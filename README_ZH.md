# Fastun

[English](README.md) · `0.2.0` · Rust 1.88+

`fastun` 通过 TUN 队列收发 IP 报文，通过 TAP 队列收发以太网帧。应用可以批量借用接收帧，保留卸载元数据直接转发，也可以逐包读取，由库完成分段和校验和计算。

Linux 和 Android 支持在 `no_std + alloc` 下使用同步设备 I/O。`fastun::wire` 提供设备层共用的帧编解码、校验和及发送规划，可在无堆分配器的环境中运行。

[crates.io](https://crates.io/crates/fastun) · [API 文档](https://docs.rs/fastun)

## 快速开始

```toml
[dependencies]
fastun = "0.2.0"
```

在 Linux 上使用具备 TUN 创建权限的账户运行以下示例。向 `10.80.0.0/24` 中的另一地址发送 IP 流量，即可从队列读取报文。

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

处理 IP 报文时使用 TUN，需要以太网帧头时使用 TAP。通过设备队列转发并保留卸载元数据时，可使用下文的批量借用接口。

## 选择构建配置

| `fastun` 的 Cargo 配置 | 可用功能 |
| --- | --- |
| `default-features = false` | 通过 `fastun::wire` 使用帧编解码、校验和、原地分段、报文合并和固定容量发送规划 |
| `default-features = false, features = ["wire-alloc"]` | 增加动态规划器 `wire::Plan` 和 `wire::gather` |
| `default-features = false, features = ["alloc"]` | 包含 `wire-alloc`。在 Linux 和 Android 上还可配置接口、管理队列并调用 `blocking_*` 和 `try_*` 方法。 |
| 默认 `std` | 启用各受支持平台的设备后端、标准 I/O 类型以及 `async` 和 `poll_*` 接口 |
| `tokio` 或 `async-io` | 在 Unix 上接收 I/O 就绪通知。Tokio 运行时需启用 I/O 驱动。Windows 使用系统事件。 |
| `uring` | 在 64 位 Linux 6.4 及以上版本可显式启用注册缓冲区批量接收 |
| `macos-batch` | 在 macOS 上通过 `recvmsg_x` 和 `sendmsg_x` 为 `utun` 启用批量收发 |
| `bytes` 或 `futures` | 支持将 `OwnedFrame` 转为 `Bytes`。`futures` 提供 `PacketStream` 和 `PacketSink`。 |

关闭默认特性后，报文处理无第三方运行时依赖，`wire-alloc` 配置同样如此。Linux 和 Android 上的同步设备使用 `ipnet` 表示网络前缀，通过 `libc` 调用系统接口。

![报文处理、存储方式与设备 I/O 的关系](assets/architecture.svg)

### 在 Linux 和 Android 上使用 `no_std`

```toml
[dependencies]
fastun = { version = "0.2.0", default-features = false, features = ["alloc"] }
```

两种构建共用 TUN 驱动、`NETLINK_ROUTE` 配置和队列实现。可从 `fastun::os` 导入 `ErrorKind`、`IoSlice` 和 `IoSliceMut`，从 `fastun::os::fd` 导入 `OwnedFd`。启用 `std` 时，这些路径导出标准库类型。关闭 `std` 时，阻塞调用通过 `poll` 等待就绪，用单调时钟计算超时，用 `eventfd` 唤醒等待线程。异步运行时适配和 `io_uring` 需要 `std`。

独立的 `no_std` 应用需提供全局分配器和 panic 处理函数，并链接支持 POSIX 线程的系统 C 库。Fastun 本身可用稳定版 Rust 构建。部分工具链预编译的 `core` 和 `alloc` 即使在应用设置 `panic = "abort"` 后仍引用 `rust_eh_personality` 等展开符号。独立设备测试按应用的 panic 策略重编这两个库。请在使用 GNU 工具链的 x86-64 Linux 上，从仓库根目录运行以下命令。 [独立设备测试](https://github.com/blueokanna/fastun/blob/main/tests/nostd/src/main.rs)

```sh
rustup toolchain install nightly-2026-11-08 --profile minimal --component rust-src
nostd=$(bash .github/scripts/prepare-fixture.sh nostd)
cargo +nightly-2026-11-08 build --locked --manifest-path "$nostd/Cargo.toml" \
  -Zbuild-std=core,alloc --target x86_64-unknown-linux-gnu --release
```

## 无堆分配的发送规划

`PlanStorage<P, W, S>` 内含流表和固定数组，最多接收 `P` 个输入报文、记录 `W` 次设备写入，并提供 `S` 字节的暂存空间。在栈空间有限的环境中，应通过 `core::mem::size_of` 计算整个类型的大小。

`Planner::prepare` 根据目标设备的 `Takes` 校验整个批次，返回借用原始输入的 `Planned`。按 `Writes::count()` 遍历写入项，每次 `Writes::pieces(index, …)` 返回的所有切片须**作为同一帧提交**。编码后的帧已位于连续内存时，`Writes::contiguous(index)` 可以直接借用整帧。需要拼接时可用 `wire::gather_into` 将其复制到调用方提供的缓冲区。提交完成前，输入内容和切片布局必须保持稳定。校验和已完整的单个报文也可用 `Takes::vectored` 提交。

负载保留在原始切片中。暂存区用于设备前缀和改写后的报文头。软件分段时，每段都需要独立的报文头。软件补全校验和时，需要复制从帧起始处到校验和字段末尾的字节。超出限额或存储容量时，规划器返回 `WireError`，清空本批次的写入项，随后即可复用。 [`PlanStorage` 文档测试](src/wire/plan/storage.rs)

## 设备队列

`Tun::builder().build()` 和 `Tap::builder().build()` 返回设备及其队列。调用 `Queue::split()` 可获得独立的 `Reader` 和 `Writer`。接收批次默认最多容纳 64 帧，可通过 `split_with_capacity` 调整。下表使用异步方法名。同步收发可调用对应的 `blocking_*` 或 `try_*` 方法，如 `blocking_recv_packet` 和 `try_send_vectored`。

| 操作 | 行为 |
| --- | --- |
| `Reader::recv` | 批量借用帧，借用期随批次结束。转发时，`frame.packet()` 保留校验和状态及分段信息。 |
| `Reader::recv_packet` | 按需分段，将一个报文复制到调用方的缓冲区，并在复制过程中补全校验和。缓冲区过小时可扩大后重试。 |
| `LentFrame::into_owned` | 从大接收块中复制小帧。大帧在接收块可移交时直接取得其所有权。来自 Wintun 环形队列和 io_uring 注册缓冲区的帧会被复制。 |
| `Writer::send_pieces` | 批量提交由多个切片组成的报文。要允许合并，请将完整的各层报文头放入 `Pieces::head`。 |
| `Writer::send_vectored` | 将最多 1,023 个非空 `IoSlice` 作为一个报文提交，沿用已有校验和。 |

### 升级到 0.2

`segments()` 现在取得原帧所有权并原地分段，`LentFrame` 也会从批次中移除。下一段的报文头可能覆盖前一段的部分负载，应在获取下一段前处理完当前报文。需要重复分段或查看同一帧时，调用 `segment_views()`，通过 `Pieces` 借用改写后的报文头和原始负载切片。

`PacketSink<B, L>` 暂存指定类型的元素，通过 `AsPacket` 保留 `Packet`、`OwnedFrame` 等类型携带的校验和状态及 GSO 元数据。实现了 `AsRef<[u8]>` 的自定义类型可使用 `PacketSink::from_bytes`。可排空 sink，或调用 `into_parts()` 取回写入端及暂存项。

`Checksum::Valid` 表示调用方确认传输层校验和完整且正确，发送规划器在合并时信任该状态。接收协议栈仍可校验报文。DF 置位且 IPv4 ID 固定的 TCP 数据报可以合并，软件分段可按原子数据报规则重新编号。 [RFC 6864](https://www.rfc-editor.org/rfc/rfc6864)

Unix 异步队列端点在首次等待时注册各自持有的描述符。端点迁移到其他 Tokio 运行时，或在 Tokio 和 async-io 之间切换时，会在下一次等待时重新注册。

![设备队列的收发路径](assets/datapath.svg)

### 发送限额与背压

`BatchLimits` 默认每批最多接收 1,024 个报文、生成 4,096 次设备写入，编码后总量不超过 8 MiB。字节数包含每个设备前缀和分段时重复生成的报文头。`Writer::set_batch_limits` 对后续批次生效。若批次含空帧或超出限额，写入端会在提交该批次前返回 `InvalidInput`。

`try_send` 和 `poll_send` 可以在全部写入完成前返回成功。写入端在提交前预留重试空间，仅复制尚未提交的尾部。`pending()` 统计缓冲区中的写入和已提交但尚未收取完成结果的写入。`try_send` 返回 `WouldBlock` 时，前一批仍有缓冲数据，本批尚未接收。

`send`、`blocking_send` 和 `writable` 系列方法会排空积压，并在后端支持时收取驱动完成结果，包括 TAP-Windows6 的重叠写入。阻塞发送对已有积压和新批次共用一个截止时间。出错、超时或取消后，可通过 `pending()` 查询待处理写入。写入端保留已接收批次中确认未写入的尾部，可调用 `writable()` 或 `blocking_writable()` 排空。

`WriterStats::drops` 分别统计拒绝、短写、结果不确定的提交和显式丢弃。`discard_buffered()` 丢弃仍在用户态缓冲的写入。通过 `observe_drop()` 获取的观察句柄，可在写入端释放后查看缓冲写入及未收取完成结果的驱动提交。同一数据流应使用同一个写入端以保持顺序。

## 平台支持

| 系统 | TUN | TAP | 后端特性 |
| --- | --- | --- | --- |
| Linux | `/dev/net/tun` | `/dev/net/tun` | 多队列、virtio 帧头、经协商启用的 TCP 和 UDP 分段卸载 |
| Android | `VpnService` 描述符或特权 TUN | 特权 TAP | ARM64、ARMv7、x86 和 x86-64 的 Linux TUN ABI |
| macOS | `utun` | `feth` 接口对和 BPF | 默认使用公开套接字接口，可选 `macos-batch` |
| iOS | 显式提供的 `utun` 描述符 | — | 公开套接字接口与地址族前缀 |
| FreeBSD | `tun` | `tap` | TAP 可启用 TCP 分段卸载 |
| NetBSD | `tun` | `tap` | 原生帧收发 |
| OpenBSD | `tun` | `tap` | 通过 `tun_hdr` 传递校验和与 TCP 分段元数据 |
| illumos | STREAMS `tun` | — | STREAMS 报文收发 |
| Windows | Wintun | TAP-Windows6 | Wintun 环形队列和 TAP 重叠 I/O |

创建和配置接口通常需要网络管理权限。Windows 下可通过 `Builder::wintun` 指定与进程架构匹配、来源可信的 `wintun.dll`，也可将其放在可执行文件旁。Wintun 发送环满时使用有上限的定时退避重试。TAP 需要 TAP-Windows6 驱动。

支持接管描述符的 Unix 后端通过 `Device::from_fd` 获取 `OwnedFd` 的所有权，并设置非阻塞和 `FD_CLOEXEC` 标志。在 Linux 和 Android 上，配置接口要求调用线程位于设备原有的网络命名空间，库通过 `/proc/thread-self/ns/net` 验证。若无法核实接管的描述符对应的接口，`index()` 返回零，依赖接口索引的操作返回 `Unsupported`，队列仍可收发报文。

Linux 和 Android 在描述符标志存在歧义时通过 rtnetlink 查询报文信息模式。跨网络命名空间传递描述符等场景中，若调用方掌握 `tun_pi` 模式，可使用 `Device::from_fd_with_packet_information` 明确指定。内核无法提供该模式时，`from_fd` 默认无 `tun_pi` 头。启用报文信息模式后，队列传递完整内核记录，包括描述符已有的 virtio 帧头。

Android 应用先调用 `VpnService.prepare` 请求用户授权，再用 `VpnService.Builder` 配置地址、路由和 MTU。`establish()` 成功后，调用 `ParcelFileDescriptor.detachFd()` 移交描述符。对返回的编号**只调用一次** `OwnedFd::from_raw_fd`，再将其传给 `Tun::from_fd`。接管失败或最后一个持有者释放时，Rust 会关闭描述符。普通 VPN 应用可获得一个 IP 队列。使用 TAP、增加队列或直接配置系统接口需要额外权限。

iOS 的 Network Extension 可通过 `NEPacketTunnelProvider.packetFlow` 收发，再将 IP 报文交给 `fastun::wire` 处理。`Tun::from_packet_tunnel()` 仅在 macOS 提供。iOS 即使启用全部 Cargo 特性，也使用 `recvmsg` 和 `sendmsg`。 [NEPacketTunnelFlow](https://developer.apple.com/documentation/networkextension/nepackettunnelflow)

Linux 默认使用直接系统调用。启用 `uring` 特性后，可选择 `Uring::Auto` 启用注册缓冲区接收并允许回退，或选择 `Uring::Required` 获取初始化失败及固定缓冲区读取不可用的错误。两种模式在接收稀疏流量时都可直接读取。发送通过 `write` 或 `writev` 提交报文切片，无需先复制到注册缓冲区。

## 性能

在单 vCPU Linux 虚拟机中，Fastun 直接收发的 UDP 往返速率中位数在 64 字节负载下为每秒 11.72 万次，在 1,200 字节负载下为每秒 8.24 万次。在相同 TUN 配置和每批 32 个数据报的条件下，`tun-rs` 两项均领先，分别为每秒 14.37 万次与 10.59 万次。 [完整结果，含 `tun` 和 io_uring](https://github.com/blueokanna/fastun/tree/v0.2.0/assets/benchmarks/compare)

历史基准保留原始源码、测量配置及样本。 [历史基准](assets/benchmarks/README.md)

### 在自己的主机上测量 TCP 和 UDP

从仓库根目录构建两个示例。在测试主机的不同终端启动反射器和流量服务，反射器打印 `ready` 后，再在第三个终端发起流量。

```sh
cargo build --locked --release --examples --features tokio

# 终端 1，在具备 TUN 权限的 Linux 测试主机上运行
sudo target/release/examples/fastun-reflect pass --offload on

# 终端 2
target/release/examples/fastun-load serve 10.80.0.1

# 终端 3
target/release/examples/fastun-load up 10.80.0.2 10
target/release/examples/fastun-load down 10.80.0.2 10
target/release/examples/fastun-load udp 10.80.0.2 10 1200
target/release/examples/fastun-load echo 10.80.0.2 200
```

`up` 和 `down` 分别以 Gbit/s 报告 TCP 上传和下载速度，`udp` 报告每秒收到的数据报数，`echo` 逐笔输出毫秒级往返时间。比较转发模式时，保持其他参数一致，用 `split` 重测。记录内核版本、CPU、MTU、队列数、报文大小及协商后的卸载能力。

## 验证

安装 `thumbv6m-none-eabi` 目标后，在仓库根目录执行以下命令。夹具脚本会在系统临时目录准备独立的测试包。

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

默认忽略的集成测试会创建接口并修改路由，应在具备相应权限的专用主机或虚拟机内串行运行。Linux CI 在独立网络命名空间中开启 IPv4 和 IPv6 转发，并挂载该命名空间的 sysfs 供接口统计使用。本地运行 Linux 测试需安装 `iproute2`。

```sh
cargo test --locked --no-default-features --features alloc --test native -- --ignored --test-threads=1
cargo test --locked --all-features --test native --test device --test tap --test kernel -- --ignored --test-threads=1
```

Android 测试应用通过系统对话框获取 VPN 授权，再将 `VpnService` 描述符交给 Rust 动态库，校验 IPv4 和 IPv6 的 UDP 回包，并确认释放描述符后 VPN 已关闭。模拟器在 SELinux 强制模式下以普通应用身份运行该测试。CI 在独立网络命名空间中运行特权 TUN 和 TAP 测试，包括静态链接 Bionic 的 32 位程序。 [测试应用](https://github.com/blueokanna/fastun/blob/main/tests/nostd/android/Main.java) · [Rust 动态库](https://github.com/blueokanna/fastun/blob/main/tests/nostd/src/vpn.rs) · [模拟器脚本](https://github.com/blueokanna/fastun/blob/main/.github/scripts/android.sh)

在 Windows 上，将 `FASTUN_WINTUN` 设为 DLL 的绝对路径，选择 `--test windows`。各平台的驱动版本、构建检查与测试命令见 CI。 [CI 配置](https://github.com/blueokanna/fastun/blob/main/.github/workflows/ci.yml)

CI 在启用全部特性时检查 iOS 目标文件的导入符号。Linux 设备测试覆盖固定缓冲区接收顺序及带卸载元数据的报文分段。macOS 和 Windows 的设备测试在原生 CI 主机上运行。 [CI 配置](https://github.com/blueokanna/fastun/blob/main/.github/workflows/ci.yml)

## 发布

`cargo package --list --locked` 可查看发布包文件，`cargo package --locked` 会构建并验证发布包。发布作业确认打标签的提交已在 `main` 上通过 CI，且标签与 `[package].version` 一致，然后上传。

首次上传时，从 GitHub 的 `crates-io` 环境读取 `CRATES_IO_BOOTSTRAP_TOKEN`。该令牌需要新建 crate 的发布权限。后续发布使用 Trusted Publishing，在 crates.io 为 `fastun` 配置 `publish.yml` 工作流和 `crates-io` 环境。首发完成后，可删除 GitHub secret 并撤销令牌。 [发布工作流](https://github.com/blueokanna/fastun/blob/main/.github/workflows/publish.yml) · [Trusted Publishing 文档](https://crates.io/docs/trusted-publishing/)

## 许可证

Fastun 采用 Apache License 2.0。发布包附有原 `fastun-wire` 源码的 MIT 声明。[许可证](LICENSE) · [第三方声明](THIRD-PARTY-NOTICES)
