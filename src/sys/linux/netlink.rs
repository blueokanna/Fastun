//! Linux and Android interface configuration over NETLINK_ROUTE.

mod codec;

use crate::os::{Error, ErrorKind, Instant, Result, fd::OwnedFd, now, reserve_error};
use alloc::{format, vec::Vec};
use core::mem::{size_of, zeroed};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use core::ptr;
use core::time::Duration;
#[cfg(feature = "std")]
use std::os::fd::{AsRawFd, FromRawFd};

use crate::IpNet;
use crate::device::Address;
use crate::sys::unix::{transport::retry, wait};
use codec::{CREATE_EXCLUSIVE, DUMP, HEADER, Request, attributes, invalid, word};

const TIMEOUT: Duration = Duration::from_secs(5);
const DUMP_ATTEMPTS: usize = 16;
// linux/if_addr.h. Bionic's libc bindings omit the extended address flags.
const IFA_FLAGS: u16 = 8;
const IFA_F_NOPREFIXROUTE: u32 = 0x200;
// linux/if_link.h
const IFLA_TUN_PI: u16 = 4;
const _: () = assert!(HEADER == size_of::<libc::nlmsghdr>());

pub(super) struct Netlink {
    socket: OwnedFd,
    seq: u32,
    buffer: Vec<u8>,
}

impl Netlink {
    pub fn new() -> Result<Self> {
        // SAFETY: no pointer arguments. The returned socket is owned by this call.
        let raw = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_ROUTE,
            )
        };
        if raw < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: raw is a new, valid descriptor.
        let socket = unsafe { OwnedFd::from_raw_fd(raw) };
        // Connect assigns a local port without an explicit bind, which Android restricts.
        // SAFETY: zero selects the kernel port and no multicast groups.
        let mut peer: libc::sockaddr_nl = unsafe { zeroed() };
        peer.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        // SAFETY: peer covers the full address and outlives connect.
        retry(|| unsafe {
            libc::connect(
                raw,
                ptr::from_ref(&peer).cast(),
                size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            ) as isize
        })?;
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(64 * 1024).map_err(reserve_error)?;
        buffer.resize(64 * 1024, 0);
        Ok(Self {
            socket,
            seq: 0,
            buffer,
        })
    }

    fn send(&self, bytes: &[u8], deadline: Instant) -> Result<()> {
        let fd = self.socket.as_raw_fd();
        while now()? < deadline {
            // SAFETY: bytes is readable for the duration of the call.
            match retry(|| unsafe { libc::send(fd, bytes.as_ptr().cast(), bytes.len(), 0) }) {
                Ok(sent) if sent == bytes.len() => return Ok(()),
                Ok(_) => return Err(ErrorKind::WriteZero.into()),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    wait(fd, libc::POLLOUT, None, Some(deadline))?
                }
                Err(error) => return Err(error),
            }
        }
        Err(ErrorKind::TimedOut.into())
    }

    fn receive(&mut self, deadline: Instant) -> Result<&[u8]> {
        let fd = self.socket.as_raw_fd();
        while now()? < deadline {
            // SAFETY: zero initializes all fields of the output address.
            let mut peer: libc::sockaddr_nl = unsafe { zeroed() };
            let mut peer_len = 0;
            // SAFETY: both output buffers are writable for the lengths passed to recvfrom.
            let result = retry(|| unsafe {
                peer_len = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
                libc::recvfrom(
                    fd,
                    self.buffer.as_mut_ptr().cast(),
                    self.buffer.len(),
                    libc::MSG_TRUNC,
                    ptr::from_mut(&mut peer).cast(),
                    &mut peer_len,
                )
            });
            match result {
                Ok(size) => {
                    // The sender address comes from the socket, unlike nlmsg_pid in the data.
                    if peer_len as usize != size_of::<libc::sockaddr_nl>()
                        || i32::from(peer.nl_family) != libc::AF_NETLINK
                        || peer.nl_pid != 0
                        || peer.nl_groups != 0
                    {
                        continue;
                    }
                    if !(HEADER..=self.buffer.len()).contains(&size) {
                        return Err(invalid());
                    }
                    return Ok(&self.buffer[..size]);
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    wait(fd, libc::POLLIN, None, Some(deadline))?
                }
                Err(error) => return Err(error),
            }
        }
        Err(ErrorKind::TimedOut.into())
    }

    /// Fold replies directly from the datagram. Each interrupted dump starts with
    /// a fresh result and a new sequence number, under the original deadline.
    fn query<T: Default>(
        &mut self,
        mut request: Request,
        deadline: Instant,
        visit: impl Fn(&mut T, u16, &[u8]) -> Result<()>,
    ) -> Result<T> {
        for _ in 0..DUMP_ATTEMPTS {
            self.seq = self.seq.wrapping_add(1).max(1);
            let mut response = request.response(self.seq);
            self.send(request.encode(self.seq), deadline)?;
            let mut result = T::default();
            loop {
                let datagram = self.receive(deadline)?;
                if response.consume(datagram, |kind, body| visit(&mut result, kind, body))? {
                    break;
                }
            }
            if !response.interrupted {
                return Ok(result);
            }
        }
        Err(Error::new(
            ErrorKind::Interrupted,
            "the interface list changed during every netlink dump",
        ))
    }

    fn apply(&mut self, request: Request) -> Result<()> {
        self.query(request, now()? + TIMEOUT, |_, _, _| Ok(()))
    }

    fn link(&mut self, index: u32) -> Result<Link> {
        let request = link_request(libc::RTM_GETLINK, index, 0, 0);
        self.query(
            request,
            now()? + TIMEOUT,
            |result: &mut Option<Link>, kind, body| {
                if kind == libc::RTM_NEWLINK {
                    *result = Some(Link::parse(index, body)?);
                }
                Ok(())
            },
        )?
        .ok_or_else(|| Error::other("the kernel did not report the link"))
    }

    pub(super) fn tun_packet_information(&mut self, index: u32) -> Result<Option<bool>> {
        Ok(self.link(index)?.packet_information)
    }

    fn set_link(&mut self, index: u32, kind: u16, value: &[u8]) -> Result<()> {
        let mut request = link_request(libc::RTM_SETLINK, index, 0, 0);
        request.attribute(kind, value)?;
        self.apply(request)
    }

    pub fn flags(&mut self, index: u32) -> Result<u32> {
        Ok(self.link(index)?.flags)
    }

    pub fn set_up(&mut self, index: u32, up: bool) -> Result<()> {
        let mask = libc::IFF_UP as u32;
        self.apply(link_request(
            libc::RTM_SETLINK,
            index,
            if up { mask } else { 0 },
            mask,
        ))
    }

    pub fn set_name(&mut self, index: u32, name: &str) -> Result<()> {
        let mut value = [0u8; libc::IF_NAMESIZE];
        if name.is_empty() || name.len() >= value.len() || name.as_bytes().contains(&0) {
            return Err(ErrorKind::InvalidInput.into());
        }
        value[..name.len()].copy_from_slice(name.as_bytes());
        self.set_link(index, libc::IFLA_IFNAME, &value[..=name.len()])
    }

    pub fn mtu(&mut self, index: u32) -> Result<u32> {
        self.link(index)?
            .mtu
            .ok_or_else(|| Error::other("the kernel did not report the MTU"))
    }

    pub fn set_mtu(&mut self, index: u32, mtu: u32) -> Result<()> {
        self.set_link(index, libc::IFLA_MTU, &mtu.to_ne_bytes())
    }

    pub fn tx_queue_len(&mut self, index: u32) -> Result<u32> {
        self.link(index)?
            .tx_queue_len
            .ok_or_else(|| Error::other("the kernel did not report the transmit queue length"))
    }

    pub fn set_tx_queue_len(&mut self, index: u32, length: u32) -> Result<()> {
        self.set_link(index, libc::IFLA_TXQLEN, &length.to_ne_bytes())
    }

    pub fn mac_address(&mut self, index: u32) -> Result<[u8; 6]> {
        self.link(index)?
            .mac
            .ok_or_else(|| Error::other("the kernel did not report a hardware address"))
    }

    pub fn set_mac_address(&mut self, index: u32, mac: [u8; 6]) -> Result<()> {
        self.set_link(index, libc::IFLA_ADDRESS, &mac)
    }

    pub fn add_address(&mut self, index: u32, address: Address, prefix_route: bool) -> Result<()> {
        let net = address.net;
        let mut flags = libc::IFA_F_PERMANENT;
        if net.addr().is_ipv6() {
            flags |= libc::IFA_F_NODAD;
        }
        if !prefix_route {
            flags |= IFA_F_NOPREFIXROUTE;
        }
        let mut request = address_request(libc::RTM_NEWADDR, index, net, flags)?;
        request.ip(libc::IFA_ADDRESS, address.peer.unwrap_or(net.addr()))?;
        if let (IpNet::V4(ip), None) = (net, address.peer)
            && ip.prefix_len() < 31
        {
            request.attribute(libc::IFA_BROADCAST, &ip.broadcast().octets())?;
        }
        request.attribute(IFA_FLAGS, &flags.to_ne_bytes())?;
        self.apply(request)?;
        if let IpAddr::V6(ip) = net.addr() {
            self.await_delivery(index, ip)?;
        }
        Ok(())
    }

    // IPv6 address installation can complete before its local route becomes visible.
    fn await_delivery(&mut self, index: u32, address: Ipv6Addr) -> Result<()> {
        let deadline = now()? + TIMEOUT;
        while now()? < deadline {
            let mut header = [0; 12];
            header[0] = libc::AF_INET6 as u8;
            header[1] = 128;
            let mut request = Request::new(libc::RTM_GETROUTE, 0, header);
            request.attribute(libc::RTA_DST, &address.octets())?;
            request.attribute(libc::RTA_OIF, &index.to_ne_bytes())?;
            let answer = self.query(request, deadline, |local: &mut bool, kind, body| {
                if kind == libc::RTM_NEWROUTE {
                    let route = body.get(..12).ok_or_else(invalid)?;
                    *local |= route[0] == libc::AF_INET6 as u8 && route[7] == libc::RTN_LOCAL;
                }
                Ok(())
            });
            match answer {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENETUNREACH | libc::EHOSTUNREACH | libc::ESRCH)
                    ) => {}
                Err(e) => return Err(e),
            }
            let pause = libc::timespec {
                tv_sec: 0,
                tv_nsec: 200_000,
            };
            // SAFETY: pause is initialized. After EINTR the next query checks the deadline.
            if unsafe { libc::nanosleep(&pause, ptr::null_mut()) } != 0 {
                let error = Error::last_os_error();
                if error.kind() != ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
        Err(Error::new(
            ErrorKind::TimedOut,
            format!("no local route for {address} on interface {index}"),
        ))
    }

    pub fn remove_address(&mut self, index: u32, net: IpNet) -> Result<()> {
        self.apply(address_request(
            libc::RTM_DELADDR,
            index,
            net,
            libc::IFA_F_PERMANENT,
        )?)
    }

    pub fn addresses(&mut self, index: u32) -> Result<Vec<IpNet>> {
        let request = Request::new(libc::RTM_GETADDR, DUMP, [0; 8]);
        self.query(
            request,
            now()? + TIMEOUT,
            |nets: &mut Vec<IpNet>, kind, body| {
                if kind == libc::RTM_NEWADDR
                    && let Some(net) = local_address(index, body)?
                {
                    nets.push(net);
                }
                Ok(())
            },
        )
    }

    pub fn add_route(&mut self, index: u32, net: IpNet, via: Option<IpAddr>) -> Result<()> {
        self.apply(route_request(libc::RTM_NEWROUTE, index, net, via)?)
    }

    pub fn remove_route(&mut self, index: u32, net: IpNet, via: Option<IpAddr>) -> Result<()> {
        self.apply(route_request(libc::RTM_DELROUTE, index, net, via)?)
    }
}

fn link_request(kind: u16, index: u32, flags: u32, change: u32) -> Request {
    let mut header = [0; 16]; // ifinfomsg
    header[4..8].copy_from_slice(&index.to_ne_bytes());
    header[8..12].copy_from_slice(&flags.to_ne_bytes());
    header[12..].copy_from_slice(&change.to_ne_bytes());
    Request::new(kind, 0, header)
}

#[derive(Default)]
struct Link {
    flags: u32,
    mtu: Option<u32>,
    tx_queue_len: Option<u32>,
    mac: Option<[u8; 6]>,
    packet_information: Option<bool>,
}

impl Link {
    fn parse(index: u32, body: &[u8]) -> Result<Self> {
        let (header, attrs) = body.split_at_checked(16).ok_or_else(invalid)?;
        if word(&header[4..8])? != index {
            return Err(invalid());
        }
        let mut link = Self {
            flags: word(&header[8..12])?,
            ..Self::default()
        };
        attributes(attrs, |kind, value| {
            match kind {
                libc::IFLA_MTU => link.mtu = Some(word(value)?),
                libc::IFLA_TXQLEN => link.tx_queue_len = Some(word(value)?),
                libc::IFLA_ADDRESS => link.mac = value.try_into().ok(),
                libc::IFLA_LINKINFO => link.packet_information = tun_packet_information(value)?,
                _ => {}
            }
            Ok(())
        })?;
        Ok(link)
    }
}

fn tun_packet_information(info: &[u8]) -> Result<Option<bool>> {
    let mut is_tun = false;
    let mut data = &[][..];
    attributes(info, |kind, value| {
        match kind {
            libc::IFLA_INFO_KIND => is_tun = value == b"tun\0",
            libc::IFLA_INFO_DATA => data = value,
            _ => {}
        }
        Ok(())
    })?;
    let mut packet_information = None;
    if is_tun {
        attributes(data, |kind, value| {
            if kind == IFLA_TUN_PI {
                packet_information = Some(match value {
                    [0] => false,
                    [1] => true,
                    _ => return Err(invalid()),
                });
            }
            Ok(())
        })?;
    }
    Ok(packet_information)
}

fn family(net: IpNet) -> u8 {
    if net.addr().is_ipv4() {
        libc::AF_INET as u8
    } else {
        libc::AF_INET6 as u8
    }
}

fn address_request(kind: u16, index: u32, net: IpNet, flags: u32) -> Result<Request> {
    let mut header = [0; 8]; // ifaddrmsg
    header[0] = family(net);
    header[1] = net.prefix_len();
    header[2] = flags as u8;
    header[4..].copy_from_slice(&index.to_ne_bytes());
    let mode = if kind == libc::RTM_NEWADDR {
        CREATE_EXCLUSIVE
    } else {
        0
    };
    let mut request = Request::new(kind, mode, header);
    request.ip(libc::IFA_LOCAL, net.addr())?;
    Ok(request)
}

fn local_address(index: u32, body: &[u8]) -> Result<Option<IpNet>> {
    let (header, attrs) = body.split_at_checked(8).ok_or_else(invalid)?;
    if word(&header[4..])? != index {
        return Ok(None);
    }
    let family = i32::from(header[0]);
    if !matches!(family, libc::AF_INET | libc::AF_INET6) {
        return Ok(None);
    }
    let mut local = None;
    attributes(attrs, |kind, value| {
        // On point-to-point links IFA_ADDRESS can describe the peer.
        if kind == libc::IFA_LOCAL || (kind == libc::IFA_ADDRESS && local.is_none()) {
            let ip = if family == libc::AF_INET {
                IpAddr::V4(Ipv4Addr::from(
                    <[u8; 4]>::try_from(value).map_err(|_| invalid())?,
                ))
            } else {
                IpAddr::V6(Ipv6Addr::from(
                    <[u8; 16]>::try_from(value).map_err(|_| invalid())?,
                ))
            };
            local = Some(IpNet::new(ip, header[1]).map_err(|_| invalid())?);
        }
        Ok(())
    })?;
    Ok(local)
}

fn route_request(kind: u16, index: u32, net: IpNet, via: Option<IpAddr>) -> Result<Request> {
    let mut header = [0; 12]; // rtmsg
    header[0] = family(net);
    header[1] = net.prefix_len();
    header[4] = libc::RT_TABLE_MAIN;
    header[5] = libc::RTPROT_STATIC;
    header[6] = if via.is_some() {
        libc::RT_SCOPE_UNIVERSE
    } else {
        libc::RT_SCOPE_LINK
    };
    header[7] = libc::RTN_UNICAST;
    let mode = if kind == libc::RTM_NEWROUTE {
        CREATE_EXCLUSIVE
    } else {
        0
    };
    let mut request = Request::new(kind, mode, header);
    request.ip(libc::RTA_DST, net.network())?;
    if let Some(gateway) = via {
        request.ip(libc::RTA_GATEWAY, gateway)?;
    }
    request.attribute(libc::RTA_OIF, &index.to_ne_bytes())?;
    Ok(request)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn route_socket_reads_a_kernel_reply_and_its_ack() {
        let index = crate::sys::unix::index_of("lo").unwrap();
        let mut socket = Netlink::new().unwrap();
        assert!(socket.mtu(index).unwrap() > 0);
        assert_ne!(socket.flags(index).unwrap() & libc::IFF_LOOPBACK as u32, 0);
        let addresses = socket.addresses(index).unwrap();
        if socket.flags(index).unwrap() & libc::IFF_UP as u32 != 0 {
            assert!(addresses.iter().any(|net| net.addr().is_loopback()));
        }
    }
}
