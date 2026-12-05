# Benchmark requirements and publication rules

早期 campaign 运行器已整体退役；`benchmark/` 统一维护当前入口、实验需求和发布规则。
当前入口与准备状态以 [registry.csv](registry.csv) 为准，未准备的模板保持未测。
产品规格由 Scrut 执行，活动测量由 Rust/Criterion 执行。站点表格直接写在 Markdown 中，
`benchmark/docs.py check` 校验保留的 JSON/CSV 与内联展示一致，不在构建时展开宏。
下文提及的旧脚本、报告和协议属于历史记录，仅可用冻结制品或 Git 历史复现。
当前复现方式见 [README.md](README.md)，支持模块见 [support/README.md](support/README.md)。
原始 `.data/` 证据不参与活动代码依赖；保留时维持原位置与原字节，清理须有明确授权。
本地制品清理后，历史来源清单不再代表可在本机完整复核原始测量。

**活动测量实现：** `registry.csv` 的 `entry` 保留原实验键，新增 `implementation`
指向 Rust/Criterion 注册模块。30 个原活动入口使用锁定的 Criterion 0.7.0；
33 个 `requires-single-condition-command` 条目仍拒绝执行。以下设计说明保留原协议、
旧 Python 文件名和固定计数，作为实验出处及历史口径，不再是可执行入口。
当前采样由 Criterion 自适应控制，统计样本不等于操作次数；必要预热、随机 pair、
正确性、隔离与原始证据要求不因采样迁移而取消。新 cohort 不与旧计时器合并。
独立臂的 Criterion 基线区间不替代下述配对区间、双峰及尾延迟发布要求；不满足时禁止
自动发布相关结论。新工具不会更新用户数字，Python 仅保留归档审计与展示用途。

**benchmark 的目的是给用户一个可以据此做决定的结论，再用实验支撑它。** 不回答用户问题的测量不写进用户文档；没有实验支撑的结论不写进任何文档。

本文件是所有 benchmark 工作的最高约束，优先于子目录 README、脚本注释和既有文档的写法。

## 给 Agent 的强制规则 {#agent-rules}

在 `benchmark/`、`docs/src/*/benchmarks/` 或 `docs/src/assets/benchmarks/` 下做任何事（新增、修改、复测、改写文档）之前：

1. **逐级阅读 README。** 先读本文件，再读从仓库根到目标文件路径上每一级目录的 `README.md`（例如 `benchmark/filesystem/README.md`）。不能只读与当前文件同级的 README，也不能因为"只是改一个数字"就跳过。
2. **先找到注册表条目。** 在[注册表](#registry)中找到对应的 benchmark ID，读完它的 motivation、想要的结论和实验设计，再读对应脚本开头的 `Benchmark:` 注释块。两者不一致时以本文件为准，并修正脚本注释。
3. **先写问题，再动手。** 开始测量或写作前，用一句话写出"这次要回答用户的哪个问题、期望得到什么形式的结论"。答不出来就停下来问用户，不要先测再找结论。
4. **新 benchmark 先登记。** 没有注册表条目的测量不得进入用户文档。新增 benchmark 时，先在注册表中加条目，再在入口脚本中加注释块，最后才写文档。
5. **区分三种角色。** 每个 benchmark 只有一种角色（见[角色](#roles)）。工程 A/B 和诊断实验的结果不进入用户文档正文。
6. **实验不能支撑想要的结论时，如实写出来。** 把结论改成实验真正支撑的范围，或者标为未测；不要扩大措辞，也不要用别的批次补齐。
7. **不在文档中讲过程。** 不写"先做了 v1，又改成 v2"、"我们发现"、"本轮"之类的叙述，不使用内部代号。过程和历史留在证据目录与 相关目录的 `.data/` 下。

完成后自查[检查清单](#checklist)，每一项都满足才算完成。

## 每篇 benchmark 的结构 {#structure}

用户文档中的每篇 benchmark 固定为以下三节，顺序不变：

```markdown
# 标题：用户关心的问题，不是被测组件名

## Motivation {#motivation}
第一段给定性判断，第一句直接回答标题。第二段给定量支撑：只放支撑该判断的数字。

## 实验设计 {#interpretation}
第一段用三句话说明用什么衡量：测量哪个量、把它叫什么；这个量代表系统的什么能力；这个量往哪个方向变化意味着什么。不写测量步骤。
后续段落说明如何测量：环境、对照、控制变量、采样、排除规则、设计不能回答什么。

## 实验数据和分析 {#results}
支撑判断的数据表或图，以及对数据的解读和适用范围。
```

各节的要求：

- **Motivation**
  - 第一段是定性判断：这个页面回答什么问题，读者该据此做什么选择。首句直接回答标题，读者只看这一句也能做决定。
  - 第二段是定量支撑：给出支撑第一段的数字。结论中的每个数字都必须出现在本页"实验数据和分析"的表或图中。
  - 写用户的决策，不写我们的工程动机。"选 staged 还是 VM 前需要知道工具任务要等多久"可以；"验证路径索引优化"不可以。
  - 不在这一节放表格、列表或批次说明；写清楚适用条件（平台、配置、负载类型），但不堆批次、日期、制品哈希。
  - 有短板就写短板。"pVisor 在 X 上更慢"也是判断。
- **实验设计**
  - 第一段是固定句式，不加小标题或粗体标签。第一句写"测量 X，作为 Y"；第二句写"Y 是系统的什么能力"；第三句写"Y 越低或越高，用户得到什么"。三句话只回答"用什么衡量"，不写怎么测。
  - 后续段落说明如何测量：负载为什么能代表用户场景，对照组为什么是这几个，控制变量（硬件预算、预热和采样数、缓存状态、隔离方式、正确性校验），什么样本被拒绝，以及这个设计不能回答什么。
  - 只描述当前批次。历史批次、旧版本和它们的口径属于"实验数据和分析"，不在这一节叙述。
  - 使用读者能理解的任务和操作描述；benchmark 注册编号、内部 API、辅助程序与开关细节留在复现手册和证据中。
- **实验数据和分析**
  - 先放回答结论的那张表，再放补充数据。
  - 每张表写明单位、统计量（P50/P95）、样本数。
  - 分析要解释数据对用户意味着什么，不复述表格。
  - 末尾按需提供白名单内的必要统计 CSV 和来源摘要，复现命令链接到 `benchmark/` 的 README。正文已有的静态表不默认另附下载；完整数据、原始样本与制品清单留在本地 `.data/`，不生成失效的站点下载链接。

先写 pVisor 做了什么、带来什么收益，用具体动词和简短判断表达。对照项目的名称、版本和数据放在实验与数据节；适用条件集中说明。实测收益与预期分开，保留不利结果；多个条件同时变化时，只报告整体效果。用户页的措辞规则和常见失败模式见 [docs/README.md § Benchmark pages](../docs/README.md#benchmark-pages)。

篇幅：正文控制在一屏到三屏。超过时，把技术分析移到 `docs/src/*/lab-notes/*-performance-analysis.md`，用户页只保留结论和一句链接。

## 角色 {#roles}

| 角色 | 回答谁的问题 | 结果放在哪里 | 能否进入用户文档正文 |
|---|---|---|---|
| **user-facing** | 用户：该不该用、选哪个模式、要预留多少资源 | `docs/src/*/benchmarks/` | 能，且必须遵守[结构](#structure) |
| **engineering A/B** | 开发者：这个改动有没有让产品变好或变差 | `docs/src/*/lab-notes/*-performance-analysis.md`、PR 描述 | 不能；只有改变了用户结论时，才更新 user-facing 页的数字 |
| **diagnostic** | 开发者：时间花在哪里 | 相关目录的 `.data/`、设计文档的分析节 | 不能 |

一个脚本可以同时被多个 benchmark 使用，但每次运行只服务一个 benchmark ID，报告中要记录该 ID。

## 数据与统计规则 {#data-rules}

- **不合并批次。** 不同日期、不同二进制、不同配置的样本分别统计。跨批次放在同一张表时，必须在表头或表注中写明。
- **同批对照才能说"更快"。** 只有同机、同预算、同负载、随机交替执行的对照，才能写百分比变化。跨批次只能并列展示各自的水平。
- **给出不确定性。** A/B 结论附上中位数差异的 95% 置信区间（bootstrap 即可）。区间包含 0 时写"未检出差异"，不写"略快"或"略慢"。
- **先看分布形状。** 分布是双峰时，报告每簇的比例和中位数，不报告单个 P50。
- **处理干扰。** 事先写好剔除规则（例如同一任务中所有负载同时超过中位数 1.5 倍即判为宿主干扰），并报告剔除了几个。不能事后挑选样本。
- **尾延迟要有足够样本。** 30 个样本不报告 P99，P95 也只作参考。需要尾延迟结论时，增加样本量。
- **正确性先于计时。** 输出校验、隔离校验、宿主未被修改的检查都通过的样本才计入。快但不正确的结果判为失败。
- **记录来源。** 二进制和源码的摘要、harness 版本、宿主内核、负载、CPU 亲和性写进报告；文档只链接到这些信息。

### 原始数据与加工数据的存储

- 原始报告、逐次样本、运行日志、profile、输入与二进制清单、冻结源码和 harness 保存到生成目录的 `.data/`。全仓库 `.data/` 被 Git 忽略；忽略规则不会自动移除已跟踪文件，迁移时保留原字节并核对摘要。
- Markdown 保存读者需要的加工表格与结论。正文已有的静态表、逐轮逐环境记录、历史表和工程中间表不默认导出到公开目录。必要的用户统计 CSV 由 [`benchmark/public_assets.py`](../benchmark/public_assets.py) 白名单控制，经 `csv_path(repo, filename, locale)` 定位到 `docs/overrides/assets/benchmarks/data/`，中英文共用一份；保留批次、配置、样本数和统计口径。动态 `.render.json` 只保留构建所需的展示表，本地化投影留在文章旁。完整 CSV/JSON 保存在原批次的本地 publication 目录或 `.data/` 归档。
- 不再把 typed TSV 完整报告、原始 samples CSV、压缩证据包或源码快照发布到 `docs/src/assets/benchmarks/`。保留本地数据与加工结果之间的摘要关联。
- 发布脚本的输入和原始归档放 `.data/`。公开数据限于白名单必要 CSV、SVG 图表和必要用户实验的精简来源摘要，不发布 PDF；工程实验只公开 SVG，完整统计和来源留在本地。公开摘要保留批次、口径、配置和制品/证据哈希；完整 manifest、逐文件 harness 清单与软件包收据留在本地。双语来源摘要共用 `docs/overrides/assets/benchmarks/`。历史与工程 CSV/JSON、旧 provenance 等归档于 `benchmark/.data/docs-assets-prune-20261018/`，迁移清单保留原路径、字节摘要与新位置；不得改写测量数据或把历史结果冒充新实验。站点构建和搜索也排除 `.data/`。
- 退役脚本与模块没有新测量入口；活动 benchmark 的注册 ID、入口和复现手册必须同步。

## 注册表 {#registry}

以下条目定义每个 benchmark **要回答的问题和期望得到的结论形式**。它们是需求，不是现有数据的摘要：如果现有实验不能支撑某条结论，应补实验或在文档中写明未测，而不是改写需求去迁就数据。

每个条目的入口脚本开头都有同名的 `Benchmark:` 注释块，格式如下：

```text
Benchmark: B-XXX (benchmark/REGISTRY.md#b-xxx), role user-facing.
Motivation: 用户的哪个决策依赖这个测量。
Conclusion sought: 期望得到的结论形式。
Design: 负载、对照、控制变量与有效样本判据。
```

只准备环境、渲染报告、绘图或作为 worker 被调用的辅助脚本（如 `prepare_*`、`render_*`、`plot_*`、`*_worker.py`、`evidence_tsv.py`）不需要注释块，它们服务于调用它们的入口脚本。

### B-OVERVIEW / B-METHOD：选型总览与比较方法 {#b-overview}

- **文档：** `index.md`（选型总览与比较方法）
- **角色：** user-facing（综合页）
- **Motivation：** 用户需要选择主题并判断哪些数字可比较。
- **想要的结论：** 各主题的选型含义、证据范围与未测项目。
- **实验设计：** 复用已登记 user-facing 主题，不引入新测量，也不拼接不同口径为排名。
- **入口脚本：** 无独立入口；每个数据点链接到所属主题。

### B-STARTUP：启动一个可用环境要等多久 {#b-startup}

- **文档：** `startup.md`
- **角色：** user-facing
- **Motivation：** Agent 频繁创建一次性环境时，启动等待直接决定交互延迟和短任务的总成本。用户需要知道 pVisor 各模式的启动处于什么量级，以及与 Docker 和轻量 VM 相比如何。
- **想要的结论：** "已准备好环境时，pVisor host/staged 的首条命令可在 X ms 内执行，VM 在 Y ms 内执行，与 Docker、Firecracker 处于同一量级或差多少"；以及"完整发行版的启动成本为 Z 秒级，pVisor 无镜像 VM 能省掉多少"。
- **实验设计：**
  - 指标分为首条有效输出（ready）和启动到进程退出（completion），两者分开报告。
  - 对照组为原生进程、Docker、Firecracker、QEMU microvm，以及 pVisor 的 host、staged、VM。Firecracker 首选显式 `fc-system` 官方发行版 stock 内核；独立定制 `fc-reference` 为补充。旧 `firecracker` 只能标为 legacy reference/unknown，不能称为系统内核。
  - 内核来源问题：相同已准备 userspace 与预算下，内核来源如何影响首条正确输出的等待？两个 FC variant 共用参数、rootfs/磁盘、CPU/RAM、logger 与 teardown；冻结内核、配置、来源元数据、stock vmlinuz/extractor 和可选 initrd 的精确字节并在前后校验，不使用 pVisor firmware 准备 FC 内核。来源/配置/initrd 的差异需记录，不能解释为纯 VMM 成本。
  - QEMU stock 对照通过 `--qemu-system-receipt` 使用同一收据保留的原版 `/boot/vmlinuz` 和可选 initrd；FC 使用从该 vmlinuz 提取的 ELF。microvm 的模块驱动可使用 `prepare_stock_initrd.py` 准备仅加载原版模块并进入共同 rootfs 的 initrd，不能将最小 userspace 称为完整发行版启动。
  - 默认 normal 必须成功退出；可选 `--fc-ready-policy ready-only` 仅用于 ready，唯一且有序 Ready/Result/Exit0 与无 panic 后才受控 SIGTERM，再校验全部输出。ready-only 不报告 Completion，也不代表完整任务或正常关机；失败不能作为有效样本。新正式 cohort 不与历史用户数字合并。
  - 环境和镜像预先准备好，准备时间单独记录；热缓存与冷镜像分成两组。
  - 统一 CPU 和内存预算，随机交替执行，每格至少 30 个样本。
  - 完整 Ubuntu 只作为"完整 OS 启动成本"的对照，不与最小 VM 做 VMM 排名。
- **入口脚本：** `benchmark/startup/timing.json` 是八个后端的 Ready / Exit 对比表，每行调用固定的 Python timing 脚本（3 次预热、60 次样本，同一次 Popen 记录精确 Ready 行与正常退出）。启动命令由 `subjects.py` 固定；解释器启动和输入准备不计时。`mise run benchmark -- startup/timing` 输出整表并生成 `timing.render.json`；`--row` 可选择单行。单后端 `*_timing.json` 可独立执行。旧 hyperfine completion 模板已删除，历史完成时间数据保留原口径。显式保留的成功批次可通过 `update.py --startup-docs` 发布，历史报告归档于 `benchmark/startup/.data/history/`。Firecracker 使用 stock 内核/MMIO，预检失败不报告有效 Exit。复现见 [`benchmark/startup/README.md`](../benchmark/startup/README.md)。历史 runner 已退役，冻结制品和原批次保留原口径；工程实验与诊断见下列独立条目。

### B-DAEMON-WARM-POOL：预留一个 VM 槽位能缩短多少 API 等待 {#b-daemon-warm-pool}

- **角色：** user-facing；在 `startup.md` 独立展示，不与进程到 Ready 的跨后端表合并。
- **Motivation：** 本地 API 用户要判断是否值得为同规格的短任务预留一个 VM 槽位。
- **想要的结论：** 冷启动与确认命中的 `Create → Running`、`Create → 首条正确命令完成` 各自的 P50、参考 P95 和配对中位数差的 95% bootstrap 区间。池空回退的耗时和实际命中数单列。
- **实验设计：** 同一冻结 performance daemon、Linux 固件和本地已准备的 Ubuntu native guest 镜像，Linux x86_64/KVM、每实例 4 vCPU / 256 MiB cgroup 上限。在专用 Linux cgroup v2 scope 内，将观察者与两台 daemon 固定于同四个宿主逻辑 CPU，共用四核 CPU 配额、2 GiB 内存上限和零 swap。两个服务的准入预算、HTTP 客户端与请求完全相同，唯一设置差异为一个 `4cx256M` 槽位。使用 loopback HTTP，不含 SDK 构造、daemon 启动、预热等待和镜像导入；计时包括请求内的镜像接入和实际服务就绪。
- **采样与校验：** 预检和三轮正确性预热之后，Criterion flat 采样，每次操作包含固定种子随机交替的冷/命中串行配对和独立双请求测试。保留 Criterion 所有原始操作（包括其校准和预热），至少 30 对，不把聚合样本当作请求。双请求在恰有一个已停泊槽位时同时发送，独立统计可验证的命中和池空回退，不外推线上命中率。逐次校验绑定的槽位身份、实际限额、正确输出、私有文件、删除后 404 和 cgroup 回收；任一正确性失败或 OOM 停止整批，保留证据，不剔除慢值。只比较相同请求条件下的配对值，不作跨沙箱排名。
- **入口：** [`startup/daemon_warm_pool.json`](startup/README.md#daemon-vm-warm-pool)；保留资料在 `startup/.data/`。

### B-LAZY-STARTUP：惰性镜像的本地与远程供给成本 {#b-lazy-startup}

- **JSON 入口状态：** 当前 V2 对原生 Docker 的入口为 [storage/lazy_storage.json](storage/lazy_storage.json)、[storage/lazy_runtime.json](storage/lazy_runtime.json)、[storage/lazy_remote.json](storage/lazy_remote.json)、[storage/lazy_local_reads.json](storage/lazy_local_reads.json)，复现前提见 [storage/README.md](storage/README.md)。已有制品的专项入口保留 [startup/image_compare.json](startup/image_compare.json)、[startup/image_lazy_compare.json](startup/image_lazy_compare.json)、[startup/stage_lazy_compare.json](startup/stage_lazy_compare.json)；完整 TurboOCI 四组 [startup/lazy_startup.json](startup/lazy_startup.json) 尚未准备（拒绝测量）。

- **文档：** `lazy-image-startup.md`（中英文同步）。
- **角色：** user-facing。
- **Motivation：** 频繁创建短任务环境时，用户需要判断本地压缩池的磁盘收益、已有镜像的启动／读取与实例内存成本，及远程按需读取相对完整拉取是否划算，明确服务准备如何摊销。
- **想要的结论：** 同一固定 linux/amd64 digest、同一负载下（Ubuntu shell、Python 标准库／NumPy 脚本与可选 PyTorch CPU 导入分别成批，不合并），原生 Docker 与 pVisor 的完整本地库存、预准备运行成本、cache-service 客户端冷/热 ready／completion／响应量与首次／重复读取；明确服务端准备与 staging，不解释为纯 VMM 或解压差异。
- **实验设计：** 开源 Distribution registry 提供固定 OCI 镜像，pvisor-daemon serve --cache 提供同镜像文件索引和内容。两服务均为本机 loopback，无人工延迟时只能解释为本机模拟远程协议，不是 WAN。按独立网络条件分批；配置两核/2 GiB（容器硬限制与 VM guest RAM 不等价，Docker daemon/containerd 未作整机两核约束，必须披露），随机交替每组至少 30 次，冷客户端缓存后紧接热缓存，新 guest/容器与工作区。Ubuntu 负载校验发行版身份和 shell 输出；Python 负载禁用 bytecode 写入，固定单线程，校验 Python/库版本和确定性 NumPy 数组与矩阵运算（可选 PyTorch 还须校验 CPU-only build 和张量运算），ready 为全部校验后的唯一输出。两组均要求成功退出；失败单列，不剔除慢有效样本。预热/预检不纳入正式样本；非分离分布 P50、分离分布各簇比例和中位数、参考 P95、配对 bootstrap 95% CI。镜像服务端拉取/解包/索引时间单独保留，原始日志、源码和制品摘要放 `.data/`。不回答完整 OS 引导、真实 WAN、并发或大型任务性能。
- **当前实现复测：** 新静态 release 的 Docker/lazy 对照按负载独立成批，显式启用客户端索引页、上游连接池及持久私有桥；私有 namespace 隔离已有 Host listener。可使用校验后的原始压缩 OCI blobs 发布新 registry，并复制支持的 cache store，此时仅报告缓存准备成本，不沿用历史首次拉取耗时；Read Data、Metadata Data 和总响应分别计数。旧批次保留且不与新批次合并或计算实现加速比。
- **TurboOCI 对照协议：** [具体协议](../benchmark/startup/TURBO_OCI.md)回答“相同 OCI 来源与应用下，TurboOCI 和 pVisor 的按需路径分别缩短多少客户端等待，准备和传输成本是多少”。四组为相同 containerd/runc 的 eager OCI 与 TurboOCI，以及相同 pVisor VM 的 eager OCI 与文件索引 lazy；内部比较加载路径，跨运行时仅比较完整产品路径。原四项公开表缺少镜像身份和负载脚本，不称精确复现；先固定 shell 与 NumPy 同类负载。独立服务、namespace 和缓存，禁止调用上游全局清理脚本；Range 206 与 200 的实际字节、元数据与内容分别计数。先预检，再按轮随机交替冷客户端及紧随其后的热客户端，3 次预热、30 个正式样本，正确性与证据门禁同上。独立 OverlayBD/TCMU 后端已部署并通过 TurboOCI shell 功能验证，操作见[部署记录](../benchmark/startup/OVERLAYBD_LAB.md)；正式四组采样/审计尚未接通，不产生或发布新性能结果。
- **历史入口：** `lazy_startup.py`。

- **当前压缩存储全路径复测：** `benchmark/storage/lazy_benefits.py` 复用原生 Docker 库存／运行时适配器，分别以独立 `storage`、`runtime`、`remote` 批次回答本地磁盘、预准备实例成本和按需供给收益。四种固定 amd64 镜像单独及组合库存各三次；运行时三次预热、三十轮随机配对和五组内存协议不变。远程批次以同 digest Ubuntu shell、Python 标准库校验和完整文件遍历／mmap 校验三种工作集独立统计，三次预热、三十轮随机配对，每臂冷客户端后紧接热客户端。Docker 从新的私有 rootless daemon 空库存经只读本机 OCI registry 拉取；pVisor 从预先发布的同镜像 cache 服务经计数代理取数，每对使用空客户端目录，热复用内容但创建新 VM；不清全局页缓存。应用 CPU 0,1、服务 2,3，2 CPU／512 MiB 容器限额与 2 vCPU／512 MiB guest RAM，明确不同边界与辅助进程预算，不声称等整机内存。时钟包括 pull+run 或实际 lazy spawn 到正确 Ready／正常退出，排除服务准备和私有 daemon 启动；服务发布从已验证的压缩 OCI blobs 出发，registry manifest 解析仍需访问上游，单列准备耗时和完整服务库存，不与 loopback Docker 导入作速度比。逐次核对 digest、内容／版本、私有文件、VM Bundle、冷非零／热零内容响应、完整响应计数与资源清理；代理保留原始帧并校验 body digest，统计应用响应而非 WAN wire bytes。任何错误使批次无效，不删慢样本，N30 不报告 P99；分布分离报告簇比例和中位数。整文件扫描不能外推随机写入或 DAX，mmap 指 guest page cache。此用户决策批次不与旧格式、旧 OverlayBD 或 OpenSandbox 工程批次拼接；本地结果可改变用户页的容量／启动判断。
- **当前批次分布规则：** 排序时钟的相邻间隔超过 `max(5 ms, 0.1 × 该条件中位数)`，且切分后每组至少 3 个样本时，按该间隔分组，报告各组比例与中位数并展示全部点，不用一个 P50 概括分离分布。区间为 5,000 次固定 seed 的配对 bootstrap；所有正确慢样本保留。HTTPS registry 仅绑定该 Docker 私有网络 namespace 的 loopback，专属 daemon 仅放行该 endpoint 的自签名证书，宿主服务及全局 TLS 信任不变；pVisor cache 为 token 鉴权的 loopback TCP，两路径传输不同，TLS／框架开销包含在各自完整计时，不解释为纯格式性能。
- **本地文件访问补充：** `storage/local_reads.py` 独立批次比较已完整准备的 Python 3.12 镜像，双方新实例、私有写入，原生 Docker 与默认 V2 Docker-style 本地压缩池，不经远程服务。使用同一完整产品四核／4 GiB／零 swap 资源组、2 CPU／512 MiB 实例配置，客户端／辅助进程亲和性 0–3，单线程应用 Docker host CPU 0,1 与 guest CPU 0,1；仍不称等价隔离或纯格式 A/B。三次预热、三十轮随机配对，分别测标准库加载 Ready，以及完整 Python 库树只读 mmap 两遍：每遍校验文件数、字节与 OCI 派生 SHA-256 聚合值，应用进程内单调时钟只测遍历／mmap／hash阶段，分别报告首次页访问与同 VM 重复页访问。前者仍保留宿主编码页缓存，不是冷磁盘；第二遍是页缓存复用，不能当成解码吞吐。Ready 与阶段时间分开、不相加，所有输出／组限制／实例清理必须通过，使用上述分布和配对区间规则。本地与远程批次独立，不相减来估算网络贡献。

- **已准备镜像的启动对照：** 同源 Ubuntu shell 的独立补充批次，对比普通 OCI/overlayfs 容器、TurboOCI/OverlayBD 容器与 pVisor 本地预准备 rootfs VM。每组 3 次预热、30 次随机交替，新执行实例和可写状态；镜像输入与宿主页缓存保留，不包含 pull、格式转换或解包。CPU 12,13，容器 2 CPU 配额/2 GiB，guest 2 vCPU/2 GiB；服务开销及 Docker exec 调用差异明确披露，不视为等整机预算或纯镜像格式比较。独立样本保存进程创建至唯一正确输出的 Ready 和同次正常退出的 Completion，校验输出、VM Bundle、实际后端与清理，配对 bootstrap 95% CI。记录其他 CPU 上的后台负载，不清理或停止无关任务；采样 CPU 上出现并发构建/其他已识别 benchmark 时整批标记受干扰，不事后剔除慢样本。不与 cold-client/warm-client 样本混合，不冒充完整四组冷镜像对照。

- **冷/热客户端镜像路径：** `benchmark/startup/image_lazy_compare.py` 单独比较 OCI/overlayfs 容器、TurboOCI/OverlayBD 容器和 pVisor lazy VM。固定上述同源 shell、CPU 和预算，每组 3 次预热、30 轮预定随机顺序，每轮冷客户端后紧接热客户端，均创建新执行实例。OCI/TurboOCI 冷条件在释放本实验任务/挂载/TCMU设备后，重启同一私有lab并将仅本lab的 containerd root、cache、run 目录归档后建立空目录；保留 registry 源内容和宿主页缓存，重启后恢复服务 CPU 14,15，故不能称冷磁盘或暖进程缓存。pVisor 使用新的空客户端缓存键及同一键的热复用，独立镜像服务预准备。客户端时钟包含 pull+run 或 pVisor CLI 的实际取数至唯一 marker/正常退出，环境重置与服务准备不计时。逐请求保留 registry 200/206 实际响应 body 和 pVisor framed 响应，content/metadata/total 分列；流量截止为完成后的明确观测点，不提供未经真实截点测量的 Ready 流量。冷内容必须非零、热内容必须为零；命令/输出/Bundle/制品/清理或流量校验失败使整批无效。两种缓存状态分别统计，不与 prepared 批次混合；缺少 pVisor eager OCI 冷准备条件，不称完整四组实验或纯格式贡献。

- **相同 stage 执行器的文件加载对照：** `benchmark/startup/stage_lazy_compare.py` 回答“去掉 VM/容器执行边界差异后，同一 pVisor host staged 任务从两种按需镜像文件系统读取同源文件，需要多久、传输多少”。两组分别为公开 cache API 持有的真实 host FUSE lower 与 TurboOCI/OverlayBD ext4 lower；同一宿主工具读取并校验固定 Ubuntu 镜像文件，在独立 stage 中只读校验，不能称镜像内程序启动。完整计时包含客户端打开/拉取和挂载、同一 staged CLI 到正确输出与正常退出；另报已挂载后的 stage 子阶段。固定 CPU 12,13、服务 14,15，保留宿主页缓存，不将其称冷磁盘；每轮新挂载与可写 stage、冷客户端后紧接热客户端，3 次预热与30轮随机配对。先功能预检；冷内容非零、热内容零、来源文件摘要、实际 FUSE/ext4 mount、host Bundle、空 changeset、正常退出与资源清理都必须成立，失败使整批无效。保存原始请求/字节、时钟、制品、后台负载、配对95% CI，分布分离时分簇报告；不合并原 VM/容器成绩，不发布为 OCI rootfs 执行支持。

### B-LAZY-ENG：小文件 lazy image V2 的工程对照 {#b-lazy-eng}

- **JSON 入口状态：** 未准备 [filesystem/lazy_image.json](filesystem/lazy_image.json)（拒绝测量）。

- **文档：** 工程结果保留 `benchmark/pvisor/LAZY_IMAGE_V2_REPORT.md`、`benchmark/pvisor/LAZY_INDEX_PAGES_REPORT.md`、`benchmark/pvisor/LAZY_BRIDGE_REPORT.md` 和 `.data/`；不混入用户启动页的历史 Docker 对照。
- **角色：** engineering A/B。
- **Motivation：** 判断有界目录元数据预取与持久连接是否减少 Python 导入的小文件请求成本。
- **想要的结论：** 同一冻结制品、同一 NumPy 镜像及脚本下，关闭/开启 V2 的冷/热 ready、completion、请求数、连接数和内容量变化，附配对 bootstrap 95% CI；不宣称 Docker/WAN 或吞吐排名。
- **实验设计：** 私有 user/mount/PID namespace 隔离 Host listener；新 VM/workspace/stage，CPU 0/1、2 vCPU、2 GiB guest RAM，预准备 cache 服务在 CPU 2/3，本机 loopback TCP，无延迟注入。每轮随机交替 V1-compatible（`PVISOR_LAZY_IMAGE_V2=0`）/V2（默认启用），每模式冷客户端后紧接热，至少 30 轮，另有初始轮与 3 warmups。两模式均包含正确分页等共同修复，开关只比较元数据预取与连接复用；当前 harness 在此对照中显式关闭客户端索引页（`PVISOR_LAZY_INDEX_PAGES=0`）。唯一正确 NumPy 输出、退出码、Run Bundle、冷内容非零、热内容为零全部通过才有效；任何失败使批次无效，不剔除慢有效样本。分布规则同 B-LAZY-STARTUP，P95 仅参考。冻结源码、制品、harness、请求和原始报告在 `.data/`，不与历史批次合并。
- **客户端索引页对照：** 独立批次比较 V2 RPC（`PVISOR_LAZY_IMAGE_V2=1, PVISOR_LAZY_INDEX_PAGES=0`）与 V2 客户端页（两项均为 1），隔离索引页带来的增量收益；另保留 V1/旧服务能力缺省回退测试。复用同一 NumPy、预算、正确性和 30 轮协议，文件内容载荷与二进制元数据载荷分别计数，不将索引页计为文件内容；原始证据及工程报告独立于已有 V1/V2 和 Docker 批次。
- **私有网络桥对照：** 独立批次比较桥 V1 单次连接与桥 V2 持久连接，V2 客户端与上游连接池均开启；分别在 RPC 与索引页模式测量，不跨模式合并。桥的连接读帧/idle 等待与四个执行 worker 分离，有界接入和队列。分别记录 runner→桥 Unix 连接/请求以及桥→服务 TCP 连接/请求，校验文件与元数据字节一致；同制品开关、预算、NumPy、30 轮、正确性和 bootstrap 规则同上，不混入历史批次。
- **历史入口：** `lazy_image_v2.py`。
- **V1 读路径与元数据投影工程对照（2026-11-25/26，手工 harness）：** 报告
  [storage/LAZY_READ_PATH_REPORT.md](storage/LAZY_READ_PATH_REPORT.md)。同一 upstream
  `708a49bd` 的干净基线、读路径候选和元数据候选、同一镜像和同一组已创建容器；主负载每臂
  3 次预热 + 30 轮、补充负载 2 + 15 轮、元数据负载 3 + 30 轮；只比较 guest 读取阶段，
  eager 臂作为对照，结果不进入用户页。

### B-FS-TOOLS：各执行模式在哪些文件系统任务上更合适 {#b-fs-tools}

- **文档：** `filesystem.md`
- **角色：** user-facing
- **Motivation：** Agent 的大部分时间花在遍历、读写、git、搜索、编译和装依赖上。用户需要知道选择 staged 或 VM 后，这些工具会慢多少，以便选择模式和设置超时。
- **想要的结论：** 分别给出仓库检查、真实增量编译、离线解包发布的等待时间，再用调用形状及工作集/并发对照说明各执行模式的适用条件；不再合成七工具或19项总分。
- **当前分层用户协议：** `benchmark/filesystem/user_workloads.py`，复用
  `WORKLOADS.md` 的12个机制、4个资源边界、3个完整工作流，但重新创建
  B-FS-TOOLS 用户配置对照批次，不复用 B-FS-ENG 的写回开关样本。
  快速覆盖 Native、普通 pVisor host、staged、CLI VM 默认、CLI VM 显式 guest
  writeback，以及 Docker、Firecracker stock kernel、QEMU q35 和 QEMU microvm。
  九种配置必须在同一新批次随机交替采样，不能拼接旧五模式的耗时。
  所有模式共用冻结 payload、fixture、Python/git/C 工具链；VM 为
  2 vCPU/512 MiB，整个串行 campaign 两核/2 GiB/零 swap。Native/host 的内存
  上限属于整个父组，不能声称与512 MiB guest等价；资源工作集统一按固定
  512 MiB参考尺度取128/640 MiB，每轮逻辑写入1 GiB，四文件不变。
  每个case/配置使用3个新环境，每环境3个相关轮次，case之间不互暖；同case
  按样本随机交替配置，无预热、无安静/干扰/全量清单门禁，保留全部慢值和失败。
  快速协议每环境最长90秒；某配置/case失败后，不再重复启动该单元剩余样本，
  明确记为未执行，其他单元继续。完整单元仍须N3，不用失败或缺失补零。
  Ready从观察者启动执行器至同一静态payload输出，排除退出；准备、工作、最终
  文件及目录同步、验证、退出分列。主要任务完成时间为work+final_sync，不含
  Ready/退出。guest逐轮验证，退出后host独立核对最终内容；失败配置/case单列。
  宿主页缓存不清理；后续轮次继承验证所造成的缓存，不等于冷磁盘。公开CSV保存
  逐环境三轮与中位数/范围，N3不提供可靠尾延迟和普遍排名。大规模单轴曲线、
  网络IOCP未测；Docker必须记录工作区存储方式与daemon预算，参考VM必须记录
  stock内核来源、virtio-blk与ext4磁盘路径，不能解释为纯VMM开销。
  当前 main rebase 后复测使用静态 musl release 的 `spawn` Session 入口和内嵌固件；
  QEMU microvm 开启 ACPI，供未修改的 stock 内核枚举 virtio-mmio；stock 内核、
  initrd、工具版本及实际配置单独冻结，不与历史动态构建／ACPI 关闭批次拼样本或计算优化比例。
  不沿用历史七工具数字补格。
  工程开关归因和请求计数保留在B-FS-ENG/B-FS-DIAG分析页。
- **历史实验设计（原始样本保持原口径）：**
- **实验设计：**
  - 七项负载：2,048 个文件的遍历、64 MiB 读取并校验、256 个文件写入、git status、rg、小型 Cargo 编译、离线 npm 安装。每项代表一类常见的 Agent 工具操作。
  - 对照组为原生、Docker bind mount、Firecracker、QEMU（q35 和 microvm），以及 pVisor host staged 和 VM。
  - 所有组使用相同的工具环境、相同的两核预算和相同的 VM 内存；每次执行使用新的工作区。
  - 工具缓存每任务从空目录开始，默认保留执行器提供的 TMPDIR，在其中创建私有 HOME 与启用的 Node 编译缓存；七项工具中的 Cargo 使用工作区内独立的 `_cargo-home`、`_tmp` 和 `_cargo-target`，固定修复中的 Cargo 使用任务临时目录。记录实际缓存目录与文件系统类型。各执行器的默认临时存储差异是配置成本的一部分，不解释为纯 VMM 成本。工作区存储缓存是显式控制条件，与默认口径分开采样和统计。
  - 分别报告每项工具耗时和完整任务耗时（包括启动与收尾）。
  - 每个样本都要校验工具输出；暂存模式还要校验宿主原文件未被写入、upper 内容完整。
  - 不能回答的问题：大型仓库、冷磁盘、真实 registry 和并发吞吐。
- **原生探针入口：** `benchmark/filesystem/tools.md` 通过 Rust worker 测量完整 metadata/read 命令（32 目录 / 2,048 文件 / 64 MiB）。Criterion 组织采样，输入准备与观察者启动不计时，进程创建、管道与负载校验计入完整命令时间。它不能替代七工具内部阶段、跨后端任务或配对区间；复现见 [`filesystem/README.md`](../benchmark/filesystem/README.md)。

**历史 Ready 与驻留环境快速对照：** `filesystem_rounds.py` / `filesystem_rounds_workload.py`
回答“启动到首条负载 Ready 要多久，同一环境连续执行三轮工具后要等多久”。
每条件五个新环境，同轮随机交替；只将启动至唯一 `REFERENCE_READY` 计作启动时间，
任务内部计时与启动、退出分开，不以 completion 排名。七工具在同一进程树、VM、工作区
和任务缓存内执行三轮；第一轮 Cargo/npm 从空输出开始，后两轮保留构建与安装结果。
256 文件写入后两轮覆盖相同文件，读/遍历/git/rg 保留相同输入。
另预先固定两个适合缓存/写回的场景：同一文件 10,000 次 open/fstat/close，
以及同一 fd 连续 8,192 次 1 KiB 写入。后者分列 write 接受耗时与包含显式 fsync/close 的总耗时，
完整读回校验在任务计时外；所有条件执行相同调用与字节量。
对照沿用八个后端，另单列 `PVISOR_VM_FS_WRITEBACK=1` 的普通 CLI VM；
默认 VM 的写回关闭，两者都不声称普通 Mutable 工作区启用了 Immutable 目录镜像。
按用户快速测试要求不设安静期、外部干扰或全量清单扫描门禁，保留失败、所有有效慢样本、
正常退出、缓存继承、暂存隔离和完整字节校验。每一轮按五个环境独立统计，不能将三轮
当作十五个独立样本；中位数与范围独立于历史批次，不据跨批次差异推算优化收益。

### B-FS-ENG：文件系统改动的工程 A/B {#b-fs-eng}

- **RNGK 混合 lower 的 Git 巡检：** [S01 配对计时与请求计数](evidence/rngk-git-scan.md#return-fallback-attributes-with-open)。回退 `OPEN` 附带句柄属性以减少 guest–host 往返；全可变 SDK 配置只作负对照，不替换 CLI 用户矩阵。
- **RNGK 不可变共享惰性只读 `OPEN`：** [128 文件微基准与独立请求计数](evidence/native-lazy-open.md#multi-file-retest-without-profiling-in-the-timing-samples)。
  固定同一制品与显式不可变共享，九组随机配对，分列空打开关闭、重开后读、预开并复用 fd；
  合计准备与循环以辨别绑定成本是否只是移到首次读取。普通只读共享只作资格负对照，不替换可变 CLI 用户表。
- **Rust native 不可变 lower 读路径：** [工程对照与逐组数据](evidence/native-guest-immutable-lower.md)在显式不可变程序根和独立 staged 工作区上运行三遍 `rg`，对照同内核缓存开关；Firecracker 私有 ext4 仅作参考。另以[普通根和混合工作区](evidence/native-guest-immutable-lower.md#automatic-reuse-in-a-mixed-workspace)对照自动逐文件复用、关闭缓存和独占 passthrough。
- **共享路径复测：** 同一 Rust native 制品和不可变程序根，4 vCPU / 256 MiB、CPU 2–5，比较普通直通、独占直通（1 秒 TTL）和 immutable lower + 私有 stage 上三遍真实 `rg`。每臂独立副本、宿主页缓存不清空；1 预热组、18 次平衡随机区组。核对每轮完整输出及宿主输入文件内容不变；独立 profile VM 分别执行 0–3 轮，用相邻前缀的最终请求数之差估计分轮增量，不混入耗时。[复现](vm/shared-paths.md)。
- **双固件工程子集：** Linux 与 Rust native 的任务日志、按需读页批处理、原始批次及配对区间见[工程记录](evidence/rust-kernel-filesystem.md)。共享 rootfs VM API 结果不填充九运行时用户表。
- **Rust native 写路径：** [配对实验](evidence/rust-kernel-write-path.md)对照按需页缓存、写入权限检查和完成通知策略；1 KiB 写、同步写、完整发布与无能力调用者单独比较，不合成用户性能分数。
- **固定输入的供给成本：** 在 Rust native KVM 中，[对照逐文件只读共享与打包后一次导入 guest tmpfs](filesystem/read-input.md)。分别测少量单次读取与重复整树扫描；报告宿主打包、guest 导入和完整使用成本，逐字节验证。限定固定普通文件，不比较 live 工作区或整棵 rootfs。[工程对照结果](evidence/native-fs-boundaries.md)。
- **Rust native 引入报告：** [架构决定与初步性能数据](evidence/rust-native-kernel-intro.zh.md)，含端到端任务和路径查询对照。
- **JSON 入口状态：** 可执行 [filesystem/dax_ab.json](filesystem/dax_ab.json)；未准备 [filesystem/ab.json](filesystem/ab.json)（拒绝测量）。

- **文档：** `docs/src/*/lab-notes/filesystem-performance-analysis.md`、
  `docs/src/*/lab-notes/filesystem-io-performance-analysis.md`
- **角色：** engineering A/B
- **Motivation：** 开发者需要判断一次文件系统改动是否让 B-FS-TOOLS 的用户结论变好，并定位时间花在哪一层（传输、OverlayCore、持久化、内容指纹）。
- **文档负载复测：** `filesystem/docs_retest.py` 复用本地 Python 标准库加载与完整
  mmap 两遍的原始脚本和 OCI oracle，比较基线、PR 默认配置、显式缓存组合。
  完整准备的同 digest V2 库存各自复制并重定位到私有目录，不写历史库存。
  三次预热、N30 seeded 随机三臂，新 VM；4 CPU/4 GiB/swap0 产品预算、
  2vCPU/512MiB guest，与本地读取用户实验一致。准备不计时，Ready/Exit和
  guest两遍扫描分别记录；任何正确性、退出或资源门禁失败使整批无效。
  这是整体配置工程对照，不推导单项贡献，不替换跨运行时用户表。
  `filesystem/docs_rootfs_retest.py` 另以共同目录rootfs复用用户实验的M01–M12、
  S01–S03、静态payload与最终host全字节oracle；基线/PR默认版本在普通VM与
  guest-WB两配置各N3、三驻留轮，按case/pair随机交替版本。父两核/2GiB/
  swap0、guest2vCPU/512MiB、单trial90秒；不封存live目录、不引入lazy资格。
  N3只报告独立环境三轮累计的水平，不发布尾延迟或因果百分比；四个资源
  饱和点不在此批覆盖范围，历史失败不改写。
- **顺序优化第一批／目录名称快照：** `directory_names_ab.py` 冻结同一 release
  `guest_metadata_case`、静态 guest、固件与 SOURCE 收据，仅切换宿主
  `PVISOR_VM_FS_DIRECTORY_NAMES_CACHE=0/1`；默认仍关。8192 个长名称文件的
  Immutable SDK share，单 VM 三轮重新挂载，guest 校验完整名称集合/重复项并
  在目录时钟外校验首/中/末文件全部字节；rootfs 为私有空目录加注入 supervisor。
  主要指标为每环境三轮目录枚举累计，VM 退出和准备另记；每格30个 fresh VM，
  seeded 配对随机顺序，两核 affinity/quota、2 GiB父预算、swap0，guest2vCPU/
  512MiB；所有有效慢值和失败保留。独立N1 profile检查READINDEX、名称缓存
  hit/miss和实际启用；插桩时间不进入正式样本。另以既有bench场景检查窄目录
  与工具式stat/open控制点。只报告SDK机制收益，不称为普通CLI或Agent收益；
  原始来源、命令和样本留在独立`.data/directory-names-*`，不更新用户排名。
- **顺序优化第二批／VM prepared-copy-up：** 同入口选择
  `--experiment prepared-copy-up`，两臂固定第一批名称缓存开启，只切换
  `PVISOR_VM_FS_PREPARED_COPY_UP=0/1`。每个fresh VM三轮各复制独立32MiB
  lower文件并发执行256次强制statx；记录OPEN、metadata和两者完成时间，
  三轮累计以环境为配对单位，30对。确定性阻塞backend单测另验准备期间
  metadata可进、namespace修改不可越过；该阻塞注入不进入性能计时。
  无journal的SDK copy-up只验证此机制，不代表live stage或lazy远程下载收益。
- **顺序优化第三批／V2逻辑目录镜像：** `logical_directory_ab.py` 从本地
  Dockerfile `FROM scratch/COPY` 构建固定V2镜像，真实Docker-style CLI
  `run --rm --network none`，无外部registry下载；静态payload遍历32×64个
  8字节文件并读回32×8个文件，三轮分记stat和read。仅切换
  `PVISOR_VM_FS_LOGICAL_DIRECTORY_CACHE=0/1`，lower仍物理Mutable；名称缓存
  与prepared-copy-up固定1，其余DATA/FLUSH/WB关闭。N30随机配对，
  2vCPU/512MiB、父两核affinity/quota、2GiB/swap0；独立N1诊断核对rootfs
  逻辑资格和协议请求、注册/final库存。完整stat三轮累计为主要指标，另记
  read及包含CLI启动/退出的进程时间，不外推真实Agent或联网任务。
  固件/二进制/源码/输入和命令独立冻结；逻辑租约只覆盖认证revision，
  不扩大物理缓存、live stage或snapshot资格。失败停止并保留，无慢值剔除。
- **想要的结论：** "改动 X 让负载 Y 的中位数变化 Z%（95% 置信区间），其余负载未检出差异"；以及"staged 与 FUSE 直通之间的差距中，持久化占 A ms，内容指纹占 B ms，路径解析占 C ms"。
- **macOS/HVF 独立复测：** 上述两个 sampler 支持 Apple Silicon，使用签名
  release 制品、Linux AArch64 musl guest 和收据匹配的 `libkrunfw.5.dylib`。
  N30 随机配对、每环境三轮、独立 profile 和原有完整性门禁保持；
  SDK 各有 N5 控制。guest 2vCPU/512MiB，宿主不设 Linux cgroup/affinity
  限制，manifest 记录 unrestricted，不与 Linux 受限批次合并。
  Linux-only `logical-data` 在准备前拒绝；对象级 READ 屏障仍未计时。
  七项复测及局部 OPEN 退化保留于 `filesystem/MACOS_OPTIMIZATION_REPORT.md`，
  原始批次 `benchmark/.data/macos-*`。这是同二进制开关 A/B，
  不是优化前后默认配置的版本级性能门禁，也不代表组合或完整 Agent 收益。
- **后续1／已解析lazy对象复用：** `logical_directory_ab.py --experiment lazy-nodes`，
  固定逻辑目录镜像和既有名称/prepared-copy-up开启，仅切换
  `PVISOR_VM_FS_REUSE_LAZY_NODES=0/1`。同一release CLI和静态guest、本地V2
  镜像、32×64文件，增加7层物理/逻辑路径，三轮stat为主要指标、读回和
  CLI进程时间分别保留。N30配对随机交替，资源/校验/profile沿用第三批。
  复用只覆盖同一投影已成功完整遍历并发布的正项，不用目录预取项或缺项
  作为祖先证明。独立批次`.data/lazy-nodes-*`，不累加旧结果或外推Agent。
- **后续2／流式lazy READ：** 同入口`--experiment read-sink`，只切换
  `PVISOR_VM_FS_STREAM_LAZY_READS=0/1`，节点复用和DATA关闭，逻辑目录镜像开启。
  8个4MiB高熵文件，每环境3轮首次/重开读分计，完整字节校验在各读时钟外。
  reopen三轮累计为主要指标；N30随机配对，固定固件、同release CLI，沿用
  两核/2GiB/swap0预算和独立profile，保持内容校验、短读/EOF、sink失败合同。
  本地`.data/read-sink-*`批次保留所有输入、失败、慢值，不宣称冷盘或零拷贝。
- **后续3／V2逻辑内容对象缓存：** 同入口`--experiment logical-data`，
  256×64KiB文件，每轮首次及4次重开读分别计时，三轮reopen累计为主要指标；
  N30、同源制品、同资源预算及完整字节校验。仅切换逻辑DATA开关，
  物理Mutable、流式读/节点复用关闭；独立profile确认receipt与READ数量，
  正式样本不插桩。先以候选在真实guest验证copy-up/旧FD/整页隔离/unlink，
  失败停止；无journal/lazy不可变revision范围，不外推live workspace。
- **后续4／直接填充upper：** 同入口`--experiment direct-copy`，三轮各新
  8MiB文件首次可写OPEN、8字节修改、文件及父目录fsync完成分别计时，逐字节
  核对8MiB upper。只切换`PVISOR_VM_FS_DIRECT_LAZY_COPY`，前述新机制关闭，
  既有prepared-copy-up开启；N30和独立profile，direct字节必须为24MiB/环境。
  原像、校验、元数据及发布顺序保持；native/legacy/backend不声明capability
  的原路径保留，lower物化/快照导出不删除。完整copy+sync为主要指标，
  不以OPEN提前返回推导收益，失败停止保留。
- **目录名称缓存失效策略：** namespace/metadata admission 统一保守失效；
  sampler 支持目录名称缓存与 prepared-copy-up 对照。按修改范围失效的独立
  N30 对照设计、数据及分析见 `filesystem/FOLLOWUP_OPTIMIZATION_REPORT.md`；
  复现使用对应批次冻结的 harness 与制品，不据此推导自然编辑器或整 Agent 收益。
- **实验设计：**
  - 版本 A/B 使用同一份冻结源码，只应用待测改动后构建两个二进制，同机随机交替运行，每格 30 个样本，并报告置信区间。
  - 分解实验在同一批次内对照原生、FUSE 直通和 staged，同时打开 profile 计数器另跑一批；带计数器的批次不计入计时结论。
  - lazy 镜像、stage 持久化策略、内核缓存探针各自独立成批。
  - 只有当结果改变了 B-FS-TOOLS 的用户结论时，才更新 `filesystem.md`。

- **guest 生命周期修复快速对照：** 固定同一个 GNU release/gateway host 制品，
  对比最终 0044 固件和叠加 0045 修复的固件；写合并关闭/开启分别成条件，
  五个随机配对环境，每环境沿用九操作三轮负载，启动只报告 Ready、内部操作排除退出。
  另以公开 VM API 的 `guest_metadata_case` / guest `bench` 模式，在显式 Immutable
  share 上比较三轮 256 文件 stat、目录扫描和 10,000 次热 open/fstat；SDK guest
  为 512 MiB、普通 CLI 为 16 GiB，分开统计。两组均 2 vCPU、相同两核宿主预算。
  按用户快速验证要求关闭外部干扰与清单门禁，保留全部有效慢样本、失败及字节校验。
  时间戳/xattr/hard-link 的原 fd 内容、并发扫描、writeback 正常及失败退出用独立
  正确性探针验证；profile 计数另跑，必须覆盖全部启动时注册的实例及预期 component。
  原始来源与失败保存在 `.data/fs-review-*`，只更新工程分析，不混入跨运行时用户表。
  2026-10-16 首批写合并开启时两版均在 unlink 后的最终同步返回 ENOENT，整批保留
  为无效尝试；后续独立 `flife16b` 仅比较写合并关闭，每版 5 个 CLI 与 5 个 SDK
  环境，三轮计时均通过。49 个指标逐项保留，单项区间未作多重比较校正。
- **分层文件系统负载 V2（协议、离线计划与guest写回浅测）：**
  `benchmark/filesystem/WORKLOADS.md` 与 `workloads_v2.py` 以机制、资源边界、
  完整任务三层替代七工具系统总分。quick目录19点（12+4+3），处理按适用case
  生成计划；`case×condition×pair`各自fresh环境、内部三轮，避免跨case互暖。
  三个完整工作流独立为主要应用结果，不合成任意总分；旧七工具及历史CSV保持原口径。
  guest WB、host WB与lower DATA分别进行隔离A/B，native仅参考；先逐family的
  N5探索及独立N1诊断，再按问题扩展单轴曲线。保留慢值和失败，无安静/干扰/清单门禁。
  离线计划不构建、不启动VM、不产生计时；独立`workloads_v2_run.py`接入19点的
  静态Rust payload、私有输入及真实git/C增量构建/Python离线解包发布。
  按用户快速采样要求可先N3配对，内部三轮，明确低样本探索范围；仅guest
  WB 0/1已接入执行。正式计时关闭profile，独立N1诊断只解释整case生命周期请求。
  工作与同步完成分列，准备/全量验证/退出另记；host验证最终保留字节与逻辑命名空间。
  实际CPU/内存预算须记录，guest队列/脏页峰值仍未知；不能用计划JSON更新用户表。
- **host-owned 写缓存曲线协议：** 问题是“相同显式持久化语义下，异步接管与合批
  随请求粒度、并发、屏障频率和容量如何影响完成吞吐、延迟与内存？”入口为
  `benchmark/filesystem/curves.py`，静态 Rust payload 在 native 与 VM 中使用相同字节。
  WB=0、DAX=0；同步、异步不合并、异步合并使用同一冻结 host 制品；
  私有有界参数逐项改变，不做未经声明的全因子搜索。每个点分列 WRITE 返回、
  checked dup/close 的 FLUSH 排空、逐文件 fsync、最终 close 和总时间；off/on 都显式
  fsync，不能用 off 的 ENOSYS SYNCFS 对照 on 的真实 SYNCFS。准备、全字节读回和
  退出分开记录。先五个 seeded 随机配对新环境、内部三轮探索，独立单位为环境；
  选定主点另做 N30 确认，不合并两个批次。保留全部有效慢值及失败，无安静期、
  外部干扰或逐轮全量清单门禁。新 VM 仅称 fresh guest，不称冷磁盘；宿主缓存状态、
  backing 文件系统和整组资源预算明确记录。正式计时关闭 profile，B-FS-DIAG 独立核对
  WRITE/实际 backing 调用、字节与队列高水位。SDK 机制曲线与普通 CLI 七工具落地
  分开，不将前者绝对时间当 CLI Ready。参数选择后的验证使用独立样本；N5 结果只作
  探索，不能宣称完成论文级跨机器、开放负载尾延迟或掉电耐久验证。
- **guest writeback 合并后续协议：** 问题是“在相同文件与目录 fsync 完成边界下，
  guest 页缓存合并能否减少跨 VM 的 WRITE，而不只减少宿主 backing 调用？”新入口
  `benchmark/filesystem/guest_writeback_curves.py` 比较新固件 `off`、`guest-wb`、
  旧固件 `old-wb` 及同静态 payload 的 `native` 参照；host writeback=0、DAX=0，
  其他实验性缓存关闭。同一 host、payload 和 guest 配置下，`old-wb` 与 `guest-wb`
  均为 WB=1，单独隔离 0048 的增量；`off` 与 `guest-wb` 比较开启 writeback 的
  联合变化。独立 driver 仅通过冻结的 `CURVES_FIRMWARE` 选择固件并记录实际路径。
  旧 0047 固件 SHA256 为 `e032682ce7be163cc37db18e5e3b1d731795e24df6c20e75adac067fdf358b74`，
  新 0048 为 `f96af96339d40698faaa88d78992d550f8403137cdb58fcce3a4f9350a3d5dbb`。
  两者 kernel-source/config 摘要相同，旧补丁均保持，只新增 0048；SOURCE 和补丁随批次冻结。
  单独的 `guest_writeback_guest.rs` 在所有条件下省掉辅助 dup/close 阶段，
  `applied_ns=0` 明确为未测的保留字段；最终文件 fsync 承担 dirty-page 排空，
  total 保留写循环、文件 fsync、最终 close 与目录 fsync。write-close 小文件保留
  原本关闭成本，不用弱化同步语义制造收益。请求粒度覆盖 1/4/64/1024 KiB、
  1/2/4 个 worker、每 1/16/256 次或末尾 fsync、128 个 1 KiB 小文件及
  8/64/128 MiB 工作量。五个 seeded 随机配对新环境、内部三轮；独立单位为环境，
  不当作 N15。独立 N1 诊断核对全部注册/final/phase 库存及 WRITE 数、payload 字节、
  尺寸桶与实际协商状态；累计 max 不能相减成逐阶段 max。准备、完整 guest/host
  字节验证与退出在完成时钟外；保留有效慢值和失败，无安静期、干扰或逐轮清单门禁。
  这是 guest 内合并机制实验，不是普通 CLI、冷磁盘、RAM 可卸载或持久化崩溃验收。
- **guest 写回热路与更大合批窗口：** `guest_writeback_curves.py --baseline-patch 48`
  以同一冻结 host/payload 对比 0048 与只新增 0049 的固件，两臂 WB=1；另保留
  新固件 WB=0 与 native 参照，原 0047/0048 样本独立保留。0049 的预定变化是
  提交阈值改为 dirty 目标的 1/4（1–16 MiB），只对真正 pending batch 调度，
  热路提交提示使用近似 BDI 计数，去掉 write_end 后重复的 pressure 检查；
  大 WRITE 在原子提交中临时分配 scatterlist 的失败已由内核栈定位，候选固件改为
  每个 request virtqueue 启动时预分配最多516项 SG 和指针暂存区，提交时在原队列锁
  内复用；它只缓存传输元数据，逐请求 argbuf 与数据页的所有权不变。
  逐 folio 的真实压力、近阈值 full sum、10ms timer、256 leases、双屏障及同步语义不变。
  仍为四臂 N5、内部三轮、15 cells/900 行和独立 N1 计数；
  同时报告 completed 和 accepted，不把1KiB已有 WB 收益算作0049增量。全部有效
  慢值保留，无干扰/清单门禁；新结果使用独立 tuning namespace，不覆盖0048来源。
- **普通 CLI guest writeback 落地对照：** 问题是“当前 host 与最终固件下，开启
  guest writeback 能否改善真实普通 CLI 七工具合计，而不仅是 SDK 小块写曲线？”
  独立入口 `benchmark/filesystem/guest_writeback_cli.py`，同一新构建的普通
  `pvisor`、同一最终固件和两份已公开准备的 owned rootfs/workspace
  generation，仅切换 `PVISOR_VM_FS_WRITEBACK=0/1`；host writeback、DAX、DATA、
  readonly FLUSH、NE、SQ 与 Core 两种缺项缓存均固定关闭，guest cache=1、目录容量256。
  每样本 fresh 私有 Host+VM，五个 seeded 配对环境、内部三轮原九操作；三轮七工具
  worker 时间之和是唯一主要指标，Ready 排除退出，原工作负载的同步/关闭与完整字节
  检查不变。小文件 write 为 write/close/stat、无显式 fsync；stream_write 含文件 fsync
  和 close，因此七工具 worker 合计不当作全部写入的持久化完成时间。独立 N1 预检和
  N1 profile，核对13个注册/final实例、每 mount 54个
  token、每 VM 216个 component interval、两设备实际 WB/批量 WB 协商及 WRITE 尺寸桶。
  32指标的5000次配对 bootstrap 不作多重比较校正，不将三轮当作N15；保留全部有效
  慢值和失败，无安静期、外部干扰或逐轮全量清单门禁。
  不混入其他制品、时序或 SDK 数据。准备与编译在测量外，只复用输入
  generation，不伪称重新封存，也不把该对照当作某个内核补丁的独立增量。
- **不可变 lower 读缓存曲线：** 问题是“同一物理不可变输入上，保留 guest 数据页
  随工作集与 reopen 复用程度减少多少 READ 和完成时间，超过 guest RAM 时在哪里
  失效？”`benchmark/filesystem/read_cache_curves.py` 使用同一冻结 public-API
  subject、相同物理 fixture、WB=0/DAX=0，仅切换 root-data/off。工作集覆盖
  1/16/64/256/384/448/512/768 MiB，在 RAM 边界加密取点；每 cell 连续五遍
  reopen/read/close，分列首遍与后四遍；
  每个新 guest 内部三轮，五个 seeded 随机配对环境，native 同静态 payload 作参照。
  读取与全字节核对同计入 cell 时钟，输入准备、独立 host 全字节验证和退出另列；
  该 read/check 口径独立于写曲线，不能混算绝对吞吐。2 vCPU/512 MiB guest 与
  两核/2 GiB enclosing 预算固定；预准备且在宿主热缓存中的共享输入页可能预先
  记账于父组之外，需明确披露，不能据此宣称整机物理内存节约。fixture 在准备时
  完整核对并保存摘要，采集后复核；诊断另跑 B-FS-DIAG，要求所有注册实例都有
  最终记录并核对首遍/复用遍 READ。N5 只作探索，不报告操作 P99 或冷磁盘结论。
- **封存输入与缓存资格的四组快速对照：** 同一当前 host/0045 固件，WB=0、DAX=0，
  比较当前 Mutable 声明、只为封存 rootfs 接通 Immutable、只为工作区快照接通
  Immutable、两者同时接通。rootfs 四组使用同一个真实封存的物理目录，只切换
  Mutable / Immutable 声明。工作区基线与 rootfs-only 条件使用独立新拷贝作为
  live Mutable lower；workspace-only 与 both 使用初始字节相同的封存快照 lower、
  frozen baseline 和 Immutable 声明，apply target 仍是独立的 trial 工作区。
  工作区对照同时改变缓存资格和 frozen-baseline 的读观察/journal 工作，结果属于
  联合处理收益，不能单独归因于 metadata cache；不把活跃目录声明为 Immutable。
  工程入口使用正常 PVisor Session、stage/journal、
  VmExecutor 和 native runner；省略 CLI Host 服务，绝对 Ready 不与 CLI 用户表混用。
  封存 generation 的导入/准备单独记录，所有权 lease 持续到 native teardown。
  每条件五个新环境，同轮 seeded 随机交替，每环境沿用九操作三轮，先逐环境合计
  七工具再统计；Ready 排除工具和退出，保留字节/Bundle/lower 隔离及正常退出校验，
  无干扰、安静期或每轮全量清单门禁。另跑四组各少量独立计数 VM，通过同步阶段
  checkpoint 核对每轮每工具的 rootfs/workspace OPEN、READ、LOOKUP、READINDEX
  和物理查询；计数含该工具进程树启动/校验，与 worker 时钟范围分别说明。
  入口 `filesystem_cache_matrix.py`；原始入口/制品/准备/失败留在 `.data/`，
  工程结论进入 `lab-notes/filesystem-performance-analysis.md`，不更新跨运行时用户表。
- **普通 CLI 封存 rootfs 入口快速对照：** 同一冻结真实 CLI 与 0047 固件，
  比较同一封存物理 rootfs 的普通 `--rootfs PATH` 与公开认证的
  `--rootfs-base-store STORE --rootfs-base ID`；通过公开 SnapshotStore API
  保留持久 catalog pin，准备在时钟外。两组工作区均为新复制的 live Mutable
  lower，不接入工作区快照或 frozen baseline。处理同时改变 rootfs 所有权/缓存
  资格和 execution checkpoint 能力/准入；记录 Bundle 中的声明能力及实际 control 配置，
  私有临时 native binding 仅能从冻结源码推断时明确标为未知，不将 Ready 差异
  单独归因于 cache，不为对照绕过能力或修改产品。
  每组五个 fresh private Host/VM 环境，seeded 随机配对，每环境九操作三轮。
  每个样本独立 user/mount/PID namespace、owned pivot_root、真实复制 CLI 与
  私有 Host authority，不接触既有用户 listener。Ready 包含对称 fresh Host+VM
  启动并排除退出，worker 保持原任务时钟。2 vCPU/16 GiB、父预算 CPU0/1
  两核及 swap0，WB=0、DAX=0、容量256、DATA/FLUSH/标准负项/两项 Core
  缺失缓存全0。保留原退出、唯一 Ready/Result、工具缓存、真实 Bundle、live
  lower 隔离及全部写文件/stream 字节检查，无安静/干扰/全量清单门禁。
  主要指标为逐环境三轮七工具累计，另保留其余31指标和全部五对原值，5000次
  环境块配对 bootstrap，区间未校正多重比较，不将三轮当独立样本或报告尾延迟。
  两组各另跑一个独立完整计数环境，复用带同步 marker 的封存 rootfs，但工作区
  仍 live；核对全部注册/final/phase、各挂载容量和实验开关实际值，计数与计时
  分开，inclusive spans 不相加。入口与冻结证据保留 `.data/pc17/`，结果只进
  工程分析，不更新跨运行时用户表或合并旧批次。
- **普通 CLI 工作区快照入口快速对照：** 两组固定同一个已认证 prepared-rootfs
  selector 与物理 generation，仅比较 live Mutable 工作区和公开 CLI 认证的
  `--workspace-base-store STORE --workspace-base ID`。历史批次用当时的
  `pvisor cache prepare-workspace --workspace SOURCE --base-store STORE` 在计时外
  准备快照并单列费用。新部署可用 `SnapshotStore::prepare_workspace`，rootfs/workspace
  使用独立 store。快照组以所选固定
  generation 为唯一 Immutable lower 与 frozen baseline，apply target 保持
  独立 trial 工作区，fresh stage 在正常 RunLease 内创建，不冒充 execution restore。
  这是所有权/缓存资格与读观察、journal 语义的联合处理，不能单独归因 metadata cache。
  每组五个 fresh private Host/VM 环境，seeded 随机配对，每环境九操作三轮，
  主要指标为逐环境三轮七工具累计；Ready 包含 fresh Host+VM 启动并排除退出，
  worker 保持原任务时钟，stream_write 保留自身 fsync/close。2 vCPU/16 GiB、
  父预算 CPU0/1 两核及 swap0，WB=0、DAX=0、容量256、guest cache=1；
  新 DATA、只读 FLUSH 消除、标准负项 entry、两项 Core 缺失缓存及同次 OPEN
  资格复用全部关闭。保留唯一 Ready/Result、正常退出、terminal Session/Bundle、
  实际 selector/lower/baseline/live target、工具缓存、lower 隔离以及全部写文件和
  stream 字节检查，无安静期、干扰或全量清单门禁，保留全部有效慢样本。
  三轮不作为独立样本；5000 次环境块配对 bootstrap，32 个区间不校正多重比较，
  不报告尾延迟。两组各另跑一个独立逐工具计数环境，按冻结构造核对全部
  注册/final/phase、挂载实际开关、OPEN/READ/LOOKUP/GETATTR 与 Core/journal
  请求，inclusive spans 不相加。新制品、准备、harness 和失败留在 `.data/pw17-cli/`，
  不复用历史计时；结果仅进入工程分析，不更新跨运行时用户表。
- **目录 FD 缓存容量快速 A/B：** 复用封存输入对照的正常 Session/Overlay/VM 工程入口，
  固定 rootfs 与 workspace 均为真实 owned Immutable、workspace 使用 frozen baseline，
  同一 host/0045 固件，仅将有界 native directory-FD cache 容量设为 256 / 1024。
  每组五个 fresh 环境、每环境原九操作三轮，同轮随机配对；WB=0、DAX=0，
  Ready 排除工具与退出，逐环境三轮七工具累计另列，不将三轮作为独立样本。
  无干扰/安静期/全量清单门禁，保留慢有效样本及原有完整字节、Bundle、lower 隔离校验。
  profiling 关闭的计时与每组一个环境的完整逐工具计数分批，核对实际容量、cache miss、
  eviction、OPEN/READ/LOOKUP/GETATTR 与 Core 查询，不从减少计数直接推算耗时。
  入口 `filesystem_cache_capacity.py`；ATIME 的 read→statx 请求掩码因果探针属于独立
  B-FS-DIAG，只说明属性失效机制；工程结果进入设计分析，不改变跨运行时用户表。
- **Immutable 物理 lower 负项快速 A/B：** 同一新 host/0045 固件、相同封存输入与
  256 容量 directory-FD cache，显式关闭/开启 `PVISOR_IMMUTABLE_LOWER_NEGATIVE_CACHE`。
  仅保存 eligible Immutable 物理层的 MissingLeaf 及其父身份；仍逐次检查 upper、
  whiteout、opaque、策略、读观察与后续 lower，不缓存合并视图不存在、错误或
  UnavailableParent。每组五个 fresh VM、九操作三轮，WB=0/DAX=0、Ready 排除退出，
  沿用上一快速 A/B 的隔离/字节校验、随机配对、无干扰/清单门禁与全部有效慢样本。
  同一入口的显式 variants 定义只改变该缓存开关，独立 N1 计数核对实际开关、负命中、
  物理查询、普通 OPEN/READ/LOOKUP，五环境配对区间和新增回归只进入设计分析。
- **Immutable regular lower 属性期限快速 A/B：** 固定上述 owned inputs、容量 256、
  负缓存关闭、WB=0/DAX=0，显式关闭/开启 `PVISOR_VM_FS_IMMUTABLE_ATTR_CACHE`。
  只对全部 lower Immutable、LinuxComplete、实际命中单硬链接 regular lower 的普通
  LOOKUP/无 FH GETATTR 响应延长 attr TTL；entry TTL、upper、Mutable、目录、符号链接、
  多硬链接和 FH 属性保持原超时。沿用已有 upper 独占变更契约及 READ 后 ATIME、guest
  mutation 失效。先完成真实 guest copy-up/硬链接/替换/属性变更一致性探针，再运行每组
  五环境、九操作三轮的随机配对；Ready 和 worker 排除退出，无干扰或清单门禁。
  正式计时与独立 N1 全阶段计数分开，检查实际开关、GETATTR/LOOKUP/OPEN/READ 与
  Core 查询。只进入工程设计分析，不改变默认开关或用户跨运行时表。
  该候选已因 O_PATH hardlink source 的 nlink 陈旧被拒绝并撤除；只保留独立诊断及
  `.data/` 冻结制品，没有正式工具时间，不应以当前产品制品调用此旧开关。
- **独占 upper 物理不存在缓存快速 A/B：** 固定 owned Immutable rootfs/workspace、
  容量 256、lower 负缓存关闭、WB=0/DAX=0，仅切换
  `PVISOR_VM_FS_EXCLUSIVE_UPPER_ABSENCE_CACHE=0|1`。借助 VM 已有独占 upper
  namespace 及稳定物理祖先契约，在连续只读 epoch 内缓存物理 upper 的 MissingLeaf /
  UnavailableParent 与完整父证明；不缓存 Entry、错误、merged winner、whiteout、
  opaque、权限或 journal 决策。每个 write_operation 获得独占锁后禁用并清空，Drop
  再清空后恢复，覆盖失败及部分 mutation；journal 与 upper 重叠不能启用。
  默认关闭，Core/host 通用路径不推断此所有权。先运行定向语义测试与新环境预检，再
  五环境每臂随机配对、九操作三轮，Ready/worker 排除退出，无干扰/安静期/全量清单
  门禁，保留全部有效慢样本和输出、Bundle、lower、完整字节校验。独立 N1 计数核对
  实际开关、命中/清空/失效、OPEN/READ/LOOKUP/GETATTR 与 Core 查询；不改变 guest
  TTL、数据页、WB 或 DAX，工程结果不更新用户跨运行时表。
- **Immutable local 只读 FLUSH 消除快速 A/B：** 固定 owned Immutable rootfs/workspace、
  容量 256、lower/upper 不存在缓存关闭、WB=0/DAX=0，同一新 host 与新固件仅切换
  `PVISOR_VM_FS_READONLY_FLUSH_ELISION=0|1`。连接 bit 43 协商后仅对合格的本地
  Immutable 只读句柄设置 FOPEN bit 29；guest 保留写同步与错误检查，再省略 backend
  FLUSH。可写、upper、Mutable、原生 FD 位于远程/未知文件系统、未标记句柄仍走原路径；不改变页缓存、TTL、
  OPEN 或 RELEASE 语义。先做 guest 只读/写入/错误与兼容性预检，再每臂五个 fresh VM、
  九操作三轮随机配对，Ready/worker 排除退出，无安静/干扰/全量清单门禁，保留全部
  有效慢样本及完整原有校验。独立 N1 诊断逐挂载核对实际开关，检查消除的 FLUSH 与
  OPEN/READ/RELEASE、Core 查询，完整注册/final/phase 覆盖；结果仅进入工程分析。
- **Immutable lower 独立数据映射快速 A/B：** 回答独立 lower 数据 inode、固定 EOF 与
  跨 OPEN 页复用能否减少驻留工具 READ 并改善耗时。同一新 host/0047 固件仅切换
  `PVISOR_VM_FS_LOWER_DATA_CACHE=0|1`；两组均为 owned Immutable rootfs/workspace、
  frozen baseline、容量 256、WB=0/DAX=0，并关闭两项缺失缓存及只读 FLUSH 消除。
  普通 OPEN 的 Core/策略/journal/native 绑定保留；新 bit 44/OPEN bit 28 给出稳定
  connection-local lower 对象 ID 和固定 size，guest 为合格只读对象分离 data mapping，
  upper/Mutable/多硬链接/不合格句柄保留原路径。对象 ID 表有界且会话内不复用含义；
  实际协商会话暂拒绝快照，不从 Immutable 元数据资格推导数据页安全。
  原 review-pages 四个 oracle 不变，候选须消除其失败；新增真实 guest cross-fd、
  mmap/COW、非页齐 EOF、truncate、rename/unlink、关闭与回退用例，记录既有
  fd 属性/copy_file_range 边界。通过候选正确性后每臂五个 fresh VM、九操作三轮，
  seeded 随机配对，Ready/worker 排除退出，无安静/干扰/全量清单门禁，保留全部
  有效慢样本与原有完整校验。另以 N1 独立逐工具计数核对实际协商、对象 ID 注册/
  复用、OPEN/READ/GETATTR/FLUSH/RELEASE 与全部注册/final/phase 完整性。
- **数据页缓存与只读 FLUSH 的四臂组合：** 同一冻结 host/0047 固件比较
  两项全关、仅 data、仅 FLUSH、两者开启的完整 2×2 组合；显式
  `treatment_design=lower-data-local-flush-factorial`，只有这两项开关变化，
  容量 256、两项缺失缓存关闭、WB=0、DAX=0、owned Immutable 输入与
  frozen baseline 相同。预先指定全关→两者、FLUSH→两者、data→两者三个
  主要对照，补充全关→各单项，共五个对照各 32 个指标，不从旧批次相加收益。
  先用组合配置运行现有数据/整页/关闭/ATIME oracle，再每臂五个新环境，
  每环境九操作三轮，固定种子块内随机交替；Ready 和 worker 排除退出，
  无干扰、安静期和全量清单门禁，保留全部有效慢样本与原有完整校验。
  以五个环境块配对 bootstrap，三轮不当独立样本，主要三轮七工具累计
  和逐轮单项分别报告区间，未校正多重比较。另每臂一个独立计数环境，
  逐设备严格核对两项实际协商 0/1、两项 Core 缓存为 0、全部 final/phase，
  检查 READ、FLUSH 与剩余 OPEN/RELEASE；结果仅进入工程分析。
- **普通 CLI 数据页与只读 FLUSH 四臂对照：** 在真实 `pvisor run`、fresh Host、
  native runner 路径中复用同一已验证 CLI/0047 制品与已认证的 rootfs/workspace
  固定 generation，比较 DATA/只读 FLUSH 的 00、10、01、11。所有条件都使用
  workspace frozen baseline 和独立 live apply target，不改变来源或重新封存；
  已有准备成本仅引用原始收据，旧批次耗时不导入。SQ、标准负项 entry、两项
  Core 缺失缓存、WB、DAX 全0，guest cache=1、目录 FD 容量256。guest 2 vCPU/
  16 GiB、父预算 CPU0/1 两核 quota、16 GiB/swap0，独立私有 namespace/Host。
  每组五个 fresh 环境，每环境九操作三轮，固定种子按环境块随机交替。预定三个
  主要三轮七工具累计对照为 00→11、01→11、10→11，补充 00→10、00→01；
  每个对照保留32指标、五对原值与5000次环境块配对 bootstrap，区间不作多重
  比较校正，三轮不作独立样本。Ready 包含 fresh Host+VM 并排除退出，worker
  保持原时钟，stream_write 保留自身 fsync/close。先每组一个真实 CLI 正确性
  预检，保留正常退出、唯一 Ready/Result、terminal Session/Bundle、来源 receipt、
  lower/cache 隔离及全部写/stream 字节检查；不放宽已有 fd/mmap/copy-up oracle。
  无安静期、干扰或每轮全量清单门禁，保留全部有效慢样本。另每组一个独立计数
  环境，按源码构造库存核对全部注册/final/phase 与每挂载 DATA/FLUSH 实际协商，
  核对减少的 READ/FLUSH 与剩余 OPEN/RELEASE、GETATTR、Core 查询；计数不作
  耗时或磁盘 I/O 归因。原始制品关联与新测量保留 `.data/cdf17-cli/`，仅发布工程
  分析，不改用户跨运行时表，不据此默认开启候选或宣称未覆盖的对象语义已修复。
- **同次 OPEN 资格查询复用快速对照：** 回答 DATA 与只读 FLUSH 同时启用后，
  复用同一实际 native FD 的资格证据能否改善普通工具耗时。新冻结 host 与既有
  0047 固件仅切换 `PVISOR_VM_FS_SHARED_OPEN_QUALIFICATION=0|1`；DATA=1、
  只读 FLUSH=1、标准负项及两项 Core 缺失缓存=0、容量256、WB=0、DAX=0，
  两组均为 owned Immutable rootfs/workspace 与 frozen workspace baseline。
  原 Core/策略/journal/native OPEN、FD lease、第二次 backend 检查及对象 ID/EOF
  约束保留；证据只在本次调用栈传递，不跨 OPEN 缓存授权。先保留原整页、数据、
  close、ATIME、负项及 exclusion 真实 guest oracle，并检查单项能力和旧 peer 回退。
  正式每臂五个 fresh 环境、九操作三轮，seeded 随机配对；Ready/worker 排除退出，
  无安静/干扰/全量清单门禁，保留全部有效慢样本及原字节/Bundle/lower 校验。
  主要指标是逐环境三轮七工具累计，5000次环境块配对 bootstrap；三轮不当独立样本，
  单项区间未校正多重比较。另每臂 N1 独立计数，按真实构造核对完整实例库存、
  注册/final/phase、挂载实际开关及四类 native 资格查询尝试（含显式零）。
  查询调用点减少不是整条 OPEN 的 syscall 数；两臂内部 `open` span 边界不同，
  不直接比较或相加，使用完整 RPC/worker 时钟。入口 `filesystem_cache_capacity.py`，
  冻结制品和原始证据保留 `.data/sq17*/`，结果只进入工程分析，不改用户性能表。
- **标准负项 entry 缓存快速对照：** 同一冻结 host 与既有 0047 固件，仅切换
  `PVISOR_VM_FS_NEGATIVE_ENTRY_CACHE=0|1`；DATA=1、只读 FLUSH=1、容量 256、
  两项 Core 缺失缓存关闭、WB=0、DAX=0、owned Immutable rootfs/workspace 与
  frozen baseline 相同。候选只把成功受检且完成缺失观察的 merged absence
  返回为标准 `nodeid=0`、entry TTL 1 秒，不延长正项或属性 TTL；未知错误、
  Mutable、远端投影、非默认策略及未满足独占命名空间契约的路径不启用。
  固定 exclusion 与 synthetic 路径按祖先、路径自身及子树保留原查询；只有无关
  路径可缓存受检缺失，不能因普通 rootfs 的 Host 控制目录隐藏规则关闭整个 owner。
  先以真实 guest 重复同名缺失、TTL 到期、create/mkdir/symlink/link/rename、
  父目录移动、失败修改、权限、并发及 Mutable 外部创建验证可见性与请求减少，
  另验证 exclusion 已有文件不可见、创建仍拒绝、缺失祖先保留原查询及允许的兄弟路径。
  不改原有数据/关闭/ATIME oracle。正确性通过后每臂五个 fresh 环境、九操作
  三轮，seeded 随机配对；Ready/worker 排除退出，无安静/干扰/清单门禁，
  保留全部有效慢样本与原有字节/Bundle/lower 校验。以五个环境块做配对
  bootstrap，主要指标为三轮七工具累计，单项区间未作多重比较校正。
  另每臂 N1 独立计数，核对 mounted owner 的 actual 资格/负项回复、两项已协商
  能力与全部注册/final/phase；不把 debug/profile 时间混入性能，不合并旧批次。
- **普通 CLI 标准负项 entry 快速对照：** 固定只读 FLUSH=1、DATA=0，
  仅切换 `PVISOR_VM_FS_NEGATIVE_ENTRY_CACHE=0|1`，验证真实 CLI 的 npm 缺项
  查询减少是否改善三轮七工具累计。两组使用相同已验证 release/0047 固件、
  已认证 prepared rootfs/workspace generation、frozen baseline 与独立 live apply
  target；引用原构建、准备及源摘要，不重新导入或混入旧批次计时。
  Core 两项缺失缓存、SQ、WB、DAX 全0，guest cache=1、目录 FD 容量256。
  负项资格、权限/别名、exclusion/synthetic 路径与修改失效契约保持，不延长属性
  或正项 TTL，不把任意缺失或其他 errno 当作可缓存 ENOENT。
  每组五个 fresh private Host/VM 环境、九操作三轮，按环境块 seeded 随机配对；
  唯一主要指标为逐环境三轮七工具累计，保留全部32指标与五对原值，5000次
  环境块配对 bootstrap、区间不校正多重比较，三轮不作独立样本。
  Ready 包含 fresh Host+VM 并排除退出，worker 保持原时钟，stream_write
  保留自身 fsync/close。每组另跑一个正确性预检和一个独立计数环境，保留正常
  退出、唯一 Ready/Result、terminal Session/Bundle、两来源 selector/receipt、
  lower/cache 隔离及全部写/stream 字节检查；核对每挂载 NE requested/enabled、
  DATA0/FLUSH1、完整注册/final/phase、LOOKUP/GETATTR/OPEN/READ/FLUSH/
  RELEASE 与 Core 缺项/父叶查询。LOOKUP 不等于 ENOENT，miss 不等于唯一名字，
  计数不解释为磁盘 I/O 或耗时份额。无安静期、干扰或每轮全量清单门禁，保留
  全部有效慢样本；原始证据在 `.data/cne17-cli/`，仅更新工程分析，不改用户表。
- **普通 CLI 封存输入的自动只读 FLUSH 快速对照：** 同一新 CLI release、0047
  固件及已认证 prepared rootfs/workspace generation，比较显式
  `PVISOR_VM_FS_READONLY_FLUSH_ELISION=0` 与该变量真正缺省。候选仅在已持有
  匹配 opaque prepared-rootfs owner、fresh 且不支持执行捕获/恢复的 runtime
  native child 中补默认；普通路径、仅 SDK `with_rootfs_base`、一般 Immutable
  share 的默认及 checkpoint 合同保持。明确0、非法值及旧 peer 回退分别核对，
  不通过全局环境修改或扩大 Immutable 声明取得资格。
  固定 DATA、NE、SQ、两项 Core 缺项缓存、WB、DAX 全0，guest cache=1、
  目录 FD 容量256；同一 frozen baseline、独立 live apply target。引用既有公开
  输入准备收据，新构建与新时序独立记录，不导入旧批次样本或相加收益。
  每臂五个 fresh private Host/VM、九操作三轮，seeded 环境块随机配对；唯一
  主要指标为三轮七工具累计，32个未校正95%区间、5000次环境块配对 bootstrap。
  Ready 包含 fresh Host+VM 并排除退出，worker 保留原时钟及 stream 自身
  fsync/close。各臂另一个正确性预检和独立计数环境，核对 caller 的变量真缺省、
  owner 的 requested/enabled/marked OPEN、全部注册/final/phase 和协议请求；
  profile 不计入性能。保留正常退出、唯一 Ready/Result、terminal Session/Bundle、
  selector/baseline receipt、lower/cache 隔离及全部写/stream 字节校验，无安静期、
  干扰或每轮全量清单门禁，保留全部有效慢样本。证据在 `.data/af17-cli/`，
  结果仅进入工程分析，不改用户跨运行时表。
- **新增独立 kernel-cache 实验：** `kernel_cache_runner.py` / `kernel_cache_driver.rs`，同一冻结 release 制品 native、legacy-writable（immutable 物理缓存开启，默认 1s）、metadata-writable60s、metadata-readonly60s、metadata-and-data-readonly60s；2048/32 half-deep、全字节验证、3 warmups/30 seed-shuffled samples、CPU 0,1；hot、legacy-TTL-expired/extended-TTL-warm、single-pass readsearch、verified git/rg 与 startup/mount/task/unmount。 全部 native/lower/upper/work 使用相同 private user/mount/PID namespace 的真正 noatime tmpfs backing；保留 mountinfo、past-atime 读验证、监督/终止回执；旧 Btrfs/future-atime kernel-cache 批次未验收，只作历史诊断，raw 保留且不可拼接。writable 必须保留 fusectl abort guard；独占 fresh upper/work、稳定 immutable lower，无 journal/preimage/metrics/custom policy/exclusions；KEEP_CACHE 只在两种 readonly 条件间归因。报告 `benchmark/pvisor/KERNEL_CACHE_REPORT.md` 仅属 Linux HOST API 工程实验，不代表 pvisor run/VM/review guarantees。
- **历史入口：** `filesystem_ab.py`、`filesystem_stage_durability.py`、`filesystem_lazy_ab.py`、`immutable_lower_cache.py`（同一 release 二进制 native/mutable/immutable-cache-off/on，独占 immutable lower，真实 host FUSE 的 hot/TTL-expiry 重复 metadata/open/read、readsearch 与 upper 正确性；无 journal，排除 review；工程报告 `benchmark/pvisor/IMMUTABLE_LOWER_CACHE_REPORT.md`）。

- **宿主请求结果复用对照：** `host_hotpath_ab.py` / `host_hotpath_driver.rs`；从当前源码冻结两份 release，仅恢复保存的优化前 `core.rs`、`service.rs`、`fs.rs` 为基线，其他修改保持一致。真实 macOS FSKit 挂载，Immutable/no-journal 与 Mutable/compact 两个独立配置，每格 3 次预热、30 个 seeded 随机配对、新 upper/work，测首次/重复 stat、小文件 append/truncate open、mkdir/FIFO/symlink。逐项验证结果、完整 lower 清单、compact 观察和正常卸载；保留全部有效慢值和失败，不作事后剔除。使用阶段时钟而非命令整体耗时，报告配对 bootstrap 95% CI 并检查分布；profile 诊断独立运行，不混入正式计时。报告留在 `benchmark/pvisor/HOST_HOTPATH_REPORT.md`，不外推 Linux、VM、冷磁盘或整个 Agent 任务。
  FSKit 不可用时，`host_hotpath_phase_ab.py` / `host_hotpath_probe.rs` 独立测实际私有适配器的 LOOKUP、无句柄 GETATTR、写 OPEN 与创建回调：两份冻结源码插入同一仅测试 probe 和 fuser ReplySender 导出，回复只检查成功，不经过内核或调度队列；其余配对、校验和分布规则相同。阶段计时使用 Rust Instant，排除初始化、退出、最终校验；与真实挂载失败或其他批次不合并。
  单写 stage 清理复测通过 `--before` 恢复清理前的 Core、service、legacy journal 和宿主适配器四份源码，其他源码相同。另插入相同的 `host_cleanup_probe.rs`，测 4096 次热 GETATTR、128/2048 项目录（四分之一 whiteout）的快照、未加载/已加载子 inode 的关闭回收；校验完整名称、回收映射和已有节点存活。沿用两个配置、3 次预热/30 随机配对、完整输入与输出校验、独立 profile、全部慢值及失败保留和配对 bootstrap 规则，不归因于此前的请求复用优化，也不代表 VM 路径。

- **宿主 copy-up 调度对照：** `host_copy_up_ab.py` / `host_copy_up_driver.rs`；从同一工作树冻结两份 release 源码，只撤销/保留宿主调度和 prepared copy-up 改动。macOS FSKit，同一 APFS lower，1 GiB 非稀疏固定数据、64 个独立 metadata 路径，关闭日志与 compact strict 日志分别成条件；3 次预热、30 个随机配对轮次。观察实际临时文件后立即测首次 stat 与 64-path metadata，另测 writable-open 完成和空闲 metadata；完整 upper/lower 内容、基线观察和卸载校验。任何错误、未命中复制窗口或检测到构建/测试干扰使批次失败；保留慢有效样本，不外推 Linux、冷磁盘、并发吞吐或整个 staged 任务。报告和加工 CSV 留在 `benchmark/pvisor/`，原始证据在 `.data/`。

- **读队列与 journal 锁对照：** `host_read_journal_ab.py` / `host_read_journal_driver.rs`；冻结同一源码，仅撤销/保留读调度与指纹锁改动。macOS FSKit 的实际部分 copy-up 窗口中并发测只读 OPEN、已打开描述符 READ、OPENDIR，关闭日志、legacy 与 compact strict 分条件；另以共享 Core 的真实 1 GiB 原生文件指纹计算测 unrelated journal 观测，legacy/compact 独立成批。原生文件访问时间变化证明首次读已发生，开始探测时哈希线程必须仍在运行，不人工延迟。每格 3 次预热、30 个 seeded 随机配对样本，空闲对照、完整内容/观察/卸载和干扰门禁、配对 bootstrap 95% CI；不合并复制与哈希条件，不宣称冷磁盘、Linux、VM、吞吐或端到端工具收益。报告/加工 CSV 在 `benchmark/pvisor/`，原始来源和失败在 `.data/`。

- **Linux staged 空闲调度对照：** 使用 `reference_baselines.run_trial` 的原 task timer，以冻结的 coordinator/namespace helper 随机配对同源码基线与仅修改 host dispatch 的候选，API/README 和私有测试同步更新。CPU 0,1、整父组两核 quota / 16 GiB / swap 0，Btrfs 热宿主缓存、相同空工具缓存与 Python bytecode 策略；每样本独立 user/mount/PID namespace、owned pivot_root 和 Host listener，namespace/输入准备不计时。3 warmups、30 配对轮次、完整七工具输出/Run Bundle/宿主隔离/upper 字节校验、前后输入清单与外部 0.5 s 构建/测试干扰门禁。插桩关闭、保留有效慢样本，5,000 次配对 bootstrap，分离簇不作整体排名。raw helper、冻结源码、制品和失败/中间尝试保留 `.data/`；整理 CSV 与结论仅进入 `lab-notes/filesystem-performance-analysis.md#host-idle-dispatch`。不作为 hyperfine 数据，也不与跨运行时用户批次或 macOS/VM 结果合并。

- **Linux VM worker 调度对照：** 同一冻结源码的三版本配对：撤销 `65e65c93`/`09bd1d59` 的优化前版本、保留当前优化与 host 修复的基线、仅修改 VM worker 调度/私有测试及 README 的候选。每版本 3 warmups、30 个随机同轮样本；独立 namespace、owned pivot_root、fresh VM/Host listener，整父组 CPU 0,1 / quota 两核 / 16 GiB / swap 0，同 B-FS-TOOLS 七工具及输入、缓存、逐字节 upper、宿主隔离与干扰门禁。使用原 reference timer，profiling 关闭；与当前基线的差异用于候选归因，优化前版本只用于同批恢复程度对照。5,000 次配对 bootstrap，分离簇不报整体排名；各候选批次独立保留，只发布通过门禁的最终制品，不合并样本。原始 helper、冻结源码、构建和诊断在 `.data/`，加工 CSV 与结果仅进入 `lab-notes/filesystem-performance-analysis.md#vm-completion-dispatch`，不重算跨运行时用户表，不外推 macOS、冷磁盘或并发吞吐。

- **不可变 share 的 DAX 开关对照：** 准备同一优化制品、固件和物理不可变输入，执行平衡随机配对。两组均通过公开 VM API 建立只读 DAX-capable share 和 128 MiB 窗口，仅 guest 挂载选项 `dax=never` / `dax=inode` 不同；statx 必须验证实际 DAX 属性。宿主热缓存、新 guest、独占 rootfs upper/work；完整 VM 组 CPU 0,1、两核 quota、2 GiB、swap 0，guest 2 vCPU/512 MiB。探针测独立 64 MiB 文件的顺序读取、双线程读取和 mmap 页遍历，以及 128×64 KiB 小文件 open/read/close、2,048 路径 metadata；首次数据访问与 guest 内重复访问分列，全量内容验证在阶段计时之外。小文件组有超过窗口容量的映射，保留其正常回收成本。确认性对照要求各组 3 次预热、30 个预先随机平衡配对，共 60 个正式 VM；5,000 次配对 bootstrap，先检查分布，保留有效慢样本，不报告 P99。校验错误、输入/制品变化、非零退出、预算不符、OOM 或外部构建/测试干扰使批次失败；报告失败和剔除数。冻结 harness、源码、制品、全部日志与样本在 `.data/`，加工表和 CSV 为工程报告；不将只读 share 的结果外推到 CLI 可写 workspace、启动退化或磁盘冷缓存。

- **guest 写合并开关对照：** 同一冻结的直接队列 GNU release/gateway 制品，仅切换宿主 runner 的 `PVISOR_VM_FS_WRITEBACK=1` / `0`，由专用 worker 恢复并校验原环境。Linux VM 的 rootfs/workspace 均无 DAX 窗口；与 B-FS-TOOLS 相同的七项操作、完整任务和校验，整父组 CPU 0,1、两核 quota、16 GiB、swap 0，guest 2 vCPU/16 GiB。热宿主缓存、每次私有 namespace/pivot_root、独立工作区与工具缓存；每臂 3 warmups、30 个 seeded 随机配对，共 60 个正式任务。输入与制品摘要、完整 upper 字节、Run Bundle、正常退出、预算和外部构建/测试门禁通过后才能发布；保留慢有效样本，分离簇不给整体排名，5,000 次配对 bootstrap，不报告 P95/P99。原始及冻结执行入口保留 `.data/writeback-ab-*` 与 `.data/writeback-quick-*`；工程表和 CSV 进入 `lab-notes/filesystem-performance-analysis.md#writeback-ab`，生产默认值和跨运行时用户表不由该开关实验改写。

- **guest 目录镜像与惰性 OPEN：** `guest_cache.py`，同一冻结 release CLI/SDK 和固件切换 `PVISOR_VM_GUEST_CACHE=0/1`，writeback 固定关闭。普通 `--safe` CLI 工作区与 SDK 显式 Immutable lower 独立成批；2 vCPU/4096 MiB、热宿主输入、新 VM/upper、3 warmups/30 seeded 随机配对。分列 2048 路径首次/重复 stat、深目录 stat、目录枚举、64 MiB 读取、1000 次热 open/fstat 与 open/read、宽目录单文件访问及 1.3s 空闲后 stat。校验全部数据、退出/Bundle 和输入不变，保留全部有效慢样本，配对 bootstrap 95% CI、先检查分布，不报告 P99。独立 B-FS-DIAG 运行用 prime-only 差分核对 READINDEX/OPEN/GETATTR 等请求，不把 profiling 耗时混入正式样本；声明资格、TTL 和跨文件数据缓存策略差异，不将 SDK 不可变 share 外推到普通 CLI 或整个 Agent。报告、来源、失败和完整数据保留 `.data/guest-cache-*`。修复预取退化时，使用 `--baseline-firmware` 在同一 CLI/SDK/payload 下比较旧/新固件，两臂 guest cache 均为 1，仍采用相同的随机配对、分布与校验规则。自适应预取由 `guest_cache_adaptive.py` 同批比较原始预取、仅枚举加载和候选三种固件（均 cache=1），增加宽目录两文件、32 随机文件、32 跨步文件及全量连续 stat，检验利用率门槛和恢复程度；预算、30 配对轮次、独立计数和校验规则相同。

- **下沉与跨文件写回整体收益：** `guest_lowering_writeback.py`，Apple Silicon/HVF，同一冻结 CLI/SDK、guest 和固件，`PVISOR_VM_GUEST_CACHE=0/1` × `PVISOR_VM_FS_WRITEBACK=0/1` 四臂；普通 `--safe` CLI 与 SDK Immutable share 分列。每 VM 2 vCPU/4096 MiB，热宿主输入、fresh VM/upper，3 warmups/30 seeded 随机配对；沿用目录镜像的 17 个元数据/读阶段，追加 defer、tiny、16 MiB boundary、24 MiB pressure、重复覆盖、单 fd 小块流写及逐文件 fsync。连续测写循环、syncfs 和两者总耗时，另记含启动/验证/收尾的任务完成时间。补充派生统计可先在每个任务内合计七个写阶段，再作配对分布；不得相加中位数或百分比，也不代表真实 Agent 权重。全部字节由 guest 与 host 校验；正常退出和 CLI Bundle 必须通过，输入/制品/harness 前后验摘要；成功 stage 经逐成员校验后压缩保留，失败现场不清理。无 host CPU affinity/cgroup 或无外部干扰保证，不剔除慢有效样本；各 cohort 内配对 bootstrap 5000 次，分离分布不作整体排名，不报告 P99。另跑 B-FS-DIAG 的独立 fresh VM 请求数与 prime-only 差分，不混入计时。技术报告/CSV 留在 `benchmark/pvisor/`，不能据此推断完整 Agent 或跨容器排名。执行时可用 `lowering_writeback_guard.py` 加入 5 GiB 启动余量和 1 GiB 运行保护线；源代码、参数及每 0.2s 的磁盘观测随批次保留，触线整批失败，不补跑或拼接样本。

### B-FS-DIAG：文件系统请求成本分解 {#b-fs-diag}

- **JSON 入口状态：** 未准备 [filesystem/diagnostic.json](filesystem/diagnostic.json)（拒绝测量）。

- **guest writeback 流水诊断：** `benchmark/filesystem/guest_writeback_pipeline.py`，
  同一冻结 SDK host/guest 以旧 0047 与新 0048 固件分别开启 WB，关闭 host 写缓存与 DAX。
  只在独立诊断中用 LD_PRELOAD 将文件 A 的首次 backing pwrite 延迟 1.5s；guest 在
  A close 后 200ms 写文件 B，以宿主单调时钟记录 A/B backing 写入开始、完成。
  核查真实拦截、全部字节、正常退出，判断 B 是否在 A 完成前到达 backing；保留未命中
  和失败，不作为性能时钟、吞吐或真实设备延迟结论。执行过程保留收据，
  原始源码、制品摘要和日志在独立 `.data/guest-writeback-pipeline-*`。
  0049 后续用同一 payload/延迟与新冻结 SDK host，再以 0048/0049 各 WB=1
  独立复核，检查放大合批提示后仍能推进后续文件；不复用旧事件或混作性能样本。
- **角色：** diagnostic
- **Motivation：** 定位 FUSE 传输、OverlayCore、持久化、内容指纹和缓存路径的成本。
- **大 WRITE 内存失败定位：** `guest_writeback_memory.py` 对失败批次冻结的
  plan001、同 SDK host、同512 MiB guest/2 GiB父组和全部三轮做独立复现；
  只在128 MiB同步前及操作错误时读取guest meminfo/buddyinfo与klogctl。
  五个fresh复现上限，首次失败后停止，保留所有尝试、源码/制品及实际调用入口；
  不扩大RAM、不dropcache、不减少校验，也不把插桩时钟当正式性能数据。
- **想要的结论：** 请求与 inclusive span 的成本分解，不能相加为精确归因，不作为用户性能数据。
- **同次 OPEN 资格复用计数：** 在上述 SQ0/1 的独立 N1 owned-input 环境中，
  固定 DATA/FLUSH=1、负项/Core 缺失缓存=0、WB0/DAX0、容量256。按真实 SDK
  构造预先确定实例库存，逐一校验注册与唯一 final、每挂载54 token及全部工具区间。
  分挂载/工具统计 F_GETFL、metadata、statx、fstatfs 的实际查询尝试，包含显式零和
  不合格回退，同时保留普通 OPEN/READ/FLUSH/RELEASE 与 Core 查询。分类入口和
  receipt hit/miss 标签不是额外 syscall；不从合格路径7→3推算整组耗时。共享分支
  将 DATA 资格移入既有 `open` span，该 span 两臂边界不同，只能用完整 RPC/worker
  边界核对性能。原始日志和分析在独立 `.data/sq17*/`，不混入 profile-off 时钟。
- **标准 FUSE 负项入口诊断：** 在独立 fresh 环境复用冻结的 owned-input
  组合配置（data=1、readonly FLUSH=1、WB=0、DAX=0、容量 256，两项 Core
  缺失缓存关闭），保留九操作三轮及原有校验，显式开启现有 server debug 日志。
  按同步阶段统计 LOOKUP 的成功、ENOENT、其他错误及 parent/name 重复；多连接
  unique 碰撞或缺少归属时单列歧义，不把总 LOOKUP 或物理 missing 当作重复负项。
  该 N1 只决定标准 nodeid=0/entry_timeout 候选是否值得实验，日志耗时不进入性能表，
  不改变 TTL 或所有权声明，原始日志与分析保存在独立 `.data/`。
- **真实 guest 一致性补充：** `guest_metadata_case` / `guest_metadata_guest` 的
  `review-pages` 比较旧 lower fd 与 copy-up 后 upper fd 在整页写后的内容；
  `review-attrs` 比较自然 stat、强制同步属性和旧 fd，覆盖属性变更、硬链接、替换及重建。
  `atime` 按请求 mask 区分首次 host READ 和同 fd 缓存读后的 GETATTR。各模式独立 fresh
  VM，保留每个 case 与失败；仅诊断语义和请求机制，不能作为工具耗时或全面正确性证明。
- **只读 FLUSH 诊断：** `filesystem_cache_capacity.py` 的独立 profiles 模式，
  同新 host/固件切换 `PVISOR_VM_FS_READONLY_FLUSH_ELISION=0|1`，固定 WB=0、DAX=0、
  容量 256 与 lower/upper 负项缓存关闭。每臂 N1、九操作三轮，同步 token 包围原有
  `checked()` 及校验；逐设备 overlay 的 `readonly_flush_elision_enabled` 必须显式为
  0/1，两项 Core 开关必须显式为 0，并检查全部实例final及54个token。保留原始
  FLUSH/OPEN/READ/RELEASE，不能把诊断时间当工具性能或跨组件相加精确归因。
- **Kernel-cache 诊断入口：** `kernel_cache_runner.py --profiles`；每个 count case 使用独立 fresh mount，记录 warm priming 与操作的完整请求总数，另测 prime-only 以分离 warm 增量。源码推导 expected instances（包括 notifier 是否创建 profile），核查全部 PID/component/instance 的唯一 final record，不能固定忽略额外线程实例；任何缺失/额外实例或失败都拒绝。诊断耗时绝不进入正式 distribution。
- **实验设计：** 独立诊断批次，直通 FUSE 仅为不含暂存语义的下限；插桩计时与正式性能采样分开。`immutable_lower_cache.py --profiles` 保留每个 PID/component/instance 的所有累计 records，以各实例 final record 比较 physical parent/leaf stats 和 cache hits/misses/evictions；inclusive spans 不相加。真实 mount 若被拒绝，保留失败并仅以明确标记的 core 机制实验补充，不替代 FUSE 结果。
- **历史入口：** `filesystem_fuse_ab.py`、`filesystem_stage_ab.py`、`filesystem_kernel_probe.py`、`filesystem_exec_probe.py`、`filesystem_counters.py`、`filesystem_diagnostic.py`、`immutable_lower_cache.py --profiles`。`filesystem_stage_durability.py --profiles` 也服务此诊断条目；不开启 profile 时服务 B-FS-ENG。`filesystem_exec_probe.py` 在新 VM 中比较相同可执行文件、loader 和全部动态库从 virtio-fs 与匿名 RAM 执行；两组都先复制并校验所有输入、传递相同 fd，避免将准备成本混入 exec。准备来源分为原始文件和独立副本：前者预热原 inode，后者从工作区独立 inode 读入相同字节，保留原工具文件首次映射的机会；共同的 Python 准备仍会预热解释器及部分共享库，不能称为完全冷启动。首个 exec 与后续重复 exec 分开，且不由热路径的零差异否定首次映射成本。guest `/dev/shm` 保持 noexec，使用显式 executable memfd；不重挂载或放宽策略。独立 VM 的完整计数器包含相同准备与指定次数 exec，差异用于请求归因，不能当作完整 Agent 启动水位。

### B-OPENSANDBOX-ENG：本地兼容后端的就绪等待 {#b-opensandbox-eng}

- **JSON 入口状态：** 未准备 [startup/opensandbox.json](startup/opensandbox.json)（拒绝测量）。

- **角色：** engineering A/B。
- **Motivation：** 判断本地 pVisor OpenSandbox 后端是否能缩短 SDK 创建到可执行命令的等待。
- **想要的结论：** 在预备好的同 digest Ubuntu、1 CPU/512 MiB、同机 SDK 1.1.0 下，报告 native VM 与官方 Docker server 的就绪延迟分布、差异区间及失败；明确 native guest 或旧版同字节 execd 配置，不混合批次，不推断完整协议、网络策略、生产密度或隔离等级等价。
- **实验设计：** 服务与镜像预先准备，另列首个请求；固定种子随机交替，每臂至少 20 次新建沙箱。服务重启首个请求另用 20 次独立服务进程重启配对，不包含服务启动时间，也不称为磁盘冷缓存。计时 SDK create 返回，再单列首次命令完成时间；必须校验 stdout、私有文件及删除成功，完整保留失败，不剔除慢样本。所有请求相同资源/argv/环境，包含各后端实际 admission/readiness 与 SDK 开销。VM 的 cgroup 限额覆盖 VMM/supervisor，Docker 限额覆盖容器；这是各自本地部署配置，不能视为相同内核隔离或同等可用 guest RAM。无 Docker 基线时只能报告 native 单臂诊断。
- **历史入口：** `benchmark/opensandbox/run.py`；准备与原始数据范围见同目录 README。
- **低内存十请求突发对照：** 当前 pVisor native guest/performance 与固定 commit 的官方 OpenSandbox 1.1.0/rootless Docker，均经官方 SDK 1.1.0、同 digest Ubuntu 来源、每实例 1 CPU/128 MiB。每臂独立产品 slice 限 4 CPU、memory.high=1.5 GiB、memory.max=2 GiB、swap=0，包含 SDK/观察者、API 以及所有 VMM/supervisor 或 dockerd/containerd/shim/容器；私有 Docker 通过显式 socket 与 cgroup-parent 证明全树归属，不使用宿主默认 Docker。预先准备镜像和私有 Docker 数据，服务启动、镜像导入、transport 构造不计时；保留宿主页缓存。先独立预检 1/2/10 个请求，再 3 对预热、20 对固定种子随机交替的新服务进程，每条件同一 barrier 放行 10 个新实例，全部首命令/私有文件校验完成前保持实例存活。比较整批全部 create 返回、全部首命令完成及每请求时延，记录发起偏移、完整内存 current/peak/events、宿主余量与确认删除。每轮配对 bootstrap 95% CI，失败停止并保留，不剔除慢请求，不合并单臂诊断；任一 OOM/资源越界/归属错误使批次无效。运行前至少 6 GiB 可用，低于 4 GiB 或产品组超过 1.75 GiB 停止；一次仅运行一个产品组。Docker 限额约束容器，VM 限额包括宿主 VMM/supervisor，完整产品预算相同但隔离契约与可用 guest RAM 不等价，不外推容量上限、持续吞吐或网络策略兼容性。冻结制品、来源、配置、harness 与失败证据于 `.data/`，不进入用户 benchmark 页。

### B-SANDBOX-ENGINE-ENG：原生 guest 执行后端的启动与命令延迟 {#b-sandbox-engine-eng}

- **JSON 入口状态：** 未准备 [startup/sandbox_engine.json](startup/sandbox_engine.json)（拒绝测量）。

- **角色：** engineering A/B；完整证据保留 `benchmark/.data/sandbox-engine-*`，不进入用户 benchmark 页。
- **Motivation：** 判断以共享 Rust guest 引擎替代每 VM 官方 execd/envd 后，SDK 首次/稳态创建与命令完成是否改善。
- **想要的结论：** 同机、同预算、同 SDK 的旧制品/官方服务与新制品/原生引擎配对中位数差异、变化比例及 95% bootstrap 区间；OpenSandbox 与 E2B 分列，不外推 Docker 或完整协议性能。
- **实验设计：** 冻结已有 performance/musl 制品、源码收据及同 digest Ubuntu 来源模板；两臂使用同一共享压缩池、同文件系统、整棵 supervisor/VMM 进程树 1 CPU/512 MiB、同 guest 1 vCPU。固定 seed 随机交替两臂，3 对预检/预热和 20 对正式轮次；每臂每轮新启 API 进程，分别记录其首个请求与随后的稳态请求，每个请求创建全新 VM。排除镜像准备、API 进程启动及 OpenSandbox transport 对象构造；E2B 记录 SDK create 的实际完整调用口径。相同 argv/环境/命令，计时 create、创建后的首/次命令及同次 create→首条正确命令完成。校验 stdout、私有文件、实际 cgroup 上限及 GET 404 删除确认；失败完整保留，不剔除慢有效样本。记录宿主负载和并发任务，不更改全局策略或停止无关服务；分布分离时列出簇比例，不以单个 P50 掩盖。实现、启动服务和模板内容共同变化，结果只归因于完整产品路径，不声称纯 Rust/Go 语言或单一机制贡献。
- **历史入口：** `benchmark/opensandbox/engine_ab.py`；计时驱动与随机顺序、制品摘要、SDK/内核/亲和性和配对统计一并归档。

- **共享 VM 启动优化的同引擎对照：** 使用同一原生 guest 模板与压缩池、官方 OpenSandbox SDK 1.1.0、performance 构建和 1 CPU/512 MiB 预算，比较本轮 FD/checkpoint/早期标准流修复前后；不更换执行引擎或上游服务。基线从同份源码单独冻结，恢复串行全内容校验并撤下 pre-Rust 标准流 constructor；daemon 未调用的 CLI FD 预扩容按实际产品路径保持未接入。记录 vsock 条件导致的 checkpoint 路径跳过，不据 Session 阶段诊断推算 API 收益。3 对预热、20 对正式随机交替，每臂每轮新启独立 API，分别测首个和随后的新 VM 创建；计时 SDK create、首/次命令及同次 create→首命令完成，验证真实 stdout、私有文件、资源上限和删除 404。失败保留并使 cohort 无效，不剔除慢样本；冻结源/制品/模板/harness、SDK 依赖、亲和性、负载和配对 bootstrap 95% CI，结果仅存 `.data/` 工程分析，不混入 Docker 或更换引擎的历史批次。
- **daemon FD 预扩容接入对照：** 延续上述同引擎、同模板、SDK 与资源/采样/正确性协议，仅比较 native-supervisor 在 Tokio 之前是否调用现有 `VmExecutor::prepare_process`；两臂均保留 checkpoint 并行校验与 guest 早期标准流修复。冻结接入前后源码和 performance 制品，独立随机交替新批次，不合并先前未接入 daemon 的结果；首个/后续新建分别给出 SDK create 与 create→首命令的配对 bootstrap 95% CI，失败完整保留，原始证据留 `.data/`。

### B-OPENSANDBOX-BURST-DIAG：低内存预算下十请求突发 {#b-opensandbox-burst-diag}

- **JSON 入口状态：** 未准备 [startup/opensandbox_burst.json](startup/opensandbox_burst.json)；通用行计时未接线，本地诊断使用冻结在 `.data/` 的专用 harness。
- **角色：** diagnostic；原始证据与结论仅留 `.data/`，不进入用户 benchmark 页。
- **Motivation：** 回答当前 OpenSandbox 接口同时收到 10 个创建请求时，整批到可用/首命令完成需要多久，并确认小内存设置不会耗尽宿主内存。
- **想要的结论：** 分列每批全部 create 返回、全部首命令正确完成、每请求时延与发起偏移、实验 cgroup 内存峰值、宿主可用内存下界、失败和 OOM；只解释单机串行批次的突发场景，不作 A/B 加速、并发容量上限或吞吐排名。
- **实验设计：** 当前冻结 performance daemon、官方 SDK 1.1.0、同一预准备 native guest Ubuntu 模板和固件。每 VM 1 vCPU/128 MiB（包括 supervisor/VMM 的硬上限）；整个独立 delegated scope 限 4 CPU、memory.high=1.5 GiB、memory.max=2 GiB、swap=0，API admission 仅允许 10 个/1280 MiB，CPU 子配额总和 10 CPU 受父组 4 CPU 约束。先 1 个、2 个预检，再固定 5 批各 10 个；每批新起 API，以异步 barrier 同时放行已构造 transport 的 SDK create，完整记录实际发起偏移，API 启动不计时。创建完成后各自执行并校验独立文件与唯一 stdout，全部 VM 保持到共同完成点再删除，批间要求 inventory 空、子 cgroup 消失；全程采集 memory.current/peak/events、swap 与宿主 MemAvailable。开始时至少有 6 GiB 可用；运行中宿主低于 4 GiB、实验用量超过 1.75 GiB、任一请求失败或 OOM 即停止后续批次并清理本实验资源，失败完整保留，不换大预算重试同一批，不剔除慢请求。报告五个批次与范围，不以五批估计尾分位；内存峰值是本实验 cgroup 实际计费，既有宿主共享缓存可能在组外，不当作整机独占物理内存。

### B-OPENSANDBOX-MEMORY-ENG：本地兼容服务的完整内存成本 {#b-opensandbox-memory-eng}

- **JSON 入口状态：** 未准备 [memory/opensandbox_memory.json](memory/opensandbox_memory.json)（拒绝测量）。

- **角色：** engineering A/B；综合报告位于 `docs/src/{zh,en}/lab-notes/opensandbox-performance-analysis.md`，原始证据保留 `benchmark/.data/opensandbox-memory-*`。
- **Motivation：** 判断默认 pVisor 及显式共享内存池在本地 OpenSandbox 用法中能否降低服务与实例的实际内存，而不是把配置 RAM 当作占用。
- **想要的结论：** 同机、同源 Ubuntu、官方 SDK 1.1.0 和每实例 1 CPU/512 MiB 下，空服务、1/4 个空闲实例及四实例各持 64 MiB 数据时的完整组 cgroup 内存分类、可获得的 PSS、CPU 与校验结果；分别报告默认配置与开启物理池，包含未获得收益的条件。完整组计费为主指标，任何进程不可读时整组 PSS 标不可用，不漏算后作比较。
- **实验设计：** 三臂为冻结 pVisor 原生后端默认模式、同制品显式物理池、官方 OpenSandbox 1.1.0 配独立 rootless Docker。API、VMM/supervisor、pool 或 dockerd/containerd/shim 全部在专属受限产品组内，外部 SDK 协调器和观察者不计入；四核配额、4 GiB、零 swap，镜像预备且宿主页缓存保留，不改变宿主 KSM/sysctl 或停止无关任务。预检每臂一组独立保存，正式至少五轮固定种子随机交替；每臂新服务、新实例。采集空服务、1/4 实例空闲窗口，四实例相同 64 MiB 确定性数据就绪后观察 30 秒，之后每实例完整改写为独有数据并观察 10 秒；全量数据校验、独立文件写入、实际 cgroup/CPU 限制、宿主进程归属与确认删除为门禁。PSS 为完整产品映射的驻留物理内存，不能代替未映射缓存和内核成本；同时给 cgroup memory.current/stat、峰值和 CPU，预备缓存的组外计费明确披露。保留失败及全部有效慢样本，失败停止，预检不混入正式数据；按轮配对 bootstrap 95% CI，分簇时单列，不作 P99、真实 Agent 工作集或生产密度推断。
- **历史入口：** `benchmark/opensandbox/memory.py`，静态负载为同目录 `memory_worker.rs`；复现与来源见目录 README。

### B-STARTUP-ENG：初始化实现的工程 A/B {#b-startup-eng}

- **JSON 入口状态：** 未准备 [startup/guest_init.json](startup/guest_init.json)（拒绝测量）。

- **角色：** engineering A/B
- **Motivation：** 判断 guest init 实现变化是否改变启动等待。
- **想要的结论：** 同输入就绪中位数差异及 95% bootstrap 区间。
- **实验设计：** 相同 runner、rootfs 与 payload，随机交错实现，不作为跨产品用户对照。
- **历史入口：** `guest_init.py`。
- **启动优化工程 cohort：** 固定 GNU release 制品、同一动态固件和静态 Ready 负载，对照基线、仅 FD 预扩容、FD＋并行 checkpoint 校验。独立 1 vCPU / 128 MiB cohort（不与 2 vCPU 诊断混合），固定两个宿主 CPU；3 轮预热、30 轮 seeded 随机三条件交替，Ready/Exit 同次记录。采样前冻结二进制、输入、顺序和 observer 源码，使用独立 Run store/stage；校验唯一正确输出、零退出、实际 VM 隔离、空 workspace changeset 与 canary 未变，任一失败使整批无效且保留现场。复算逐次时钟并报告配对差的 bootstrap 区间。源码/制品及全部结果留在 `.data/startup-opt-*/`；不发布为用户启动水位，默认 2 vCPU 的既有 guest 早退另列。


### B-STARTUP-REVISION-ENG：提交版本的启动与收尾对照 {#b-startup-revision-eng}

- **角色：** engineering A/B；结果独立保存在 `benchmark/startup/.data/`，不更新用户启动水位。
- **Motivation：** 定位指定提交与父提交或已归档历史版本是否改变首条有效输出和正常退出等待。
- **想要的结论：** host、staged、VM 的 Ready / Exit 统计及同轮中位数差的 95% 配对 bootstrap 区间；不能用跨批次数字归因。
- **实验设计：** 精确源码归档、相同 release/musl/gateway 构建参数和冻结内核；相同 rootfs、探针、CPU 0,1、2 vCPU / 128 MiB、热缓存。各条件 3 次预热、60 对正式样本，固定 seed 随机交替两个版本；Ready / Exit 同次采样。版本在独立 user/mount/PID namespace 中运行，私有 Host 状态目录，退出 namespace 时销毁自有服务；不重启宿主已有 Host。复用当前启动 observer 与完整正确性门禁，保留全部有效慢样本，无事后剔除。
- **批次证据：** 构建收据、冻结源码、轮次顺序、逐次输出与统计一并保存在 `.data/revision-<commit>/`。
- **历史差距复核：** 先以同一 observer、探针和私有环境随机配对历史原始二进制与指定提交，明确 GNU 动态 / musl 静态等构建差异；此对照只能判断制品差距。确认差距后，以同一固件和构建目标重建源码版本，再判断源码贡献。原始固件提取出的内核摘要必须与冻结内核逐字节核对，不能仅根据链接方式断言固件不同。
- **构建控制：** 历史 GNU、指定提交 GNU、指定提交 musl 可在同轮三条件随机顺序中采样，各 3 次预热 / 60 次正式试次，固定同一历史内核；分别报告 GNU 源码对照及指定提交 GNU/musl 路径对照的配对区间。内核差异另用同源码、同 musl 参数的两条件对照，不能从多个批次差值相减估算贡献。

### B-KERNEL-ENG：裁剪固件是否缩短当前产品的启动 {#b-kernel-eng}

- **JSON 入口状态：** 未准备 [startup/kernel.json](startup/kernel.json)（拒绝测量）。

- **角色：** engineering A/B；放入 `docs/src/*/lab-notes/vm-startup-performance-analysis.md`，不作为跨产品用户排名。
- **Motivation：** 判断裁剪 guest 内核的收益，以及它是否仍支持工作区、开发工具和网络所需能力。
- **想要的结论：** 相同 pVisor 二进制、相同 Linux 源码和补丁、相同打包方式，仅配置不同的两份新固件，其就绪/完整任务中位数差及 95% 配对 bootstrap 区间；列出减少的功能与未验证能力。
- **实验设计：** 冻结固件源码、输入 tarball、补丁、配置与编译记录，分别重建通用配置和裁剪配置；不复用旧固件作为基线。先验证构建和同样负载的输出、暂存隔离与工作区内容；Linux KVM 上以相同两核/内存/工具输入，随机交替 shell-ready、七项文件工具和修复任务，每格 30 次、3 次预热。CPU 缓解、seccomp、namespaces、virtio-fs 等所需配置必须保留；网络/恢复能力需独立正确性检查，不能由 shell 启动通过推导。配置中 guest LSM/设备功能差异必须明确，不称为相同加固程度的排名。
- **历史入口：** `kernel_comparison.py`；`prepare_firmware_comparison.py` 是离线构建和来源准备 helper。

### B-STARTUP-DIAG：固件启动阶段诊断 {#b-startup-diag}

- **JSON 入口状态：** 未准备 [startup/diagnostic.json](startup/diagnostic.json)（拒绝测量）。

- **角色：** diagnostic
- **Motivation：** 定位内核、初始化和宿主启动/收尾阶段对就绪时间及正常退出的贡献。
- **想要的结论：** 各阶段计时及计时边界，不作为用户启动水位。
- **实验设计：** 固定 guest payload 与 runner；早期内核时钟和收尾时间分别解释。
- **历史入口：** `firmware_boot.py`。
- **双固件阶段诊断：** `startup/firmware_stages.py` 在 KVM 上用同一 VM API runner、独立 rootfs 和 1 vCPU/256 MiB 配对采集配置开始至 guest 确认控制台设备的宿主时钟。附带校验 shell 文件标记与退出；不把阶段耗时当作 shell Ready。
- **版本退化诊断：** 冻结历史与指定版本制品，在启动工程对照的私有环境下启用 `PVISOR_STARTUP_TIMING=1` / `PVISOR_STARTUP_PROFILE=1`，各做少量独立试次，保留 stderr 阶段记录。诊断行命令与输出独立归档；插桩时间不发布为性能水位，不将重叠 span 相加，缺失阶段标记视为未知。
- **当前阶段诊断入口：** `startup/startup_profile.py --collect NEW_DIR -- COMMAND` 独立采集少量新进程试次，以唯一精确 Ready 行和零退出校验成功；失败/超时保留 stdout、stderr 与 observer。固定原始 argv、cwd、二进制/harness 摘要和 CPU affinity，每次使用独立 Run store，不清理宿主页缓存或修改全局系统状态。`startup_profile.py LOG...` 可离线汇总。宿主 checkpoint 只在同 PID 内求间隔；owner 交接仅使用显式 frontend/owner 绑定。VMM/宿主/guest supervisor span 按各自 process-local epoch 展示，嵌套/重叠不相加；缺失与 unknown outcome 明示，执行/收尾不计入启动。Popen→Ready 包含 observer 管道与调度延迟；VMM-built→Ready 包含 callback、event loop、guest 与输出观察，不能称为纯内核启动。profile=1 的诊断时间不作为性能水位；泛用 `diagnostic.json` 仍未接线，不通过用户表发布。
- **FD 扩展微诊断：** `startup/fd_probe.rs` 复现 runner 的 Linux `F_DUPFD_CLOEXEC >= 202`，在独立新进程中交替比较单线程、多线程及创建线程前预扩展表三组，每组至少五次；每次记录首次和表已扩展后的第二次复制原值，校验获得不同的有效 FD。只打开 `/dev/null`，不修改全局策略/资源限制；该结果只归因于宿主 FD 管理成本，不能直接充当 VM 加速幅度或安全替代设计的验证。

- **启动优化分阶段验证：** 同一 release 构建配置、内核/rootfs/Ready 负载，冻结基线、仅 FD 预扩容、叠加 checkpoint 优化三个制品，固定 seed 交替各十次并保留命令、摘要和全部原始输出。比较全部尝试中已成功结束的 `vm.ipc.ram_fd` 与 `vm.checkpoint.compatibility` 阶段；要求每次均有唯一、时钟一致的成功记录，不剔除后续 guest 失败的尝试。guest 正常退出与 Ready 另列成功/失败，任一失败均使整体 Ready 性能 cohort 无效，不能据阶段诊断发布端到端加速百分比。无故障的正式无插桩工程 A/B 仍按 B-STARTUP-REVISION-ENG 独立执行。


### B-AGENT-TASK：一次完整的 Agent 修复任务要多久，主流 CLI 能否正常运行 {#b-agent-task}

- **JSON 入口状态：** 未准备 [agent/agent.json](agent/agent.json)（拒绝测量）。

- **文档：** `agent-tasks.md`
- **角色：** user-facing
- **Motivation：** 启动时间和单项工具时间都不能代表"改代码、跑测试"的总等待。用户还需要知道自己使用的 Agent CLI 能否在 pVisor 中正常工作。
- **想要的结论：** "固定修复任务在 staged 和 VM 中的端到端耗时分别是多少，与原生和 Docker 相比差多少"；以及"Claude Code、Codex 等 CLI 在各模式下能否完成受控工具闭环"，不能完成的要写明失败点。
- **实验设计：**
  - 使用固定的修复任务和测试，模型响应在本地固定回放，排除推理时间和公网波动。
  - 对照组与 B-FS-TOOLS 相同。
  - 以任务通过测试作为成功判据，失败单独计数，不计入耗时分布。
- **历史入口：** `reference_baselines.py`（tools 模式）、`v1/agent.py`。

### B-APPLY：审查后合入改动要多久，并行修改是否安全 {#b-apply}

- **JSON 入口状态：** 未准备 [workflow/apply.json](workflow/apply.json)（拒绝测量）。

- **文档：** `supervision-cost.md#apply-cost`
- **角色：** user-facing
- **Motivation：** 暂存改动的价值要到合入时才兑现。用户需要知道合入的耗时如何随文件数增长，以及宿主上的并行修改会不会被覆盖。
- **想要的结论：** "合入 N 个文件需要多少时间，在多大规模以内适合交互式使用"；"宿主并行修改一定会被检测为冲突，不会被静默覆盖"；"合入中途被中断后可以恢复，或者状态明确"。
- **实验设计：**
  - 文件数按 10 到 10 万的数量级扫描，并与同批的 Git patch 合入做对照。
  - 冲突注入：在合入前或合入过程中修改宿主文件，检查是否全部被检测到。
  - 中断注入：在合入的各阶段 SIGKILL，检查重新执行后的最终状态。
- **历史入口：** `v1/apply.py`。

### B-APPLY-ENG：合入目录索引的工程 A/B {#b-apply-eng}

- **JSON 入口状态：** 未准备 [workflow/apply_ab.json](workflow/apply_ab.json)（拒绝测量）。

- **角色：** engineering A/B，不进入用户页正文。
- **Motivation：** 判断目录依赖闭包索引是否减少大批合入的等待，同时保持冲突检测和完整结果。
- **想要的结论：** 同机配对的合入/冲突拒绝中位差及 95% 区间；只有输出和冲突保护全部通过后才比较。
- **实验设计：** 同一冻结父源码，仅修改 apply 实现；编译器、依赖、release 配置一致。默认 1,000/10,000 文件、合入与合入前冲突、每格 30 次和三次预热，随机交替新旧二进制；每次创建独立 stage/target，准备排除在合入计时之外。诊断计数另跑，不把插桩时间混入性能结论。
- **历史入口：** `apply_plan_ab.py`。

### B-APPLY-DIAG：合入计划的计数分解 {#b-apply-diag}

- **JSON 入口状态：** 未准备 [workflow/apply_diagnostic.json](workflow/apply_diagnostic.json)（拒绝测量）。

- **角色：** diagnostic。
- **Motivation：** 判断时间是否花在收集改动、硬链接分组、目录索引或依赖闭包上。
- **想要的结论：** 完整的 plan inclusive span、改动数、目录数、闭包迭代和祖先查询数；嵌套项不可相加。
- **实验设计：** `apply_plan_ab.py --profile` 独立插桩批次，保存所有 stderr 计数；与正式计时分开。旧实现没有某项计数时明确为缺失，不当作零。可同时指定冻结的 `--trace-syscalls` 和 `--tracer-receipt`，只对合入/冲突命令运行 strace，保留源码、编译器、tracer 二进制和逐进程原始记录；分别统计 target、stage 和其他路径的元数据、复制与同步请求。tracing 耗时不能作为正式性能收益，syscall 用时不能与嵌套 span 相加。
- **历史入口：** `apply_plan_ab.py --profile`。

### B-NETWORK：网络代理和 VM 网络有多大开销 {#b-network}

- **JSON 入口状态：** 未准备 [network/network.json](network/network.json)（拒绝测量）。

- **文档：** `network.md`
- **角色：** user-facing
- **Motivation：** Agent 会频繁发小请求、下载依赖、拉取模型流式响应。用户需要知道开启网络策略和使用 VM 后，延迟和吞吐会损失多少。
- **想要的结论：** "小请求经过 pVisor 代理增加多少毫秒；VM 中的批量传输吞吐是原生的几分之一"，并说明这些开销与模型响应时间相比是否重要。
- **实验设计：**
  - 使用本地 HTTP 服务，分别测小请求延迟和 32 MiB 量级的传输吞吐。
  - 对照组为原生、host 代理和 VM。
  - 不访问公网，不代表真实模型 API 的延迟。
- **历史入口：** `v1/network.py`、`ubuntu_vm_network.py`。

### B-NETWORK-PROFILE-ENG：网络热路径的编译优化收益 {#b-network-profile-eng}

- **入口：** `network/profile_ab.json` 登记 `network/profile_ab.py` 的独立随机配对工程协议；不启用未准备的 `network.json`，不更新历史用户页。
- **角色：** engineering A/B；复现规则见 `network/README.md`，原始证据、冻结制品和报告保存在 `network/.data/`。
- **问题与结论：** 真实 KVM guest 中，建连、小包、新连接 RPC、长连接 RPC、合成 DNS、定时小块流、单连接与并发上传/下载分别有多少延迟和有效吞吐；只将 `pvisor-overlaynet`、`smoltcp` 从 release 的 `opt-level="z"` 改为 `3` 是否改善它们。报告同轮配对中位数差异及 bootstrap 95% CI，不把全程序 performance profile 的效果归因于网络栈。
- **设计：** 同源码、Cargo.lock、features、固件和静态 Rust worker，基线为原始 release，候选仅通过 Cargo package profile 覆盖上述两个 crate。宿主原生使用相同 worker，仅作绝对参考。服务只绑定 loopback，guest 通过合成 DNS 的 `localhost.localdomain` 映射和正常授权 host TCP connector 访问；预检要求宿主解析仅返回 loopback，不访问公网。一个新 VM 为一个独立样本，2 vCPU/256 MiB、固定四个逻辑 CPU 亲和性，服务使用另外两个逻辑 CPU；guest RAM 不冒充宿主硬限制。每轮三个条件 seeded 随机交替，3 轮预热、至少 30 轮正式运行；场景次序同轮相同且随机，不把同 VM 内的请求当独立样本。
- **时钟与正确性：** worker 内的单调网络时钟排除 VM 启停、程序加载和准备；另保留完整进程耗时和宿主 CPU 观察但不混为网络指标。每条连接有限读写超时，逐字节校验位置相关 payload，上传由服务完整校验后回执，RPC 检查完整回显，DNS 检查事务 ID/回答，stream 检查内容与完整事件数。所有命令必须零退出，所有预定场景/样本齐全；任意失败使批次无效，保留已完成结果和失败日志，不剔除慢有效样本、不补跑选取较快批次。
- **环境与边界：** 记录亲和性、源码和制品摘要、每轮 loadavg、CPU/内存/网络线程观察及并行 cargo/rustc 工作。正式测量发现外部构建即使整批无效并停止；不终止外部任务，不改宿主 sysctl、代理、DNS、CPU governor 或缓存。公网、TLS、丢包/WAN、多 VM peer 与跨机网络均未测。双峰先报告簇比例/中位数；30 样本的 P95 只作参考，不报告 P99。

### B-PEER-NET-ENG：同机直连转发的可靠性与热路径成本 {#b-peer-net-eng}

- **JSON 入口状态：** 未准备 [network/peer.json](network/peer.json)（拒绝测量）。

- **角色：** engineering A/B；原始证据和工程分析保存在 `benchmark/peer/.data/`，不进入用户网络页。
- **Motivation：** 验证 daemonless peer 网络在拥塞、重启和双向流量中保持隔离与完整性，并避免转发热路径出现明显性能退化。
- **想要的结论：** 同机冻结基线/候选的有效 Ethernet goodput、往返延迟和全进程 CPU 成本，附配对中位数差异 bootstrap 95% CI；明确不代表 KVM、Docker bridge 或应用 TCP 吞吐。
- **实验设计：** 公共 `VmNetwork` guest framed stream 与真实 Unix datagram 转发，两个 backend 线程、两个 guest 驱动线程；64-byte ping/pong 和 1514-byte、窗口 8 的有序完整性验证批传输。每样本独立网络目录和 owner，计时前预热；同一四核亲和性、相同负载，3 轮预热后至少 30 轮 seeded 随机配对，不剔除慢样本。所有帧逐字节验证，任何超时/损坏/丢包保留且使批次无效。输出 sent/received/dropped、wall、process CPU、原始 RTT 与宿主/源码/二进制/harness 摘要。故障注入正确性测试独立于计时。
- **历史入口：** `benchmark/peer/run.py` 调用 `crates/pvisor-overlaynet/examples/peer_forwarding.rs`；复现与限制见 `benchmark/peer/README.md`。
- **发行配置补充：** 默认 `release` 候选可单独采样 3 次预热和至少 30 次正式运行；同样的完整性、亲和性和证据规则。只报告绝对水平，不与独立 `performance` 批次计算变化或归因编译优化。

### B-FOUR-PEER-ENG：512 MiB 上限下四实例的真实网络通信 {#b-four-peer-eng}

- **JSON 入口状态：** 未准备 [network/four_peer.json](network/four_peer.json)（拒绝测量）。

- **角色：** engineering A/B；Docker 对照报告 `benchmark/peer/FOUR_NODE_REPORT.md`，转发优化报告 `benchmark/peer/PEER_OPTIMIZATION_REPORT.md`；原始证据在该目录 `.data/`，不更新用户网络 benchmark 页。
- **Motivation：** 判断真实四 pVisor 的复杂通信是否稳定，以及相对四 Docker bridge 容器的网络性能成本。
- **想要的结论：** 每实例宿主 cgroup 内存硬上限 512 MiB、swap 0、1 CPU 配额下，四节点全互连 RPC、12 条有向 TCP 批传输及四跳环形 RPC 的吞吐、RTT、CPU 和内存；同批随机配对差异 bootstrap 95% CI，保留失败和性能短板。
- **实验设计：** 原生 KVM 四 VM（各 384 MiB guest，VMM/网络/前端计入各自 512 MiB scope）与四 rootful Docker 自定义 bridge 容器（各 512 MiB），同一静态 musl worker、IP、MTU 1500、四逻辑 CPU 亲和性及输入。先真实 guest 正确性与慢接收端/重启预检，再 3 次预热和 30 对 seeded 随机交替；每条件启动四个新实例，启动/准备/控制器不计网络时钟，组内三个正常负载按固定顺序执行。逐字节/数量校验、scope/cgroup 实际限制、guest 内存及 OOM 事件均核对；错误使批次失败，保留全部已完成数据，不剔除慢样本、不拼接失败批次。记录全节点输出、逐 RPC RTT、宿主 CPU/内存曲线、二进制/源码/镜像和环境摘要。Docker daemon/containerd 为宿主既有服务，其开销另观察，不冒充完全受限的整机预算；共享宿主内核与 VM 内核的不同明确披露。不改宿主 sysctl、不操作无关容器/网络，不据小规模结果推导生产密度。
- **历史入口：** `benchmark/peer/four_node.py`、`four_node_worker.rs`；复现见 `benchmark/peer/README.md`。
- **转发优化对照：** 同一当前运行时代码的冻结 baseline/candidate，复用上述四 VM、512 MiB/零 swap/1 CPU、三个负载、3 次预热与 30 对随机协议；`four_node.py --compare-pvisor BASELINE` 比较两个 pVisor 制品，不与旧 Docker 批次计算优化收益。诊断用 `trace_syscalls.c` 的局部 LD_PRELOAD 计数器记录各线程 socket、read/write（包含 eventfd）及 epoll 次数与时间，不采集 ioctl；只注入专属实验进程，诊断结果独立，不计入正式样本。正式对照必须移除计数器。GSO/MTU/协议变化需独立正确性验证，不以放宽校验或扩大未约束队列换取吞吐。
- **优化批次干扰规则：** `reject_foreign_work` 在入场和每 0.5 秒检查同 UID 的构建、测试及可见 KVM FD，排除本实验冻结可执行文件。发现外部工作使整批无效并停止，保留原始值，不补选较快样本；不终止外部任务。无法读取的进程不作为全宿主安静证明。清理前保存本实验实例状态、completion 和日志，避免无输出退出码丢失诊断。
- **持续批传输补充：** 每方向 32 MiB（12 方向共 384 MiB），新 worker 相同于两臂，额外采集 guest `/proc/net/snmp` 的 TCP 重传增量。3 对预热与 30 对正式样本独立成批，控制程序在计时和 CPU 窗口外采集计数，不与 4 MiB 样本合并，也不以延长采样直到显著的方式挑选结果。
- **系统调用批量化：** 以已有 read-ahead/gather-write 优化为基线，仅增加 VMM stream TX gather、Linux peer `sendmmsg/recvmmsg`，保持帧协议、32 帧上限、socket 预算及拥塞丢弃语义。沿用三个默认负载、3 次预热和 30 对正式样本；独立 profile 同时记录 mmsg 调用和成功 message 数，区分“循环排空”和真正系统调用批量化。报告为 `benchmark/peer/PACKET_BATCH_REPORT.md`；其他并行修改不进入冻结候选，失败批次不补选或合并。
- **批量化版本重测 Docker：** 冻结当前批量 I/O 制品，重新与四 Docker bridge 容器按上述默认三个负载、3 对预热和 30 对随机配对测量。使用新专用网络、相同静态 worker/预算、持续干扰门禁；一次正式批次，错误停止，不用旧 Docker 样本补齐。新报告 `benchmark/peer/FOUR_NODE_BATCHED_DOCKER_REPORT.md` 与旧报告分开保留，不由跨批次差异推算优化百分比。
- **两 VM 共享 ring 对照 Firecracker（独立工程子实验）：** 比较同宿主 pVisor Rust native 的共享 ring/自动 KVM doorbell 与 Firecracker/Linux 的 virtio-net/TAP bridge，报告 256 B 热连接 RPC、双向各 32 MiB 顺序持续流的有效吞吐及双 VMM 进程 CPU。每端 1 vCPU / 256 MiB guest RAM、固定不同物理核、同一静态 `AF_INET` worker；不把 guest RAM 当作宿主 cgroup 上限。Firecracker bridge 放在临时 user/network namespace，记录实际 MTU、卸载和固件身份，不调宿主网络。单独预检后每负载 3 对预热和 30 对随机交替，失败停止、无慢样本剔除；同轮差值 bootstrap 95% CI，保留完整性、原始样本和制品摘要。此子实验不复用上述四节点 JSON 入口或历史样本，不宣称纯协议栈归因、生产容量或隔离等价。

### B-PEER-CHAOS-ENG：持续流量中的四实例故障隔离与恢复 {#b-peer-chaos-eng}

- **JSON 入口状态：** 未准备 [network/peer_chaos.json](network/peer_chaos.json)（拒绝测量）。

- **角色：** diagnostic；正确性与有界持续运行检查，不是性能比较，也不进入用户 benchmark 页。
- **Motivation：** 检查批量转发实现是否在持续通信、节点不可用和地址代际变化下保持数据完整性，并隔离故障节点。
- **想要的结论：** 固定观察窗内，完整性校验、健康节点可达性、故障后恢复、真实资源限制及失败记录；不将有限时长无故障称为生产可靠性保证。
- **实验设计：** 同一冻结网络运行时，四个真实 Linux/KVM VM，各 384 MiB guest、512 MiB 宿主硬上限、零 swap、1 CPU 配额、CPU 4–7。默认 30 分钟、30 个预定故障周期，持续交替全互连 TCP RPC、12 向批传输、四跳环形 RPC、变长 UDP 和慢读端；节点 1 依次经历三秒 cgroup 冻结、正常停止/启动、SIGKILL VMM、删除/同名同 IP 重建，其余三节点在故障窗口内必须完成健康通信。冻结时已建立 TCP 必须在解冻后完成；崩溃不承诺旧 TCP 会话延续，重建后新连接、DNS 和 UDP 必须恢复。逐字节验证，不把超时当成功；UDP 允许有界重传但逐项报告实际尝试/重复/超时。每秒采集 cgroup 内存/OOM/swap、进程/线程/FD；节点 0/2/3 持续保留以观察积累。记录宿主干扰但不做性能归因，不终止无关任务。失败停止并保存全部证据，不剔除、不拼接或自动重试整批；短预检独立保存。
- **历史入口：** `benchmark/peer/chaos.py`、`udp_worker.rs`，复用 `four_node.py` 和原 TCP worker。公开边界及恶意报文/分片/拥塞/丢包乱序测试另通过 `mise run test -- pvisor-overlaynet pvisor-vm -- --features pvisor-vm/net`；二者覆盖范围分别报告。
- **并发协议补充：** `mixed_chaos.py` 独立启动一组四 VM，在三个 384 MiB 全互连 TCP 传输中并发校验 12 向 UDP；必须保留 UDP 完成时 TCP 客户端尚未完成的证据。预算、校验和失败停止规则相同，不与持续运行批次合并，不做性能比较。

### B-DENSITY：一台机器能同时跑多少个环境 {#b-density}

- **JSON 入口状态：** 未准备 [density/density.json](density/density.json)（拒绝测量）。

- **文档：** `density.md`
- **角色：** user-facing
- **Motivation：** 多 Agent 并行时，内存和启动成本会累积。用户需要知道给定的机器能稳定支撑多少个 staged 或 VM 环境。
- **想要的结论：** "在 X GiB 内存下，staged 可稳定并发 N 个、VM 可稳定并发 M 个，每个环境平均占用多少内存"；超过多少开始失败，失败的形式是什么。
- **实验设计：**
  - 按 1 到 128 的并发度扫描，同时记录成功率、启动等待、RSS 与 cgroup 内存。
  - 对照组为 Podman 或 Docker。
  - 先测空闲探针，再测带真实工具负载的情况；两者分别报告。
  - 成功率与资源一起报告，不能只报告成功的样本。
- **历史入口：** `density.py`，worker 为 `density_worker.py`。每批使用独立、固定 CPU/内存预算且禁用 swap 的 cgroup；所有任务到达 readiness barrier 后才一起释放。空闲与 Python/Git 修改和校验任务分开报告。OCI 对照必须证明 payload 与 conmon 没有逃离资源预算。记录整个 cgroup、完整 VM backing、RSS、OOM、尝试与完成数量。共享的预先准备工具/镜像缓存可能由父 cgroup 计费，不能把受限 cgroup 的容量换算为整机净内存节省。
- **暂停等待的容量另测：** `parked_density.py` 使用相同静态 worker（`parked_memory_probe.rs`）、64 MiB 完整触碰和校验的数据、64 个文件与四个恢复后改动；重复与确定性随机数据分开。逐个创建并暂停到共同 parked barrier，比较当前 Session raw/压缩执行快照、native SIGSTOP 和 Podman pause；统一包含协调器、辅助进程、backing/页缓存的两核、2 GiB、零 swap 预算。随后以固定一个恢复槽逐个恢复，校验同一执行 token、全部内存和文件结果；分别报告停驻容量、准备成本、恢复至完整结果的成本、失败/未知/OOM，不能称为活跃并发或用快照文件大小推算物理密度。先单独验证四类机制的 stdin barrier 可保存/恢复；不支持的机制明确为未测，不改用计时 sleep。OCI payload/conmon 与 pause 使用的子 cgroup 必须都处于同一总预算。完整容量扫描每格至少五个批次；共享预备工具缓存的计费范围和快照相对容器 pause 的语义差异需明确。SDK offload 与自动冷页压缩不包含在此快照对照中。

### B-ISOLATION：隔离是否真的生效 {#b-isolation}

- **JSON 入口状态：** 未准备 [isolation/isolation.json](isolation/isolation.json)（拒绝测量）。

- **文档：** `isolation-tests.md`
- **角色：** user-facing（正确性，不是性能）
- **Motivation：** 性能数字只有在隔离真正生效时才有意义。用户需要知道每种模式实际阻止了什么、放行了什么。
- **想要的结论：** "每种模式下，视图外的读、写、网络访问是否被阻止"，用一张模式乘以行为的表回答，并对比 OCI 可写挂载等常见做法。
- **实验设计：**
  - 每种行为都有负对照（必须被阻止）和正对照（必须被允许）。
  - 以宿主上的最终状态作为判据，而不是只看请求返回了什么。
- **历史入口：** `v1/isolation.py`。

### B-SUPERVISION：审查改动的机器成本有多大 {#b-supervision}

- **JSON 入口状态：** 未准备 [workflow/review.json](workflow/review.json)（拒绝测量）。

- **文档：** `supervision-cost.md`
- **角色：** user-facing
- **Motivation：** 用户在 Agent 运行之外，还要审查 diff、选择性合入或丢弃。用户需要知道这一流程中工具本身占用的时间是否可以忽略。
- **想要的结论：** "审查 N 个文件、合入其中一部分的机器流程耗时为多少，与 Git diff 流程相当或差多少"；人的阅读时间不在测量范围内，需要明确写出。
- **实验设计：** 固定数量的改动文件，测 status、review、选择性 apply 和 drop 的完整流程，并与 Git 工作流做同批对照。
- **历史入口：** `v1/supervision.py`。

### B-WORKFLOW：保留少量改动的完整任务流程是否更便宜 {#b-workflow}

- **JSON 入口状态：** 未准备 [workflow/workflow.json](workflow/workflow.json)（拒绝测量）。

- **文档：** `supervision-cost.md`
- **角色：** user-facing
- **Motivation：** Agent 常在大工作区中修改少量文件。用户要付出创建独立工作区、运行、查看 diff、选择性合入和丢弃其余结果的总成本，而不只是工具执行时间。
- **想要的结论：** 同机、同工作区规模下，pVisor stage 与 Git worktree、文件系统 reflink 副本的完整机器流程成本，以及并发宿主修改能否阻止合入。
- **实验设计：** 预先准备相同 Git 仓库；每次创建独立任务视图，修改 20 个文件，生成内容 diff，合入 10 个并丢弃其他改动。分别测小工作区和 10,000 文件工作区，普通合入和宿主冲突独立成组；随机交替执行，至少 30 个样本、3 次预热。验证任务执行不修改原工作区、选择性结果一致、冲突时没有任何文件被覆盖。计时包括任务视图创建到清理，排除相同起始仓库的实验夹具准备与机器校验；不测推理、人类阅读、容器或 VM 隔离。
- **历史入口：** `review_workflow.py`。

### B-REPLAY：轨迹回放能否忠实准备环境 {#b-replay}

- **文档：** `replay-fidelity.md`
- **角色：** user-facing（正确性与成本）
- **Motivation：** 训练和复现需要把历史轨迹准确还原到同一个起点。用户需要知道支持哪些轨迹格式、准备是否有副作用、成本是多少。
- **想要的结论：** "支持的格式全部通过一致性校验，准备阶段不执行工具也不修改工作区，每条轨迹的准备耗时为 X ms"。
- **实验设计：** 对每个适配器使用固定的原生格式样本，校验前缀结构、工具参数和观测内容，同时校验工作区没有被修改。
- **入口：** `benchmark/replay/replay.md` 对应 Rust/Criterion 的七种原生轨迹准备适配器，逐次验证前缀、结果与工作区不变。每种时钟、任务集与采样协议独立成批，不覆盖其他口径的公开绑定。

### B-ALLOCATOR-RECLAIM-ENG：预加载回收能否降低整台 VM 的宿主占用 {#b-allocator-reclaim-eng}

- **角色：** engineering A/B；仅保存工程实验，不发布用户 benchmark。
- **Motivation：** 判断 PID-1 控制的 malloc_trim 是否经空闲页报告实际降低 VMM 的内存，而非只降低 guest 进程 RSS。
- **想要的结论：** 64/256 MiB 已释放堆在显式回收与相同 SO 的仅查询对照下，VMM 整个进程的驻留内存/物理 footprint、guest MemAvailable/RssAnon 及回收后重分配完整性；不将配置容量或 guest RSS 当作宿主收益。
- **实验设计：** 当前 Apple Silicon/HVF 单 VM、512 MiB/2 vCPU、最小 glibc userspace；四个分配线程、单 arena、禁用自动 trim/mmap，每页非零数据并全量验证。每轮两个大小、trim/inspect 条件预先随机排序，各条件新 VM，同样 SO/固件/二进制；先自由释放后固定 5 秒基线、15 秒观察，宿主每 250 ms 采样，阶段末 2 秒中位数作为稳定读数。五轮独立配对，报告全部样本、范围及配对 bootstrap 95% 区间，不报告尾延迟。外部观察者不在 VMM 计量范围内；物理 footprint 包含 VMM 进程及其 guest RAM，但不包含未归属该进程的宿主文件缓存和内核成本。无冷压缩/offload/去重，无全局缓存或系统设置变更。内容/退出/身份/外部构建或其他 VM 干扰失败即批次失败，保留失败证据，不剔除有效慢样本。记录宿主、来源和制品摘要，原始数据保存在 memory/.data/。
- **入口：** `benchmark/memory/allocator_reclaim.py`，使用 `allocator_reclaim_vm.rs` 公共 VM API runner 和 `crates/pvisor-guest/allocator-reclaim/payload.rs`；宿主回收默认关闭，实验须显式设置 `PVISOR_GUEST_RECLAIM=1`，复现见 memory/README.md。
- **宿主释放修复验证：** 先使用无 vCPU 的独立 HVF 映射探针比较 mapped MADV_FREE、unmap/MADV_FREE/remap 和 unmap/匿名零映射替换/remap，记录 footprint/RSS 与边界内容；只作机制诊断。修复后保持原 64/256 MiB、5/15 秒、五轮随机配对协议，新批次独立保存，不与修复前样本合并。增加跨回收周期页复用与活跃边界完整性验证，默认路径不依赖账本 reusable 标记或强制造内存压力。

### B-VM-MEMORY：VM 闲置时能省多少内存，恢复要付出什么 {#b-vm-memory}

- **JSON 入口状态：** 未准备 [memory/memory.json](memory/memory.json)（拒绝测量）。

- **文档：** `vm-memory/index.md`
- **角色：** user-facing
- **Motivation：** 长期挂起的 Agent 环境占用内存。用户需要知道冷页回收、offload 和快照能省多少内存，以及恢复访问时要等多久。
- **想要的结论：** "闲置 VM 的驻留内存可以降低 X%，以整机物理内存衡量；恢复后首次访问会增加 Y ms"；以及与 Docker 或其他 VM 相比是否真的更省。
- **实验设计：**
  - 用整机或 cgroup 的物理内存作为主要指标，进程 footprint 只作参考。
  - 用户选型按默认空闲页回收、运行中压缩、闲置卸载和跨实例共享组织。默认回收测工作集释放/再次分配；压缩测可压缩、随机和读热点混合内容；卸载比较继续运行、仅暂停、raw 和压缩 backing；共享测 1/2/4 实例与写入后的退化。开启命令与内存、CPU、峰值和下一次完整工具任务等待一起报告。
  - 同时测回收量、恢复延迟和 CPU 开销。
  - 历史用户测量以 512 MiB 配置的 VM 为基准（旧表与文本已归档，当前页面展示单独标注的去重预检曲线）：主表使用完整产品进程 PSS 之和描述实际常驻物理内存，共享页按比例计入，包含压缩池和辅助进程；明确它不包含未映射文件缓存及内核内存，整组 cgroup 内存与缓存另外报告。不能把 PSS 当作完整宿主成本，也不能把配置容量当作实际占用。
  - 先提供短窗口静态读数：单实例每格一个新 VM、零预热、5 秒观察；跨实例先测四实例、每格一个新组、零预热、2 秒扫描窗。启动前一次检查，采样期间持续监测；后台构建如实记录，只允许解释静态内存，不用于速度比较；其他 VM 干扰、预算或校验失败仍拒绝。静态读数只回答指定窗口的占用及观测到的恢复成本，不报告 P50/P95、置信区间、长期稳定性或密度。完整多轮设计是独立后续批次，不能将短窗口读数混入。
  - 跨实例选型另设 `memory_sharing.py --static --strategies`：原始不共享与 KSM 均为四台独立启动的私有匿名 RAM VM，原始组关闭 advice（SDK `with_private_ram()`）、共享快照＋COW 从一份 sealed RAM 恢复、KSM 在相同 RAM 映射上开启 RAM advice；三者同为 512 MiB/2 vCPU、64 MiB 工作集、四实例，ready/25%/100% 写入逐阶段对照。每格 N=1、默认扫描 2 秒，比例以相同阶段原始不共享组为分母；不得将旧独立快照副本或 restored-KSM 的数值充当这些新条件。传入 frozen `--pool-daemon`/`--pool-receipt` 加入 daemon 持有的内存池，四方案共 12 格，包含池进程 PSS、全组计费和内容恢复校验。Linux daemon 池扫描已驻留的 4 KiB 页，优先收纳跨 VM 重复候选，物理页由 daemon memfd 持有；读取保持共享、写入 COW，扫描后释放已改写页的旧引用。独有候选只保留有界摘要，不提前复制页；不需要 userfaultfd，也不压缩独有页。保留稀疏 RAM；为了与既有条件保持一致，四方案统一 `--group-memory-max 4294967296`；上限不作节约分母。`--ksm-scan-seconds 60` 仅延长原始 KSM 组到 60 秒，其余保持静态 2 秒窗，完整 12 格重新测量并保留逐条件窗口；KSM 每台 VM 必须有正的 advice 接受字节，ready smaps 必须有四个 mergeable VM 进程，不能将全部 SharedMapping 跳过当作有效 KSM 结果。单方案 `--preflight --arm/--pattern` 仅诊断，不得发布部分 cohort。完整 smaps 使用流式写入且逐 MiB 同步／缓存丢弃的独立证据文件，测量组内只保留汇总与文件引用；进程 PSS 使用 smaps_rollup，避免逐 VMA 千字节取整；逐映射汇总另行保留。发布时重验字节、SHA-256、进程／逐映射汇总及 KSM flags。避免大量页映射的原始文本驻留在测量进程中造成假占用；保留证据，不将此前内存驻留 smaps 的读数混入本轮。
  - 区分重复数据和随机数据负载。
  - 每次试验使用新的 VM，并校验数据完整性。
  - `memory_savings.py` / `vm_memory_savings` 提供当前 Linux 默认回收、live 压缩、暂停和 raw/compressed offload 用户对照。每格先预检，再 3 次预热、30 次正式样本；完整组四核/2 GiB/零 swap，512 MiB/2 vCPU guest、64 MiB 应用数据、固定 60 秒闲置窗。逐块独立摘要、全量工具写入/读回和原生 reap 为成功门禁，观察者与协调器在组外。新制品与既有快照/offload 批次分开保留。`publish_memory_savings.py` 校验完整条件、预热与正式样本、来源和干扰门禁后导出阶段/峰值/CPU/存储分布及相对默认模式的配对 bootstrap 区间。
  - `memory_sharing.py` 使用同一 SDK worker 的独立用户协议：1/2/4 个 2 vCPU/512 MiB VM，重复、相同随机和独有随机 64 MiB 数据；同一 sealed 快照的共同 inode 与全字节复制的独立 inode 对照，动态私有页 KSM advice off/on。完整组四核/2 GiB/零 swap、扫描器状态只读、每个扫描窗 30 秒；独立 inode 不是独立启动捕获，ready 与动态改写阶段不能混作同一比较。每格 3 次预热、30 个新组，独立恢复/写入/退出校验、全组内存与 CPU 和组外干扰观察；不得将 B-MEMORY-SCALE 工程批次或建议登记字节替代为这些用户数据。
- **历史入口：** `memory_savings.py`（历史 Linux 单实例回收、压缩、暂停和卸载）、`memory_sharing.py`（共享基线和动态 KSM 的独立用户协议）、`macos_cold_ram.py`（Apple Silicon live cold-page pool）、`vm_memory.py`（历史 Session API 的 Linux raw/compressed execution suspend/resume）、`live_vm_memory.py`（历史 SDK 的 Linux whole-VM offload，使用 `vm_live_memory_bench` example）。Linux 使用独立受限 cgroup，包含 backing/cache、捕获与恢复进程；报告 active、suspended 和恢复阶段、数据完整性与 CPU 成本。SDK offload 每个样本创建新的 VM，重复数据与确定性随机数据、raw 与压缩 backing 随机配对；记录完整 cgroup 的 anon/file/kernel 与 CPU，校验恢复后的全部数据和可变状态。执行快照、whole-VM offload 与运行中自动冷页压缩分别报告；单 VM 回收量不能替代密度实验，不恢复退役的独立 snapshot CLI。

### B-MEMORY-SCALE：最多四个 VM 的共享、写入退化与卸载恢复 {#b-memory-scale}

- **JSON 入口状态：** 可执行 [memory/scanner_compare.json](memory/scanner_compare.json)、[memory/pool_compare.json](memory/pool_compare.json)、[memory/library_compare.json](memory/library_compare.json)；未准备 [memory/scale.json](memory/scale.json)（拒绝测量）。

- **角色：** engineering A/B；实验计划与报告留在 `benchmark/pvisor/`，不填充用户 benchmark 数字。
- **Motivation：** 验证内存去重设计在多个独立 runner 中是否保持同一基线、写入隔离和独立退出；区分基线共享、动态 KSM 合并与单实例 offload 的收益及成本。
- **想要的结论：** 1/2/4 个 VM 的完整 cgroup 内存、每 runner PSS/KSM 和 advice 状态，0/25/100% COW 写入退化曲线、退出后剩余实例的完整性、raw/compressed 卸载后的回收与读回；不将登记字节当作节省，不外推超过四个 VM 的密度。
- **实验设计：** 同源恢复的共同 inode与独立 inode 对照，KSM advice off/on 随机配对；重复、实例独有随机、相同随机内容分别测量。每条件创建新 VM，256 MiB RAM/1 vCPU，完整组统一四核/2 GiB/零 swap 预算，所有 VM barrier-ready 后按阶段采样。基线生产者退出后才启动最多四个恢复实例；每份 64 MiB payload 逐字节/摘要校验，固定写入比例、递增状态和退出顺序。raw/compressed whole-VM offload 使用独立 fresh-live 分组；私有 COW offload 拒绝、KSM 与冷回收互斥作为正确性门禁。读取完整 cgroup anon/file/kernel、CPU/peak/PSI/OOM 与所有 runner smaps，保留来源收据、输入清单、完整失败。预检一轮与正式至少五轮分目录；未运行条件标未测，不报告小样本尾延迟。禁止实例改变全局 KSM；扫描开启的实验仅在管理员预先配置的受控宿主执行，记录预算与扫描时间窗，deadline 到达不是产品失败。
- **Firecracker 对照扩展：** `firecracker_ksm.py` 使用相同页面生成器、64 MiB payload、四 VM 和组预算，测量独立 fresh boot 的 RAM-VMA PSS/KSM、20 秒窗口及 25/100% 写入完整性。仅使用安装版本支持的去重接口；没有接口的 advice-on 标为 unsupported，不注入建议、不把 scanner 开启当作 guest RAM 可合并。跨内核、backing、启动方式的批次只并列展示，不作纯 VMM 排名；最小 PID-1 worker 的组计费不能直接与 SDK checkpoint/runtime 组计费比较。
- **自适应扫描对照扩展：** `benchmark/memory/scanner_compare.py` 比较 fresh 私有 RAM 关闭去重、宿主默认参数 KSM、pVisor UKSM-inspired daemon 物理页池；后者不是原版 UKSM 内核补丁。四个新 VM 各 256 MiB/1 vCPU/64 MiB payload，整组四核/2 GiB/零 swap；三种内容、统一 60 秒 ready 后扫描窗、25/100% 写入完整性。预检每格一次，正式至少五轮随机交替，不拼接历史结果。保留整组 PSS、cgroup 内存/CPU、daemon、KSM advice/实际合并、全局 ksmd CPU 独立计数及完整原始证据；全局 CPU 不能严格归因到本组，固定窗口不代表收敛。KSM 必须由管理员预配置，协调器不写 sysfs。所有失败保留并停止批次；已有完整性/资源/外部 VM 与构建干扰门禁适用。报告中位数、范围和配对 bootstrap 95% CI，不作尾延迟或纯扫描算法归因。可选线性扫描制品必须只替换物理页候选调度，并冻结差异后独立登记对照条件。
- **Firecracker 与池化曲线扩展：** `benchmark/memory/pool_compare.py` 使用相同静态 guest worker、64 MiB payload 和逐字节/独立 SHA-256 oracle，主基线为原版 Firecracker fresh boot，辅助控制为 pVisor off/KSM/物理池/sealed 压缩池/实例内压缩。两者各四个 256 MiB/1 vCPU VM、整组四核/2 GiB/零 swap，阻塞等待控制输入，不引入 Python payload 或高频文件心跳。60 秒 ready 后窗口，外部每 50 ms 记录完整组计费曲线，每 500 ms 记录进程 PSS；包括 daemon，记录独立全局 ksmd CPU。保存 0/1/2/5/10/20/40/60 秒边界、首次全量读回、25/100% 私有写入、peer/退出完整性、实际 RAM advice/共享映射证据。启动期间可开始扫描，曲线须保留启动到 all-ready 的时间关系，不称同步扫描起点。不同内核及 virtio-blk/virtio-fs、guest supervisor 差异显式披露；原版 FC 未提供合并开关时只运行其真实默认，不注入建议，也不标成 FC+KSM。各机制同时改变块大小/缺页恢复，不能把全部差异称为纯 codec 成本；codec 与哈希/IPC/映射归因须独立诊断。预检 n=1 与正式至少五轮随机交替分目录，失败停止并保留；只读宿主配置，不改变 KSM。源码、输入、制品、命令及完整原始曲线保存在 `.data/`，工程结论不进入用户 benchmark 正文。
- **写后释放窗口：** 曲线协议 v3 在 100% 私有写入及 peer 校验后，保留四 VM 30 秒，另存 1/2/5/10/20/30 秒计费、PSS、内核分类与 CPU；随后完成原生退出及 survivor 校验。区分即时双份驻留、旧槽释放延迟和稳定管理开销。v2 没有此窗口的批次只保留其原口径，不拼入 v3。原 60 秒闲置窗、58 项完整内容与生命周期校验、四核/2 GiB/零 swap 和每条件 180 秒资源期限不变。正式汇总重验完整矩阵、至少五个随机轮次、来源/输入/观察者摘要和完整写后窗口，未达到的回收阈值保持删失，不填作零或 60 秒。
- **Docker 对照扩展：** 独立 rootless Docker daemon 与四容器共用一个受限 systemd slice，将 dockerd、containerd、shim、连接客户端及应用完整纳入四核/2 GiB/零 swap；每容器 256 MiB/一核配额。协议 v4 为所有条件统一设置 256 任务上限，并核对实际上限和任务耗尽事件；旧 v2/v3 保持原 128 任务校验，不混入新正式批次。`prepare_docker.py` 使用冻结的同一静态 worker、Python userspace 和 `.so`，每组独立镜像存储副本。镜像导入在测量前，daemon 启动包含在启动曲线。宿主未委派 cpuset 时由静态 launcher 在 payload 分配前设置亲和性，并核对实际 PID/亲和性、容器与完整组限制、递归 PSS、原生退出及同一完整性 oracle。容器共享宿主内核，rootless 与独立 daemon 的成本显式标注；应用 PSS 和完整组计费同时报告。不得漏掉子 scope、以 `docker stats` 替代全组核算，或将此配置外推为所有 Docker 部署。只操作专属 daemon/socket/镜像，不操作现有宿主容器。Docker 静态与共享库完整预检已通过，每条件 N=1；正式随机轮次未完成，单次预检不能标为正式结果。
- **文件读取驱动共享库：** `benchmark/memory/library_compare.py` 独立批次使用同源 Python userspace 和实际 `dlopen` 的 64 MiB 唯一随机页 `.so`。七个条件为原版 Firecracker virtio-blk、独立 rootless Docker、pVisor 普通 rootfs off/KSM、同二进制物理池文件 READ 提示关闭/开启、显式不可变 DAX 参考。后者不是自动 rootfs 共享。沿用四 VM、资源/干扰/58 项完整性门禁与 60 秒闲置、30 秒写后窗口，正式至少五轮预定随机顺序；不与静态 worker 矩阵合并。空闲计时后由组外观察者核对库页的完整字节、backing inode/offset 及前后 present-file PTE，仅描述观察到的跨 VM 同槽共享，不以此代替完整组净内存。记录 userspace 文件清单及 ext4 字节、源库前后摘要、实际 DAX 属性和全局 ksmd；物理池未共享目标页是有效的零收益，不按速度剔除。额外观察阶段单列，不计入首次读回和 60 秒 CPU。普通 mutable lower 的 READ 仅提供候选顺序，不提供不可变性或合并授权。
- **历史入口：** `memory_scale.py` 调用 SDK `vm_memory_scale` example；实验方案见 `benchmark/pvisor/MEMORY_SCALE_PLAN.md`。Firecracker 工程对照入口 `firecracker_ksm.py`，报告见 `benchmark/pvisor/FIRECRACKER_KSM_REPORT.md`。

### B-MEMORY-DIAG：去重登记、COW 与文件回收的机制验证 {#b-memory-diag}

- **角色：** diagnostic；结果不进入用户 benchmark 正文。
- **Motivation：** 在没有 KVM/FUSE 或没有启用 KSM 扫描的宿主上，区分区域建议登记、不可变基线共享、私有写入隔离和原始 backing 回收，避免把登记字节或进程 RSS 当成实际去重收益。
- **想要的结论：** 给出当前宿主上 advice 安装状态、每映射 smaps 的 PSS/KSM 字节、COW 完整性、原始文件回收后的驻留与读回校验；缺少真实 VM 或扫描器时明确记为未测。
- **实验设计：** 三次独立 64 MiB 映射试验；同 inode 双私有基线、相同内容双匿名映射和单共享磁盘文件分别测量。固定非零重复页、完整字节校验；记录内核、文件系统、KSM 全局状态、来源摘要及命令。禁止改变宿主全局 KSM 设置。smaps PSS 仅描述选定映射，不代表整机净节省；不报告尾延迟或生产密度。
- **入口：** `crates/pvisor-vm/src/ram_dedup.rs` 中 Linux ignored `memory_diagnostic` 测试，使用显式 `cargo test --ignored --nocapture` 特殊诊断 runner。原始数据保留在 `benchmark/pvisor/.data/`；复现命令与机制报告见[历史诊断手册](https://github.com/DeepLink-org/pvisor/blob/555e750105e8072e0b85030dfb36226c66dae206/benchmark/pvisor/README.md#memory-mechanism-diagnostic)。

### B-COLD-RUNTIME-ENG：Linux 实例内冷压缩的真实回收与恢复 {#b-cold-runtime-eng}

- **JSON 入口状态：** 未准备 [memory/cold_runtime.json](memory/cold_runtime.json)（拒绝测量）。

- **角色：** engineering A/B；报告留在 `benchmark/pvisor/`，不发布生产密度结论。
- **Motivation：** 验证 Linux 内核缺页恢复、自动回收和实例内压缩存储的组合能否安全降低运行 VM 的宿主占用。
- **想要的结论：** 明确实例内 cold off/on 的完整受限 cgroup 内存、RAM PSS、压缩 store/临时峰值、冷页和恢复计数，以及全部 payload 摘要、mutation、设备 I/O、退出；原始随机内容是否拒绝无益回收。
- **实验设计：** 初始 1 VM 新实例 off/on、256 MiB/1vCPU、64 MiB 重复/独有随机数据，每格固定两段冷窗口和两次全量恢复；组四核/2GiB/零 swap，最多四 VM，无全局 KSM/sysctl 修改。kernel-fault userfaultfd 权限由用户授权。每条件独立新 cgroup，固定等待和 deadline，完整保留失败，不以 codec 字节当作净内存节省。初始预检每格 n=1，计时含 debug/校验边界，先正确性后扩展。
- **历史入口：** `crates/pvisor/examples/vm_cold_runtime.rs` 与 `benchmark/pvisor/linux_cold_runtime.py`；报告 `LINUX_COLD_RUNTIME_REPORT.md`；同源冻结 GNU release 预检与加工 CSV 见 `benchmark/pvisor/COLD_RUNTIME_RELEASE_REPORT.md`，独立成批，不与既有 cohort 合并。

### B-VCPU-IDLE-ENG：真实 guest 的 vCPU 等待窗口与观测开销 {#b-vcpu-idle-eng}

- **JSON 入口状态：** 未准备 [memory/vcpu_idle.json](memory/vcpu_idle.json)（拒绝测量）。

- **角色**：engineering A/B；EXP-001 M0 observe-only，不进入用户 benchmark 正文。
- **历史入口：** `benchmark/pvisor/vcpu_idle.py`，真实 VM SDK example `vm_vcpu_observe`；协议 `benchmark/pvisor/vcpu_idle_plan.md`。
- **Motivation**：决定当前后端观测是否足以发现真实 guest 等待机会，以及开启采集与有界采样的成本是否值得继续研究。
- **想要的结论**：按后端/负载报告窗口、Unknown 与拒绝原因，observer off/on 的同批配对 wall/CPU 差异及 bootstrap 95% CI；无法证明的能力明确未测。
- **实验设计**：同机同制品，fresh VM，sleep/busy/短 timer，1/2 CPU 与 SMP 单 CPU busy 负对照；预先保存 seeded 随机配对顺序，完整输出校验、有界采样、超时、来源及失败保留。KVM_RUN 是 Unknown；HVF WaitingForEvent 不证明 Linux runqueue 空闲。无 pause/offload、全局 sysctl 修改或自动策略；卸载收益未测，M1/M2 未实现。

### B-COLD-STORAGE-DIAG：冷压缩存储的空间与完整性边界 {#b-cold-storage-diag}

- **角色：** diagnostic；不进入用户 benchmark 正文。
- **Motivation：** 当本机没有 live pager 或实例内后端时，验证可运行的编码存储是否保持全部内容，并区分 encoded payload 缩减与真实 VM 驻留收益。
- **想要的结论：** 64 MiB fill、非填充可压缩和确定性随机数据的编码字节、对象数、两次完整读回及编码/恢复墙钟成本；真实自动回收和实例内 pager 明确标 unsupported/not implemented，不以存储测试替代。
- **实验设计：** 新进程、新的实例独占 CompressedPool，每块 64 KiB，三次独立执行；填充模式允许对象复用，其他模式保持块内容唯一以分开压缩与去重。全字节检查，拒绝校验失败，记录原文/编码 SHA-256 身份、来源/制品摘要和完整失败。编码字节排除索引、allocator、scratch 和原 RAM；不宣称净物理节省或业务延迟。无 VM、无全局 KSM 修改。
- **入口：** `crates/pvisor/examples/cold_storage_probe.rs`；历史运行命令与报告见[归档手册](https://github.com/DeepLink-org/pvisor/blob/555e750105e8072e0b85030dfb36226c66dae206/benchmark/pvisor/README.md#cold-runtimestorage-validation)。

### B-IMAGE-FORMAT-ENG：分帧目录索引和小文件聚合的存储对照 {#b-image-format-eng}

- **入口：** `storage/image_format.json` → `storage/image_format.py`；专用、显式运行的 ignored Rust storage runner，两版使用同一 runner 源码，不作为普通测试计时。
- **角色：** engineering A/B；不进入用户 benchmark 页。
- **Motivation：** 判断新存储格式相对固定基线的元数据准备、精确查找、小文件读取、全目录枚举及持久存储变化。
- **想要的结论：** 同源合成目录输入下，各阶段毫秒、索引/内容逻辑与分配字节、对象数，以及配对中位差的 bootstrap 95% CI；不推导 VM 启动、mmap、S3/WAN 或应用吞吐结论。
- **实验设计：** 冻结基线和候选 release 测试制品及同一 runner；固定 seed 生成唯一 1 KiB 小文件，分别用重复 SHA-256 字节和 SHAKE256 高熵 payload，覆盖平坦大目录和多目录，源和两个 cache 均为本批次新私有目录。两后端分别为 filesystem 和本地 pool，独立成批。保留宿主页缓存，每次新进程、空解码缓存，不称冷磁盘；正式测量随机交替 30 轮、3 轮预热，不丢弃慢样本，任何输出/文件长度/完整内容或枚举计数错误使批次失败。首次发布单独计量，不能将单次构建差异当延迟统计；排除源树、制品和测量证据的容量。固定 CPU，保存全部命令/原始阶段计时、环境、源码与制品摘要、逻辑及分配空间库存；同时记录宿主负载，受干扰批次明确披露。

### B-IMAGE-STORAGE-ENG：本地镜像池能节省多少磁盘空间 {#b-image-storage-eng}

- **JSON 入口状态：** 显式 Python 入口 [storage/image_storage.json](storage/image_storage.json)，调用 `storage/native_docker.py --phase storage`。

- **角色：** engineering A/B；库存、日志及来源保留 `benchmark/.data/image-storage-*`，不发布到用户 benchmark 页。
- **Motivation：** 判断压缩内容池相对完整解包及 Docker 实际镜像存储的容量收益，以及多镜像内容共享是否提供额外节省。
- **想要的结论：** 固定 linux/amd64 manifest 的单镜像及组合库存，分别报告 pVisor 完整存储、Docker 完整存储、压缩 blobs 和解包树的字节与分配块；明确 metadata、层共享、删除后残留和计量边界。
- **实验设计：** 同一宿主、文件系统和来源 digest，新的私有 pVisor store 与独立 rootless Docker daemon，禁用实验目录的 Btrfs 透明压缩。Docker 使用 containerd overlayfs snapshotter，并记录与宿主发行配置的差异；不操作既有 daemon 的镜像/容器。按 manifest/config/layer SHA-256 验证来源，检查镜像能读取已知内容；硬链接仅计一次。静态库存可重复采集，报告每次原值及范围；不是延迟采样，不从容量计数推导速度或 mmap 收益。源下载缓存、测量工具和二进制不计入任一镜像存储；包含各后端的镜像内容和元数据，Docker 空 daemon 的固定开销另列。失败保留，不用独立单镜像之和代替真正组合存储。不将 rmi 后未 GC 的空目录当作可回收空间。
- **历史入口：** `benchmark/image_storage/run.py`，复现与计量边界见该目录 README。

### B-NATIVE-DOCKER-ENG：同镜像原生容器与 V2 VM 的启动和内存 {#b-native-docker-eng}

- **入口：** `storage/native_runtime.json` → `storage/native_docker.py --phase runtime`。
- **角色：** engineering A/B；与容量库存分开成批，结果写入镜像存储实验记录，不替代用户页数据。
- **Motivation：** 在同 digest Ubuntu 已准备、无 SDK/API 包装时，直接比较原生 Docker/runc 与 pVisor V2 容器 VM 的首条正确输出和完整部署内存，检验磁盘节省是否伴随运行代价。
- **想要的结论：** CLI 启动到精确 Ready 行／正常退出的配对中位差与 bootstrap 95% CI；新产品组在零／一／四实例阶段的完整 cgroup memory.current 中位数、范围、anon/file/kernel 分类与扣除空服务后的实例摊销增量。不能把 VM guest RAM 和容器进程限额称为等价隔离或整机新增物理内存。
- **实验设计：** 相同 linux/amd64 manifest、独立私有 rootless Docker 29/containerd overlayfs 数据目录和 V2 pool、冻结 release CLI。启动三轮预热、三十轮固定种子随机配对，新实例、保留宿主页缓存、不含镜像获取／daemon 启动，观察完整正确 Ready 行。内存独立五轮随机交替，每臂新受限四核／4 GiB／零 swap slice，包含 dockerd/rootlesskit/containerd/shim/容器或 supervisor/VMM，观察者在组外；镜像导入在同组内先完成，空基线包含其缓存计费，空闲每阶段三秒取最后两秒中位数。每实例 1 CPU／256 MiB 配置，明确 VM 配置 RAM 与容器 limit 的范围差异。两臂使用相同的委派叶保持进程并计入空基线；相同镜像的 taskset 在应用前设置相应 CPU 命名空间的 mask，避免 runc 在无 cpuset 委派时恢复为全宿主 CPU。窗口成员见证不证明所有短暂 init 线程过去的亲和性。核对实际 cgroup 成员、CPU 亲和性、memory/oom/swap、正确内容、私有 token、空容器清理；保留预检与失败，不从短峰值 RSS 或 docker stats 推导容量。无全局 sysctl/KSM/缓存修改，不操作既有 Docker daemon。所有库存和原始时钟留在新 `.data/`，不混入历史 V1 或 OpenSandbox 数字。

### B-CLUSTER：增加机器和资源后，能否得到更多有效结果 {#b-cluster}

- **文档：** 无用户页；原 `cluster-scalability.md` 已删除，历史证据只保留在本地归档。
- **状态：** 已退役；无活动测量、发布入口或用户页。旧 Controller/Worker 数据不是当前 daemon 的吞吐、密度或历史成本。
- **角色：** user-facing（历史证据）
- **Motivation：** 规模化运行 Agent 时，用户关心的是增加 Worker 和资源能不能线性地增加有效产出，以及控制面在长期运行后是否会成为瓶颈。
- **想要的结论：** "在固定的总资源预算下，每秒完成的有效任务数随 Worker 数增长的曲线"；"控制面在保留 N 条历史记录时的内存和重启耗时"。
- **实验设计：**
  - 固定包含 Controller 和全部 Worker 的总 CPU/内存预算，另保留每个 Worker 的资源上限，扫描 Worker 数量。
  - 以完成且通过校验的任务数作为产出指标。
  - 控制面的历史规模单独扫描。
  - 不能只报告就绪时间来代替吞吐。
- **历史入口：** 无。旧 `cluster_scalability.py`、`cluster_worker.py`、`controller_history.py`、专属测试及绘图/发布 helper 随 Controller/Worker 退役而删除；不得改名为 daemon 测量。历史数据只回答冻结旧制品的问题。B-DENSITY 与 B-VM-MEMORY 的需求继续保留，其通用 JSON 模板尚未准备；历史本机探针不能替代 daemon 或跨主机实验。

### B-MACOS：macOS 上的工具和迁移成本 {#b-macos}

- **JSON 入口状态：** 未准备 [agent/macos.json](agent/macos.json)（拒绝测量）。

- **文档：** 并入 `filesystem.md` 和 `startup.md` 的 macOS 小节
- **角色：** user-facing
- **Motivation：** macOS 用户的对照对象通常是 Docker Desktop。他们需要知道在 Apple Silicon 上，pVisor VM 的工具执行和启动相对 Docker 如何。
- **想要的结论：** "在 Apple Silicon 上，pVisor VM 与 Docker Desktop 在相同工具负载下的耗时对比"。
- **实验设计：** 同机随机交替执行，使用相同的 Alpine 环境和工具负载，分别计时 worker 耗时和完整任务耗时。
- **历史入口：** `macos_docker_tools.py`。迁移版本 A/B 另属 B-MACOS-ENG。

### B-MACOS-ENG：macOS CLI 迁移的工程对照 {#b-macos-eng}

- **JSON 入口状态：** 未准备 [agent/macos_ab.json](agent/macos_ab.json)（拒绝测量）。

- **文档：** 技术分析与工程报告，不进入用户页正文。
- **角色：** engineering A/B
- **Motivation：** 开发者需要防止 CLI 迁移导致启动、文件工具或冷页恢复回归。
- **想要的结论：** 同机两个冻结版本的配对中位数差异与 95% 置信区间。
- **实验设计：** 相同 rootfs、firmware 与预算，随机交替、检查输出与隔离；诊断另列。
- **历史入口：** `macos_migration.py`。

### B-COMPARE：端到端任务与强化学习训练的场景分析 {#b-compare}

- **文档：** `agent-tasks.md`（整合 B-AGENT-TASK 的实测与任务场景分析）、`compare-rl-infra.md`（强化学习训练）；隔离和回放证据分别由 B-ISOLATION、B-REPLAY 维护。
- **角色：** user-facing（综合页）
- **Motivation：** 用户需要按完整任务或 rollout 流程选择执行层，判断现有 Agent 沙箱、容器、VM、Git 工作区和训练系统是否需要改变。
- **想要的结论：** pVisor 在两类场景中的实测优势、额外成本、兼容性失败和选型边界；每条定量结论链接到 owning user-facing benchmark 的数据与条件。
- **实验设计：** 场景分析不做新测量，复用启动、惰性镜像、文件系统、审查合入、容量、隔离、回放等独立实验，不合并批次或相加中位数。原生 Agent 沙箱、Docker/devcontainer、云端和隔离基座的分析整合进端到端任务；OpenHands/SWE-Gym/verl 的职责与限制整合进强化学习训练。没有同条件数据的方案只说明适用需求和缺失验证，不给数值排名、不引用宣传数字。未执行完整 RL 训练时，不推导有效 rollout 吞吐、reward、任务成功率或账单收益。

### B-PROCESS：Run 本身的进程级开销（CI 回归门禁） {#b-process}

- **文档：** 无用户文档；结果用于 CI 和 PR
- **角色：** engineering A/B
- **Motivation：** 防止 Run 的启动和 Bundle 读取在日常开发中出现回归。
- **想要的结论：** "候选版本相对主干，最小 Run 的耗时和 status 读取耗时没有超过阈值的回归"。
- **实验设计：** 同机同套件；smoke 至少2次正确性预热、nightly至少10次，两者均为50个统计样本、每条件5秒目标测量预算。Criterion额外预热仍为100ms。保留所有慢样本与失败，不重测择优；默认15%中位数阈值不变。
- **入口：** `mise run benchmark -- smoke` / `nightly` 通过 Rust/Criterion 测量四种条件；设计见 `benchmark/process/smoke.md` 与 `nightly.md`。准备与正确性检查不计入返回的耗时，逐操作证据与 Criterion 统计分别保存。

### B-VM-STARTUP-ENG：直接启动与 daemon 预热启动的独立 PR 专报 {#b-vm-startup-eng}

- **角色与问题：** engineering A/B。从创建到 guest 内核启动完毕、首个用户命令开始执行，调用方要等多久？
- **实验设计：** 同机 4 vCPU / 256 MiB。直接启动从宿主发起 VMM spawn 至收到首个 guest 命令入口写出的完整标记；daemon 从客户端发出 HTTP Create 至观察到该请求指定的入口命令在已停泊 VM 的独占文件系统中写出本次标记。均用宿主单调时钟；不以 VMM 启动日志、API Running 或命令完成代替入口标记。
- **判据：** 两个 pVisor 直接启动项和 Linux daemon 预热命中项分别对比本后端基线，阈值 15%；Firecracker 直接启动作参照。Rust native 和 Firecracker 不支持该 daemon 预热路径，明确标 N/A；缺少命令开始证据、基线或预热命中不能通过。
- **入口：** [`vm/startup`](vm/startup.md)，独立于 [`vm/guest`](vm/guest.md) 运行时表。

### B-VM-GUEST-ENG：guest 内部操作的回归门禁 {#b-vm-guest-eng}

- **角色与问题：** engineering A/B。候选版本是否使 Linux 固件或 Rust native guest 的计算、系统调用、进程间通信、跨 vCPU 唤醒、内存、磁盘文件或 virtio-fs 多文件元数据操作变慢？
- **结论形式：** 按后端、负载列出基线和候选的 Criterion 中位耗时。两个 pVisor 后端各自对比本后端基线；顺序比较单项变慢超过 15% 时，用 16 对平衡试次复核，复核的配对变化下四分位仍超过 15% 才失败。固定 Firecracker 是同机参照，不是产品性能下限。
- **实验设计：** 同一台 Linux x86_64/KVM 主机，256 MiB，使用相同静态探针；保留原 17 项（1 vCPU，跨 vCPU 唤醒项为 2 vCPU），另以 4 vCPU 跑同一组负载。每项只和同后端、同 vCPU 数的基线比较；各版本用自身默认定时器策略。每次新 VM 在 guest 内计时。分别采样整数循环、系统调用、单/跨 vCPU 双进程管道往返、内存复制和匿名映射首次触页。文件负载区分顺序写、预热后顺序/乱序读和乱序覆写；磁盘写含 fsync；`/work` 上另外创建、`stat` 和删除 32×32 个文件，覆盖 virtio-fs 根的多文件元数据路径。tmpfs 单独测数据读写、单文件元数据和多文件目录遍历。检查数据、挂载类型和成功完成标记；4 vCPU 组另核验 guest 在线 CPU 数，跨 vCPU 唤醒项还要确认两端位于不同 vCPU。缺项或失败不计作通过。pVisor 使用 virtio-fs，Firecracker 使用 ext4/virtio-blk，不宣称裸盘等价。跨 vCPU 唤醒和多文件元数据项直接来自 kata 3.31.0 对照中发现的跨核 IPI 与目录元数据路径，用来防止后续回归。
- **Stage 口径：** 两种 pVisor guest 的四个磁盘负载和文件树负载在 `/work` 测，使用不可变空 lower 和每 VM 独占的新 upper/work，不含 review/apply；其他负载及 Firecracker 路径不变。保持原操作、计时边界和校验，重建两版，不与直通历史样本混用。
- **入口：** `mise run benchmark -- vm/guest`；[复现与门禁](vm/guest.md)。这是顺序测量的工程门禁，不发布跨后端加速结论。
- **机制诊断：** [Rust guest 共享文件 I/O](evidence/native-guest-file-io.md) 分开验证热读的属性校验、同步写的确认、tmpfs 目录遍历和新文件分阶段发布。
- **#212 后续：** [可变文件的请求与确认](evidence/native-file-handoff.md) 对照标量和散读、精确写入、宿主 RAM 屏障与显式新树发布；不更改原门禁或为 `:rw` 延迟确认。
- **物理核心准入：** [队列交接](evidence/native-queue-handoff.md)用同核 SMT 线程与不同核心分别核验协商。在仅允许同一物理核心的条件下，比较两版均请求交接时的热读与写加同步；不改变三后端门禁。
- **自动交接诊断：** 使用同一候选制品，比较 `0` / `1` / `auto` 在连续读写、间歇读上的时间与 CPU 成本；另用 profile 确认协商，回退不得计作成功启用。独立于原 45 项矩阵。
- **两版读路径归因：** 单 vCPU Rust native 热读或乱序读超过顺序阈值时，在同一 runner 上做 16 个区组，每组以固定种子打乱 `auto`、`1`、`0` 的顺序，各模式内两版本的先后平衡。用单独的 VM 采集两版实际协商与交接/内联计数；证据不参与门禁判定。
- **[Rust native idle arm 诊断](evidence/native-idle-arm.md)：** 同一宿主和内嵌 guest 制品、同一静态 stdin fixture，Linux x86_64/KVM、1 vCPU/256 MiB。三组为周期 tick（关闭 handoff）、ABI v2 的 50 ms 重试（`PVISOR_DIAG_NATIVE_IDLE_WAKE=0`）和注册 LAPIC 唤醒。先验证唤醒和退出；各组用 fresh VM，固定 CPU affinity，随机交替，按 ready 后 1 秒的整个 runner CPU 时间、arm 到 pause ACK 的延迟分别报告。保留冻结制品摘要和全部样本；不据此推断真实 Agent 完成时间、P99、RAM 或并发容量。
- **[Rust native wall-clock deadline 诊断](evidence/native-wall-deadline.md)：** 同一制品在 Linux x86_64/KVM、1 vCPU 上随机交替启用／关闭 APIC deadline，两臂均不启用 idle handoff。检查 `timerfd` 和 futex 正确性，分别记录空闲硬件中断、忙时定时器 softirq 和 200 µs `timerfd` 唤醒超时量。不替代默认路径的 45 项门禁；以同一候选另跑一次开启 deadline 的矩阵，单独判定。
- **[Rust native 短阻塞诊断](evidence/native-short-io.md)：** 固定 Linux x86_64/KVM 单 vCPU，均启用 wall-clock deadline，交替比较 idle 重编程优化前后与按需 worker／抢占 deadline。检查 `timerfd`、管道往返和间隔 1 ms 的热读；分别记录 guest 延迟与整个 runner CPU 时间，不以中断数代替 APIC 写次数，不改默认门禁。
- **[Rust native CPU-time deadline 诊断](evidence/native-cpu-runtime.md)：** 同一单 vCPU 制品交替开关 CPU 执行区间记账，检验忙时中断数、CPU-time timer 在宿主争用下的到期行为，以及 `getpid` 和管道往返成本。优化采样时在同一随机区组中交替两版制品和两种记账模式，保留关闭记账的对照。另跑原有默认路径门禁，不以实验路径的正确性或中断数代替性能结论。
- **单 vCPU tickless 临时工程豁免。** 默认路径门禁的 16 对复核中，`getpid` 慢 26.52%，本核管道往返慢 16.29%。允许在这两项仍为 FAIL 时继续修复计账、空闲交接并定位固定开销。两项与同制品 periodic 配对的中位回退均降至 15% 以内，且原门禁复核通过后撤销豁免。数据及对照见[工程记录](evidence/native-cpu-runtime.md)。
- **[#219 红项复测](evidence/native-guest-regression-retest.md)：** 原 CI 制品和本地当前制品分别做热读配对，固定 virtio-fs 队列交接为 `auto` 或 `off`；此前本地红项另做配对和同制品顺序 A/A。区分版本差异、传输路径敏感性和测量漂移，不改门禁判据。
- **tmpfs 对照：** [匿名页、文件空洞和并发读](evidence/native-guest-tmpfs.md) 用上一轮制品与 PR #209 为独立基线，区分共享文件同步成本和 guest 内存文件的访问成本。
- **Linux 固件：** [virtio-fs 往返与目录发布](evidence/linux-fw-file-io.md) 记录同固件 tmpfs 配对、传输层消融、完整门禁和新目录的分阶段发布边界。
- **受限提交：** [定长批量提交](vm/packed-tree.md) 对照逐文件导出与 guest 退出后宿主一次导入；相同的新目录内容，区分生产结束、可见与同步确认，不改变普通共享写语义。
- **写入粒度：** [同一新目录的三档生产写入](vm/tree-granularity.md)，比较直接生成和 guest 本地生成后批量导出的完整发布耗时；不改变 gate cell 或用户默认挂载。
- **共享路径复测：** [复现](vm/shared-paths.md)。在 4 vCPU / 256 MiB 的 Rust native 直通根拆分原文件树探针的创建、stat、删除与清理后目录同步；1 次预热、18 次正式计时。三组独立 profile 分别跑 0–4 个阶段的前缀，以相邻前缀最终请求数之差估计阶段增量。另用现有八文件发布探针比较 shared/local/pack，1 vCPU / 256 MiB，1 预热组、18 次平衡随机区组，包含真实宿主同步和内容校验，不把八文件成绩外推到 1,024 文件。
- **父目录查找诊断：** 同一 4 vCPU / 256 MiB 直通根对照完整路径与持有父目录 fd；分别计时创建、stat 和删除，另用阶段前缀差分核对请求数。独立配对比较 Rust native 仅内联 `GETATTR` 与同时内联 `LOOKUP`，保持零 TTL，并使用热读作对照。复用 [树阶段探针](vm/shared-paths.md)，不改变原门禁负载。

### B-GUEST-KERNEL：为何做 Rust guest 内核、何时值得试用 {#b-guest-kernel}

- **文档：** `guest-kernels.md`（中英文），user-facing。独立于启动与运行时工程门禁。
- **问题与结论：** 在同机预算下，默认 Linux 固件、实验性 Rust native guest 与 Firecracker 在首命令、计算、IPC、内存和文件访问上各有什么取舍？解释对 Agent VM 的架构动机与当前试用边界，区分已支持能力、实测结论和未验证目标。按操作报告中位耗时与同区组差值区间，不合成总分；工程 A/B 与诊断只链接原报告。
- **设计：** Linux x86_64/KVM，4 vCPU、256 MiB、四个不同物理核的逻辑 CPU，同一静态探针和全新可写根。pVisor 两臂共用 VMM 和 virtio-fs；Firecracker 使用 Linux 与 ext4/virtio-blk，比较整条路径。直接启动从宿主 spawn 到探针首个命令标记；其余 17 项沿用 [guest 探针](vm/guest.md#测量内容)的 4 vCPU 口径。每项先运行一个不取样的区组，再做 30 个三臂区组；每连续六组覆盖随机打乱的全部六种顺序。不丢慢样本；挂载、输出、内容、退出或超时校验失败即停止并保留证据。报告 P50 和配对差的保守至少 95% 符号区间；检查分布形状，无尾分位。未测驻留内存、生产密度、网络、整条 Agent 工作流或等价持久性。
- **入口：** `mise run benchmark -- vm/guest-kernels`；[复现](vm/guest-kernels.md)。Rust benchmark 工具使用固定样本区组，不使用 Criterion 自适应采样或门禁基线。

## 检查清单 {#checklist}

提交 benchmark 相关改动前逐项确认：

- [ ] 已阅读本文件和路径上每一级目录的 README。
- [ ] 改动对应的注册表条目存在，脚本注释块与条目一致。
- [ ] 用户文档页严格按"Motivation → 实验设计 → 实验数据和分析"三节组织。
- [ ] Motivation 第一段是定性判断、首句直接回答标题；第二段是定量支撑，所有数字都能在本页的表或图中找到。
- [ ] 实验设计先回答"衡量什么"、再回答"如何测量"，且只描述当前批次。
- [ ] 结论以 pVisor 的技术选择、用户价值与适用条件为主线；对照身份明确，预期与实测区分，不利结果完整保留。
- [ ] 没有过程叙述、版本迭代史和内部代号；工程 A/B 和诊断结果没有进入用户页正文。
- [ ] 百分比变化来自同批对照，并附有置信区间；双峰分布与受干扰样本已按[规则](#data-rules)处理。
- [ ] 所有计入样本都通过了正确性和隔离校验，失败已单独计数。
- [ ] 中英文两版同步更新；加工表格、必要公开 CSV 与构建所需 JSON 已加入版本控制，完整统计、原始样本与制品清单位于忽略的 `.data/`。

## 目录

- [当前入口](README.md)：测量脚本、运行方式与报告格式。
- [`replay/`](https://github.com/DeepLink-org/pvisor/blob/555e750105e8072e0b85030dfb36226c66dae206/benchmark/replay/qwen3.6-results.md)：Qwen3.6 SandboxReplay 实验记录，保留历史样本，不作为产品保证。
- 用户文档：[`docs/src/zh/benchmarks/`](../docs/src/zh/benchmarks/index.md)。
- 技术分析：`docs/src/zh/lab-notes/*-performance-analysis.md`。

### B-SWE-RESIDENT-ENG：真实 SWE 工具与模型等待期间的 VM 资源 {#b-swe-resident-eng}

- **Fixed-cohort replay:** `replay/density_gate.py` opens the shared measurement window after every VM is prepared. It defaults to one cgroup-scoped reclaim and records the selected cache policy for verification. See `replay/README.md` for the natural-cache control and deployment interface.

- **Concurrent-controller diagnostics:** `replay/resource_sampler.py` and `replay/wait_timing.py` provide bounded blocking sampling, cancellation draining and wait attribution; opt-in engineering helpers only. See `replay/README.md` and `replay/sampling-evidence.json`. No new public benchmark claim or measurement entry.

- **Model-free single-task adapter:** `replay/workload.py` reuses normalized command/wait semantics with current pVisor CLI and optional AgentENV transports. See `replay/README.md` for initialization, evaluator classification and create-through-cleanup timing. This is engineering-only tooling, not a replacement for B-REPLAY native context recovery, a prepared density campaign, or evidence for historical offload gains. It does not change the unprepared `agent/swe_resident.json` measurement/publication entry.

- **JSON 入口状态：** 未准备 [agent/swe_resident.json](agent/swe_resident.json)（拒绝测量）。

- **角色：** engineering A/B（resident 基线与可选单 vCPU 管理对照）。
- **Motivation：** 为判断模型等待期间 VM 保留的内存是否值得卸载，先把真实工具调用与宿主资源时间序列对齐。
- **想要的结论：** 显式选择的一批题目在持久 microVM 内是否可完成 Agent/验证流程，并产出可审计的 CPU、memory、模型请求和工具阶段记录；成功运行前不声明优化收益或解题率。
- **实验设计：** 首批为 SweEval 的 NodeBB 291、Vuls 666、qutebrowser 667；扩展题目另记批次，不能混合不同配置统计。mini-swe-agent 2.4.6 在宿主调用外部模型，所有工具在每题一台持续运行的 VM 内执行；首批任务资源为 2 vCPU、7168 MiB guest RAM，其他任务沿用任务定义资源，服务 cgroup 另留 2048 MiB VMM/helper 预算、零 swap。串行执行，镜像准备与初始化/验证单列；250 ms 采样，模型等待包含 API 排队、推理和网络。完整保留失败、镜像 digest、原生轨迹和版本。宿主 Agent/外部模型计算不计入 VM cgroup，不能据此推断整个系统资源或纯 reasoning 时间。
- **历史入口：** `benchmark/pvisor/sweeval/run.py`；`smoke.py` 和 `trial_smoke.py` 仅为诊断与协议验证，不属于真实 SWE 性能样本。复现见同目录 README。


This isolated engineering cohort compares single-vCPU baseline, pause/resume and offload using the same VM-bound Gateway and event-driven worker. It retains task/verifier results, per-transition timing, cgroup and RAM residency; live model variation is not treated as causal latency overhead.
