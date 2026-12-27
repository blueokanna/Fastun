//! Linux UDP round trips through genuine TUN devices. Run in a private network namespace.

use fastun::{Reader, Tun, Uring, Writer};
use std::io::{self, IoSlice};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::thread;
use std::time::{Duration, Instant};

const LOCAL: Ipv4Addr = Ipv4Addr::new(10, 204, 0, 1);
const PEER: Ipv4Addr = Ipv4Addr::new(10, 204, 0, 2);
const PORT: u16 = 20_400;
const MTU: u16 = 1500;
const STOP: u64 = u64::MAX;
const SAMPLES: usize = 12;

trait TunnelIo: Send + 'static {
    fn descriptor(&self) -> RawFd;
    fn receive(&mut self, packet: &mut [u8]) -> io::Result<usize>;
    fn send(&mut self, packet: &[u8]) -> io::Result<()>;
}

struct Fastun {
    _device: Tun,
    fd: RawFd,
    reader: Reader,
    writer: Writer,
}

impl Fastun {
    fn open(uring: Uring) -> io::Result<Self> {
        let (device, mut queues) = Tun::builder()
            .address(format!("{LOCAL}/24").parse().expect("valid prefix"))
            .mtu(u32::from(MTU))
            .offload(false)
            .uring(uring)
            .build()
            .map_err(|error| io::Error::other(format!("creating TUN: {error}")))?;
        let fd = device.queue_fd(0)?.as_raw_fd();
        let (reader, mut writer) = queues
            .pop()
            .expect("one queue")
            .split()
            .map_err(|error| io::Error::other(format!("opening TUN queue: {error}")))?;
        writer.set_timeout(Some(Duration::from_secs(5)));
        Ok(Self {
            _device: device,
            fd,
            reader,
            writer,
        })
    }
}

impl TunnelIo for Fastun {
    fn descriptor(&self) -> RawFd {
        self.fd
    }

    fn receive(&mut self, packet: &mut [u8]) -> io::Result<usize> {
        self.reader.try_recv_packet(packet)
    }

    fn send(&mut self, packet: &[u8]) -> io::Result<()> {
        self.writer.try_send_vectored(&[IoSlice::new(packet)])?;
        if self.writer.pending().writes > 0 {
            self.writer.blocking_writable()?;
        }
        Ok(())
    }
}

impl TunnelIo for tun::Device {
    fn descriptor(&self) -> RawFd {
        self.as_raw_fd()
    }

    fn receive(&mut self, packet: &mut [u8]) -> io::Result<usize> {
        tun::Device::recv(self, packet)
    }

    fn send(&mut self, packet: &[u8]) -> io::Result<()> {
        send_frame(self.as_raw_fd(), packet, || tun::Device::send(self, packet))
    }
}

impl TunnelIo for tun_rs::SyncDevice {
    fn descriptor(&self) -> RawFd {
        self.as_raw_fd()
    }

    fn receive(&mut self, packet: &mut [u8]) -> io::Result<usize> {
        tun_rs::SyncDevice::recv(self, packet)
    }

    fn send(&mut self, packet: &[u8]) -> io::Result<()> {
        send_frame(self.as_raw_fd(), packet, || {
            tun_rs::SyncDevice::send(self, packet)
        })
    }
}

fn wait(fd: RawFd, events: libc::c_short) -> io::Result<()> {
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        // SAFETY: `poll` is one writable pollfd and the timeout is in milliseconds.
        match unsafe { libc::poll(&mut poll, 1, 5000) } {
            0 => return Err(io::ErrorKind::TimedOut.into()),
            1 => return Ok(()),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

fn send_frame(
    fd: RawFd,
    packet: &[u8],
    mut send: impl FnMut() -> io::Result<usize>,
) -> io::Result<()> {
    loop {
        match send() {
            Ok(n) if n == packet.len() => return Ok(()),
            Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => wait(fd, libc::POLLOUT)?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error),
        }
    }
}

fn reflect(mut tunnel: impl TunnelIo) -> io::Result<()> {
    let mut buffer = [0u8; 2048];
    loop {
        let length = match tunnel.receive(&mut buffer) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait(tunnel.descriptor(), libc::POLLIN)?;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let packet = &mut buffer[..length];
        if length < 36
            || packet[0] != 0x45
            || packet[9] != libc::IPPROTO_UDP as u8
            || packet[12..16] != LOCAL.octets()
            || packet[16..20] != PEER.octets()
            || packet[22..24] != PORT.to_be_bytes()
        {
            continue;
        }
        let stop = packet[28..36] == STOP.to_be_bytes();
        // Exchanging the addresses and ports preserves both checksums.
        packet[12..20].rotate_left(4);
        packet[20..24].rotate_left(2);
        tunnel.send(packet)?;
        if stop {
            return Ok(());
        }
    }
}

struct Sample {
    elapsed: Duration,
    latency: Vec<u64>,
}

fn retry_interrupted<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn transfer(socket: &UdpSocket, size: usize, burst: usize, packets: usize) -> io::Result<Sample> {
    let mut payload = vec![0x69u8; size];
    let mut reply = [0u8; 2048];
    let mut latency = Vec::with_capacity(if burst == 1 { packets } else { 0 });
    let started = Instant::now();
    for first in (0..packets).step_by(burst) {
        let count = burst.min(packets - first);
        let sent_at = (burst == 1).then(Instant::now);
        for id in first..first + count {
            payload[..8].copy_from_slice(&(id as u64).to_be_bytes());
            retry_interrupted(|| socket.send(&payload))?;
        }
        let mut seen = 0u64;
        for _ in 0..count {
            let length = retry_interrupted(|| socket.recv(&mut reply))?;
            let id = u64::from_be_bytes(reply[..8].try_into().expect("sequence field"));
            if length != size
                || id < first as u64
                || id >= (first + count) as u64
                || reply[8..size] != payload[8..]
            {
                return Err(io::Error::other("unexpected UDP reply"));
            }
            let bit = 1 << (id as usize - first);
            if seen & bit != 0 {
                return Err(io::Error::other("duplicate UDP reply"));
            }
            seen |= bit;
        }
        if let Some(sent_at) = sent_at {
            latency.push(sent_at.elapsed().as_nanos() as u64);
        }
    }
    Ok(Sample {
        elapsed: started.elapsed(),
        latency,
    })
}

fn run(tunnel: impl TunnelIo, size: usize, burst: usize, packets: usize) -> io::Result<Sample> {
    let socket = retry_interrupted(|| UdpSocket::bind((LOCAL, 0)))?;
    retry_interrupted(|| socket.connect((PEER, PORT)))?;
    retry_interrupted(|| socket.set_read_timeout(Some(Duration::from_secs(3))))?;
    let worker = thread::spawn(move || reflect(tunnel));
    let result =
        transfer(&socket, size, burst, 512).and_then(|_| transfer(&socket, size, burst, packets));
    let stop = retry_interrupted(|| socket.send(&STOP.to_be_bytes()));
    let relayed = worker
        .join()
        .map_err(|_| io::Error::other("relay panicked"))?;
    let sample = result.map_err(|error| io::Error::other(format!("UDP client: {error}")))?;
    stop?;
    relayed.map_err(|error| io::Error::other(format!("TUN relay: {error}")))?;
    Ok(sample)
}

#[derive(Clone, Copy)]
enum Backend {
    Fastun,
    FastunUring,
    Tun,
    TunRs,
}

impl Backend {
    fn name(self) -> &'static str {
        match self {
            Self::Fastun => "fastun-0.2.0",
            Self::FastunUring => "fastun-0.2.0-uring",
            Self::Tun => "tun-0.8.17",
            Self::TunRs => "tun-rs-2.8.21",
        }
    }

    fn run(self, size: usize, burst: usize, packets: usize) -> io::Result<Sample> {
        match self {
            Self::Fastun => run(Fastun::open(Uring::Off)?, size, burst, packets),
            Self::FastunUring => run(Fastun::open(Uring::Required)?, size, burst, packets),
            Self::Tun => {
                let mut config = tun::Configuration::default();
                config
                    .address(LOCAL)
                    .netmask((255, 255, 255, 0))
                    .mtu(MTU)
                    .up();
                let device = tun::create(&config).map_err(io::Error::other)?;
                device.set_nonblock()?;
                run(device, size, burst, packets)
            }
            Self::TunRs => {
                let device = tun_rs::DeviceBuilder::new()
                    .ipv4(LOCAL, 24, None)
                    .mtu(MTU)
                    .offload(false)
                    .packet_information(false)
                    .build_sync()?;
                device.set_nonblocking(true)?;
                run(device, size, burst, packets)
            }
        }
    }
}

fn main() -> io::Result<()> {
    let mut backends = vec![Backend::Fastun, Backend::Tun, Backend::TunRs];
    for argument in std::env::args().skip(1) {
        if argument != "--with-uring" || backends.len() == 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: fastun-tun-comparison [--with-uring]",
            ));
        }
        backends.push(Backend::FastunUring);
    }
    println!(
        "backend,sample,payload_bytes,burst,packets,elapsed_ns,packets_per_second,rtt_p50_ns,rtt_p99_ns"
    );
    for size in [64, 1200] {
        for (burst, packets) in [(1, 4096), (32, 32_768)] {
            for iteration in 0..SAMPLES {
                for index in 0..backends.len() {
                    let backend = backends[(iteration + index) % backends.len()];
                    let mut result = backend.run(size, burst, packets).map_err(|error| {
                        io::Error::other(format!(
                            "{} size {size} burst {burst} sample {}: {error}",
                            backend.name(),
                            iteration + 1
                        ))
                    })?;
                    result.latency.sort_unstable();
                    let percentile = |percent: usize| {
                        let count = result.latency.len();
                        if count == 0 {
                            String::new()
                        } else {
                            result.latency[(count * percent).div_ceil(100) - 1].to_string()
                        }
                    };
                    println!(
                        "{},{},{size},{burst},{packets},{},{:.3},{},{}",
                        backend.name(),
                        iteration + 1,
                        result.elapsed.as_nanos(),
                        packets as f64 / result.elapsed.as_secs_f64(),
                        percentile(50),
                        percentile(99)
                    );
                }
            }
        }
    }
    Ok(())
}
