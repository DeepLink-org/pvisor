# 同宿主双 VM：共享 ring 与 Firecracker 网络

## Motivation {#motivation}

同一宿主上的两台 KVM guest 运行相同 IPv4 应用时，pVisor 共享 ring 相比 Firecracker 的标准虚拟网卡路径，256 B RPC RTT P50 低约 **74%**，持续有效吞吐高约 **65%**。这不是通用 VM 网络排名。

## 实验设计 {#method}

在同一台 AMD Ryzen 7 9700X（宿主 Linux `7.3.3-300.fc45.x86_64`）上，每端配置 1 vCPU、256 MiB guest RAM；服务端和客户端的 VMM 进程及线程分别固定在物理核 4 和 5，观察者在核 6。256 MiB 是 guest RAM 配置，不是宿主进程内存硬上限。

- **pVisor：** PR #253 的 `0a42c4e5`，debug VMM、优化构建的 Rust native guest。用同宿主共享 ring 结对，KVM 自动 doorbell 通知对端；测量连接不经过 virtio-net。
- **Firecracker：** `1.13.1`，Fedora 45 原版 `7.2.11-300.fc45.x86_64` guest kernel，使用加载了 virtio 驱动的临时 initramfs。两个 virtio-net 接口各接一条 MTU 1500 的 TAP，接入每次新建的 Linux bridge；bridge 和 TAP 都在临时 user/network namespace 中，不改宿主网络。保留默认卸载设置并记录实际状态。

两臂执行同一个静态 `AF_INET` 二进制，使用相同 IPv4 地址，启用 `TCP_NODELAY`。长连接先预热 100 次，然后计时 5,000 次 256 B echo；持续流在同一连接上发送 32 MiB，再反向发送 32 MiB。启动和建连不计入应用计时。每种负载 3 对预热，30 对按固定随机种子交替的正式样本；每臂每轮启动一对新 VM。RPC 分位数先逐轮计算再取中位数，差值按轮配对做 bootstrap 95% CI。吞吐是应用校验通过的字节数除以 guest 计时；CPU 是工作窗口内两个 VMM 的 `/proc/*/task/*/schedstat` 运行时间合计，含 guest 应用和校验，不等于整机 CPU，也不计归属到其他宿主线程的 bridge 处理。

## 实验数据和分析 {#results}

30 对正式样本均通过，零失败、零剔除。每轮均确认 Firecracker 两端 MTU 为 1500，guest 和 TAP 的 TSO、GSO、GRO 均开启；执行期间未改变卸载设置。

| 指标 | Firecracker / TAP bridge | pVisor 共享 ring | 配对差（95% CI，ring − Firecracker） |
| --- | ---: | ---: | ---: |
| 256 B RPC RTT P50 | 110.25 µs | 29.11 µs | −82.50 µs [−87.34, −80.68] |
| 256 B RPC RTT P95 | 134.66 µs | 74.30 µs | −59.82 µs [−67.50, −53.57] |
| 256 B RPC RTT P99 | 160.50 µs | 91.29 µs | −76.68 µs [−95.09, −67.59] |
| 双 VMM CPU / RPC | 183.95 µs | 43.86 µs | −140.81 µs [−143.33, −139.06] |
| 双向各 32 MiB 持续有效吞吐 | 7.57 Gbit/s | 12.41 Gbit/s | +4.75 Gbit/s [+4.63, +5.05] |
| 传完 64 MiB 的双 VMM CPU | 121.84 ms | 74.81 ms | −45.01 ms [−50.97, −41.45] |

Firecracker 保留通用 TCP/IP 和设备卸载；ring 依靠同宿主共享页和直接的 KVM 唤醒。数据支持比较这两条完整路径，不能只归因于其中一个组件。结果不推及 Docker、跨宿主或多连接，不包括建连成本，也不代表功能或隔离等价。

原始 RTT、逐轮 CPU/吞吐、Firecracker VM 配置与控制台日志、TAP 和卸载状态、随机种子及制品哈希保存在本地 `target/firecracker-ring-ab/samples/`。制品和执行脚本位于其父目录。工程登记为 `B-FOUR-PEER-ENG` 的独立双 VM 子实验，不与四节点或历史 Docker 批次合并。

复测应冻结同一 worker 与两端制品。Firecracker 用原版 Fedora ELF 内核和对应模块生成 initramfs，在 `unshare -Urn` 中为每台 VM 创建一条 TAP，并将两条 TAP 接入无地址的 bridge；guest 在临时根中配置 `10.231.70.11/24` 和 `10.231.70.12/24`。pVisor 按[共享 ring 配置](https://github.com/DeepLink-org/pvisor/blob/0a42c4e5bc10434efe3e67118e1a868c1d395203/crates/pvisor-vm/README.md#shared-ring-data-path)开两台 VM，每轮使用新 memfd。两个 runner 都等应用建连后再开始 CPU 计量，结束前校验 payload；ring 另校验游标，并确认传输期间没有 virtio-net 输出。
