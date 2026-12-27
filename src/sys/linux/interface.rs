//! A Linux interface by its index, configured over rtnetlink like any other.

use crate::os::{
    Error, ErrorKind, Result,
    fd::{BorrowedFd, OwnedFd},
};
use alloc::{string::String, vec::Vec};
use core::net::{IpAddr, Ipv4Addr};
#[cfg(feature = "std")]
use std::os::fd::{AsRawFd, FromRawFd};

use ipnet::IpNet;

use super::netlink::Netlink;
use super::{metadata, refused_to_application};
use crate::device::Address;
use crate::sys::unix::{copy_name, index_of, read_name};

const THREAD_NETWORK_NAMESPACE: &core::ffi::CStr = c"/proc/thread-self/ns/net";

// The descriptor prevents namespace inode reuse while an interface index is cached.
pub(super) struct NetworkNamespace(OwnedFd);

impl NetworkNamespace {
    pub(super) fn current() -> Result<Self> {
        // SAFETY: the path is NUL-terminated and no creation mode is needed.
        let fd = unsafe {
            libc::open(
                THREAD_NETWORK_NAMESPACE.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: open returned a new descriptor owned by this call.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn for_device(fd: BorrowedFd<'_>) -> Result<Option<Self>> {
        // SAFETY: the kernel ignores the argument. Supply it for variadic libc wrappers.
        let namespace = unsafe {
            libc::ioctl(
                fd.as_raw_fd(),
                libc::TUNGETDEVNETNS,
                core::ptr::null_mut::<libc::c_void>(),
            )
        };
        if namespace < 0 {
            let error = Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ENOTTY | libc::EINVAL | libc::EPERM | libc::EACCES) => Ok(None),
                _ => Err(error),
            };
        }
        // SAFETY: the descriptor returned by the ioctl is owned by this call.
        Ok(Some(Self(unsafe { OwnedFd::from_raw_fd(namespace) })))
    }

    fn is_current(&self) -> Result<bool> {
        // stat64 avoids truncating nsfs inode numbers on 32-bit ABIs.
        // SAFETY: stat64 is plain data and the path is a live C string.
        let mut current: libc::stat64 = unsafe { core::mem::zeroed() };
        // SAFETY: current is writable and correctly aligned.
        if unsafe { libc::stat64(THREAD_NETWORK_NAMESPACE.as_ptr(), &mut current) } < 0 {
            let error = Error::last_os_error();
            return match error.kind() {
                ErrorKind::NotFound | ErrorKind::PermissionDenied => Ok(false),
                _ => Err(error),
            };
        }
        let namespace = metadata(self.0.as_raw_fd())?;
        Ok((namespace.st_dev, namespace.st_ino) == (current.st_dev, current.st_ino))
    }
}

/// The interface behind a device.
pub struct Interface {
    binding: Option<Binding>,
}

struct Binding {
    index: u32,
    namespace: NetworkNamespace,
}

impl Interface {
    pub(super) fn bind(name: &str, namespace: NetworkNamespace) -> Result<Self> {
        Ok(Self {
            binding: Some(Binding {
                index: index_of(name)?,
                namespace,
            }),
        })
    }

    pub(super) fn adopted(fd: BorrowedFd<'_>, name: &str) -> Result<Self> {
        let unknown = Self { binding: None };
        if name.is_empty() {
            return Ok(unknown);
        }

        let Some(namespace) = NetworkNamespace::for_device(fd)? else {
            return Ok(unknown);
        };
        if !namespace.is_current()? {
            return Ok(unknown);
        }
        match Self::bind(name, namespace) {
            Err(error) if refused_to_application(&error) => Ok(unknown),
            result => result,
        }
    }

    fn known(&self) -> Result<u32> {
        let binding = self.binding.as_ref().ok_or_else(|| {
            Error::new(
                ErrorKind::Unsupported,
                "the interface of the adopted descriptor could not be verified",
            )
        })?;
        if !binding.namespace.is_current()? {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "interface access requires its original network namespace",
            ));
        }
        Ok(binding.index)
    }

    fn netlink<T>(&self, request: impl FnOnce(&mut Netlink, u32) -> Result<T>) -> Result<T> {
        let index = self.known()?;
        request(&mut Netlink::new()?, index)
    }

    pub(super) fn packet_information(&self) -> Result<Option<bool>> {
        match self.netlink(Netlink::tun_packet_information) {
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::Unsupported
                ) =>
            {
                Ok(None)
            }
            result => result,
        }
    }

    pub fn name(&self) -> Result<String> {
        let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
        // SAFETY: `name` holds the longest name and its NUL.
        if unsafe { libc::if_indextoname(self.known()?, name.as_mut_ptr()) }.is_null() {
            return Err(Error::last_os_error());
        }
        Ok(read_name(&name))
    }

    pub fn set_name(&self, name: &str) -> Result<()> {
        self.netlink(|socket, index| socket.set_name(index, name))
    }

    pub fn index(&self) -> u32 {
        self.binding.as_ref().map_or(0, |binding| binding.index)
    }

    pub fn mtu(&self) -> Result<u32> {
        self.netlink(Netlink::mtu)
    }

    pub fn set_mtu(&self, mtu: u32) -> Result<()> {
        self.netlink(|socket, index| socket.set_mtu(index, mtu))
    }

    pub fn is_up(&self) -> Result<bool> {
        Ok(self.netlink(Netlink::flags)? & libc::IFF_UP as u32 != 0)
    }

    pub fn set_up(&self, up: bool) -> Result<()> {
        self.netlink(|socket, index| socket.set_up(index, up))
    }

    pub fn is_running(&self) -> Result<bool> {
        let mask = (libc::IFF_UP | libc::IFF_RUNNING) as u32;
        Ok(self.netlink(Netlink::flags)? & mask == mask)
    }

    pub fn addresses(&self) -> Result<Vec<IpNet>> {
        self.netlink(Netlink::addresses)
    }

    pub fn add_address(&self, address: Address, prefix_route: bool) -> Result<()> {
        self.netlink(|socket, index| socket.add_address(index, address, prefix_route))
    }

    pub fn remove_address(&self, net: IpNet) -> Result<()> {
        self.netlink(|socket, index| socket.remove_address(index, net))
    }

    /// The broadcast address of the first IPv4 address. The system says 0.0.0.0 for an address
    /// without one, such as one of a subnet of one or two addresses.
    pub fn broadcast(&self) -> Result<Option<Ipv4Addr>> {
        let mut request = self.request()?;
        match ioctl(libc::SIOCGIFBRDADDR, &mut request) {
            // SAFETY: SIOCGIFBRDADDR filled in an IPv4 socket address.
            Ok(()) => Ok(Some(unsafe { ipv4_of(&request.ifr_ifru.ifru_broadaddr) })
                .filter(|address| !address.is_unspecified())),
            Err(error) if error.raw_os_error() == Some(libc::EADDRNOTAVAIL) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn set_broadcast(&self, broadcast: Ipv4Addr) -> Result<()> {
        let mut request = self.request()?;
        request.ifr_ifru.ifru_broadaddr = sockaddr_v4(broadcast);
        ioctl(libc::SIOCSIFBRDADDR, &mut request)
    }

    pub fn mac_address(&self) -> Result<[u8; 6]> {
        self.netlink(Netlink::mac_address)
    }

    pub fn set_mac_address(&self, mac: [u8; 6]) -> Result<()> {
        self.netlink(|socket, index| socket.set_mac_address(index, mac))
    }

    pub fn add_route(&self, net: IpNet, via: Option<IpAddr>) -> Result<()> {
        self.netlink(|socket, index| socket.add_route(index, net, via))
    }

    pub fn remove_route(&self, net: IpNet, via: Option<IpAddr>) -> Result<()> {
        self.netlink(|socket, index| socket.remove_route(index, net, via))
    }

    pub fn tx_queue_len(&self) -> Result<u32> {
        self.netlink(Netlink::tx_queue_len)
    }

    pub fn set_tx_queue_len(&self, packets: u32) -> Result<()> {
        self.netlink(|socket, index| socket.set_tx_queue_len(index, packets))
    }

    fn request(&self) -> Result<libc::ifreq> {
        // SAFETY: `ifreq` is plain old data.
        let mut request: libc::ifreq = unsafe { core::mem::zeroed() };
        copy_name(&self.name()?, &mut request.ifr_name)?;
        Ok(request)
    }
}

fn ioctl(request: libc::c_ulong, argument: &mut libc::ifreq) -> Result<()> {
    // SAFETY: plain socket creation; the descriptor is owned right away.
    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if socket < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: `socket` is new and owned by nobody else.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    // SAFETY: each request is paired with an `ifreq` it reads and writes.
    if unsafe {
        libc::ioctl(
            socket.as_raw_fd(),
            request as _,
            argument as *mut libc::ifreq,
        )
    } < 0
    {
        return Err(Error::last_os_error());
    }
    Ok(())
}

fn sockaddr_v4(ip: Ipv4Addr) -> libc::sockaddr {
    // SAFETY: plain old data.
    let mut address: libc::sockaddr_in = unsafe { core::mem::zeroed() };
    address.sin_family = libc::AF_INET as libc::sa_family_t;
    address.sin_addr.s_addr = u32::from(ip).to_be();
    // SAFETY: a `sockaddr_in` is as large as a `sockaddr`.
    unsafe { core::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(address) }
}

/// # Safety
///
/// `address` must hold an IPv4 socket address.
unsafe fn ipv4_of(address: &libc::sockaddr) -> Ipv4Addr {
    // SAFETY: the caller says it is a `sockaddr_in`, which is no larger than a `sockaddr`; it is
    // read where it lies, which a `sockaddr_in` need not be aligned for.
    let address = unsafe {
        core::ptr::read_unaligned((address as *const libc::sockaddr).cast::<libc::sockaddr_in>())
    };
    Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr))
}
