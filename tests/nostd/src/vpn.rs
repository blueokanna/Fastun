//! Echo two UDP datagrams through the descriptor supplied by Android's VpnService.

use core::{ffi::c_void, time::Duration};
use fastun::{
    Tun,
    os::{self, IoSlice, fd::OwnedFd},
};

fn echo(fd: OwnedFd) -> os::Result<()> {
    let (_device, queue) = Tun::from_fd(fd)?;
    let (mut reader, mut writer) = queue.split_with_capacity(4)?;
    let timeout = Some(Duration::from_secs(6));
    reader.set_timeout(timeout);
    writer.set_timeout(timeout);
    let mut packet = [0; 2048];
    for (header, address, protocol) in [(20, 4, 9), (40, 16, 6)] {
        let n = loop {
            let n = reader.blocking_recv_packet(&mut packet)?;
            if n == header + 8 + b"fastun-vpn".len()
                && (if header == 20 {
                    packet[0] == 0x45
                } else {
                    packet[0] >> 4 == 6
                })
                && packet[protocol] == libc::IPPROTO_UDP as u8
                && packet[header + 2..header + 4] == 32132u16.to_be_bytes()
                && &packet[header + 8..n] == b"fastun-vpn"
            {
                break n;
            }
        };
        // Swapping addresses and ports preserves the IP and UDP checksums.
        packet[header - 2 * address..header].rotate_left(address);
        packet[header..header + 4].rotate_left(2);
        writer.blocking_send_vectored(&[
            IoSlice::new(&packet[..header]),
            IoSlice::new(&packet[header..n]),
        ])?;
    }
    assert_eq!((writer.stats().writes, writer.stats().dropped), (2, 0));
    Ok(())
}

/// # Safety
/// The service must transfer an open, detached VPN descriptor exactly once.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_fastun_verify_Main_echo(
    _env: *mut c_void,
    _class: *mut c_void,
    raw: i32,
) -> i32 {
    // SAFETY: Main detaches the descriptor immediately before the call.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    match echo(fd) {
        Ok(()) => 0,
        Err(error) => error.raw_os_error().unwrap_or(-1),
    }
}
