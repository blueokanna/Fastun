use fastun::{Checksum, Packet, Tun, os::IoSlice};
use fastun::checksum::Sum;
use fastun::wire::{Framing, Plan, Prefix, Takes, Writes};
use std::hint::black_box;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

fn packet(size: usize) -> Vec<u8> {
    let mut packet = vec![0x34; size];
    packet[..28].fill(0);
    packet[0] = 0x45;
    packet[2..4].copy_from_slice(&(size as u16).to_be_bytes());
    packet[8] = 64;
    packet[9] = 17;
    packet[12..16].copy_from_slice(&[10, 172, 0, 2]);
    packet[16..20].copy_from_slice(&[10, 172, 0, 1]);
    packet[20..22].copy_from_slice(&4000u16.to_be_bytes());
    packet[22..24].copy_from_slice(&4100u16.to_be_bytes());
    packet[24..26].copy_from_slice(&((size - 20) as u16).to_be_bytes());
    let checksum = Sum::ZERO.bytes(&packet[..20]).checksum();
    packet[10..12].copy_from_slice(&checksum.to_be_bytes());
    packet
}

fn measure(mut run: impl FnMut(), samples: usize, rounds: usize, name: &str, batch: usize) {
    for _ in 0..(rounds / 8).max(1) {
        run();
    }
    for sample in 0..samples {
        let start = Instant::now();
        for _ in 0..rounds {
            run();
        }
        let ns = start.elapsed().as_nanos() as f64 / (rounds * batch) as f64;
        println!("{name} sample={} ns/packet={ns:.3}", sample + 1);
    }
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "all".into());
    let samples = std::env::args().nth(2).map_or(5, |n| n.parse().unwrap());
    let (device, mut queues) = Tun::builder()
        .name("ftperf0")
        .address("10.172.0.1/24".parse().unwrap())
        .offload(false)
        .build()
        .unwrap();
    let (mut rx, mut tx) = queues.pop().unwrap().split_with_capacity(128).unwrap();
    let socket = UdpSocket::bind("10.172.0.1:4100").unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    socket.connect("10.172.0.2:4000").unwrap();
    tx.set_timeout(Some(Duration::from_secs(2)));
    rx.set_timeout(Some(Duration::from_secs(2)));
    let takes = Takes {
        framing: Framing { prefix: Prefix::None, ethernet: false },
        tcp: false, udp: false, udp_max_segments: 0, max_frame: 1500,
    };
    let mut receive = [0u8; 1500];
    for size in [64, 1500] {
        let wire = packet(size);
        let pkt = Packet::new(&wire).with_checksum(Checksum::Valid);
        for batch in [1, 32, 128] {
            let packets = vec![pkt; batch];
            let mut plan = Plan::new();
            if mode == "plan" || mode == "all" {
                measure(|| {
                    let writes = plan.prepare(black_box(&takes), black_box(&packets)).unwrap();
                    for i in 0..writes.count() {
                        writes.pieces(i, |piece| { black_box(piece); });
                    }
                }, samples, 2_000_000 / batch, &format!("plan-{size}-{batch}"), batch);
            }
            if mode == "kernel" || mode == "all" {
                measure(|| {
                    tx.blocking_send(black_box(&packets)).unwrap();
                    for _ in 0..batch {
                        let n = socket.recv(&mut receive).unwrap();
                        assert_eq!(n, size - 28);
                        assert_eq!(receive[..n], wire[28..]);
                    }
                }, samples, 120_000 / batch, &format!("kernel-{size}-{batch}"), batch);
                let payload = &wire[28..];
                measure(|| {
                    for _ in 0..batch {
                        assert_eq!(socket.send(black_box(payload)).unwrap(), payload.len());
                    }
                    let mut received = 0;
                    while received < batch {
                        let mut frames = rx.blocking_recv().unwrap();
                        for frame in frames.frames() {
                            if frame.data()[0] >> 4 == 6 { continue; }
                            assert_eq!(frame.data().len(), size);
                            assert_eq!(frame.data()[28..], *payload);
                            received += 1;
                        }
                    }
                    assert_eq!(received, batch);
                }, samples, 120_000 / batch, &format!("receive-{size}-{batch}"), batch);
            }
        }
        if mode == "kernel" || mode == "all" {
            let parts = [IoSlice::new(&wire[..28]), IoSlice::new(&wire[28..])];
            measure(|| {
                tx.blocking_send_vectored(black_box(&parts)).unwrap();
                assert_eq!(socket.recv(&mut receive).unwrap(), size - 28);
            }, samples, 120_000, &format!("vectored-{size}-1"), 1);
        }
    }
    assert_eq!(tx.stats().dropped, 0);
    assert_eq!(tx.stats().writes, tx.stats().packets);
    assert_eq!(tx.pending().writes, 0);
    drop((socket, tx, device));
}
