//! Length-delimited Linux UAPI records. Headers and integer attributes use native
//! byte order. No casts or alignment assumptions are made about receive buffers.

use crate::os::{Error, ErrorKind, Result};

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
        Self {
            bytes,
            len: HEADER + N,
            dump: flags & DUMP == DUMP,
        }
    }

    pub fn attribute(&mut self, kind: u16, value: &[u8]) -> Result<()> {
        let remaining = self.bytes.len() - self.len;
        if remaining < ATTRIBUTE || value.len() > remaining - ATTRIBUTE {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "netlink request exceeds its buffer",
            ));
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
        Response {
            sequence,
            dump: self.dump,
            interrupted: false,
        }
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

pub(super) fn attributes<'a>(
    mut data: &'a [u8],
    mut visit: impl FnMut(u16, &'a [u8]) -> Result<()>,
) -> Result<()> {
    while !data.is_empty() {
        let [a, b, c, d, ..] = *data else {
            return Err(invalid());
        };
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
    pub fn consume(
        &mut self,
        mut data: &[u8],
        mut visit: impl FnMut(u16, &[u8]) -> Result<()>,
    ) -> Result<bool> {
        while !data.is_empty() {
            let header = data.get(..HEADER).ok_or_else(invalid)?;
            let len = word(&header[..4])? as usize;
            let payload = take(&mut data, len, HEADER)?;
            if word(&header[8..12])? != self.sequence {
                continue;
            }
            let kind = u16::from_ne_bytes([header[4], header[5]]);
            let flags = u16::from_ne_bytes([header[6], header[7]]);
            self.interrupted |= self.dump && flags & NLM_F_DUMP_INTR != 0;
            match kind {
                NLMSG_ERROR | NLMSG_DONE => {
                    // Even a capped ACK carries the original nlmsghdr after the status.
                    if kind == NLMSG_ERROR && payload.len() < 4 + HEADER {
                        return Err(invalid());
                    }
                    if kind == NLMSG_ERROR || !payload.is_empty() {
                        let status = word(payload.get(..4).ok_or_else(invalid)?)? as i32;
                        if status != 0 {
                            let errno = status
                                .checked_neg()
                                .filter(|n| *n > 0)
                                .ok_or_else(invalid)?;
                            return Err(Error::from_raw_os_error(errno));
                        }
                    }
                    let terminal = if self.dump { NLMSG_DONE } else { NLMSG_ERROR };
                    if kind == terminal {
                        return Ok(true);
                    }
                }
                NLMSG_OVERRUN => {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "netlink receive overrun",
                    ));
                }
                16.. => visit(kind, payload)?,
                _ => {}
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{borrow::ToOwned, vec, vec::Vec};

    fn reply(kind: u16, seq: u32, flags: u16, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((HEADER + body.len()) as u32).to_ne_bytes());
        out.extend_from_slice(&kind.to_ne_bytes());
        out.extend_from_slice(&flags.to_ne_bytes());
        out.extend_from_slice(&seq.to_ne_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn request_aligns_attributes_and_preserves_ip_byte_order() {
        let mut request = Request::new(24, CREATE_EXCLUSIVE, [0; 12]);
        request.attribute(19, &[1, 2, 3]).unwrap();
        request.ip(5, "2001:db8::1".parse().unwrap()).unwrap();
        assert!(request.attribute(42, &[0; 96]).is_err());
        let bytes = request.encode(9);
        assert_eq!(word(&bytes[..4]).unwrap(), 56);
        assert_eq!(bytes[6..8], 0x605u16.to_ne_bytes());
        assert_eq!(bytes[8..12], 9u32.to_ne_bytes());
        assert_eq!(bytes[28..30], 7u16.to_ne_bytes());
        assert_eq!(bytes[32..36], [1, 2, 3, 0]);
        assert_eq!(bytes[40..44], [0x20, 1, 0x0d, 0xb8]);
        assert_eq!(bytes[55], 1);
        let mut decoded = Vec::new();
        attributes(&bytes[28..], |kind, value| {
            decoded.push((kind, value.to_owned()));
            Ok(())
        })
        .unwrap();
        assert_eq!(decoded, [(19, vec![1, 2, 3]), (5, bytes[40..].to_owned())]);
        let mut last = Vec::new();
        attributes(&bytes[28..35], |_, value| {
            last.extend_from_slice(value);
            Ok(())
        })
        .unwrap();
        assert_eq!(last, [1, 2, 3]);
    }

    #[test]
    fn dumps_ignore_stale_sequences_and_wait_for_done_after_ack() {
        let mut response = Request::new(22, DUMP, [0; 8]).response(3);
        let mut datagram = reply(NLMSG_ERROR, 2, 0, &(-1i32).to_ne_bytes());
        datagram.extend(reply(20, 3, NLM_F_DUMP_INTR, &[3; 8]));
        datagram.extend(reply(NLMSG_ERROR, 3, 0, &[0; 20]));
        let mut messages = Vec::new();
        let done = response
            .consume(&datagram, |kind, body| {
                messages.push((kind, body.to_vec()));
                Ok(())
            })
            .unwrap();
        assert!(!done);
        assert!(response.interrupted);
        assert_eq!(messages, [(20, vec![3; 8])]);
        assert!(
            response
                .consume(&reply(NLMSG_DONE, 3, 0, &[0; 4]), |_, _| unreachable!())
                .unwrap()
        );
    }

    #[test]
    fn a_single_reply_requires_an_ack_and_reports_receive_overrun() {
        let mut response = Request::new(18, 0, [0; 16]).response(17);
        let data = reply(16, 17, 0, &[0; 16]);
        let mut seen = false;
        assert!(
            !response
                .consume(&data, |kind, body| {
                    assert_eq!((kind, body.len()), (16, 16));
                    seen = true;
                    Ok(())
                })
                .unwrap()
        );
        assert!(seen);
        let done = reply(NLMSG_DONE, 17, 0, &[]);
        assert!(!response.consume(&done, |_, _| unreachable!()).unwrap());
        let truncated = reply(NLMSG_ERROR, 17, 0, &[0; 19]);
        assert!(response.consume(&truncated, |_, _| unreachable!()).is_err());
        let ack = reply(NLMSG_ERROR, 17, 0, &[0; 20]);
        assert!(response.consume(&ack, |_, _| unreachable!()).unwrap());
        let overrun = reply(NLMSG_OVERRUN, 17, 0, &[]);
        assert_eq!(
            response
                .consume(&overrun, |_, _| unreachable!())
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn truncated_records_and_invalid_status_are_rejected() {
        let mut response = Request::new(18, 0, [0; 16]).response(7);
        let record = reply(16, 7, 0, &[0; 16]);
        for end in 1..record.len() {
            assert!(
                response
                    .consume(&record[..end], |_, _| unreachable!())
                    .is_err()
            );
        }
        for status in [1i32, i32::MIN] {
            let mut ack = [0; 20];
            ack[..4].copy_from_slice(&status.to_ne_bytes());
            let bytes = reply(NLMSG_ERROR, 7, 0, &ack);
            assert_eq!(
                response
                    .consume(&bytes, |_, _| unreachable!())
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData
            );
        }
        let error = reply(NLMSG_DONE, 7, 0, &(-16i32).to_ne_bytes());
        assert_eq!(
            response
                .consume(&error, |_, _| unreachable!())
                .unwrap_err()
                .raw_os_error(),
            Some(16)
        );
        for len in [0u16, 1, 3, 6, u16::MAX] {
            let mut attr = [0; 5];
            attr[..2].copy_from_slice(&len.to_ne_bytes());
            assert!(attributes(&attr, |_, _| unreachable!()).is_err());
        }
    }
}
