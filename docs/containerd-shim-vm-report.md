# pVisor containerd shim（VM 模式）测试报告

| 项目 | 内容 |
| --- | --- |
| 被测组件 | `containerd-shim-pvisor-v2`（x86_64-musl 静态构建，`--features vm`） |
| 测试环境 | Ubuntu 24.04 / containerd v2.2.5 / Kubernetes v1.36.2（kubeadm + Cilium CNI）/ AMD KVM 物理机 |
| 测试条件 | kubelet 全程运行、真实 CRI/CNI 调度、真实 kubelet 生成 OCI spec；辅助验证环境：本地 KVM 容器化 containerd |
| 测试方式 | 功能:RuntimeClass `pvisor` + kubectl/crictl/ctr 端到端 + 单元测试 + 静态检查;压力:单节点分批加压密度摸底 |

## 一、功能测试

### 结论

| 维度 | 结果 |
| --- | --- |
| 功能回归 | **42 项通过 / 0 项失败**（详见下文明细） |
| 工程门禁 | clippy + rustfmt 零告警；单元测试 **52/52 通过** |
| 生产判定 | **VM 模式达到生产替换标准**；无已知功能缺陷 |

### 1. 任务生命周期（7 项）

| # | 测试项 | 验证方法 | 结果 |
| --- | --- | --- | --- |
| 1.1 | Pod 调度与就绪 | RuntimeClass + VM 注解 Pod → `Running/Ready` | ✅ |
| 1.2 | CNI 集成 | Pod IP 由 Cilium 正常分配 | ✅ |
| 1.3 | exec 退出码传播 | `kubectl exec -- sh -c "exit 7"` → 客户端收到 rc=7 | ✅ |
| 1.4 | workload 异常退出上报 | 容器 `exit 3` → Pod status `exitCode: 3` | ✅ |
| 1.5 | 优雅终止 | Pod 删除 → SIGTERM → 上报 exit 143 | ✅ |
| 1.6 | 故障自动恢复 | CrashLoop 后 kubelet 自动重启、恢复 Running | ✅ |
| 1.7 | 宿主内核路径任务 | ctr create/start/exit + cgroup 隔离 | ✅ |

### 2. 执行与 IO 流（8 项）

| # | 测试项 | 验证方法 | 结果 |
| --- | --- | --- | --- |
| 2.1 | guest 内核隔离 | workload `uname` = 6.12.91（宿主 6.8.0） | ✅ |
| 2.2 | 日志-stdout | `kubectl logs` 完整输出 | ✅ |
| 2.3 | 日志-stderr | `echo x 1>&2` 出现在 `kubectl logs` | ✅ |
| 2.4 | exec 基础语义 | 裸命令 / `sh -c` / 参数传递 | ✅ |
| 2.5 | exec stdin 管道 | `kubectl exec -i -- cat` 往返 | ✅ |
| 2.6 | exec 大流量 | 1MiB 输出完整无截断 | ✅ |
| 2.7 | exec 并发与长连接 | 3 路并行互不干扰；空闲 30s 后仍可用 | ✅ |
| 2.8 | tty 异常路径 | tty exec 明确报错、不挂死 | ✅ |

### 3. VM 参数与注解（7 项）

| # | 测试项 | 验证方法 | 结果 |
| --- | --- | --- | --- |
| 3.1 | `vm.cpus` | 注解 =1 → guest `/proc/cpuinfo` 1 核 | ✅ |
| 3.2 | `vm.memory-mib` | 注解 =256 → guest MemTotal 265MiB（内核账目内） | ✅ |
| 3.3 | guest hostname | `uname -n` 正常 | ✅ |
| 3.4 | `vm.log` 诊断 | bundle 内生成 VMM 诊断日志（99KB），不混入 workload 输出 | ✅ |
| 3.5 | `vm.agent=off` 运行 | workload 正常执行、输出正常 | ✅ |
| 3.6 | `vm.agent=off` exec | 明确拒绝、不挂死 | ✅ |
| 3.7 | 可写 rootfs | exec 内文件写读（virtio-fs 双向） | ✅ |

### 4. 网络能力（7 项）

| # | 测试项 | 验证方法 | 结果 |
| --- | --- | --- | --- |
| 4.1 | 默认关闭 | 无注解 → guest 无 eth0（仅 lo） | ✅ |
| 4.2 | public 模式 | 内网源 TCP 连通 | ✅ |
| 4.3 | allowlist 放行 | 白名单内网源（含私网解析 + allow-private）连通 | ✅ |
| 4.4 | allowlist 拒绝 | 白名单外目标 RST；重定向到未授权域拒绝 | ✅ |
| 4.5 | 合成 DNS | guest resolv.conf → 192.0.2.1，域名解析正常 | ✅ |
| 4.6 | 非法注解 | 未知模式/格式错误 fail-closed 拒绝（不静默降级） | ✅ |
| 4.7 | 流量审计 | 任务删除输出 per-target allowed/denied/failed 计数 | ✅ |

### 5. 隔离与稳定性（4 项）

| # | 测试项 | 验证方法 | 结果 |
| --- | --- | --- | --- |
| 5.1 | 同 Pod 多 VM 容器 | 双容器独立 Ready | ✅ |
| 5.2 | 容器间文件隔离 | 同 Pod 两 VM 容器文件作用域互不可见 | ✅ |
| 5.3 | 稳定性窗口 | 60s 观测：0 重启、无 sandbox 重建 | ✅ |
| 5.4 | 事件发布 | containerd task 事件正常发出 | ✅ |

### 6. 资源治理与节点健康（5 项）

| # | 测试项 | 验证方法 | 结果 |
| --- | --- | --- | --- |
| 6.1 | 无 shim 进程残留 | 全部删除后 pgrep = 0 | ✅ |
| 6.2 | 无 agent socket 残留 | `/run/pvisor-agent-*.sock` = 0 | ✅ |
| 6.3 | 无 VM runner 残留 | 任务删除后进程清零 | ✅ |
| 6.4 | 业务零影响 | 全程业务容器 20/20、containerd/kubelet active | ✅ |
| 6.5 | 镜像/临时文件回收 | 测试镜像与集群对象（Pod/RuntimeClass）清理干净 | ✅ |

### 7. 工程门禁（4 项）

| # | 测试项 | 结果 |
| --- | --- | --- |
| 7.1 | cargo clippy（-D warnings，musl 目标） | ✅ 零告警 |
| 7.2 | rustfmt | ✅ |
| 7.3 | 单元测试 | ✅ 52/52（含注解解析、task_stdio 契约、路径约束） |
| 7.4 | 交叉构建（cargo-zigbuild + 内嵌内核） | ✅ 产物 23.4MB 静态二进制 |

## 二、压力测试

### 结论

| 维度 | 结果 |
| --- | --- |
| 密度极限 | **空载 3200 VM/节点;真实负载(每沙盒 128MB 工作集触页)1615 VM/节点**——均为内存安全线下限,非故障上限 |
| 单沙盒开销 | 空载全栈 ~111MB;真实负载 ~240MB;可按公式 **84MB + 1.06 × guest 触页量** 精确推算 |
| 稳定性与安全性 | 两轮全程零失败、零残留;开销随规模线性且零漂移;业务容器 0 重启、0 NotReady |

### 1. 测试环境与方法

worker 节点 255 vCPU / 503GiB DRAM,与 16 个业务容器(istio/ollama/postgres/tetragon 等)共存;沙盒规格 1 vCPU / 256MiB guest,经 RuntimeClass + Pod 注解接入,分批加压(100 个/批、批间全收敛),节点可用内存低于安全线(80G)自动停机。
两轮 Pod 镜像:第一轮用 `busybox:1.36-amd64`(空载 sleep);第二轮用 `python:3.12-slim`(guest 内跑 python 负载)。

### 2. 两轮结果

| 指标 | 第一轮空载 | 第二轮真实负载 |
| --- | --- | --- |
| 负载形态 | busybox `sleep infinity` | guest 内 python3 分配 128MB 工作集逐页触页，每 20-30s 一次计算突发 |
| 密度极限 | 3200 VM 全部 Running | 1615 VM 全部 Running |
| 停机原因 | 内存安全线（非故障） | 内存安全线（非故障） |
| 单沙盒宿主开销 | 全栈约 111MB（runner 84MB） | 全栈约 240MB（runner 220MB） |
| 开销稳定性 | 10→3200 恒定，零漂移 | 115→1615 恒定，零漂移 |
| 稳态 CPU | idle 85-89% | us 13%、idle 85% |
| 功能抽检 | exec 5/5 正常 | exec 3/3 正常，工作集稳定驻留 |
| 业务影响 | 0 重启、0 NotReady | 0 重启、0 NotReady |
| 归一化密度 | 约 6360 沙盒/TB DRAM | 约 3210 沙盒/TB DRAM |

### 3. 单沙盒成本模型(容量规划公式)

三组标定(96/128/256MB 触页)得出线性模型:

**宿主开销 ≈ 84MB 固定底 + 1.06 × guest 实际触页量**

guest 未触碰的页在宿主上不占内存(KVM 按需分页),已触碰页 1:1 落入宿主、仅 6% 额外开销,全程无放大无泄漏。任意负载画像的密度可直接推算,例如 agent 实际用 200MB → 约 300MB/沙盒 → 503G 节点约 1280 个。

### 4. 外部方案公开数据的对照

下表只陈述各系统**自报**的数值：pVisor 一行为本报告实测，DSec 一行为其公开报告中的生产运行点。

| 方案 | 自报运行点 | 出处 |
| --- | --- | --- |
| pVisor（本报告实测） | 空载 3,200 VM/节点；128 MB 触页负载 1,615 VM/节点（255 vCPU / 503 GiB 节点，guest 1 vCPU / 256 MiB） | 本报告 §二 |
| DSec 容器后端 | 生产节点稳定运行至少 3,200 个容器 | [DSec §1、§4.3](https://arxiv.org/html/2609.22978v1#S4.SS3)（arXiv 2609.22978v1，2026-09-19） |
| DSec microVM 后端 | 生产节点稳定运行至少 800 个 microVM | 同上 |

DSec 明确这些数字是“demonstrated operating points rather than hard limits”，其报告未给出各后端生产节点的逐项规格或按 DRAM 归一化的密度；报告另自报一个规模单元约 160 个 CPU 节点、约 250 TB DRAM、峰值并发约 38 万（[§2.4](https://arxiv.org/html/2609.22978v1#S2.SS4)）。AgentENV 与 E2B 的公开仓库与文档（[AgentENV](https://github.com/kvcache-ai/AgentENV)、[E2B](https://github.com/e2b-dev/infra)）未给出每节点密度，因此本文不列。

## 三、集成测试

同一 OpenSandbox server 切换 BatchSandbox 模板做 vm/container/native 三档对照，SDK 全参数回归（生命周期、env/metadata、命令前后台与会话、文件全家桶、network_policy、ttl/renew、hostPath volume、resource、pause、metrics、snapshot）+ 定向 e2e 探针。

### 结论

| 档位 | 回归结果 | 说明 |
| --- | --- | --- |
| native runc（对照） | 16 通过 / 2 失败 | 失败项：lifecycle hooks 不执行、pause/resume 坏 |
| pVisor container | 16 通过 / 2 失败 | 与 native 完全对齐 |
| pVisor VM | 16 通过 / 2 失败 | 同上 |

三档失败项完全一致，均为**上游问题而非 pVisor 差距**：lifecycle hooks（preStart/periodic）server/execd 未执行；pause/resume 三档全坏（native 的 pause 甚至直接把沙箱终到 Succeed，controller 的 pause 实现在本部署不可用）。

### 1. 私有镜像拉取

`SandboxImageSpec(image=..., auth=SandboxImageAuth(username=..., password=...))` 端到端验证通过：私有仓库的 SWE-bench 镜像（551MB，未带凭据时返回 401）在 VM 档创建成功、exec 正常（guest 6.12.91 / 镜像 Ubuntu 20.04）。两个部署要点：带 auth 时 server 临时 pull secret 会替换模板 `imagePullSecrets`（基础镜像 execd/egress 需节点预缓存或节点级凭据）；冷拉大镜像可能超 SDK 默认 `request_timeout=180`（server 同步等就绪，内部 300s）。

### 2. 性能中位数

| 指标 | native runc | pVisor container | pVisor VM |
| --- | --- | --- | --- |
| 沙箱创建→就绪 | 2.0s | 2.1–3.0s | 2.0–3.0s |
| 单次命令往返 | 1.03s | 1.03s | 1.09s（vsock agent +0.06s） |
| 销毁 | ~0s | ~0s | ~0s |

**结论：pVisor 两档与原生几乎持平**——VM 档沙箱创建（含 microVM 冷启动）仍 ~2-3s，命令往返仅 +0.06s；用可忽略的性能代价换取独立 guest 内核与非旁路出站策略。

### 3. 启动耗时拆解

| 口径 | 耗时 | 构成 |
| --- | --- | --- |
| 最小 VM 本体（runner 起 → 内嵌内核 boot → console/stdio 就绪；无注入/无网络） | **~80-150ms** | 内嵌内核无固件加载、小内存 guest |
| Pod 全程（API → container Running） | 1.2-1.5s | 控制面+调度 ~0.4s、PodSandbox+CNI ~0.5s、容器链路 ~0.3s；VM 仅 ~0.1s |
| SDK 全链路（create → ready） | 2-3s | 上述之外再加注入 staging、egress 门等待、server 1s 轮询发现与健康检查粒度 |

结论：秒级耗时几乎全部为 k8s 控制面与 server 侧固定成本，VM 化本身开销为百毫秒级。

## 四、环境受限项

| 项 | 说明 |
| --- | --- |
| 公网出站 | 测试节点无公网出口，公网目标 allowlist 连通性无法在该节点验证（策略路径与内网源等价，已覆盖） |

## 五、语义说明

| 项 | 行为 |
| --- | --- |
| 停止语义 | VM 停止 = 销毁 VM；退出码正确合成上报（143），guest 内信号处理/preStop 类逻辑不执行 |
| vm.log 生命周期 | 位于 `/run/containerd/io.containerd.runtime.v2.task/<ns>/<id>/`（tmpfs），随任务删除回收 |

## 六、设计边界

| 边界 | 影响面 |
| --- | --- |
| 无 Pod 网络入站/Service 语义 | 不适用网络服务型负载（沙箱/计算/评测场景不受影响） |
| tty exec 不支持 | 明确报错；非交互 exec 完整可用 |
| 宿主内核路径在 AppArmor 节点 fail-closed | 仅影响该路径的 CRI 容器；VM 模式不受影响 |
| hostNetwork Pod | 触发 containerd ≤2.2.5 上游 panic（已由上游 b32cecd3 修复），pvisor Pod 勿用 hostNetwork |

## 七、上线建议

1. **适用范围**：沙箱执行、RL rollout、SWE-bench 评测、CI 任务等"计算 + 受控出站"型负载
2. **接入方式**：RuntimeClass `pvisor` 定向调度；出站策略经 Pod 注解声明（`io.pvisor.vm.network` 系列）
3. **可观测**：任务删除时的 `vm network snapshot` 流量计数可对接采集
4. **容量规划**:按"84MB + 1.06 × 沙盒实际内存"估算单沙盒宿主开销
5. **灰度路径**：先单容器沙箱负载小流量验证，再扩大至批量 rollout 任务

## 八、内嵌 docker（DinD）存储驱动 A/B（2026-11-04）

同 shim / 同 guest 内核（6.12.109，netfilter+BPF）/ 同 Pod 模板，唯一变量 `--storage-driver`，各取全新 Pod 一轮：

| 指标 | overlay2 | vfs | 结论 |
| --- | --- | --- | --- |
| Pod → dockerd ready | 19.99s | 19.95s | 无差异，驱动不参与启动路径 |
| build 6 层×30MB + whiteout | 4.28s | 20.16s | overlay2 快 4.7× |
| docker run 大镜像（180MB，--rm） | 1.24s | 5.30s | overlay2 快 4.3× |
| docker run busybox（--rm） | 1.24s | 4.33s | overlay2 快 3.5× |
| /var/lib/docker 磁盘 | 185.7MB | 970.3MB | overlay2 省 5.2× |

结论：overlay2 支持（RENAME_WHITEOUT + overlay xattr 翻译）落地后，镜像构建与容器启停在热缓存实测下 **3.5~4.7×**、磁盘占用 **5×+**；差距随镜像层数与体积放大（vfs 逐层累积拷贝近似平方级写放大）。dockerd 默认参数（bridge/iptables/MASQ/DNAT/内嵌 DNS）在自建内核上全功能可用，无需 `--iptables=false` 等限制。

## 九、DinD 三拓扑压测（2026-11-04/05）

三拓扑：① VM 档 Pod → DinD → `docker run`（VM 内 runc）；② 原生 Pod → DinD → `docker run`（宿主 runc，privileged）；③ 每容器一个 pVisor VM（`pvisor run`，guest 内核 6.12.109）。同节点、同 busybox/dind 镜像、`kubectl exec` 计时口径一致；①②另测有参数对齐组（`--network=host`+`seccomp=unconfined`），下表取默认参数组，对齐组结论一致（VM 边界税 ≈3.0×，见下）。

**①②基准条件**：①= RuntimeClass pvisor（VM 档）零特权；②= 普通 RuntimeClass + `privileged: true`（DinD 常规最低要求）；①②镜像集经 docker load 预置，排除网络方差。

| 指标 | ① pVisor VM DinD | ② 原生 DinD | ③ pvisor run（每容器一 VM）* |
| --- | --- | --- | --- |
| 容器单元 run（中位/p90） | 1380/1457ms | 476/514ms | **402/420ms** |
| 全周期（create+start+wait+rm / run-d+stop+rm，中位） | 1504ms | 534ms | **400ms** |
| 并发 4 worker × 20 run（墙钟） | 9.4s | 3.6s | **2.54s** |
| Pod → dockerd ready（①②） | 19.9s | 19.6s | — |
| build 6 层×30MB + whiteout（①②） | 4.72s | 1.95s | — |
| 销毁（kubectl delete --wait，①②） | 1.33s | 2.00s | — |
| 空载内存（①②，dockerd idle） | ~815MB | 79MB | — |

结论：①的隔离税 = 稳态操作慢 2.4~2.9× + 每实例约 750MB 内存（元数据逐次跨 VM FUSE 往返为主因，见 filesystem 基准），供给持平、销毁更快；换来零特权部署、VM 内核硬隔离、OverlayNet/OverlayCore 全链路管控与可快照。**③是隔离最强的形态（每容器独占 VM 内核），供给成本仅比原生 runc 容器慢 ~25%（402 vs 476ms 默认组；对齐组 322ms），比"VM 内再跑一层 docker"快 2.5×**——pVisor 的 per-task VM 供给路径本身很快，慢的是 VM 内嵌套 docker/runc 那一层。

*③的外层载体为 native privileged Pod（非 pVisor container 档），原因见下方缺口 2；被测单元（pvisor run 进程内起 VMM）不经过外层 runtime，计时不受外层壳影响，每次 run 含经代理的 manifest 解析。pvisor CLI 在容器内使用时 store/home 必须与宿主同名路径挂载（镜像投影元数据记录宿主绝对路径，防符号链接劫持的逐段 readlink 校验会因路径缺失 ENOENT）。

### 压测发现的产品缺口（阻塞"container 档 Pod 内起 pVisor VM"）

1. **container 档 + hostNetwork 组合会打崩 containerd**：shim 对该组合的 RunPodSandbox 返回空 sandbox id，containerd v2.2.5 对空 id nil-deref SIGSEGV（节点级故障，journal 有完整日志链）。两侧都应修：shim 不应返回空 id；containerd 不应对空 id 不设防。
2. **container 档沙盒内无法访问 /dev/kvm**：沙盒 device 策略（BPF）只放行 kubelet 默认设备集，Kvm::new() EPERM；k8s 无"仅追加设备规则"的表达（`devices:` 字段触发 shim 对 `linux.devices` 的 fail-closed 拒绝）。需 shim 支持设备白名单注解或放行 privileged devices。
3. （docker 路径）docker 无法为容器选 VM 档：moby 不把 docker label 映射为 OCI annotation，`--runtime` 名字是唯一通道，shim 侧缺一个"runtime 名→默认档"入口（如 `io.containerd.pvisor-vm.v2` 别名二进制）。

## 十、DinD 全功能验证记录（2026-11-04）

| 检查项 | 结果 |
| --- | --- |
| DOCKERD_READY | ✅ 默认参数启动 |
| Storage Driver | ✅ overlay2 |
| Kernel / Cgroup | 6.12.109 / v2（宿主 6.8.0-49，内层容器同 guest 内核） |
| MASQUERADE | ✅ POSTROUTING 规则就位 |
| PULL | ✅ 从私有 registry 拉取成功 |
| RUN / build | ✅ 内层容器执行成功 |
| 容器出网 | ✅ 容器→docker0→NAT→guest→overlaynet 全链路 |
| 端口发布 | ✅ -p 8080:80 DNAT 可访问 |
| DNS | ✅ 内嵌 127.0.0.11 解析正常 |
