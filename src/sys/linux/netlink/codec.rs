//! Length-delimited Linux UAPI records. Headers and integer attributes use native
//! byte order. No casts or alignment assumptions are made about receive buffers.

use std::io::{Error, ErrorKind, Result};

pub(super) const HEADER: usize = 16;
const ATTRIBUTE: usize = 4;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_ACK: u16 = 4;
const NLM_F_DUMP_INTR: u16 = 16;
pub(super) const DUMP: u16 = 0x300;
pub(super) const CREATE_EXCLUSIVE: u16 = 0x600;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLMSG_OVERRUN: u16 = 4;

/// The largest request is an IPv6 route with a destination, gateway and output
/// interface. A link update has just one attribute, at most IFNAMSIZ bytes.
pub(super) struct Request {
    bytes: [u8; 96],
    len: usize,
    dump: bool,
}

impl Request {
    pub fn new<const N: usize>(kind: u16, flags: u16, body: [u8; N]) -> Self {
        const { assert!(matches!(N, 8 | 12 | 16)) } // ifaddrmsg, rtmsg, ifinfomsg
        let mut bytes = [0; 96];
        bytes[4..6].copy_from_slice(&kind.to_ne_bytes());
        bytes[6..8].copy_from_slice(&(flags | NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
        bytes[HEADER..HEADER + N].copy_from_slice(&body);
        Self { bytes, len: HEADER + N, dump: flags & DUMP == DUMP }
    }

    pub fn attribute(&mut self, kind: u16, value: &[u8]) -> Result<()> {
        let remaining = self.bytes.len() - self.len;
        if remaining < ATTRIBUTE || value.len() > remaining - ATTRIBUTE {
            return Err(Error::new(ErrorKind::InvalidInput, "netlink request exceeds its buffer"));
        }
        let len = ATTRIBUTE + value.len();
        let out = &mut self.bytes[self.len..self.len + len];
        out[..2].copy_from_slice(&(len as u16).to_ne_bytes());
        out[2..4].copy_from_slice(&kind.to_ne_bytes());
        out[4..].copy_from_slice(value);
        self.len += len.next_multiple_of(4);
        Ok(())
    }

    pub fn ip(&mut self, kind: u16, ip: core::net::IpAddr) -> Result<()> {
        match ip {
            core::net::IpAddr::V4(ip) => self.attribute(kind, &ip.octets()),
            core::net::IpAddr::V6(ip) => self.attribute(kind, &ip.octets()),
        }
    }

    pub fn encode(&mut self, sequence: u32) -> &[u8] {
        self.bytes[..4].copy_from_slice(&(self.len as u32).to_ne_bytes());
        self.bytes[8..12].copy_from_slice(&sequence.to_ne_bytes());
        &self.bytes[..self.len]
    }

    pub fn response(&self, sequence: u32) -> Response {
        Response { sequence, dump: self.dump, interrupted: false }
    }
}

pub(super) fn invalid() -> Error {
    Error::new(ErrorKind::InvalidData, "malformed rtnetlink reply")
}

pub(super) fn word(bytes: &[u8]) -> Result<u32> {
    Ok(u32::from_ne_bytes(bytes.try_into().map_err(|_| invalid())?))
}

fn take<'a>(data: &mut &'a [u8], len: usize, header: usize) -> Result<&'a [u8]> {
    let payload = data.get(header..len).ok_or_else(invalid)?;
    // Linux permits the final record to omit its alignment padding.
    *data = if len == data.len() {
        &[]
    } else {
        data.get(len.next_multiple_of(4)..).ok_or_else(invalid)?
    };
    Ok(payload)
}

pub(super) fn attributes(mut data: &[u8], mut visit: impl FnMut(u16, &[u8]) -> Result<()>) -> Result<()> {
    while !data.is_empty() {
        let [a, b, c, d, ..] = *data else { return Err(invalid()) };
        let len = usize::from(u16::from_ne_bytes([a, b]));
        let kind = u16::from_ne_bytes([c, d]) & 0x3fff; // NLA_TYPE_MASK
        visit(kind, take(&mut data, len, ATTRIBUTE)?)?;
    }
    Ok(())
}

pub(super) struct Response {
    sequence: u32,
    dump: bool,
    pub interrupted: bool,
}

impl Response {
    /// A successful ACK ends a single request. Dumps require NLMSG_DONE even if
    /// the ACK arrived first. Discard other sequences before decoding their payload.
    pub fn consume(&mut self, mut data: &[u8], mut visit: impl FnMut(u16, &[u8]) -> Result<()>) -> Result<bool> {
        while !data.is_empty() {
            let header = data.get(..HEADER).ok_or_else(invalid)?;
            let len = word(&header[..4])? as usize;
            let payload = take(&mut data, len, HEADER)?;
            if word(&header[8..12])? != self.sequence { continue; }
            let kind = u16::from_ne_bytes([header[4], header[5]]);
            let flags = u16::from_ne_bytes([header[6], header[7]]);
            self.interrupted |= self.dump && flags & NLM_F_DUMP_INTR != 0;
            match kind {
                NLMSG_ERROR | NLMSG_DONE => {
                    if kind == NLMSG_ERROR || !payload.is_empty() {
                        let status = word(payload.get(..4).ok_or_else(invalid)?)? as i32;
                        if status != 0 {
                            let errno = status.checked_neg().filter(|n| *n > 0).ok_or_else(invalid)?;
                            return Err(Error::from_raw_os_error(errno));
                        }
                    }
                    if !self.dump || kind == NLMSG_DONE { return Ok(true); }
                }
                NLMSG_OVERRUN => return Err(Error::new(ErrorKind::InvalidData, "netlink receive overrun")),
                16.. => visit(kind, payload)?,
                _ => {}
            }
        }
        Ok(false)
    }
}
