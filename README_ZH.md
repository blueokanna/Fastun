# fastun

[English](README.md) · Rust 1.88 及以上 · Edition 2024 · [Apache-2.0](LICENSE)

`fastun` 通过 TUN 队列收发 IP 报文，通过 TAP 队列收发以太网帧。应用可以批量借用接收帧，保留卸载元数据直接转发，也可以逐包读取，由库完成分段和校验和计算。

报文处理由 `fastun-wire` 实现。即使目标环境没有标准库和堆分配器，也能使用与设备层相同的帧编解码、校验和及发送规划逻辑。

## 选择构建配置

| `fastun` 的 Cargo 配置 | 可用功能 |
| --- | --- |
| `default-features = false` | 通过 `fastun::wire` 使用帧编解码、校验和、原地分段、报文合并和固定容量发送规划 |
| `default-features = false, features = ["alloc"]` | 增加可复用、按需扩容的 `wire::Plan` 和 `wire::gather`。最终程序需提供分配器。 |
| 默认 `std` | 增加接口配置、设备队列、阻塞调用和非阻塞的 `try_*` 调用 |
| `tokio` 或 `async-io` | 在 Unix 上接收 I/O 就绪通知。Tokio 运行时需启用 I/O 驱动。Windows 使用系统事件。 |
| `uring` | 在 64 位 Linux 6.4 及以上版本使用注册缓冲区，取决于内核能力和进程资源限额 |
| `bytes` 或 `futures` | `bytes` 支持将 `OwnedFrame` 转为 `Bytes`。`futures` 同时启用 `bytes`，并提供 `PacketStream` 和 `PacketSink`。 |

直接依赖 `fastun-wire` 时，默认启用 `alloc`。仅需固定存储时可关闭默认特性。两种报文层配置均无第三方运行时依赖。设备层默认使用 `ipnet` 表示网络前缀，以 `libc` 或 `windows-sys` 调用系统接口。Linux 和 Android 通过 `NETLINK_ROUTE` 直接配置网络接口。

![报文处理、存储方式与设备 I/O 的关系](assets/architecture.svg)

## 无堆分配的发送规划

`PlanStorage<P, W, S>` 内含流表和固定数组，最多接收 `P` 个输入报文、记录 `W` 次设备写入，并提供 `S` 字节的暂存空间。在栈空间有限的环境中，应通过 `core::mem::size_of` 计算整个类型的大小。

`Planner::prepare` 根据目标设备的 `Takes` 校验整个批次，返回借用原始输入的 `Planned`。按 `Writes::count()` 遍历写入项，每次 `Writes::pieces(index, …)` 返回的所有切片须**作为同一帧提交**。若设备要求一帧占用连续内存，可用 `wire::gather_into` 将其复制到调用方提供的缓冲区。提交完成前，输入内容和切片布局必须保持稳定。校验和已完整的单个报文也可用 `Takes::vectored` 提交。

负载保留在原始切片中。暂存区用于设备前缀和改写后的报文头。软件分段时，每段都需要独立的报文头。软件补全校验和时，需要复制从帧起始处到校验和字段末尾的字节。超出限额或存储容量时，规划器返回 `WireError`，清空本批次的写入项，随后即可复用。具体用法见 [`PlanStorage` 文档测试](wire/src/plan/storage.rs)。

## 设备队列

`Tun::builder().build()` 和 `Tap::builder().build()` 返回设备及其队列。调用 `Queue::split()` 可获得独立的 `Reader` 和 `Writer`。接收批次默认最多容纳 64 帧，可通过 `split_with_capacity` 调整。

| 操作 | 行为 |
| --- | --- |
| `Reader::recv` | 批量借用帧，借用期随批次结束。转发时，`frame.packet()` 保留校验和状态及分段信息。 |
| `Reader::recv_packet` | 将一个报文复制到调用方的缓冲区，按需分段并补全校验和。缓冲区过小时可扩大后重试。 |
| `LentFrame::into_owned` | `block_len()` 返回 `Some` 时保留整个接收块。其他情况会复制帧，包括来自 Wintun 环形队列和 io_uring 注册缓冲区的帧。 |
| `Writer::send_pieces` | 批量提交由多个切片组成的报文。要允许合并，请将完整的各层报文头放入 `Pieces::head`。 |
| `Writer::send_vectored` | 将最多 1,023 个非空 `IoSlice` 作为一个报文提交，沿用已有校验和。 |

可通过 `LentFrame::data_mut()` 原地编辑帧，需保持帧布局与卸载元数据一致。`segments()` 会复用帧内存，应处理完当前报文再读取下一段。需要完整校验和时，对分段后的各个报文调用 `complete_checksum()`。

![设备队列的收发路径](assets/datapath.svg)

### 发送限额与背压

`BatchLimits` 默认每批最多接收 1,024 个报文、生成 4,096 次设备写入，编码后总量不超过 8 MiB。字节数包含每个设备前缀和分段时重复生成的报文头。`Writer::set_batch_limits` 对后续批次生效。若批次含空帧或超出限额，写入端会在提交该批次前返回 `InvalidInput`。

`try_send` 和 `poll_send` 可以在设备接收全部数据之前返回成功。写入端在提交前预留重试空间，仅复制尚未提交的尾部。`pending()` 返回待写次数和字节数。若 `try_send` 返回 `WouldBlock`，表示前一批仍有积压，本批尚未接收。

`send` 和 `blocking_send` 会在积压清空后返回成功。阻塞调用对已有积压和新批次共用一个截止时间。超时或取消后，可通过 `pending()` 查看积压，再调用 `writable()` 或 `blocking_writable()` 排空。设备报错前可能已经接收了部分数据，重发整批可能造成重复。`WriterStats::dropped` 记录设备拒绝的单次写入。需要保持流内顺序时，请让同一数据流始终使用同一个写入端。

## 平台支持

| 系统 | TUN | TAP | 后端特性 |
| --- | --- | --- | --- |
| Linux | `/dev/net/tun` | `/dev/net/tun` | 多队列、virtio 帧头、经协商启用的 TCP 和 UDP 分段卸载 |
| Android | `VpnService` 描述符或特权 TUN | 特权 TAP | ARM64、ARMv7、x86 和 x86-64 的 Linux TUN ABI |
| macOS | `utun` | `feth` 接口对和 BPF | `utun` 批量收发 |
| iOS | 隧道提供方传入的 `utun` 描述符 | — | 地址族前缀 |
| FreeBSD | `tun` | `tap` | TAP 可启用 TCP 分段卸载 |
| NetBSD | `tun` | `tap` | 原生帧收发 |
| OpenBSD | `tun` | `tap` | 通过 `tun_hdr` 传递校验和与 TCP 分段元数据 |
| illumos | STREAMS `tun` | — | STREAMS 报文收发 |
| Windows | Wintun | TAP-Windows6 | Wintun 环形队列和 TAP 重叠 I/O |

创建和配置接口通常需要网络管理权限。Windows 下可通过 `Builder::wintun` 指定与进程架构匹配、来源可信的 `wintun.dll`，也可将其放在可执行文件旁。TAP 需要 TAP-Windows6 驱动。

支持接管描述符的 Unix 后端通过 `Device::from_fd` 获取 `OwnedFd` 的所有权。Android 应用先用 `VpnService.Builder` 配置地址、路由和 MTU，再将描述符交给 `Tun::from_fd`。在 Linux 和 Android 上，使用接口索引的操作要求调用线程位于设备原有的网络命名空间，库通过 `/proc/thread-self/ns/net` 验证。无法验证时，已接管的队列仍可收发报文。

Linux 下，若固定缓冲区 I/O 不可用，`Uring::Auto` 可回退到直接系统调用。`Uring::Required` 会报告初始化和注册错误。提交结果无法确定时，库会停用当前环并返回错误。两种模式处理小批次时均可能直接调用系统接口。

## 验证

安装 `thumbv6m-none-eabi` 目标后，在工作区根目录执行以下命令。

```sh
cargo test --locked --workspace --all-features
cargo test --locked -p fastun-wire --no-default-features
cargo check --locked -p fastun --no-default-features --target thumbv6m-none-eabi
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo check --locked --manifest-path fuzz/Cargo.toml
```

默认忽略的集成测试会创建接口并修改路由，应在具备相应权限的专用主机或虚拟机内串行运行。在 Linux 上需安装 `iproute2`，并为内核对照测试开启 IPv4 和 IPv6 转发。

```sh
cargo test --locked -p fastun --all-features --test device --test tap --test kernel -- --ignored --test-threads=1
```

在 Windows 上，将 `FASTUN_WINTUN` 设为 DLL 的绝对路径，选择 `--test windows`。各平台的驱动版本、构建检查与测试命令见 [CI 配置](.github/workflows/ci.yml)。Android VPN 收发测试需要在设备或模拟器上运行应用。

使用 `cargo build --release -p fastun-bench` 构建测量工具。启动 `fastun-reflect pass` 或 `fastun-reflect split`，运行 `fastun-load serve 10.80.0.1`，再向 `10.80.0.2` 发起 `up`、`down`、`udp` 或 `echo` 测试。记录内核版本、CPU、MTU、队列数、报文大小及协商后的卸载能力，便于复测。

## 许可证

Fastun 所有的许可证采用的是 [Apache License 2.0](LICENSE)。
