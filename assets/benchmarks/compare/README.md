# Linux TUN round trips / Linux TUN 往返测试

A UDP socket sends to a peer address routed through a real Linux TUN device. A worker reads the IP packet through the library under test, swaps its addresses and ports, then writes it back through TUN. The socket verifies the sequence number and payload of every reply. Each library uses one nonblocking queue, an MTU of 1,500, raw IP frames and offloads disabled. The test includes kernel I/O and worker scheduling. It exercises each library's single-packet API, with internal receive batching where the library provides it.

UDP 套接字向经真实 Linux TUN 设备路由的对端地址发送数据报。工作线程通过被测库读取 IP 报文，交换地址与端口，再通过 TUN 写回。套接字逐个校验回包序号和负载。各库均使用单个非阻塞队列，MTU 为 1,500，直接收发 IP 报文并关闭卸载。计时包含内核收发和线程调度，使用各库的单报文接口，允许库在内部批量接收。

Each sample warms up with 512 round trips. The latency workload times 4,096 round trips with one datagram in flight. The burst workload sends 32 datagrams before reading their replies and times 32,768 round trips. The table uses the median of 12 samples for each workload and backend. For latency, it takes the median of each sample's p50 and p99 separately. The backend order rotates across samples.

每个样本先预热 512 次往返。延迟用例每次只发送一个数据报，计时 4,096 次往返。突发用例每次发送 32 个数据报后读取回包，计时 32,768 次往返。每组配置采集 12 个样本，轮换后端测试顺序。表中延迟为各样本 p50、p99 的中位数，吞吐为各样本速率的中位数。

## Results / 结果

Linux `6.18.71-0-virt` on Alpine x86-64, one vCPU, 896 MiB of RAM, QEMU 11.2.0 with WHPX on Windows, Intel Core i7-11850H. The release binary was built with Rust 1.100.1 for `x86_64-unknown-linux-musl` using the checked-in lockfile. The io_uring run selects `Uring::Required`. Sparse traffic can still use direct reads.

| Backend | 64 B RTT p50 / p99 (µs) | 1,200 B RTT p50 / p99 (µs) | 64 B bursts (k round trips/s) | 1,200 B bursts (k round trips/s) |
| --- | ---: | ---: | ---: | ---: |
| Fastun 0.2.0 | 8.85 / 59.35 | 10.20 / 40.10 | 117.2 | 82.4 |
| Fastun 0.2.0 with io_uring | 8.75 / 51.70 | 10.25 / 45.60 | 119.8 | 86.5 |
| `tun` 0.8.17 | 8.90 / 53.70 | 10.10 / 38.60 | 130.0 | 69.5 |
| `tun-rs` 2.8.21 | 8.70 / 62.80 | 10.05 / 39.75 | 143.7 | 105.9 |

`tun-rs` had the highest median burst rate at both payload sizes. Sample ranges overlap. At 1,200 bytes, for example, Fastun direct I/O ranged from 39.9 to 127.1 thousand round trips/s and `tun-rs` ranged from 41.1 to 132.5. These measurements describe the VM workload above. [Raw CSV](linux-6.18.71-whpx.csv)

`tun-rs` 在两种负载大小下的突发吞吐中位数最高，各组样本区间存在重叠。例如，1,200 字节时，Fastun 直接收发的速率为每秒 3.99 万至 12.71 万次往返，`tun-rs` 为每秒 4.11 万至 13.25 万次。结果对应上述虚拟机内的测试负载。 [原始 CSV](linux-6.18.71-whpx.csv)

## Reproduce / 复测

Build from the repository root on Linux. Run in a fresh network namespace with access to `/dev/net/tun`. To approximate the measured scheduling conditions, use a Linux VM with one vCPU. Include `--with-uring` on a kernel that permits registered-buffer io_uring and give the process sufficient locked memory.

在 Linux 上从仓库根目录构建，在可访问 `/dev/net/tun` 的独立网络命名空间内运行。可使用单 vCPU 虚拟机复现测试的调度条件。测试 io_uring 时需使用允许注册缓冲区的内核，并提供足够的锁定内存额度。

```sh
rustup target add x86_64-unknown-linux-musl
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld cargo build \
  --locked --release --target x86_64-unknown-linux-musl \
  --manifest-path assets/benchmarks/compare/Cargo.toml --target-dir target/tun-compare

sudo unshare --net -- sh -c '
  set -eu
  ip link set lo up
  ulimit -l unlimited
  exec "$1" --with-uring
' sh "$PWD/target/tun-compare/x86_64-unknown-linux-musl/release/fastun-tun-comparison" > comparison.csv
```

For the three direct-I/O runs, omit `--with-uring` and the locked-memory setting. The throughput column in the CSV measures completed socket round trips per second, one TUN read and one TUN write per round trip.

只测三个直接收发配置时，可省去 `--with-uring` 及锁定内存设置。CSV 中的速率以套接字每秒完成的往返次数计，每次往返对应一次 TUN 读取及一次写入。
