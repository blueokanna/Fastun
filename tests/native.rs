//! Synchronous device contract shared by Linux and Android, including `alloc`-only builds.

#![cfg(all(feature = "alloc", any(target_os = "linux", target_os = "android")))]

#[cfg(feature = "std")]
use fastun::os::fd::AsRawFd;
use fastun::os::{ErrorKind, IoSlice, IoSliceMut};
use fastun::{Interrupt, Packet, Tap, Tun};
use std::net::UdpSocket;
use std::time::{Duration, Instant};

#[test]
#[ignore = "creates a multiqueue TUN interface in the current network namespace"]
fn a_shared_interrupt_wakes_both_queues_and_can_be_reused() {
    fn wait(reader: &mut fastun::Reader, timeout: Duration) -> ErrorKind {
        let deadline = Instant::now() + Duration::from_secs(10);
        reader.set_timeout(Some(timeout));
        // An interface coming up may emit IPv6 control traffic before the wait starts.
        loop {
            if let Err(error) = reader.blocking_recv() {
                return error.kind();
            }
            assert!(Instant::now() < deadline, "the queue never became idle");
        }
    }

    let (_device, queues) = Tun::builder()
        .name("ft_interrupt")
        .reuse(false)
        .queues(2)
        .build()
        .unwrap();
    let interrupt = Interrupt::new().unwrap();
    let mut readers: Vec<_> = queues
        .into_iter()
        .map(|queue| {
            let (mut reader, _) = queue.split_with_capacity(1).unwrap();
            reader.set_interrupt(Some(interrupt.clone()));
            reader
        })
        .collect();
    assert_eq!(readers.len(), 2);
    let ready = std::sync::Barrier::new(readers.len() + 1);
    for _ in 0..2 {
        std::thread::scope(|scope| {
            for reader in &mut readers {
                let ready = &ready;
                scope.spawn(move || {
                    ready.wait();
                    assert_eq!(wait(reader, Duration::from_secs(5)), ErrorKind::Interrupted);
                });
            }
            ready.wait();
            std::thread::sleep(Duration::from_millis(25));
            interrupt.trigger().unwrap();
        });
        interrupt.reset().unwrap();
        let timeout = Duration::from_millis(25);
        let start = Instant::now();
        assert_eq!(wait(&mut readers[0], timeout), ErrorKind::TimedOut);
        assert!(start.elapsed() >= timeout);
    }
}

#[test]
#[ignore = "creates a TUN interface in the current network namespace"]
fn descriptor_handoff_and_udp_echo() {
    let (device, mut queues) = Tun::builder()
        .name("ft_echo")
        .reuse(false)
        .offload(false)
        .mtu(1400)
        .address("10.191.0.1/24".parse().unwrap())
        .address("fd91::1/64".parse().unwrap())
        .build()
        .unwrap();
    let fd = device.into_fd(queues.pop().unwrap()).unwrap();
    let number = fd.as_raw_fd();
    // SAFETY: fd owns the descriptor. Simulate a caller handing over a blocking descriptor
    // without close-on-exec and verify that adoption restores both invariants.
    unsafe {
        assert_eq!(libc::fcntl(number, libc::F_SETFD, 0), 0);
        assert_eq!(libc::fcntl(number, libc::F_SETFL, 0), 0);
    }
    let duplicate = fd.try_clone().unwrap();
    // SAFETY: F_GETFD reads descriptor flags and takes no further argument.
    assert_eq!(
        unsafe { libc::fcntl(duplicate.as_raw_fd(), libc::F_GETFD) },
        libc::FD_CLOEXEC
    );
    assert_eq!(
        Tap::from_fd(duplicate).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    let (device, queue) = Tun::from_fd(fd).unwrap();
    assert_eq!(device.queue_fd(0).unwrap().as_raw_fd(), number);
    // SAFETY: both commands inspect the live descriptor without modifying it.
    let (flags, status) = unsafe {
        (
            libc::fcntl(number, libc::F_GETFD),
            libc::fcntl(number, libc::F_GETFL),
        )
    };
    assert_eq!(flags, libc::FD_CLOEXEC);
    assert!(status >= 0 && status & libc::O_NONBLOCK != 0);
    assert_eq!(device.mtu().unwrap(), 1400);
    let route = "198.51.100.37/24".parse().unwrap();
    device.add_route(route, None).unwrap();
    device
        .remove_route("198.51.100.0/24".parse().unwrap(), None)
        .unwrap();
    let (mut reader, writer) = queue.split_with_capacity(4).unwrap();
    let mut cloned = writer.try_clone().unwrap();
    drop(writer);
    drop(device);
    let timeout = Some(Duration::from_secs(5));
    reader.set_timeout(timeout);
    cloned.set_timeout(timeout);
    let interrupt = Interrupt::new().unwrap();
    reader.set_interrupt(Some(interrupt.clone()));
    interrupt.trigger().unwrap();
    assert_eq!(
        reader.blocking_recv().unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    interrupt.reset().unwrap();

    for (local, peer, ip_len, addr_len) in [
        ("10.191.0.1:0", "10.191.0.2:12345", 20, 4),
        ("[fd91::1]:0", "[fd91::2]:12345", 40, 16),
    ] {
        let socket = UdpSocket::bind(local).unwrap();
        socket.set_read_timeout(timeout).unwrap();
        socket.connect(peer).unwrap();
        let payload = b"native TUN echo";
        socket.send(payload).unwrap();
        let mut ip = [0; 40];
        let mut udp = [0; 2048];
        loop {
            let len = reader
                .blocking_recv_vectored(&mut [
                    IoSliceMut::new(&mut ip[..ip_len]),
                    IoSliceMut::new(&mut udp),
                ])
                .unwrap();
            if len == ip_len + 8 + payload.len() && &udp[8..8 + payload.len()] == payload {
                break;
            }
        }
        // Exchanging the source and destination preserves both Internet checksums.
        ip[ip_len - 2 * addr_len..ip_len].rotate_left(addr_len);
        udp[..4].rotate_left(2);
        cloned
            .blocking_send_vectored(&[
                IoSlice::new(&ip[..ip_len]),
                IoSlice::new(&udp[..8 + payload.len()]),
            ])
            .unwrap();
        let mut response = [0; 64];
        let size = socket.recv(&mut response).unwrap();
        assert_eq!(&response[..size], payload);
    }
    assert_eq!((cloned.stats().writes, cloned.stats().dropped), (2, 0));
    assert_eq!(cloned.pending().writes, 0);
    drop((reader, cloned));
    // SAFETY: the name is a NUL-terminated string. A leaked descriptor would keep it alive.
    assert_eq!(unsafe { libc::if_nametoindex(c"ft_echo".as_ptr()) }, 0);
}

#[test]
#[ignore = "creates a multiqueue TAP interface in the current network namespace"]
fn ethernet_arp_reply_on_multiple_queues() {
    let mac = [2, 0, 0, 0, 0, 1];
    let peer = [2, 0, 0, 0, 0, 2];
    let (tap, mut queues) = Tap::builder()
        .name("ft_arp")
        .reuse(false)
        .queues(2)
        .mac_address(mac)
        .address("10.192.0.1/24".parse().unwrap())
        .build()
        .unwrap();
    assert_eq!(tap.mac_address().unwrap(), mac);
    queues.push(tap.add_queue().unwrap());
    let mut ends: Vec<_> = queues
        .into_iter()
        .map(|q| q.split_with_capacity(2).unwrap())
        .collect();
    let mut arp = vec![0xff; 6];
    arp.extend_from_slice(&peer);
    arp.extend_from_slice(&[8, 6, 0, 1, 8, 0, 6, 4, 0, 1]);
    arp.extend_from_slice(&peer);
    arp.extend_from_slice(&[10, 192, 0, 2]);
    arp.extend_from_slice(&[0; 6]);
    arp.extend_from_slice(&[10, 192, 0, 1]);
    let writer = &mut ends[1].1;
    writer.try_send(&[Packet::new(&arp)]).unwrap();
    writer.set_timeout(Some(Duration::from_secs(2)));
    writer.blocking_writable().unwrap();
    assert_eq!(writer.stats().writes, 1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        for (reader, _) in &mut ends {
            let mut batch = match reader.try_recv() {
                Ok(batch) => batch,
                Err(error) if error.kind() == ErrorKind::WouldBlock => continue,
                Err(error) => panic!("{error}"),
            };
            for frame in batch.frames() {
                if frame.data().get(12..14) != Some(&[8, 6]) {
                    continue;
                }
                let owned = frame.into_owned();
                assert_eq!(&owned.data()[..6], &peer);
                assert_eq!(&owned.data()[6..12], &mac);
                assert_eq!(&owned.data()[20..22], &[0, 2]);
                assert_eq!(&owned.data()[28..32], &[10, 192, 0, 1]);
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("no ARP response from the TAP interface");
}
