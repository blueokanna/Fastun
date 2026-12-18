//! Standalone Linux and Android device test. No Rust test harness or standard library.

#![no_std]
#![no_main]

// Link the same allocator and panic handler as the Android test library.
extern crate fastun_nostd_test;

use core::time::Duration;
use fastun::{Interrupt, Packet, Tap, Tun, os::ErrorKind};

#[unsafe(no_mangle)]
pub extern "C" fn main() -> libc::c_int {
    let (tun, mut queues) = Tun::builder()
        .name("ft_nostd")
        .reuse(false)
        .queues(2)
        .mtu(1400)
        .address("10.199.0.1/24".parse().unwrap())
        .build()
        .unwrap();
    assert_eq!(tun.mtu().unwrap(), 1400);
    assert_eq!(tun.add_queue().unwrap().index(), 2);
    let (mut reader, _writer) = queues.pop().unwrap().split().unwrap();
    let interrupt = Interrupt::new().unwrap();
    reader.set_interrupt(Some(interrupt.clone()));
    interrupt.trigger().unwrap();
    assert_eq!(
        reader.blocking_readable().unwrap_err().kind(),
        ErrorKind::Interrupted
    );

    let (tap, mut queues) = Tap::builder()
        .name("ft_nostd_arp")
        .reuse(false)
        .mac_address([2, 0, 0, 0, 0, 1])
        .address("10.201.0.1/24".parse().unwrap())
        .build()
        .unwrap();
    let fd = tap.into_fd(queues.pop().unwrap()).unwrap();
    let (_device, queue) = Tap::from_fd(fd).unwrap();
    let (mut reader, mut writer) = queue.split().unwrap();
    let timeout = Some(Duration::from_secs(3));
    reader.set_timeout(timeout);
    writer.set_timeout(timeout);
    // Ethernet broadcast asking who owns 10.201.0.1, sent by 10.201.0.2.
    let arp = [
        255, 255, 255, 255, 255, 255, 2, 0, 0, 0, 0, 2, 8, 6, 0, 1, 8, 0, 6, 4, 0, 1, 2, 0, 0, 0,
        0, 2, 10, 201, 0, 2, 0, 0, 0, 0, 0, 0, 10, 201, 0, 1,
    ];
    writer.blocking_send(&[Packet::new(&arp)]).unwrap();
    assert_eq!(writer.stats().writes, 1);
    let mut frame = [0; 2048];
    loop {
        let n = reader.blocking_recv_packet(&mut frame).unwrap();
        if n >= 42 && frame[12..14] == [8, 6] && frame[20..22] == [0, 2] {
            assert_eq!(&frame[..6], &arp[6..12]);
            assert_eq!(&frame[28..32], &arp[38..42]);
            assert_eq!(&frame[38..42], &arp[28..32]);
            return 0;
        }
    }
}
