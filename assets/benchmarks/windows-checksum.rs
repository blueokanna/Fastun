use fastun::checksum::{pseudo_v4, pseudo_v6};
use std::{hint::black_box, io, time::Instant};

fn sample(mut checksum: impl FnMut(usize) -> u16) -> (f64, u32) {
    const ROUNDS: usize = 12_000_000;
    let mut output = 0u32;
    for i in 0..ROUNDS / 12 {
        output = output.wrapping_add(u32::from(checksum(i)));
    }
    black_box(output);
    let start = Instant::now();
    for i in 0..ROUNDS {
        output = output.wrapping_add(u32::from(checksum(i)));
    }
    (start.elapsed().as_secs_f64() * 1e9 / ROUNDS as f64, black_box(output))
}

fn main() {
    let mut ready = String::new();
    io::stdin().read_line(&mut ready).unwrap();
    let addresses: [[u8; 16]; 256] = std::array::from_fn(|i| {
        let word = (i as u32 + 1).wrapping_mul(2_654_435_761);
        std::array::from_fn(|j| (word.rotate_left(j as u32 * 3) >> 16) as u8)
    });
    let payload: [u8; 64] = std::array::from_fn(|i| (i * 17) as u8);
    let cases = [
        ("ipv4_pseudo", sample(|i| {
            let src = black_box(&addresses[i & 255]);
            let dst = black_box(&addresses[(i >> 3) & 255]);
            pseudo_v4(src, dst, 17, i as u16).fold()
        })),
        ("ipv6_pseudo", sample(|i| {
            let src = black_box(&addresses[i & 255]);
            let dst = black_box(&addresses[(i >> 3) & 255]);
            pseudo_v6(src, dst, 17, i as u32).fold()
        })),
        ("ipv4_udp_64", sample(|i| {
            let src = black_box(&addresses[i & 255]);
            let dst = black_box(&addresses[(i >> 3) & 255]);
            pseudo_v4(src, dst, 17, 64).bytes(black_box(&payload)).udp_checksum()
        })),
        ("ipv6_udp_64", sample(|i| {
            let src = black_box(&addresses[i & 255]);
            let dst = black_box(&addresses[(i >> 3) & 255]);
            pseudo_v6(src, dst, 17, 64).bytes(black_box(&payload)).udp_checksum()
        })),
    ];
    for (case, (ns, sum)) in cases {
        println!("{case},{ns:.4},{sum}");
    }
}
