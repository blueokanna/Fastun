//! Reflects benchmark traffic through a TUN interface.

mod nat;

use std::io;
use std::net::Ipv6Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use nat::{Nat, rewrite};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Pass,
    Split,
}

struct Options {
    mode: Mode,
    #[cfg(target_os = "linux")]
    queues: usize,
    offload: bool,
    #[cfg(target_os = "linux")]
    uring: bool,
    #[cfg(windows)]
    ring: Option<u32>,
}

#[derive(Default)]
struct Counters {
    frames: AtomicU64,
    packets: AtomicU64,
}

fn options() -> io::Result<Options> {
    let mut args = std::env::args().skip(1);
    let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidInput, message.to_owned());
    let mode = match args.next().as_deref() {
        Some("pass") => Mode::Pass,
        Some("split") => Mode::Split,
        _ => return Err(invalid("expected mode 'pass' or 'split'")),
    };
    let mut options = Options {
        mode,
        #[cfg(target_os = "linux")]
        queues: 1,
        offload: cfg!(target_os = "linux"),
        #[cfg(target_os = "linux")]
        uring: false,
        #[cfg(windows)]
        ring: None,
    };
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .ok_or_else(|| invalid(&format!("missing value for {flag}")))?;
        let switch = || match value.as_str() {
            "on" => Ok(true),
            "off" => Ok(false),
            _ => Err(invalid(&format!("expected 'on' or 'off' for {flag}"))),
        };
        match flag.as_str() {
            #[cfg(target_os = "linux")]
            "--queues" => {
                options.queues = value.parse().map_err(|_| invalid("invalid queue count"))?
            }
            "--offload" => options.offload = switch()?,
            #[cfg(target_os = "linux")]
            "--uring" => options.uring = switch()?,
            #[cfg(windows)]
            "--ring" => {
                let bytes = value
                    .parse::<u32>()
                    .ok()
                    .and_then(|mib| mib.checked_mul(1 << 20));
                options.ring = Some(bytes.ok_or_else(|| invalid("invalid ring capacity in MiB"))?);
            }
            _ => return Err(invalid(&format!("unsupported option {flag}"))),
        }
    }
    Ok(options)
}

fn nat() -> Nat {
    Nat {
        v4: [[10, 80, 0, 1], [10, 80, 0, 2], [10, 80, 0, 3]],
        v6: [1, 2, 3].map(|host| Ipv6Addr::new(0xfd80, 0, 0, 0, 0, 0, 0, host).octets()),
    }
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let options = options()?;
    let counters = Arc::new(Counters::default());
    let tasks = fastun_backend::start(&options, counters.clone())?;
    println!("ready");
    let result = tokio::select! {
        _ = terminated() => Ok(()),
        result = futures_any(tasks) => result,
    };
    println!(
        "frames {} packets {}",
        counters.frames.load(Ordering::Relaxed),
        counters.packets.load(Ordering::Relaxed)
    );
    result
}

#[cfg(unix)]
async fn terminated() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("a handler for SIGTERM");
    tokio::select! {
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

#[cfg(not(unix))]
async fn terminated() {
    let (ended, input_ended) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        let _ = ended.send(());
    });
    tokio::select! {
        _ = input_ended => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

async fn futures_any(tasks: Vec<tokio::task::JoinHandle<io::Result<()>>>) -> io::Result<()> {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(tasks.len());
    for task in tasks {
        let sender = sender.clone();
        tokio::spawn(async move {
            let result = task
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)));
            let _ = sender.send(result).await;
        });
    }
    receiver.recv().await.unwrap_or(Ok(()))
}

mod fastun_backend {
    use super::*;
    use fastun::{Checksum, Packet, Reader, Tun, Writer};

    pub fn start(
        options: &Options,
        counters: Arc<Counters>,
    ) -> io::Result<Vec<tokio::task::JoinHandle<io::Result<()>>>> {
        let builder = Tun::builder()
            .mtu(1500)
            .address("10.80.0.1/24".parse().unwrap())
            .address("fd80::1/64".parse().unwrap())
            .offload(options.offload);
        #[cfg(target_os = "linux")]
        let builder = {
            let uring = if options.uring {
                fastun::Uring::Required
            } else {
                fastun::Uring::Off
            };
            builder.name("bench0").queues(options.queues).uring(uring)
        };
        #[cfg(windows)]
        let builder = match options.ring {
            Some(bytes) => builder.name("bench0").ring_capacity(bytes),
            None => builder.name("bench0"),
        };
        let (device, queues) = builder.build()?;
        eprintln!("fastun on {}", device.name()?);
        let mut tasks = Vec::new();
        for queue in queues {
            let (reader, writer) = queue.split()?;
            tasks.push(tokio::spawn(reflect(
                reader,
                writer,
                options.mode,
                counters.clone(),
            )));
        }
        Ok(tasks)
    }

    async fn reflect(
        mut reader: Reader,
        mut writer: Writer,
        mode: Mode,
        counters: Arc<Counters>,
    ) -> io::Result<()> {
        let nat = nat();
        let mut pool: Vec<(Vec<u8>, Checksum)> = Vec::new();
        loop {
            let mut batch = reader.recv().await?;
            counters
                .frames
                .fetch_add(batch.len() as u64, Ordering::Relaxed);
            match mode {
                Mode::Pass => {
                    let mut frames: Vec<_> = batch.frames().collect();
                    frames.retain_mut(|frame| {
                        let partial = matches!(frame.checksum(), Checksum::Partial { .. });
                        rewrite(frame.data_mut(), partial, &nat)
                    });
                    let packets: Vec<Packet<'_>> =
                        frames.iter().map(|frame| frame.packet()).collect();
                    counters
                        .packets
                        .fetch_add(packets.len() as u64, Ordering::Relaxed);
                    writer.send(&packets).await?;
                }
                Mode::Split => {
                    let mut used = 0;
                    for mut frame in batch.frames() {
                        let mut segments = frame.segments();
                        while let Some(mut segment) = segments.next() {
                            let checksum = segment.checksum();
                            if !rewrite(
                                segment.data_mut(),
                                matches!(checksum, Checksum::Partial { .. }),
                                &nat,
                            ) {
                                continue;
                            }
                            if used == pool.len() {
                                pool.push((Vec::with_capacity(2048), checksum));
                            }
                            let (buffer, state) = &mut pool[used];
                            buffer.clear();
                            buffer.extend_from_slice(segment.data());
                            *state = checksum;
                            used += 1;
                        }
                    }
                    let packets: Vec<Packet<'_>> = pool[..used]
                        .iter()
                        .map(|(buffer, checksum)| Packet::new(buffer).with_checksum(*checksum))
                        .collect();
                    counters
                        .packets
                        .fetch_add(packets.len() as u64, Ordering::Relaxed);
                    writer.send(&packets).await?;
                }
            }
        }
    }
}
