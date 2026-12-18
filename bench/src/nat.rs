//! The address rewrite of the reflector, with checksums kept right incrementally.

use fastun::checksum::Sum;

/// Addresses by IP version: the interface, the address clients dial, and the address the server
/// sees them come from.
pub struct Nat {
    pub v4: [[u8; 4]; 3],
    pub v6: [[u8; 16]; 3],
}

/// Rewrites one packet in place. `partial` says the transport checksum field holds only the
/// pseudo header sum. Returns false for a packet that is not for the reflector.
pub fn rewrite(packet: &mut [u8], partial: bool, nat: &Nat) -> bool {
    let (v6, ip_len, protocol, [local, peer, other], src_at, dst_at) =
        match packet.first().map(|byte| byte >> 4) {
            Some(4) if packet.len() >= 20 => {
                let len = usize::from(packet[0] & 0x0f) * 4;
                if len < 20
                    || len > packet.len()
                    || u16::from_be_bytes([packet[6], packet[7]]) & 0x3fff != 0
                {
                    return false;
                }
                (
                    false,
                    len,
                    packet[9],
                    nat.v4.each_ref().map(|ip| ip.as_slice()),
                    12,
                    16,
                )
            }
            Some(6) if packet.len() >= 40 => (
                true,
                40,
                packet[6],
                nat.v6.each_ref().map(|ip| ip.as_slice()),
                8,
                24,
            ),
            _ => return false,
        };
    let checksum_at = match (v6, protocol) {
        (_, 6) => Some(ip_len + 16),
        (_, 17) => Some(ip_len + 6),
        (true, 58) => Some(ip_len + 2),
        (false, 1) if !partial => None,
        _ => return false,
    };
    if checksum_at.is_some_and(|at| at + 2 > packet.len()) {
        return false;
    }
    let len = local.len();
    let dst = &packet[dst_at..dst_at + len];
    let new_src = if dst == peer {
        other
    } else if dst == other {
        peer
    } else {
        return false;
    };
    let old = Sum::ZERO
        .bytes(&packet[src_at..src_at + len])
        .bytes(&packet[dst_at..dst_at + len]);
    let new = Sum::ZERO.bytes(new_src).bytes(local);
    packet[src_at..src_at + len].copy_from_slice(new_src);
    packet[dst_at..dst_at + len].copy_from_slice(local);
    if !v6 {
        let value = u16::from_be_bytes([packet[10], packet[11]]);
        let updated = !Sum::ZERO.word(!value).word(!old.fold()).combine(new).fold();
        packet[10..12].copy_from_slice(&updated.to_be_bytes());
    }
    let Some(at) = checksum_at else { return true };
    let value = u16::from_be_bytes([packet[at], packet[at + 1]]);
    let updated = if partial {
        Sum::ZERO.word(value).word(!old.fold()).combine(new).fold()
    } else if protocol == 17 && !v6 && value == 0 {
        0
    } else {
        let sum = Sum::ZERO.word(!value).word(!old.fold()).combine(new);
        if protocol == 17 {
            sum.udp_checksum()
        } else {
            sum.checksum()
        }
    };
    packet[at..at + 2].copy_from_slice(&updated.to_be_bytes());
    true
}
