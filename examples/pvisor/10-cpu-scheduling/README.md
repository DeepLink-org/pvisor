# CPU 二层调度原型（Linux/KVM）

## `sched_ext`：实例独立加入，内核按 VM 公平派发

`pvisor_fair` 是面向受控测试节点的 `sched_ext` 策略。每个 pVisor 实例独立把自己的
vCPU 线程加入 `SCHED_EXT`，不需要向其他实例申请时片；同一个内核 BPF 策略为所有已
加入的实例计账。它用 VMM 的线程组 ID 和进程启动时间标识 VM，不用 cgroup 权重做派发。
镜像 VM 可通过 `pvisor run --sched-ext IMAGE COMMAND` 在 vCPU 启动时加入；原生
Session 用 `pvisor spawn --executor vm --feature pvisor-fair -- COMMAND`。两者都默认
关闭，显式请求但策略不可用时启动失败。下文 A/B 实验仍在窗口间临时切换以复用同一批 VM。
可信 owner 可独立启用[工具派发队列](../../../crates/pvisor-daemon/README.md#optional-tool-dispatch-limit)。

每个 VMM 一个 FIFO 派发队列。CPU 要找工作时，优先选累计 CPU 时间最少的有活 VM；
同时给已在运行的 vCPU 暂计一个时间片，减少多 CPU 同时选择同一 VM 的偏差。实际扣除
的是线程消耗的 CPU 时间，不是派发次数。空闲组不能无限攒额度。共享相同 CPU 亲和性、
持续竞争的等权 VM 应趋近相同总份额，先用完需求的 VM 不阻止其它 VM 继续执行。
这不是任意亲和性或宿主混合负载下的硬公平保证。

### 安装到 systemd 测试节点

安装的是 `pvisor_fair` 策略，不是内核功能本身。需要 Linux 系统级 systemd、
支持 `sched_ext` 和 BTF 的内核，以及包含内置策略的 pVisor CLI。加载器支持
x86-64 和小端 AArch64 的 glibc 系统，运行时需要 `libbpf.so.1`。
安装不依赖源码、构建目录或编译器，可在任意目录执行。安装只做 `daemon-reload`，不会启动服务、
替换正在运行的策略或给 pVisor CLI 提权。

```bash
sudo pvisor sched-ext install
sudo systemctl start pvisor-fair.service
pvisor sched-ext status                 # 期望 kernel policy: pvisor_fair
```

这是实验策略；确认节点适用后，可显式执行 `sudo systemctl enable pvisor-fair.service`
设为开机启动。已有其他调度器时，启动检查会失败，不会将其卸载。
检查失败原因：`journalctl -u pvisor-fair.service`。

```bash
sudo systemctl disable --now pvisor-fair.service
sudo pvisor sched-ext uninstall
```

文件位于 `/usr/local/libexec/pvisor-sched-ext`，systemd unit 通过
`/usr/local` 下的链接引用它；管理命令内置于 `pvisor`，不依赖独立脚本或源码目录。
如曾用旧的独立安装器安装，先用旧工具停用、卸载，再切换到内置子命令。相同文件可以重复安装；
变更版本需先停用、卸载再安装。升级内核后要重新验证 BPF 兼容性。
不接受外部加载器或策略对象。`install --destdir DIR` 和
`uninstall --destdir DIR` 只操作离线目录，不调用 systemd、不需要 root。

### 源码开发与前台验证（安装不需要此步骤）

需要提供 sched_ext 和内核 BTF 的 Linux、支持 BPF 的 Clang、bpftool、libbpf 开发包。
默认从正在运行的内核生成 `vmlinux.h`；也可用 `VMLINUX_H=/path/to/vmlinux.h`
指定目标内核的头文件。本原型以 Linux 7.3.3 为验证目标，不承诺跨内核版本兼容。

```bash
cd examples/pvisor/10-cpu-scheduling
make
.build/fair-test normal
# 在专用测试节点的另一个终端以前台方式启动，Ctrl-C 会卸载：
sudo .build/pvisor-fair .build/fair.bpf.o
```

确认加载器宣布已挂载后，从原有用户终端运行：

```bash
.build/fair-test scx
.build/fair-test scx 2
# 仅在没有其他 SCHED_EXT 工作负载的隔离节点上运行；此用例占满 32 个并发槽。
.build/fair-test churn
pvisor pull python:3.12-alpine
python3 run.py --scx --samples 24 > scx-workload.json
# 非对称 vCPU：同一 CPU 池内比较 1 vCPU 交互 VM 与 4 vCPU 后台 VM。
python3 run.py --scx --front-vcpus 1 --batch-vcpus 4 --batch-vms 1 \
  --samples 16 --interval 1.2 > scx-asymmetric.json
```

`fair-test` 让两个独立进程的 1 和 4 个 CPU 密集线程争一颗（或两颗）逻辑 CPU，量实际
线程 CPU 时间。在隔离 QEMU/KVM 节点的 Linux 7.3.3 上，单 CPU 等权 Linux 基线是
`20.0% : 80.0%`，同一负载经 `pvisor_fair` 是 `50.0% : 50.0%`；双 CPU 下
`pvisor_fair` 同样是 `50.0% : 50.0%`。卸载后核实了 `sched_ext` 回到 `disabled`。
这个测试验证了真实内核派发，不是 pVisor guest 的延迟或吞吐结果。

`--scx` 让下文的三台真实 pVisor VM 在普通等权和 `pvisor_fair`
之间交替，输出同样的延迟、吞吐和 CPU 时间指标。`--scx` 不做交互提权；不带此选项时
仍是原有的 `cpu.weight` 对照。

### 非对称 VM 的端到端实测

在 Ryzen 7 9700X 上启动隔离的 Linux 7.3.3 QEMU/KVM 节点，在该节点内用 pVisor
0.3.1 启动两台真实 VM：1-vCPU 的交互 VM 编译 48 个 Python 标准库文件，
4-vCPU 的后台 VM 用四个 worker 持续 gzip 压缩。两台 VM 争用同一组两个逻辑 CPU；
实验用直接创建的同级 cgroup 代替 systemd scope，基线的两组 `cpu.weight` 都为 100。
切换到 `pvisor_fair` 时只切换 vCPU 线程的调度类别，不重启 VM，也不设置交互优先。

同一批 VM 先运行 `equal → scx → scx → equal`，再反序
`scx → equal → equal → scx`。每窗口 16 次交互请求，间隔 1.2 秒，每种策略合计 64 次：

| 指标 | 等权 cgroup | `pvisor_fair` |
|---|---:|---:|
| 交互端到端 P50 | 1.20 s | 0.58 s |
| 交互端到端 P95 | 1.95 s | 0.66 s |
| 不含排队的处理 P95（仍含 CLI 开销） | 1.52 s | 0.66 s |
| 排队 P95 | 748 ms | 0.45 ms |
| 请求执行期间交互 VM 的 CPU 时间份额 | 28.6% | 48.6% |
| 后台 gzip 吞吐 | 47.2 次/s | 49.3 次/s |

两轮的交互 P95 分别从 2.33 s 降到 0.71 s、从 1.65 s 降到 0.66 s。
后台吞吐按整个窗口计算，包括交互 VM 空闲的间隔；它没有下降，不意味着请求运行
期间后台没有少分到 CPU。结果只覆盖这一种嵌套 KVM 拓扑和负载，不能外推到物理机
直跑、不同 VM 密度或所有业务。实验结束后验证了测试节点的 `sched_ext` 已卸载，
没有在外层宿主机加载策略。

### 原型边界

- 加载是节点级操作，但使用部分接管模式。未切入 `SCHED_EXT` 的线程保持原策略，并可能
  抢占实验中的 vCPU；实验应在专用 CPU 上进行。此原型不为 `SCHED_EXT` 实现 `cpu.max`，
  **不要接管需要保证 CPU 硬上限的沙箱**。
- 最多同时登记 32 个 VMM。一个 VMM 的 vCPU 共用一个槽；线程阻塞不释放槽，
  最后一个 vCPU 退出或切回普通调度后释放，后续 VM 不继承旧 VM 的计账。
  这不是生命周期累计上限。若已有 32 个 VMM 仍在登记，第 33 个加入仍会触发
  整个实验策略退出，而不是只拒绝新 VM；不要在无法控制并发登记数的节点部署。
- 只实现 VM 间等权，不实现交互突发、跨节点公平或 guest 内部的线程优先级。

## 原有 `cpu.weight` 实验

另有独立的[工具突发派发对照](#工具突发派发对照)，不修改 CPU 权重或调度类别。

Linux 内核仍然调度宿主机线程。这个实验把每台 pVisor VM 放进独立、同级的 CPU
cgroup，确认实际 `fc_vcpu` 线程属于该组并限制在相同的两个宿主逻辑 CPU 上。
外部 pVisor 任务派发器知道哪个 `pvisor exec` 是交互请求：开始前提高该 VM 的
`cpu.weight`，核验内核读回值，任务完成或失败后恢复。后台 VM 同时继续运行。
权重作用于该 VM 的整个组，包括 VMM 辅助线程；它既不是 CPU 预留，也不是实时优先级。

原型不修改 guest 内核、不拦截其他调用者发起的 `exec`、不做 vCPU 热插拔，
也不保证 guest 内部某个线程先于同一 VM 的其它线程运行。交互与后台负载因此
放在不同 VM 里。这验证的是任务感知的 VM 间调度，不是统一的跨 VM 线程调度。

## 运行

需要 Linux x86_64/KVM、pVisor CLI/固件、Python 3.10+、`taskset`、cgroup v2
且 systemd 用户管理器可以给 transient scope 配置 `CPUWeight`。建议在没有其它重负载
的开发节点运行，不需要 `sudo`。准备缓存可避免测量过程中拉取镜像：

```bash
pvisor pull python:3.12-alpine
python3 examples/pvisor/10-cpu-scheduling/run.py --samples 60 > cpu-scheduling.json
```

默认选择调用方允许的前两个逻辑 CPU；可在外层用 `taskset` 选两个不同物理核上的 CPU。
每次运行用随机名称启动 3 台 2-vCPU VM，并清理本次的容器和 transient scope。
运行中修改的权重仅用于这一批实验 scope。

## 怎么读结果

- 三台 VM 不重启，依次跑 `equal → aware → aware → equal`。前者所有权重
  都是 100；后者只在交互请求期间把交互 VM 的权重提高到 `--boost`（默认 800）。
  同样的 CPU、vCPU 数和请求排程适用于两组。
  复测可加 `--aware-first` 反转顺序，避免只看同一种实验顺序。
- 交互请求在 guest 内把相同的 48 个 Python 标准库源文件编译成 `.pyc`；
  两台后台 VM 各用两个 worker 持续 gzip 压缩同一批源文件，记录完成的压缩次数。
  这是真实编译和压缩工作，不是完整 agent 应用回放。
- `summary` 报告从计划提交到完成的 P50/P95/P99（包括排队、CLI、权重更新和恢复）、
  两台后台 VM 的合计吞吐，以及交互请求执行窗口内交互 VM 占三台 VM 的 CPU 时间比例。
  `windows` 保留逐次延迟、每 VM 的后台计数和 cgroup CPU 用量增量。短 smoke
  的 P99 接近样本最大值，不宜当尾延迟结论。派发器一次执行一个交互请求；
  上一个请求尚未完成时，后续请求等待，其排队时间由 `queue_ms` 单独记录。

## 实机对照

AMD Ryzen 7 9700X，pVisor 0.3.1，使用不同物理核上的逻辑 CPU 0、1。
运行 `taskset -c 0,1 python3 examples/pvisor/10-cpu-scheduling/run.py --samples 24 --interval 1.5`，
再加 `--aware-first` 复测。每轮、每种模式各 48 次交互请求：

| 指标 | 首轮等权 | 首轮任务感知 | 反序等权 | 反序任务感知 |
|---|---:|---:|---:|---:|
| 交互端到端 P50 | 2.56 s | 0.64 s | 1.71 s | 0.55 s |
| 交互端到端 P95 | 12.53 s | 0.90 s | 2.41 s | 0.89 s |
| 排队 P95 | 11.03 s | 1.4 ms | 0.91 s | 2.1 ms |
| 请求期间交互 VM 的 CPU 时间份额 | 16.3% | 38.9% | 15.5% | 34.0% |
| 后台 gzip 吞吐 | 56.1 次/s | 54.3 次/s | 67.2 次/s | 67.7 次/s |

首轮的两个等权窗口波动明显，且较慢窗口出现排队积压。反序复测中，扣除排队后，
交互请求的处理 P95（仍包含 CLI 和权重变更开销）从 1.83 s 降到 0.89 s。
两轮都观测到实际 CPU 份额向交互 VM 转移；不能把单轮尾延迟改善倍数当作通用预期，
也不能用这个样本断定后台吞吐没有代价。

## 工具突发派发对照

```bash
python3 examples/pvisor/10-cpu-scheduling/bursts.py --rounds 12 > bursts.json
```

四台 1-vCPU VM 常驻，全部等权，共用两个宿主逻辑 CPU，不加载 `sched_ext`。
每波包含一个交互编译和三个后台压缩任务，各自在独立 VM 中运行。每个后台任务压缩
同一批标准库文件 24 次并验证最后一次解压结果。四种策略必须完成相同的四个任务，
不允许丢弃、抢占或缩小后台工作；一波全部完成后才开始下一波。

| 策略 | 同时执行上限 | 已到达任务如何选 |
|---|---:|---|
| `open` | 4 | 按到达顺序全部派发 |
| `fifo2` | 2 | FIFO |
| `priority2` | 2 | 交互先于仍在排队的后台任务，否则 FIFO，不抢占已派发任务 |
| `borrow1` | 通常 2，最多 3 | 与 `priority2` 相同，但两个名额已满时仍可派发一个到达的交互任务。后台任务必须等执行数降到 2 以下 |

每轮测试两种到达方式：四个任务同时到达，或交互比三个后台任务晚 150 ms。
同一轮每种策略使用相同的到达序列；跨轮轮换同刻提交顺序、策略顺序和场景顺序。
JSON 保留从**计划到达**算起的逐任务排队及完成延迟，以及从波开始到**全部任务完成**
的时间。按有限突发报告中位数，不把 12 个样本的最大值当作可靠 P99，
也不将这一组闭环波次外推为饱和吞吐或长期无饥饿保证。

Ryzen 7 9700X，Linux 7.3.3，pVisor 0.3.1，宿主逻辑 CPU 0、1。一次四策略对照共
96 波、384 个完成的工具调用。以下为中位数，自计划到达起计时，单位为毫秒：

| 派发策略 | 同到：交互延迟 | 同到：全部完成 | 晚到：交互延迟 | 晚到：全部完成 |
|---|---:|---:|---:|---:|
| `open` | 884 | 1196 | 880 | 1200 |
| `fifo2` | 687 | 1286 | 868 | 1284 |
| `priority2` | 367 | 1291 | 855 | 1299 |
| `borrow1` | 366 | 1291 | 654 | 1442 |

同时到达时，`priority2` 与 `fifo2` 的并发上限相同，交互 P50 降了 47%，整波完成时间
基本不变。交互晚到时，已有后台任务不能被换出；`priority2` 的交互排队中位数是 493 ms。
`borrow1` 将它压到 0.2 ms，12 个配对轮次中交互均更快，但整波 P50 比 `priority2`
慢了 11%，最久一次后台排队也从 673 ms 增至 855 ms。临时多放行一个请求是延迟与
后台进度之间的取舍，不应解释为节点吞吐提升。
