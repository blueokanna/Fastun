//! Linux and Android: `/dev/net/tun`, which Android has as `/dev/tun`, with `IFF_VNET_HDR`
//! offloads and multiple queues. TUN and TAP interfaces are the same device, opened with
//! another flag.

mod interface;
mod netlink;
#[cfg(all(feature = "uring", target_os = "linux", target_pointer_width = "64"))]
mod uring;
#[cfg(not(all(feature = "uring", target_os = "linux", target_pointer_width = "64")))]
#[path = "nouring.rs"]
mod uring;

use crate::os::fd::{BorrowedFd, OwnedFd, RawFd};
use crate::os::{Error, ErrorKind, Mutex, Result, lock};
use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
#[cfg(feature = "std")]
use std::os::fd::{AsFd, AsRawFd, FromRawFd};

use crate::wire::{Framing, MAX_PREFIX, Prefix, Takes, VIRTIO_HEADER};

pub use interface::Interface;
use interface::NetworkNamespace;

use super::unix::transport::{Facts, Gathered, Sink, Source};
use super::unix::{Queue, copy_name, read_name, set_nonblocking};
use crate::device::{Offload, Options};

/// Stop the queue instead of dropping packets when the ring is full (Linux 7.3).
const IFF_BACKPRESSURE: libc::c_int = 0x0080;
const IFF_TUN_EXCL: libc::c_int = 0x8000;
const TUN_F_TCP: libc::c_uint =
    libc::TUN_F_CSUM | libc::TUN_F_TSO4 | libc::TUN_F_TSO6 | libc::TUN_F_TSO_ECN;
const TUN_F_UDP: libc::c_uint = libc::TUN_F_USO4 | libc::TUN_F_USO6;

/// A TUN or TAP device.
pub struct Tunnel {
    interface: Interface,
    ethernet: bool,
    /// The flags the queues are opened with, for opening more.
    flags: libc::c_int,
    /// Queues are only ever added, so a queue lives as long as the device.
    queues: Mutex<Vec<Arc<Queue>>>,
    /// The size of the `virtio_net_hdr` in front of every frame, or zero without offloads.
    vnet_len: usize,
    offload: Offload,
    packet_information: bool,
    udp_max_segments: usize,
    uring: uring::Mode,
}

impl Facts for Tunnel {
    fn takes(&self) -> Takes {
        let prefix = if self.vnet_len > 0 {
            Prefix::Virtio(self.vnet_len)
        } else {
            Prefix::None
        };
        Takes {
            framing: Framing {
                prefix,
                ethernet: self.ethernet && !self.packet_information,
            },
            tcp: self.offload.tcp,
            udp: self.offload.udp,
            udp_max_segments: self.udp_max_segments,
            max_frame: usize::MAX,
        }
    }
}

impl super::Tunnel for Tunnel {
    type Source = Source<Tunnel, uring::Reads>;
    type Sink = Sink<Tunnel, Gathered>;

    fn create(options: &Options) -> Result<Tunnel> {
        let namespace = NetworkNamespace::current()?;
        let uring = uring::choose(options)?;
        let first = open_tun()?;
        let mut features: libc::c_uint = 0;
        // SAFETY: TUNGETFEATURES writes one unsigned int.
        if unsafe { libc::ioctl(first.as_raw_fd(), libc::TUNGETFEATURES, &mut features) } < 0 {
            return Err(Error::last_os_error());
        }
        let flags = creation_flags(options, features as libc::c_int)?;
        let exclusive = if options.reuse { 0 } else { IFF_TUN_EXCL };

        let (first, name) = attach(first, options.name.as_deref(), flags | exclusive)?;
        let mut fds = vec![first];
        for _ in 1..options.queues {
            fds.push(attach(open_tun()?, Some(&name), flags)?.0);
        }
        let (vnet_len, offload) = if flags & libc::IFF_VNET_HDR != 0 {
            (
                vnet_size(fds[0].as_raw_fd())?,
                negotiate(fds[0].as_raw_fd())?,
            )
        } else {
            (0, Offload::default())
        };
        Ok(Tunnel {
            interface: Interface::bind(&name, namespace)?,
            ethernet: options.ethernet,
            flags,
            queues: Mutex::new(fds.into_iter().map(|fd| Arc::new(Queue::new(fd))).collect()),
            vnet_len,
            offload,
            packet_information: options.packet_information,
            udp_max_segments: udp_max_segments(),
            uring,
        })
    }

    fn queues(&self) -> usize {
        lock(&self.queues).len()
    }

    fn source(self: &Arc<Tunnel>, queue: usize, frames: usize) -> Result<Self::Source> {
        let reads = uring::Reads::new(self.uring, frames)?;
        Source::new(self.clone(), &self.queue(queue)?, reads, frames)
    }

    fn sink(self: &Arc<Tunnel>, queue: usize) -> Result<Self::Sink> {
        Ok(Sink::new(
            self.clone(),
            &self.queue(queue)?,
            Gathered::default(),
        ))
    }

    fn interface(&self) -> &Interface {
        &self.interface
    }

    fn offload(&self) -> Offload {
        self.offload
    }

    fn packet_information(&self) -> bool {
        self.packet_information
    }

    fn set_persist(&self, persist: bool) -> Result<()> {
        self.tun_ioctl(libc::TUNSETPERSIST, libc::c_ulong::from(persist))
    }

    fn prepare(&self, options: &Options) -> Result<()> {
        if let Some(length) = options.tx_queue_len {
            self.interface.set_tx_queue_len(length)?;
        }
        if let Some(uid) = options.owner {
            self.set_owner(uid)?;
        }
        if let Some(gid) = options.group {
            self.set_group(gid)?;
        }
        Ok(())
    }
}

impl super::Descriptors for Tunnel {
    fn queue_fd(&self, queue: usize) -> Result<BorrowedFd<'_>> {
        let fd = self.queue(queue)?.raw_fd();
        // SAFETY: queues are never removed, so the descriptor stays open as long as the device.
        Ok(unsafe { BorrowedFd::borrow_raw(fd) })
    }

    fn into_fd(self) -> core::result::Result<OwnedFd, Tunnel> {
        let mut queues = lock(&self.queues);
        if queues.len() == 1 {
            match Arc::try_unwrap(queues.pop().expect("one queue")) {
                Ok(queue) => return Ok(queue.into_fd()),
                Err(queue) => queues.push(queue),
            }
        }
        drop(queues);
        Err(self)
    }
}

impl super::Adopt for Tunnel {
    fn adopt(fd: OwnedFd, ethernet: bool) -> Result<Tunnel> {
        Self::adopt_with_packet_information(fd, ethernet, None)
    }
}

impl Tunnel {
    pub(crate) fn adopt_with_packet_information(
        fd: OwnedFd,
        ethernet: bool,
        expected: Option<bool>,
    ) -> Result<Tunnel> {
        let (name, flags) = match get_iff(fd.as_raw_fd()) {
            Ok(found) => found,
            Err(error) if refused_to_application(&error) => {
                validate_vpn_descriptor(fd.as_raw_fd())?;
                (String::new(), libc::IFF_TUN | libc::IFF_NO_PI)
            }
            Err(error) => return Err(error),
        };
        if (flags & libc::IFF_TAP != 0) != ethernet {
            let (is, wanted) = if ethernet {
                ("TUN", "TAP")
            } else {
                ("TAP", "TUN")
            };
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("the descriptor is of a {is} interface, not of a {wanted} interface"),
            ));
        }
        let interface = Interface::adopted(fd.as_fd(), &name)?;
        // TUNGETIFF reports IFF_NOFILTER in the same bit as IFF_NO_PI.
        let reported = if flags & libc::IFF_NO_PI == 0 {
            Some(true)
        } else {
            interface.packet_information()?
        };
        if let (Some(expected), Some(reported)) = (expected, reported)
            && expected != reported
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "the descriptor's packet information does not match the requested layout",
            ));
        }
        let packet_information = reported.or(expected).unwrap_or(false);
        let flags = if packet_information {
            flags & !libc::IFF_NO_PI
        } else {
            flags | libc::IFF_NO_PI
        };
        // Packet-information mode passes the complete kernel record, including any virtio header.
        let (vnet_len, offload) = if !packet_information && flags & libc::IFF_VNET_HDR != 0 {
            (vnet_size(fd.as_raw_fd())?, negotiate(fd.as_raw_fd())?)
        } else {
            (0, Offload::default())
        };
        set_nonblocking(fd.as_raw_fd())?;
        Ok(Tunnel {
            interface,
            ethernet,
            flags: flags & !libc::IFF_PERSIST,
            queues: Mutex::new(vec![Arc::new(Queue::new(fd))]),
            vnet_len,
            offload,
            packet_information,
            udp_max_segments: udp_max_segments(),
            uring: uring::adopted(),
        })
    }

    pub fn set_owner(&self, uid: u32) -> Result<()> {
        self.tun_ioctl(libc::TUNSETOWNER, libc::c_ulong::from(uid))
    }

    pub fn set_group(&self, gid: u32) -> Result<()> {
        self.tun_ioctl(libc::TUNSETGROUP, libc::c_ulong::from(gid))
    }

    /// Opens one more queue of a device made with several, and returns its number.
    pub fn add_queue(&self) -> Result<usize> {
        if self.flags & libc::IFF_MULTI_QUEUE == 0 {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "the device was made with one queue",
            ));
        }
        let name = self.interface.name()?;
        let (fd, _) = attach(open_tun()?, Some(&name), self.flags)?;
        let mut queues = lock(&self.queues);
        queues.push(Arc::new(Queue::new(fd)));
        Ok(queues.len() - 1)
    }

    fn tun_ioctl(&self, request: libc::Ioctl, value: libc::c_ulong) -> Result<()> {
        let fd = self.queue(0)?.raw_fd();
        // SAFETY: the request takes its argument by value.
        if unsafe { libc::ioctl(fd, request, value) } < 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }

    fn queue(&self, queue: usize) -> Result<Arc<Queue>> {
        let queues = lock(&self.queues);
        queues.get(queue).cloned().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "the device has {} queues, there is no queue {queue}",
                    queues.len()
                ),
            )
        })
    }
}

fn creation_flags(options: &Options, supported: libc::c_int) -> Result<libc::c_int> {
    let mut required = if options.ethernet {
        libc::IFF_TAP
    } else {
        libc::IFF_TUN
    };
    if !options.packet_information {
        required |= libc::IFF_NO_PI;
    }
    if options.queues > 1 {
        required |= libc::IFF_MULTI_QUEUE;
    }
    let missing = required & !supported;
    if missing != 0 {
        return Err(Error::new(
            ErrorKind::Unsupported,
            format!("the kernel's TUN driver lacks required flags {missing:#x}"),
        ));
    }
    let mut optional = 0;
    if options.offload && !options.packet_information {
        optional |= libc::IFF_VNET_HDR;
    }
    if options.backpressure {
        optional |= IFF_BACKPRESSURE;
    }
    Ok(required | (optional & supported))
}

fn open_tun() -> Result<OwnedFd> {
    #[cfg(target_os = "android")]
    match open_clone_device(c"/dev/tun") {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        result => return result,
    }
    open_clone_device(c"/dev/net/tun")
}

fn open_clone_device(path: &core::ffi::CStr) -> Result<OwnedFd> {
    // SAFETY: a plain open of a NUL-terminated path.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDWR | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        let error = Error::last_os_error();
        return Err(Error::new(
            error.kind(),
            format!("opening {}: {error}", path.to_string_lossy()),
        ));
    }
    // SAFETY: `fd` is new and owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn attach(fd: OwnedFd, name: Option<&str>, flags: libc::c_int) -> Result<(OwnedFd, String)> {
    // SAFETY: `ifreq` is plain old data.
    let mut request: libc::ifreq = unsafe { core::mem::zeroed() };
    if let Some(name) = name {
        copy_name(name, &mut request.ifr_name)?;
    }
    request.ifr_ifru.ifru_flags = flags as libc::c_short;
    // SAFETY: TUNSETIFF reads and writes the `ifreq`.
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::TUNSETIFF, &mut request) } < 0 {
        let error = Error::last_os_error();
        let what = if flags & IFF_TUN_EXCL != 0 && error.raw_os_error() == Some(libc::EBUSY) {
            "an interface of that name exists"
        } else {
            "creating the interface"
        };
        return Err(Error::new(error.kind(), format!("{what}: {error}")));
    }
    Ok((fd, read_name(&request.ifr_name)))
}

fn refused_to_application(error: &Error) -> bool {
    cfg!(any(target_os = "android", target_env = "ohos"))
        && matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM))
}

fn metadata(fd: RawFd) -> Result<libc::stat64> {
    // SAFETY: zero initializes the stat record including its padding fields.
    let mut stat: libc::stat64 = unsafe { core::mem::zeroed() };
    // SAFETY: the output points to a complete stat64 record.
    if unsafe { libc::fstat64(fd, &mut stat) } < 0 {
        return Err(Error::last_os_error());
    }
    Ok(stat)
}

fn validate_vpn_descriptor(fd: RawFd) -> Result<()> {
    // Linux encodes the TUN driver's major 10 and minor 200 in the low 16 bits of st_rdev.
    let stat = metadata(fd)?;
    let mode = stat.st_mode as libc::mode_t;
    if mode & libc::S_IFMT != libc::S_IFCHR || stat.st_rdev != ((10 << 8) | 200) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "the VPN descriptor does not belong to the TUN driver",
        ));
    }
    Ok(())
}

fn get_iff(fd: RawFd) -> Result<(String, libc::c_int)> {
    // SAFETY: `ifreq` is plain old data.
    let mut request: libc::ifreq = unsafe { core::mem::zeroed() };
    // SAFETY: TUNGETIFF writes the `ifreq`.
    if unsafe { libc::ioctl(fd, libc::TUNGETIFF, &mut request) } < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: TUNGETIFF filled in the flags member.
    let flags = unsafe { request.ifr_ifru.ifru_flags };
    Ok((
        read_name(&request.ifr_name),
        libc::c_int::from(flags) & 0xffff,
    ))
}

fn vnet_size(fd: RawFd) -> Result<usize> {
    let mut size: libc::c_int = 0;
    // SAFETY: TUNGETVNETHDRSZ writes one int.
    if unsafe { libc::ioctl(fd, libc::TUNGETVNETHDRSZ, &mut size) } < 0 {
        return Err(Error::last_os_error());
    }
    let size =
        usize::try_from(size).map_err(|_| Error::other("the virtio header size is negative"))?;
    if !(VIRTIO_HEADER..=MAX_PREFIX).contains(&size) {
        return Err(Error::other(format!(
            "a virtio header of {size} bytes is not supported"
        )));
    }
    Ok(size)
}

/// Tells the kernel which segments this side takes: TCP always, UDP where the kernel knows how
/// (Linux 6.2 and later).
fn negotiate(fd: RawFd) -> Result<Offload> {
    // SAFETY: TUNSETOFFLOAD takes its argument by value.
    if unsafe {
        libc::ioctl(
            fd,
            libc::TUNSETOFFLOAD,
            libc::c_ulong::from(TUN_F_TCP | TUN_F_UDP),
        )
    } == 0
    {
        return Ok(Offload {
            tcp: true,
            udp: true,
        });
    }
    let error = Error::last_os_error();
    if error.raw_os_error() != Some(libc::EINVAL) {
        return Err(error);
    }
    // SAFETY: as above.
    if unsafe { libc::ioctl(fd, libc::TUNSETOFFLOAD, libc::c_ulong::from(TUN_F_TCP)) } < 0 {
        return Err(Error::last_os_error());
    }
    Ok(Offload {
        tcp: true,
        udp: false,
    })
}

pub(crate) fn kernel_version() -> (u32, u32) {
    // SAFETY: `utsname` is plain old data that `uname` fills in.
    let mut name: libc::utsname = unsafe { core::mem::zeroed() };
    // SAFETY: `name` is writable.
    if unsafe { libc::uname(&mut name) } < 0 {
        return (0, 0);
    }
    let release = read_name(&name.release);
    let mut numbers = release.split(|c: char| !c.is_ascii_digit());
    let major = numbers
        .next()
        .and_then(|part| part.parse().ok())
        .unwrap_or(0);
    let minor = numbers
        .next()
        .and_then(|part| part.parse().ok())
        .unwrap_or(0);
    (major, minor)
}

/// `UDP_MAX_SEGMENTS`: 64 until Linux 6.10, 128 since.
fn udp_max_segments() -> usize {
    if kernel_version() >= (6, 10) { 128 } else { 64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_requires_the_requested_framing_and_queue_flags() {
        let mut options = Options {
            name: None,
            ethernet: false,
            mtu: None,
            addresses: Vec::new(),
            mac_address: None,
            queues: 1,
            offload: true,
            packet_information: false,
            up: crate::device::Up::Yes,
            prefix_routes: true,
            persist: None,
            reuse: true,
            #[cfg(target_os = "linux")]
            uring: crate::Uring::Off,
            backpressure: true,
            tx_queue_len: None,
            owner: None,
            group: None,
        };
        let plain = libc::IFF_TUN | libc::IFF_NO_PI;
        let offload = libc::IFF_VNET_HDR | IFF_BACKPRESSURE;
        assert_eq!(creation_flags(&options, plain).unwrap(), plain);
        assert_eq!(
            creation_flags(&options, plain | offload).unwrap(),
            plain | offload
        );
        options.queues = 2;
        assert_eq!(
            creation_flags(&options, plain).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        options.packet_information = true;
        let supplied = plain | offload | libc::IFF_MULTI_QUEUE;
        assert_eq!(
            creation_flags(&options, supplied).unwrap(),
            libc::IFF_TUN | IFF_BACKPRESSURE | libc::IFF_MULTI_QUEUE
        );
    }

    #[test]
    fn vpn_descriptor_check_rejects_a_different_character_device() {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(
            validate_vpn_descriptor(file.as_raw_fd())
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
}
