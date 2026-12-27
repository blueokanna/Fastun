# Fastun

[简体中文](README_ZH.md) · `0.2.0` · Rust 1.88+

`fastun` provides TUN queues for IP packets and TAP queues for Ethernet frames. Applications can read a batch of borrowed frames, forward packets with their offload metadata, or receive individual packets with checksums completed in software.

Linux and Android support synchronous device I/O with `no_std` and `alloc`. The `fastun::wire` module provides the framing, checksum and transmit planning used by the device layer. It also runs without a heap.

[crates.io](https://crates.io/crates/fastun) · [API documentation](https://docs.rs/fastun)

## Quick start

```toml
[dependencies]
fastun = "0.2.0"
```

On Linux, run this with permission to create a TUN interface. Send IP traffic to another address in `10.80.0.0/24` to read a packet from the queue.

```rust
use fastun::Tun;

fn main() -> std::io::Result<()> {
    let (_device, mut queues) = Tun::builder()
        .address("10.80.0.1/24".parse().expect("valid prefix"))
        .mtu(1500)
        .build()?;
    let (mut reader, _writer) = queues.pop().expect("one queue").split()?;
    let mut packet = [0; 1500];
    let len = reader.blocking_recv_packet(&mut packet)?;
    println!("Read {len} bytes from TUN");
    Ok(())
}
```

Use TUN for IP packets and TAP when the application needs Ethernet headers. Choose the borrowed-batch API below when forwarding offload metadata through a device queue.

## Choosing a build

| Configuration for `fastun` | Available APIs |
| --- | --- |
| `default-features = false` | `fastun::wire` with framing, checksums, in-place segmentation, coalescing and fixed-capacity transmit planning |
| `default-features = false, features = ["wire-alloc"]` | Adds the growable `wire::Plan` and `wire::gather` |
| `default-features = false, features = ["alloc"]` | Includes `wire-alloc`. On Linux and Android it also enables interface configuration, queues, `blocking_*` and `try_*` calls. |
| Default `std` | Enables all supported host backends, standard I/O types and the `async` and `poll_*` APIs |
| `tokio` or `async-io` | Unix readiness notifications. Tokio requires a runtime with I/O enabled. Windows uses native events. |
| `uring` | Opt-in registered-buffer receive batching on 64-bit Linux 6.4 or later |
| `macos-batch` | Opt-in `utun` batching on macOS through `recvmsg_x` and `sendmsg_x` |
| `bytes` or `futures` | `OwnedFrame` conversion to `Bytes`. `futures` adds `PacketStream` and `PacketSink`. |

Packet processing has zero third-party runtime dependencies with default features disabled, including when `wire-alloc` is enabled. On Linux and Android, synchronous devices use `ipnet` for network prefixes and `libc` for system calls.

![Packet processing, storage options and host device I/O](assets/architecture.svg)

### Linux and Android without `std`

```toml
[dependencies]
fastun = { version = "0.2.0", default-features = false, features = ["alloc"] }
```

Both builds use the same TUN driver, `NETLINK_ROUTE` configuration and queue implementation. Import `ErrorKind`, `IoSlice` and `IoSliceMut` from `fastun::os`, and `OwnedFd` from `fastun::os::fd`. With `std` these paths re-export the standard types. Without `std`, blocking calls use `poll`, a monotonic clock and `eventfd` for interrupts. Runtime adapters and `io_uring` require `std`.

A standalone `no_std` application provides a global allocator and a panic handler and links the system C library with POSIX thread support. The crate builds on stable Rust. Some prebuilt `core` and `alloc` libraries retain unwind references such as `rust_eh_personality` even with `panic = "abort"`. The standalone device test rebuilds both libraries with the application's panic strategy. Run the following commands from a repository checkout on x86-64 Linux with the GNU toolchain. [Standalone device test](https://github.com/blueokanna/fastun/blob/main/tests/nostd/src/main.rs)

```sh
rustup toolchain install nightly-2026-11-08 --profile minimal --component rust-src
nostd=$(bash .github/scripts/prepare-fixture.sh nostd)
cargo +nightly-2026-11-08 build --locked --manifest-path "$nostd/Cargo.toml" \
  -Zbuild-std=core,alloc --target x86_64-unknown-linux-gnu --release
```

## Transmit planning without a heap

`PlanStorage<P, W, S>` holds the flow table and space for `P` input packets, `W` output writes and `S` bytes of scratch data. The arrays live inside the value. Account for the entire type with `core::mem::size_of`, especially on a small stack.

`Planner::prepare` validates a batch against the destination's `Takes` and returns a `Planned` value that borrows the input. Iterate over `Writes::count()` and submit all slices from each `Writes::pieces(index, …)` call as **one frame**. `Writes::contiguous(index)` can borrow the entire encoded frame as one slice when that layout is available. `wire::gather_into` can assemble a frame into a caller-provided buffer. Keep the input stable until submission finishes. `Takes::vectored` handles a single packet with complete checksums.

Payloads stay in their original slices. Scratch space holds device prefixes and rewritten headers. Software segmentation needs a header for every output segment. Checksum completion needs a copy through the end of the checksum field. If a limit or capacity is exceeded, the planner returns `WireError`, clears all writes and can be reused immediately. [Tested `PlanStorage` example](src/wire/plan/storage.rs)

## Device queues

`Tun::builder().build()` and `Tap::builder().build()` return a device and its queues. Each `Queue::split()` produces a `Reader` and a `Writer`. The default receive batch holds up to 64 frames. Use `split_with_capacity` to change it. The table uses async method names. For synchronous I/O, use the corresponding `blocking_*` or `try_*` methods, such as `blocking_recv_packet` and `try_send_vectored`.

| Operation | Behavior |
| --- | --- |
| `Reader::recv` | Borrows frames until the batch is dropped. `frame.packet()` preserves checksum and segmentation metadata for forwarding. |
| `Reader::recv_packet` | Copies one packet, splitting segments and completing partial checksums during the copy. If the buffer is too small, retry with a larger one. |
| `LentFrame::into_owned` | Copies small frames out of large blocks. Larger frames detach their block where possible. Wintun ring and io_uring registered buffers are copied. |
| `Writer::send_pieces` | Accepts a batch of headers and payload slices. Put all headers in `Pieces::head` to allow coalescing. |
| `Writer::send_vectored` | Submits one packet in up to 1,023 nonempty `IoSlice`s with checksums already in place. |

### Upgrading to 0.2

`segments()` now consumes the frame for in-place splitting. It also removes a `LentFrame` from its batch. Process each packet before requesting the next because the next header can overwrite bytes from the preceding packet. To split or inspect the same frame repeatedly, call `segment_views()`. It lends `Pieces` with adjusted headers and the original payload slices.

`PacketSink<B, L>` stages typed items and uses `AsPacket` to preserve checksum and GSO metadata from types such as `Packet` and `OwnedFrame`. For custom types that provide `AsRef<[u8]>`, use `PacketSink::from_bytes`. Flush the sink or recover its writer and staged items with `into_parts()`.

`Checksum::Valid` declares a complete, correct transport checksum. The transmit planner trusts it during coalescing. The receiving stack may still validate it. IPv4 TCP datagrams with DF set can coalesce when their IDs stay constant. Software segmentation can renumber those atomic datagrams. [RFC 6864](https://www.rfc-editor.org/rfc/rfc6864)

On Unix, each asynchronous queue endpoint registers an owned descriptor on its first wait. Moving the endpoint to another Tokio runtime or between Tokio and async-io replaces the registration on its next wait.

![Receive and transmit paths through a device queue](assets/datapath.svg)

### Limits and backpressure

`BatchLimits` defaults to 1,024 input packets, 4,096 device writes and 8 MiB of encoded data per batch. The byte count includes every prefix and repeated header. `Writer::set_batch_limits` applies to future batches. The writer rejects empty frames and over-budget batches with `InvalidInput` before submitting any of their writes.

`try_send` and `poll_send` can accept a batch while writes remain outstanding. The writer reserves retry space before submission and copies only the unwritten suffix. `pending()` counts buffered writes and any submissions whose completion has yet to be collected. A `WouldBlock` from `try_send` means an earlier batch still has buffered writes and the new batch was not accepted.

`send`, `blocking_send` and the writable methods drain buffered writes and collect driver completions where available, including overlapped writes on TAP-Windows6. A blocking send uses one deadline for the backlog and the new batch. After an error, timeout or cancellation, use `pending()` to check for outstanding writes. The writer retains the confirmed unwritten suffix of each admitted batch. Use `writable()` or `blocking_writable()` to drain it.

`WriterStats::drops` distinguishes refusals, short writes, indeterminate submissions and explicit discards. `discard_buffered()` discards writes still held in user space. A handle from `observe_drop()` reports buffered writes and outstanding driver submissions after the writer is dropped. Keep each flow on one writer to preserve order.

## Platforms

| System | TUN | TAP | Backend details |
| --- | --- | --- | --- |
| Linux | `/dev/net/tun` | `/dev/net/tun` | Multiqueue, virtio headers, negotiated TCP and UDP segmentation offload |
| Android | `VpnService` descriptor or privileged TUN | Privileged TAP | Linux TUN ABI on ARM64, ARMv7, x86 and x86-64 |
| macOS | `utun` | `feth` pair and BPF | Public socket I/O by default, optional `macos-batch` |
| iOS | Explicitly supplied `utun` descriptor | — | Public socket I/O with an address-family prefix |
| FreeBSD | `tun` | `tap` | Optional TCP offload on TAP |
| NetBSD | `tun` | `tap` | Native frame I/O |
| OpenBSD | `tun` | `tap` | `tun_hdr` checksum and TCP segmentation metadata |
| illumos | STREAMS `tun` | — | STREAMS packet I/O |
| Windows | Wintun | TAP-Windows6 | Wintun rings and overlapped TAP I/O |

Creating and configuring interfaces usually requires network administration privileges. On Windows, supply a trusted `wintun.dll` matching the process architecture through `Builder::wintun` or place it beside the executable. Wintun retries full send rings with a bounded timer backoff. TAP requires the TAP-Windows6 driver.

On supported Unix backends, `Device::from_fd` takes ownership of an `OwnedFd` and sets nonblocking and close-on-exec flags. On Linux and Android, configuration requires the original network namespace, verified through `/proc/thread-self/ns/net`. When an adopted descriptor's interface cannot be verified, `index()` returns zero and operations that need the index return `Unsupported`. Packet I/O remains available.

Linux and Android query rtnetlink for packet-information mode when the descriptor flags are ambiguous. Use `Device::from_fd_with_packet_information` when the caller knows the `tun_pi` mode, for example when passing a descriptor across network namespaces. `from_fd` assumes no `tun_pi` header when the kernel cannot report the mode. In packet-information mode the queue transfers the complete kernel record, including an existing virtio header.

For an Android app, request VPN consent with `VpnService.prepare`, then configure addresses, routes and MTU with `VpnService.Builder`. After `establish()` succeeds, transfer the descriptor with `ParcelFileDescriptor.detachFd()`. Wrap the returned number **once** in `OwnedFd::from_raw_fd` and pass it to `Tun::from_fd`. Rust closes the descriptor on failure or when its last owner is dropped. An ordinary VPN app receives a single IP queue. TAP, extra queues and system interface configuration require additional privileges.

In an iOS Network Extension, use `NEPacketTunnelProvider.packetFlow` for packet I/O and pass the IP packets to `fastun::wire`. `Tun::from_packet_tunnel()` is macOS-only. The iOS build uses `recvmsg` and `sendmsg` with every Cargo feature enabled. [NEPacketTunnelFlow](https://developer.apple.com/documentation/networkextension/nepackettunnelflow)

Linux uses direct I/O by default. With the `uring` feature, select `Uring::Auto` for registered-buffer receives with syscall fallback, or `Uring::Required` to surface setup failures and unsupported fixed reads. Sparse receive batches can use direct reads in either mode. Transmit uses `write` or `writev` on packet slices without staging them in a registered buffer.

## Performance

In a one-vCPU Linux VM, Fastun's direct I/O completed a median of 117.2 thousand UDP round trips/s with 64-byte payloads and 82.4 thousand with 1,200-byte payloads. With the same TUN configuration and bursts of 32, `tun-rs` led both cases at 143.7 and 105.9 thousand round trips/s. [Full results, including `tun` and io_uring](https://github.com/blueokanna/fastun/tree/v0.2.0/assets/benchmarks/compare)

Historical measurements include the original source, configurations and samples. [Benchmark archive](assets/benchmarks/README.md)

### Measure TCP and UDP on your host

From a checkout, build the two examples. Run the reflector and traffic server in separate terminals on a test host. Once the reflector prints `ready`, start the clients in a third terminal.

```sh
cargo build --locked --release --examples --features tokio

# Terminal 1 on a Linux test host with TUN privileges
sudo target/release/examples/fastun-reflect pass --offload on

# Terminal 2
target/release/examples/fastun-load serve 10.80.0.1

# Terminal 3
target/release/examples/fastun-load up 10.80.0.2 10
target/release/examples/fastun-load down 10.80.0.2 10
target/release/examples/fastun-load udp 10.80.0.2 10 1200
target/release/examples/fastun-load echo 10.80.0.2 200
```

`up` and `down` measure TCP upload and download in Gbit/s, `udp` measures received datagrams per second, and `echo` reports round-trip samples in milliseconds. For a forwarding-mode comparison, repeat with `split` and keep the other settings constant. Record the kernel, CPU, MTU, queue count, packet sizes and negotiated offloads.

## Verification

Run these commands from the repository root with the `thumbv6m-none-eabi` target installed. The fixture script prepares an independent test package in the system temporary directory.

```sh
cargo test --locked --all-features
cargo test --locked --no-default-features
cargo test --locked --no-default-features --features wire-alloc
cargo check --locked --no-default-features --features alloc
cargo check --locked --no-default-features --target thumbv6m-none-eabi
cargo clippy --locked --all-targets --all-features -- -D warnings
fuzz=$(bash .github/scripts/prepare-fixture.sh fuzz)
cargo check --locked --manifest-path "$fuzz/Cargo.toml"
```

The ignored suites create interfaces and modify routes. Run them serially on a dedicated host or VM with the required privileges. On Linux, CI uses a private network namespace with IPv4 and IPv6 forwarding enabled and a private sysfs mount for interface statistics. Install `iproute2` to run the Linux suites.

```sh
cargo test --locked --no-default-features --features alloc --test native -- --ignored --test-threads=1
cargo test --locked --all-features --test native --test device --test tap --test kernel -- --ignored --test-threads=1
```

The Android test app requests authorization through the system VPN dialog, passes a `VpnService` descriptor to the Rust library, verifies IPv4 and IPv6 UDP replies and waits for the VPN to close. The emulator runs the app under its own UID with SELinux enforcing. CI runs privileged TUN and TAP tests in a private network namespace, including 32-bit tests linked with static Bionic. [Test app](https://github.com/blueokanna/fastun/blob/main/tests/nostd/android/Main.java) · [Rust library](https://github.com/blueokanna/fastun/blob/main/tests/nostd/src/vpn.rs) · [Emulator script](https://github.com/blueokanna/fastun/blob/main/.github/scripts/android.sh)

On Windows, set `FASTUN_WINTUN` to the absolute DLL path and select `--test windows`. See CI for the driver versions and test commands. [CI workflow](https://github.com/blueokanna/fastun/blob/main/.github/workflows/ci.yml)

CI checks the iOS object's imported symbols with all features enabled. The Linux device suites test fixed-buffer receive ordering and segmentation with offload metadata. macOS and Windows device suites use native CI hosts. [CI workflow](https://github.com/blueokanna/fastun/blob/main/.github/workflows/ci.yml)

## Publishing

Use `cargo package --list --locked` to inspect the archive and `cargo package --locked` to build and verify it. The release workflow checks that the tagged `main` commit passed CI and that the tag matches `[package].version`.

The first upload uses the `CRATES_IO_BOOTSTRAP_TOKEN` secret in the `crates-io` GitHub environment. Give the token permission to publish new crates. For later versions, configure Trusted Publishing for `fastun` with the workflow `publish.yml` and the environment `crates-io`. Remove the bootstrap secret and revoke the token after the first upload. [Release workflow](https://github.com/blueokanna/fastun/blob/main/.github/workflows/publish.yml) · [Trusted Publishing documentation](https://crates.io/docs/trusted-publishing/)

## License

Fastun is distributed under the Apache License 2.0. The package includes the MIT notice for the original `fastun-wire` source. [License](LICENSE) · [Third-party notice](THIRD-PARTY-NOTICES)
