# fastun 0.1.0

[English](README.md) · 设计与维护者 `blueokanna`

fastun 是面向 TUN/TAP 报文 I/O 的 Rust 库。TUN 队列承载 IP 报文，TAP 队列承载以太网帧。最低支持 Rust 1.88。

![从报文原语到宿主设备 I/O 的特性边界](assets/architecture.svg)

## 架构

`fastun-wire` 在调用方提供的缓冲区内处理帧格式、校验和与分段。`alloc` 启用可复用的发送规划器，根据报文元数据和设备能力生成写入计划。`std` 层负责接口配置、队列就绪通知及背压期间的积压写入。

| Cargo 配置 | 可用功能 |
| --- | --- |
| `default-features = false` | `no_std`，通过 `fastun::wire` 提供无分配的帧解析、校验和与原地分段 |
| `default-features = false, features = ["alloc"]` | 启用可复用的 `wire::Plan` 发送规划器，最终程序需要提供全局分配器 |
| 默认 `std` | 创建设备、在支持的平台接管描述符、配置接口，以及阻塞与非阻塞队列 I/O |
| `tokio` / `async-io` | 将 Unix I/O 就绪通知接入对应运行时，Tokio 需要启用 I/O 驱动 |
| `uring` | 64 位 Linux 6.4 及以上内核允许时启用 io_uring 批量 I/O |
| `bytes` / `futures` | 将 `OwnedFrame` 转为 `Bytes`，流和 sink 适配器会启用 `bytes` |

无分配配置没有第三方运行时依赖。校验和累加器保留跨切片的字节配对状态，以不超过 64 KiB 的块归约 SIMD 累加结果。`no_std` 构建通过编译目标选择 SIMD 路径，x86-64 的 `std` 构建还可在运行时检测 AVX2。

## 设备后端

| 系统 | TUN | TAP | 原生数据路径 |
| --- | --- | --- | --- |
| Linux | `/dev/net/tun` | `/dev/net/tun` | 多队列、virtio 元数据、TCP GSO、协商后的 UDP GSO |
| Android | `VpnService` 描述符或有权限时创建设备 | 有权限时创建设备 | ARM64、ARMv7、x86、x86-64 的 Linux TUN ABI |
| macOS | `utun` | `feth` 接口对和 BPF | `utun` 批量收发 |
| iOS | 系统交给 Packet Tunnel Provider 的接口 | — | `utun` 地址族前缀 |
| FreeBSD | `tun` | `tap` | 启用后支持 TAP TCP offload |
| NetBSD | `tun` | `tap` | 原生帧 I/O |
| OpenBSD | `tun` | `tap` | 启用后通过 `tun_hdr` 传递校验和与 TCP 分段元数据 |
| illumos | STREAMS `tun` | — | STREAMS 报文 I/O |
| Windows | Wintun | TAP-Windows6 | Wintun 环形队列或 TAP 重叠 I/O |

创建或配置接口需要网络管理权限。Windows 的 TUN 后端需要与进程架构匹配且来源可信的 `wintun.dll`，TAP 后端需要 TAP-Windows6 驱动。Unix 应用可通过 `Device::from_fd` 接管受支持的设备描述符。Android 应用通常从 `VpnService` 获取描述符。

在 Linux 和 Android 上，基于接口索引的操作及新增队列要求调用线程位于设备登记的网络命名空间。验证依赖 `/proc/thread-self/ns/net`。接管描述符时，命名空间无法验证的设备仍可收发报文。

Android 应用通过 `VpnService.Builder` 配置地址、路由和 MTU，再将描述符的所有权交给 `Tun::from_fd`。如果系统拒绝接口查询 ioctl，fastun 会校验描述符对应的 TUN 字符设备，再按 IP 队列接管。有权限直接创建设备时，优先使用 `/dev/tun`，路径缺失时再尝试 `/dev/net/tun`。Linux 和 Android 创建队列时，需由调用方请求且驱动声明支持，才启用 virtio 帧头。

## 队列语义

通过 `Tun::builder()` 或 `Tap::builder()` 构建设备后，将 `Queue` 拆分为 `Reader` 和 `Writer`。接收帧随批次借出。`LentFrame::into_owned` 可保留独立的 Unix 接收块，块大小由 `block_len()` 提供。来自可复用驱动缓冲区或 io_uring 注册缓冲区的帧在转为自有数据时复制。

`Frame::segments()` 复用接收缓冲区存放各段报文头。下游要求完整校验和时，调用 `complete_checksum()`。目标设备支持相应卸载能力时，可保留原有元数据转发。`Writer::send_pieces` 接收分离的报文头和负载切片，供分散聚集 I/O 提交。

### 发送限额与背压

`BatchLimits` 默认每批最多接收 1,024 个输入报文、生成 4,096 次设备写入和 8 MiB 编码数据。字节限额计入每次写入的设备前缀和软件分段生成的报文头。超限时，整个批次在提交前返回 `InvalidInput`。通过 `Writer::set_batch_limits` 调整后续批次的限额，或用 `wire::Plan::with_limits` 创建指定限额的规划器。

写入端在提交前为可能积压的尾部预留空间，发生背压时仅复制该尾部。`Writer::pending()` 返回待写次数及编码字节数，`Writer::writable()` 等待积压清空。阻塞发送使用同一截止时间处理既有积压和新批次。同一数据流由单个写入端处理时，可保持流内顺序。

### Linux 注册缓冲区

`uring` 后端从注册映射区借出批量接收的帧。批量发送时，每个写入端最多使用 256 KiB 注册内存。内核固定注册缓冲区 I/O 所用的内存页。`Uring::Auto` 在无法初始化、注册或使用固定缓冲区 I/O 时可改用直接系统调用。提交结果无法确定时，本次调用返回错误，当前 io_uring 实例退出服务。`Uring::Required` 会报告初始化及注册错误，实例失效后的后续调用也会返回错误。小批次可使用直接系统调用。

![接收、分段与发送路径](assets/datapath.svg)

## 验证

```sh
cargo test --locked --workspace --all-features
cargo test --locked -p fastun-wire --no-default-features
cargo check --locked -p fastun --no-default-features --target thumbv6m-none-eabi
cargo check --locked --manifest-path fuzz/Cargo.toml
```

默认忽略的集成测试会变更接口、地址和路由，应在专用测试机或虚拟机中串行执行。Linux 的 `kernel` 套件还需要启用 IPv4、IPv6 转发并安装 `iproute2`。

```sh
cargo test --locked -p fastun --all-features --test device --test tap -- --ignored --test-threads=1
```

Windows 上在管理员终端将 `FASTUN_WINTUN` 设为 DLL 的绝对路径，使用 `--test windows` 执行对应套件。TAP 用例需要 TAP-Windows6，虚拟机防火墙须放行测试网段的流量。illumos 安装 STREAMS 驱动后执行 `--test device`。

CI 配置了使用固定版本驱动包的 Windows UDP 往返测试，并检查 Android 的四种 ABI。Android 交叉编译覆盖 Rust 后端，`VpnService` 往返测试需要在设备或模拟器上运行应用。

用 `cargo build --release -p fastun-bench` 构建 `fastun-reflect` 和 `fastun-load`。以 `pass` 或 `split` 模式启动反射器，将 `fastun-load serve` 绑定至 `10.80.0.1`，再向 `10.80.0.2` 发送 `up`、`down`、`udp` 或 `echo` 流量。记录系统与内核版本、CPU、MTU、队列数、报文大小及协商的 offload 能力，便于复测。

## 许可证

设备包随附以下许可条款。[Apache-2.0](LICENSE) · [MIT](LICENSE-MIT)
