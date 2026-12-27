# Benchmark data / 基准数据

Fastun 0.2.0 has a separate end-to-end comparison with `tun` and `tun-rs`. [Linux TUN round trips](https://github.com/blueokanna/fastun/tree/v0.2.0/assets/benchmarks/compare)

Fastun 0.2.0 与 `tun`、`tun-rs` 的端到端对照测试见链接。 [Linux TUN 往返测试](https://github.com/blueokanna/fastun/tree/v0.2.0/assets/benchmarks/compare)

Both figures show historical Fastun baseline and optimized builds. Each reported value is a median from 24 samples per case and build. The percent change is `(optimized − baseline) / baseline × 100`, with negative values indicating less elapsed time.

两图比较 Fastun 的历史基线与优化版。每个用例对每种构建采集 24 个样本，图中展示中位数。变化率按 `(优化版 − 基线) / 基线 × 100` 计算，负值表示耗时下降。

## Linux TUN

The baseline was `48d7957`. The optimized build used that checkout with the historical packet-planning and Unix I/O changes applied before the single-crate merge. Both builds used Rust 1.100.1, `x86_64-unknown-linux-musl`, Thin LTO, one codegen unit and the Fastun `alloc` feature. The harness used `std` for sockets and timing. Both binaries ran alternately in the same one-vCPU QEMU guest on an Intel Core i7-11850H host with a Linux 6.18.68 guest kernel and TUN offloads disabled. Each of the two series contains four rounds of three post-warmup samples per case and build.

| CSV case prefix | Work timed |
| --- | --- |
| `plan` | User-space batch validation and write-slice traversal, about two million packets per sample |
| `kernel` | TUN writes, kernel processing and UDP socket reads with payload checks |
| `receive` | UDP socket sends and TUN reads with length and payload checks |
| `vectored` | Single-packet TUN sends from two slices and UDP socket reads with length checks |

Case names end with the IP packet size in bytes and the number of packets per batch. The device cases processed about 120,000 packets per sample. The CSV also includes 64-byte TUN results and vectored writes.

基线为 `48d7957`，优化版基于该提交应用当时报文规划和 Unix I/O 的改动。两版在同一个单 vCPU 虚拟机内交替测试，并关闭 TUN 卸载。CSV 覆盖 64 和 1,500 字节 IP 报文，包含用户态发送规划、内核收发和单报文散布写入。

[Raw samples](linux-tun.csv) · [Harness source](linux-tun.rs)

### Batch I/O follow-up / 批量收发复测

The follow-up compares `571bcf1` with the batch I/O revision. Both builds ran the same harness with `alloc`, Rust 1.100.1, `x86_64-unknown-linux-musl`, Thin LTO and one codegen unit. The 16 rounds balanced the order of both builds in a single one-vCPU QEMU guest using WHPX, on an Intel Core i7-11850H host. The guest ran Linux 6.18.68 with TUN offloads disabled and `net.core.rmem_default` set to 2 MiB. Each build has 24 post-warmup samples per case.

复测将 `571bcf1` 与本次修改后的版本对照，两版共用同一份基准源码。使用相同的 `alloc` 配置、构建参数和单 vCPU 虚拟机，关闭 TUN 卸载，且将来宾系统的默认套接字接收缓冲区设为 2 MiB。每个用例对每种构建采集 24 个预热后的样本。

| 1,500-byte packets / 1,500 字节报文 | Before, ns/packet | After, ns/packet | Change |
| --- | ---: | ---: | ---: |
| TUN write → UDP receive, 32 packets | 2,432.756 | 2,394.025 | −1.59% |
| UDP send → TUN read, 32 packets | 2,689.292 | 2,597.840 | −3.40% |
| UDP send → TUN read, 128 packets | 2,506.965 | 2,570.336 | +2.53% |

For the 128-packet receive case, the two halves of this run yielded +4.13% and −3.26%. For single 64-byte packets, send and receive elapsed times rose by 8.02% and 9.01% respectively. The complete CSV also records the vectored and userspace planning workloads.

128 包接收在本轮复测的前半和后半分别变化 +4.13% 和 −3.26%。64 字节单包的发送和接收耗时分别上升 8.02% 和 9.01%。CSV 同时记录了散布写入及用户态规划的结果。 [Raw samples / 原始样本](linux-tun-batch.csv)

## Windows checksum / Windows 校验和

Both builds used the merged Fastun crate with default features disabled and differed in the pseudo-header implementation. The harness ran on Windows x86-64 with an Intel Core i7-11850H, Rust 1.100.1, release mode, Thin LTO and one codegen unit. Both builds ran alternately on the same logical CPU. Each sample warmed up with one million calculations and timed the next twelve million. For each workload, both builds produced the same accumulated checksum. The UDP workloads compute the pseudo-header and a 64-byte buffer checksum.

两版均关闭 Fastun 默认特性，仅伪首部实现存在差异。测试固定在同一逻辑 CPU 上，每个样本预热 100 万次并计时 1,200 万次。各用例的累计校验和值在两版间一致。

[Raw samples](windows-checksum.csv) · [Harness source](windows-checksum.rs)

## Reproduce the workloads / 复测用例

For a fresh comparison, build the same harness against each version under test. Place the harness in `examples/` in each checkout. For Linux, enable `alloc` without default features and run `linux-tun all 3` in an isolated network namespace with TUN access. For Windows, disable default features and send a newline to `windows-checksum` to start timing. Use the same target, release profile and host for both builds, then alternate runs and summarize each series separately or pool the samples as above. The historical measurements are labeled by the original builds because a fresh comparison can produce a different distribution.

复测时，将对应基准源码放到两个版本的 `examples/` 中，用相同的目标、release 配置和主机交替运行。Linux 启用 `alloc`、关闭默认特性，在具备 TUN 权限的独立网络命名空间运行 `linux-tun all 3`。Windows 关闭默认特性，向 `windows-checksum` 的标准输入发送换行后开始计时。
