# `pvisor` 命令参考

在 Unix 上，`pvisor run` 在独立的 Linux VM 中创建容器型 Session。Windows 有[独立的 WHP profile](platforms.md)。`pvisor spawn` 创建任务型 Session，省略子命令也默认进入 `spawn`。
Session 生命周期和变更审查命令直接操作 Session，不新增 `session` 子命令，
`replay` 从轨迹创建 Session。Session、Run 与 Execution 的关系见[执行模型](../design/execution-model.md)；现有 Session ID 和磁盘记录仍保留
`run-*`、`Run Bundle` 等名称。
Host、OCI VM 和透明 host-rootfs VM 的完整命令示例见
[使用 pVisor 运行工作负载](../guides/executors/index.md)。

根帮助（`pvisor` 或 `pvisor --help`）按 **Commands**（兼容 Docker 的容器命令）、
**Agent Commands**（`spawn`、`status`、`kill`、`review`、`apply`、`drop`、`inspect`、`checkpoint`、`suspend`、`resume`、`fork`）和 **Tools**
（已安装的 `daemon` 和 `replay` 伴随程序、`feature`、`help`）分组。帮助提供简短的
run-review-apply 示例；用 `pvisor help COMMAND` 查看详细选项。

```bash
pvisor spawn --safe -- claude
pvisor review last
pvisor apply last --path src
pvisor help suspend
```

帮助、版本和 feature 查询不输出 startup 日志。执行命令仅在命令解析完成后
打出 `process.entry` 和 `cli.parsed`；这些标记不测量完整的进程入口或参数
解析开销。

## 容器命令 {#container-commands}

`run`、`exec`、`ps`、`start`、`stop`、`restart`、`wait`、`cp`、`rm`、`logs`、
`build`、`pull`、`push`、`images`、`rmi`、`network`、`volume` 和 `builder`
提供 Docker 风格的选项子集，每个容器使用独立 VM，无需全局 daemon。
用 `pvisor COMMAND --help` 查看支持的参数。
`--safe`、`--stage`、`--executor` 等 Session 参数属于 `spawn`，不属于容器 `run`。

```bash
pvisor pull alpine:3.20
pvisor run --rm alpine:3.20 echo hello
pvisor run -d --name redis redis:7
pvisor exec redis redis-cli ping
pvisor stop redis
pvisor rm redis
```

在 Linux 和 Apple Silicon macOS 上，`pvisor start -a CONTAINER` 启动一个已停止的容器，
转发信号并实时显示本次运行的 stdout 和 stderr。命令返回本次运行的退出码，不接入 stdin。
`ps` 和 `images` 默认在终端对齐显示，`ps` 还显示创建至今和持续运行的时长。重定向输出时保留
原有的制表符分隔列；脚本可用 `--format` 或 `-q` 明确选择输出。

`pull --platform linux/amd64` 或 `linux/arm64` 选择镜像架构，`linux/arm64/v8` 是别名。
省略时使用原生架构。可以下载异构镜像，但尚未实现 CPU 模拟，`run` 和 `start` 只能运行原生镜像。
私有 registry 返回 Bearer challenge 时，可用 `--username` 搭配
`--password-stdin` 向 token 端点认证。`--password` 也受支持，但会让秘密出现在
进程参数中。未给出 `--username` 时，会使用 `$DOCKER_CONFIG/config.json` 或
`~/.docker/config.json` 中的静态 `auths` 条目。当前不支持 Docker credential
helper 或 Docker Engine API。

Unix 容器与任务 Session 使用 schema 4 记录，各有独立存储和命令能力。
容器 review/apply/drop 选择暂存绑定挂载。

若容器删除报告清理未完成，使用错误消息中的完整 ID 执行 `pvisor rm --retired FULL_ID`。
此命令拒绝仍有活动记录的容器。完整 ID 已不存在时返回成功，可重复执行。

### 用 `@root` 运行宿主已安装的工具 {#run-host-tools}

在支持 KVM 的 Linux x86_64 上，把 `@root` 放在镜像名的位置。它不是 OCI 镜像，不会被拉取
或出现在镜像列表中。VM 以实时宿主 `/` 为只读底层，写入留待审查，即使命令非零退出也会保留。
请从你可能要写回文件的项目目录启动：

```bash
pvisor run -v ../experiment:/:stage @root /bin/sh -c 'echo changed > example.txt'
pvisor review ../experiment --diff
pvisor apply ../experiment --path example.txt --dry-run --diff
pvisor apply ../experiment --path example.txt
pvisor drop ../experiment
```

对于 `@root`，`-v PATH:/:stage` 指定一个尚未使用的宿主目录来保存改动，不是绑定挂载源。
省略时使用默认 Session 存储，退出后打印路径。对于普通镜像，[`-v HOST:GUEST:stage`](#container-staged-binds)
仍暂存对已有绑定挂载源的改动。普通 `apply` 只写回 `@root` 启动时记录的项目范围。

Guest 默认断网，显式传 `--network bridge` 才开启网络。宿主上可读的文件（包括凭据）仍然可见。
`@root` 是前台 Session，不出现在容器 `ps` 中，不接受 `-d`、`--rm`、端口转发或额外挂载。
macOS 和 Windows 不支持。旧 `pvisor stage` 命令仍接受 `--stage PATH`，网络默认值仍是 `bridge`。

### Compose 项目（实验性） {#compose}

在 Linux x86_64 或 Apple Silicon macOS 上，用 `pvisor compose` 从单个 Compose
文件启动服务，无需 Docker daemon。完成 [VM 准备](../start/installation.md#docker-prerequisites)后，在空的演示目录中将以下内容保存为 `compose.yaml`。若容器存储中已有 `pvisor-demo` 项目，请改用未占用的名称。

```yaml
name: pvisor-demo
services:
  web:
    image: python:3.12-alpine
    command: ["python", "-m", "http.server", "8000"]
    depends_on: [cache]
  cache:
    image: redis:7
```

验证文件、等待启动、查看两个服务，再删除演示容器：

```bash
pvisor compose config -q
pvisor compose up -d --wait
pvisor compose ps
pvisor compose down
```

执行 `up --wait` 后，`web` 和 `cache` 都应处于运行状态。首次运行需要访问镜像仓库。
每个服务运行在独立 VM 中，可通过名称在项目默认网络内互访。启动时可等待声明的
依赖条件，包括健康检查和成功退出。把 `-f FILE` 和 `-p PROJECT` 放在子命令前。
`down` 默认保留镜像与托管卷。迁移现有 Compose 项目前请核对支持的参数和示例。
[Compose 命令范围](https://github.com/DeepLink-org/pvisor/blob/main/crates/pvisor-cli/README.md#compose-command-profile-experimental)

### 容器绑定挂载暂存（仅 Linux） {#container-staged-binds}

使用 pVisor 扩展 `-v HOST:GUEST:stage`，先审查绑定挂载的改动，再写回已有宿主目录。
Guest 看到写时复制视图；apply 前宿主源目录保持不变。必须使用 `./project` 或绝对目录路径
等显式 bind 源，以及绝对 guest 目标。已有 `:ro`/`:rw` bind 和命名、匿名 volume 行为不变。
`stage` 不适用于托管 volume，不能与 `ro`/`rw` 组合，也不表示完整 Docker 兼容。

对于已有的 `./project`，下列前台命令退出后再审查。先只读预览，再仅应用 `src`，
最后丢弃剩余候选改动：

```bash
pvisor run --name edit -v ./project:/workspace:stage alpine:3.20 \
  sh -c 'mkdir -p /workspace/src; echo kept > /workspace/src/staged.txt; echo discarded > /workspace/scratch.txt'
pvisor review edit --diff
pvisor apply edit --path src --dry-run --diff
pvisor apply edit --path src
pvisor drop edit
pvisor rm edit
```

`review`、`apply`、`drop` 接受当前容器存储中的实例名称或 ID（用 `PVISOR_DOCKER_HOME`
选择存储）。`--mount GUEST` 必须精确匹配某个暂存 bind 的绝对 guest 目标，不能使用前缀或
宿主路径。恰好一个暂存 bind 时可省略；多个时必须指定，即使只有一个仍有改动。
普通 bind 和 volume 不能被选为这些操作的对象。

对于已有、互不重叠的 `./project` 与 `./notes` 目录，显式选择各挂载：

```bash
pvisor run --name edits \
  -v ./project:/workspace:stage -v ./notes:/notes:stage alpine:3.20 \
  sh -c 'echo kept > /workspace/result.txt; echo discarded > /notes/result.txt'
pvisor review edits --mount /workspace --diff
pvisor apply edits --mount /workspace --all --dry-run --diff
pvisor apply edits --mount /workspace --all
pvisor review edits --mount /notes --diff
pvisor drop edits --mount /notes
pvisor rm edits
```

路径与 glob 均相对于所选宿主源目录：`--path src` 选择 `HOST/src`，不是 guest 的
`/workspace/src`。Apply 使用记录的源目录 scope 和目录身份，并检查 preimage 冲突，
不能改向其他目标。镜像 rootfs 独立，绝不写回宿主 `/`；暂存 bind 的 apply 拒绝
`--rootfs`。[Apply 选项](#apply-options)同样约束预览、显式选择和部分写回。

以下配置在启动前被拒绝：

- 暂存 bind 与 `--rm` 组合；应在审查后显式删除实例。
- 任一暂存 bind 与直接可写挂载混用，包括路径看似互不重叠的可写 bind 或 volume。
  允许互不重叠的只读挂载。
- 涉及暂存 bind 的 guest 目标或规范化宿主源路径重叠，包括相同路径和祖先/后代关系。
- 将宿主 `/` 用作暂存源，包括文件系统身份与其相同的别名。

Review/apply/drop 要求实例已停止且完成证据已确认；运行中的实例拒绝三种操作，
包括预览。`stop` 保留 stage，不应用也不丢弃。部分 apply 将未选改动继续暂存；
drop 丢弃剩余候选，但不撤销已应用的宿主文件。`start` 重启前，每个暂存 bind 的改动
都须通过 apply/drop 解决（或本来就没有改动）。重启创建新 generation 和新的 bind stage；
旧 stage 不能授权新 generation 的操作。

Pending apply ledger 或未知的完成/recovery 状态会阻塞清理，包括 `rm -f`；
强制删除不能绕过恢复要求。保留 stage、ledger 和完成证据以便显式协调处理。
证据缺失不等于未发生改动。Apply 不自动运行测试，也不提供原子多文件写回；
接受的改动须单独验证。远程 API 调用及其他外部副作用不在 apply/drop 范围内。

### 同机容器网络 {#container-networks}

`network create/ls/inspect/rm` 管理当前 `PVISOR_DOCKER_HOME` 中的逻辑网络。默认 `bridge` 支持按 IP 互通；用户自定义网络另提供容器名 DNS。`--network none` 不创建网卡，`--ip` 仅用于自定义网络。

```bash
pvisor network create --subnet 172.20.0.0/24 dev
pvisor run -d --name web --network dev python:3.12-alpine python -m http.server 8000
pvisor run --rm --network dev alpine:3.20 wget -qO- http://web:8000/
pvisor network inspect dev
pvisor stop web
pvisor rm web
pvisor network rm dev
```

同网络成员支持 IPv4 TCP、UDP、ICMP 和定向 ARP；外部出口仍受 TCP/DNS profile 限制。成员互访无需 `-p`，宿主访问才需端口发布。当前只支持允许范围内的 IPv4 /24，每个容器一个网络；IPv6、host 网络和 connect/disconnect 不支持。停止的容器仍保留地址与网络关联，需先删除容器再删除网络。

### 镜像构建

```bash
pvisor build -t app:local --network=none .
pvisor run --rm app:local
pvisor build -f Dockerfile --build-arg VERSION=1 \
  --output type=oci,dest=app.oci.tar -t app:local .
```

`build` 支持本地上下文、`-f`、可重复的 `-t`/`--build-arg`、`--target`、
`--platform`（仅原生架构）、`--pull`、`--no-cache`、`-q`、`--iidfile`、
`-o type=oci,dest=PATH`、`--network default/none`、`--cpus`、`-m/--memory`、
`--timeout`（每条 RUN 的秒数，默认 600）和 `--progress auto/plain`。
每条 RUN 使用新 VM，只能写入私有 rootfs overlay。上下文先捕获为私有副本，
仅由 COPY 复制，RUN 不挂载上下文。超时或失败会回收 VMM；前端死亡会关闭
生命周期管道并终止 VMM。后台进程不能跨 RUN 存活。默认网络沿用公开 IPv4
TCP/DNS 策略；`none` 不创建网卡。CPU/内存参数设置整个 VM 的资源。

支持的 Dockerfile 指令包括 FROM/AS、RUN、本地 COPY、已完成阶段的 COPY --from、
ARG、ENV、WORKDIR、USER、CMD、ENTRYPOINT、SHELL、LABEL、EXPOSE、VOLUME 元数据和
STOPSIGNAL。COPY 支持 JSON/glob、数字 --chown 和八进制 --chmod；支持
`.dockerignore` 及 Dockerfile 专用 ignore。变量支持简单 `$NAME`/`${NAME}` 展开。
`--build-arg NAME` 仅转发指定变量，构建参数不用于存放秘密。
产物是单个扁平 OCI layer，保留合并后的删除、guest 属主/权限、符号链接和硬链接。
成功后登记本地标签，可直接 run；普通失败清理私有暂存并保留旧标签。
前端突然死亡可能留下未发布的暂存目录。OCI 导出必须使用新文件。
成功的 RUN 会发布本地文件系统和配置检查点。命中缓存时跳过该 RUN 的 VM 启动。
`--no-cache` 跳过缓存读取，并刷新成功的检查点。使用 `pvisor builder prune` 清理可删除的检查点。

这是 Docker build 子集：拒绝远程/stdin 上下文、ADD、ONBUILD、heredoc、RUN mount、
secret/SSH/cache mount、名称形式 COPY 属主、外部镜像 COPY、扩展变量替换、
异构执行、设备节点和文件 capabilities。COPY 源路径不能穿过符号链接。
尚不支持推送到 OCI registry、Docker archive 导出或多平台构建。Apple Silicon/HVF 有原生验收覆盖，
Linux/KVM 需要单独进行运行时验收。

### 发布懒加载镜像 {#image-publication}

用 `pvisor push IMAGE --to URI` 或 `pvisor image push` 将本地镜像发布到 S3
或绝对 `file:///` 目录。JSON 回执包含固定的 `source`。接收端用
`pvisor image pull IMAGE --from SOURCE` 从 S3 或 HTTP(S) 导入，显式指定
`--refresh` 才能替换已有本地名称。使用 `--images-dir DIR` 直接访问 daemon 的预制模板目录。
操作示例见[共享镜像缓存指南](shared-image-cache.md)。

### 维护本地镜像池 {#image-maintenance}

`pvisor image df --json` 报告池格式、revision、对象、字节和可写投影占用。
`pvisor image prune` 回收未引用 revision、内容对象、废弃导入和过期投影，同时保护
catalog 标签和容器固定 revision；默认宽限 24 小时，`--all`、`--until`、
`--keep-storage` 和 `--dry-run` 显式控制范围。`pvisor image verify` 读取并校验所有
可达对象，损坏时失败。`pvisor image stats --endpoint tcp://127.0.0.1:PORT` 读取
进程内缓存服务计数；不带 `--endpoint` 时报告本地存储占用。

## Session owner 与持久操作 {#host-agentctl}

`pvisor spawn` 启动前端和私有 Session owner。活 status、kill、VM 控制与执行捕获
连接 Session 记录中的 owner；普通命令不需要 socket 参数。已停止 Session 的 status、
review、apply、drop 和 inspect 在调用方持有 `session.lock` 时直接执行。
有效 owner 仍持有 stage 时，apply/drop 拒绝执行。交互执行沿用原终端，允许
Ctrl-C 到达工作负载，并在退出后恢复前台进程组。

实例协议为 `pvisor-instance-control-3`。同 UID 私有 socket 使用有界换行 JSON，不接收终端描述符或 Guest
AgentCtl token。响应丢失、超时和取消之后，副作用仍可能已经发生，命令不自动重试。

新启动、已启用文件系统隔离的 Linux Host Session 可用
`pvisor exec --session -it SELECTOR /bin/sh` 连接 shell。shell 继承现有沙箱，
主任务退出时随之结束。暂停的 Session 和仅启用 Landlock 的 Host 路径拒绝连接。
用 `pvisor status SELECTOR --lifecycle --json` 轻量轮询生命周期。

控制协议所有权见 [Host 与 Guest AgentCtl](../design/architecture.md#host-agentctl)，
持久状态见[记录矩阵](../design/records-and-versions.md)。

## 实验性特性 {#features}

在调用方查询运行时特性，无需启动 Session 或连接 owner：

```bash
pvisor feature
pvisor feature list --json
pvisor --feature workload-aware-memory-offloading feature --json
```

每项包含 `name`、`stage`、`default`、`enabled` 和 `description`。`default` 是注册默认值；`enabled` 是默认值叠加本次查询的 `--feature` 选项。查询不加载 Run 配置，也不检查正在运行的 Session。启用值不代表平台可用或运行成功。

全局 `--feature NAME` 可重复，可放在 `spawn` 前后，也接受逗号分隔名称。未知名称被拒绝。`--` 后的参数属于工作负载。

```bash
pvisor spawn --executor vm --feature workload-aware-memory-offloading -- /bin/sleep 10
```

| 特性 | 阶段 | 默认值 | 范围 |
|---|---|---|---|
| `workload-aware-memory-offloading` | `experimental` | `false` | EXP-001 M0 原生 VM vCPU 观测；自动 offload 尚未实现 |
| `pvisor-fair` | `experimental` | `false` | 让本 Linux VM Session 的 vCPU 加入已加载的 `pvisor_fair` 调度器；无法加入则启动失败。镜像 VM 使用 `pvisor run --sched-ext`。 |

`workload-aware-memory-offloading` 要求最终 executor 为 VM，且构建平台为 Linux x86_64/KVM 或 Apple Silicon macOS/HVF。它不替换 executor 选择。HVF 运行验收尚未完成。原生 runner 会实际开启观测；目前没有 live Host 观测查询接口。

特性启用仅适用于 `spawn` 和特性查询，其他生命周期命令拒绝该选项；execution resume/fork 保留存储的配置。显式 Run 配置中的 `[features]` 也可启用特性；CLI 启用覆盖 `false`，省略保留配置。当前没有 CLI 禁用选项或持久化的 `feature enable` 操作。见[特性配置](config.md#features)。运行时特性与 Cargo 编译特性独立，既有 VM 内存参数保持不变。

## Daemon 与缓存命令 {#service}

`pvisor spawn` 与后续 Session 命令提供原生执行与审查；`pvisor run` 等容器命令管理独立 VM。直接调用 `pvisor-daemon` 准备模板并运行部分 OpenSandbox/E2B profile，或单独启用缓存/池组件。

```bash
pvisor-daemon prepare-image --help
pvisor-daemon serve --help
pvisor-daemon memory-pool --help
```

为 `pvisor-daemon serve --sandbox` 添加 `--memory-pool`，启用默认关闭的独立池组件。`pvisor-daemon serve --cache` 提供缓存服务。文件查询使用 Rust 缓存客户端。Node 运行时协议供原生调用方使用，没有 daemon acquire/release 适配器。NativeRuntime 嵌入 VM 执行；checkpoint/fork 与 stage/apply API 未实现。所有权、安装与部署边界见 [daemon 指南](../guides/daemon/index.md)。

其他未知名称按默认执行规则处理。不支持的控制命令 `ctrl` 是明确例外：
`pvisor ctrl`、`pvisor ctrl --help` 和 `pvisor help ctrl` 在 Session 准入前
拒绝并给出迁移提示，不会按默认规则运行名为 `ctrl` 的程序。控制 VM
使用下方 live VM 命令。`pvisor spawn -- ctrl` 仍表达显式工作负载意图，
不恢复旧控制 API。使用 `pvisor -- COMMAND` 显式执行程序。

## 按任务查找命令

- **运行命令：** 从[`pvisor spawn`](../start/first-run.md)开始，再用 `status --review`、
  `inspect` 和 `apply` 决定哪些修改进入项目。
- **理解执行边界：** 使用 `status` 和 `inspect`，然后阅读[执行指南](../guides/executors/index.md)。
- **继续轨迹：** 只有在已有受支持轨迹时才使用 `replay`，先阅读[回放指南](../guides/replay.md)。

第一次使用时，可以先运行并审查一个 Session：

```bash
pvisor spawn --safe -- codex
pvisor status --review last
pvisor apply last --path src
```

`last` 只解析默认存储中属于当前工作区的 Session；用 `--stage PATH` 时，后续命令传入该路径或 Session ID，见 [Session 与存储](../concepts/sessions.md)。

### 暂存与存储 {#暂存与存储}

下表描述默认 CLI 行为。显式配置的提交方式、可写共享和应用兼容策略可能改变写入去向。

| 运行方式或目录 | 写入去向 | 退出后的处理 |
| --- | --- | --- |
| 普通 host，未启用暂存 | 原工作区 | 已写入宿主；不能用 `drop` 撤销 |
| `--safe` 的工作区 | Session 存储中的写时复制 stage | 默认保留，供 `status --review`、`apply`、`drop` 使用 |
| 显式 `--stage PATH` 的工作区 | 指定 stage | 默认保留；该选项也启用暂存 |
| VM 工作区 | 指定 stage 或默认 Session 存储 | 默认保留 |
| VM 根目录的其他写入 | 私有临时 upper | VM 退出后丢弃 |
| `--safe` 的 HOME／`CODEX_HOME` 状态 | 独立私有 stage | 退出后丢弃，不进入工作区 Run Bundle |
| 显式 `--mount SOURCE:write` | 宿主 SOURCE | 直接持久写入，不经工作区 apply/drop |

Session 记录和 Run Bundle 保存在运行存储中。`--stage PATH` 选择位置，
不是 `--safe` 保留工作区改动的前提。文件审查不覆盖已经发生的远程副作用。

### 文件系统参数 {#文件系统参数}

macOS 的 macFUSE 临时工作区默认以启动 pVisor 时的当前目录作为 lower；
`/Volumes/pvisor-*` 是合并视图的挂载点，包含当前目录已有的文件。
显式配置工作目录或 OverlayFS base 时，以显式配置为准。

普通 host Session 默认将工作区写入直接透传到 lower。`--safe` 默认将工作区
改动保留在 Session 存储中，退出后用 `status --review`、`apply` 或 `drop` 手动处理。
`--stage PATH` 仅用于指定存储位置，不是保留改动的前提。

```bash
pvisor spawn --stage ../run-stage -- codex
pvisor spawn --safe --mount /opt/zcode:read --mount /var/lib/zcode:write -- zcode
pvisor spawn --access '**/.ssh:deny' -- zcode
pvisor spawn --access '.env:deny' -- codex
```

`--mount SOURCE:read` 向 host executor 授予原绝对路径的只读访问，要求 `--safe`；
`SOURCE:write` 直接修改宿主机。两者不支持改写 TARGET，不能与工作区、Session 存储或可写运行时路径重叠；
Linux 的私有 `/tmp` 内不能使用只读共享。不要共享含秘密的目录。
`--mount SOURCE[:TARGET]:stage` 则把 SOURCE 加入工作区写时复制视图的底层，并非独立目录挂载。
`--access PATH-GLOB:deny|warn` 默认累加配置、预设和 CLI 规则：deny 拒绝、warn 放行并警告。
清空配置与默认文件保护必须显式使用 `--clear-access`；之后再加入 CLI 规则。deny > warn。
访问规则不接受 `:read` 动作；警告使用 `:warn`，只读挂载使用 `--mount PATH:read`。

启动前配置静态文件与网络边界。
执行后用 `review` 审查暂存文件，用 `apply` 接受选定路径，再用 `drop` 丢弃剩余改动。
代理网络属于协作式边界：直接连接可能绕过代理。

```text
Commands:
  run         在独立 VM 中创建并运行容器
  pull        下载 OCI 镜像
  images      列出本地镜像
  rmi         删除镜像引用
  prune-staging 清理中断的本地导入
  prune       回收未引用的本地池数据
  df          查看本地镜像池占用
  verify      校验本地镜像内容对象
  stats       查看本地占用或缓存服务计数
  exec        在容器 VM 中执行命令
  ps          列出容器
  start       启动已停止的容器
  stop        停止容器
  rm          删除容器
  logs        查看容器输出

Agent Commands:
  spawn       启动 Session
  status      查看 Session 状态
  kill        终止 Session
  review      审查暂存变化与执行证据
  apply       接受选定的暂存变化
  drop        丢弃暂存变化
  inspect     只读查看 Session 文件系统
  checkpoint  create, list, show, delete, verify, import-base, verify-base, gc
  suspend     保存执行状态并暂停 Session
  resume      继续暂停的 Session
  fork        从暂存文件或 VM 执行状态创建分支

Tools:
  cache       构建、发布与查询缓存
  replay      回放 Agent 轨迹（安装后可见）
  feature     查询运行时实验特性
  help        查看命令详细选项
```

## 安全的第一次运行 {#安全的第一次运行}

```bash
pvisor spawn --safe -- codex
pvisor status --review last
```

默认 host 执行保留宿主机文件系统视图；`--filesystem sandbox` 才启用 pVisor 的 synthetic-root/Landlock 或 Seatbelt 文件系统访问策略。`--safe` 默认暂存工作区，并给 HOME（包括在 shell 内启动的 Codex）提供独立的写时复制视图。没有 `--stage` 时，changeset 和 Run Bundle 默认保留在 Session 存储中，退出后可 review/apply/drop。显式 `--stage <PATH>` 会保留 Session 和可写 stage，改动可供人工审查，并以 `0600` 写入 `run-bundle.json`。

`--strict` 要求每个被请求的 capability 维度都有不可绕过的 enforcement 证据，否则在 Agent 启动前失败关闭。当前 host / container / VM 都会请求 Network 与 Subprocess，且无一 claim Subprocess，因此 `--strict` 在这些路径上会以 `UnsupportedPolicy` 退出。该旗标用于验证 fail-closed，不表示「更强沙箱已就绪」。

在 Linux 上，`--filesystem sandbox` 会使用 pVisor 的 rootless launcher，启用 User/mount/PID namespace、最小 bind-projected root、`chroot` 和按内核协商的 Landlock 策略。`--overlaynet-deny-all` 独立增加私有 network namespace；public/allowlist 代理模式仍是协作式。在 macOS 上，host executor 只在请求文件系统 sandbox 或网络隔离时安装生成的 Seatbelt 策略；文件系统策略与网络策略相互独立。对 deny-all Run，它拦截 IP 和 ambient host Unix socket，同时保留精确的 AgentCtl 与 Run 本地 IPC。读取和选择性网络策略仍是 ambient/协作式，并在 Bundle 中单独标注。原生 OCI 和 libkrun executor 保留同样的外层 Run、OverlayFS 和 AgentCtl 状态观察。

完成后：

```bash
pvisor status --review last
pvisor fork last -- codex
pvisor apply last --all # or: pvisor drop last
```

`fork` 会先为已停止 Session 的暂存文件系统创建快照，再启动子 Session。
传入 `--checkpoint ID` 可复用已有逻辑检查点。嵌入式 host 可以调用
`RunHandle::checkpoint`：pVisor 发布 AgentCtl quiesce 指令，要求每个被冻进
checkpoint 的 Session 报告匹配的 quiesced 状态，快照 raw upper，再发布
`continue`。逻辑 checkpoint 保留文件系统和协作客户端 safe-point 边界，不
保留进程内存。

要结束正在运行的 Session，使用 `pvisor kill SESSION_ID`。它向 Session 的监督进程请求正常
终止；用 `pvisor status SESSION_ID` 查看最终状态。已停止的 Session 仍可审查并选择应用或丢弃。

## 应用暂存的项目改动 {#apply}

```bash
pvisor apply SOURCE [OPTIONS]
pvisor apply last
pvisor apply last --path src --dry-run --diff
pvisor apply last --path src
pvisor apply last --all --exclude 'build/**'
pvisor apply last --include 'src/**' --dry-run --json
```

`SOURCE` 必填，接受 Session ID、stage 目录、`last` 等工作区选择器，或
[暂存 bind 的实例名称/ID](#container-staged-binds)（需要时指定 `--mount`）。
Upper 目录及 stage 内部路径（包括 upper 内的路径）不能作为 apply 来源。
共享的 status/inspect upper 选择器保持不变。
Apply 要求 Session 已停止、完成证据有效，且 stage 支持 apply。默认范围是记录中的项目；
路径和 glob 均相对于该范围。项目外的改动继续保留在 stage 中。

**Breaking change：** `apply --target` 已删除，不能任意改向其他目录写回。
Apply 也拒绝 `-o` 和 `--output-dir`，Session 查找存储只使用 `--store`；
不提供隐藏别名或兼容适配器。
运行时使用 `SessionService::apply_command`、`ApplyCommandRequest` 和 schema-1 结果；
旧 `ApplyRequest` 与 `SessionService::apply` 入口已删除。

### 选择与输出 {#apply-options}

| 参数 | 契约 |
| --- | --- |
| `--path RELATIVE_PATH` | 选择该路径及其后代；可重复。 |
| `--include GLOB` | 使用 git 风格 glob 选择路径；可重复。用引号防止 shell 展开。 |
| `--exclude GLOB` | 排除匹配路径；可重复。排除优先；单独使用时必须加 `--interactive`。 |
| `--all` | 选择当前范围内的全部改动。允许配合 `--exclude`；与 `--path`、`--include` 冲突。 |
| `-i`、`--interactive` | 打开终端选择器；已有显式正向选择会预选匹配路径。与 `--dry-run`、`--json` 冲突。 |
| `--dry-run` | 只读预检：展示所选改动、必要依赖、阻塞原因和剩余数量；不消费暂存改动。 |
| `--diff` | 展示有大小限制的文本 diff，跳过二进制内容。要求 `--dry-run`；与 `--json` 冲突。 |
| `--json` | stdout 只输出一个 schema 版本 1 的结果对象；要求 `--path`、`--include` 或 `--all`，绝不打开选择器。诊断写入 stderr。 |
| `--store DIR` | Session 查找存储，默认 `.pvisor/capture`。 |
| `--mount GUEST` | 使用容器名称/ID 时，选择精确的暂存 bind guest 目标；一个暂存 bind 时可省略，多个时必填。 |
| `--rootfs` | 高级操作：以特权写回记录中的 `/` 目标；容器暂存 bind 拒绝此选项。 |

未指定选择时，仅当 **stdin 和 stdout 都是终端** 才自动打开选择器，初始没有勾选项。
非交互调用必须提供正向选择（`--path`、`--include` 或 `--all`）；只给排除条件会被拒绝，
即使在终端中也必须显式加 `--interactive`。正向选择默认直接执行，不再提示，
除非加上 `--interactive` 或选择 `--dry-run`。空路径、绝对路径和包含 `..` 的选择路径均被拒绝。

规划结果分别展示显式选择的 `selected` 和必要依赖 `required`，例如新父目录或硬链接同组路径。
依赖不能静默越过项目边界或覆盖排除条件；这类选择会被阻塞。
应用前应停止编辑器及其他目标写入者：preimage 检查不能提供跨文件事务。

### 终端审查与只读预览 {#apply-preview}

选择器中，↑/↓ 移动，空格切换勾选，`a` 全选可选路径，`n` 清空，`d` 查看 diff，
Enter 进入预览，`q` 取消。被排除的路径不能勾选。预览中，`a` 应用，`b` 返回选择器，
`d` 查看 diff，`q` 退出。执行会固定来源，并校验预览的 expected-plan token；
计划发生变化时会展示新预览，必须再次确认。

`--dry-run` 不写目标、journal、apply ledger 或 recovery 状态，不隐式恢复，
也不创建目标目录或缺失的锁文件。预览使用严格只读的观察锁和 lease；
已有 `session.lock` 或必需 lease 文件缺失时直接拒绝，不补建。
新 `stage` 在启动时预建这些锁，使首次预览可直接使用。


### 项目授权与记录目标 {#apply-scope}

新的 Linux rootfs stage 在启动时记录 `ProjectApplyScope` version 1：
非 `/` 的规范项目 `root` 及其 `device`、`inode` 身份。
RunRecord 与 Run Bundle 携带该 scope，并由完成 receipt 绑定。
Apply 重新校验绑定和目录身份；项目目录被替换、契约改变或绑定缺失都会阻塞写回。
当前目录不能补授缺失的权限。
项目 apply 要求存在已记录的 scope。
普通工作区 stage 只使用其所属 overlay 记录的目标。
该目标与 rootstage 绑定的项目根目录均不可覆盖；apply 不猜测替代范围。

这条受限的 rootstage 项目路径支持普通文件新增、修改、删除，以及必要的新目录。
不支持符号链接、特殊文件、opaque 改动、目录删除或替换、已有目录元数据修改和项目根目录改动。
非 root apply 还会拒绝没有 owner-read 权限的逻辑文件模式，包括只写的 `0200`，
因为恢复必须能在不先修改目标权限的前提下重新读取 postimage。
新目录必须属于调用者，且 owner 可读、可搜索。
私有 backing 的物理权限不能绕过逻辑元数据校验。这些限制不重新定义普通工作区 apply。

高级 `--rootfs` 保持 effective UID 0、同 UID Session 锁和存储要求：stage 必须由 root 创建，
位于规范的 root 所有目录，所有祖先目录也必须归 root 且不可被 group/world 写入。
它不提权或导入普通用户 stage；`/tmp` 存储不符合要求。此时路径相对于 `/`。
新契约 rootstage 的非 root 项目 apply 不授权 rootfs apply。
系统写回不提供原子 OS 升级或回滚；软件包一致性、服务和启动行为须另行验证。

### 结果与失败处理 {#apply-results}

JSON 结果包含 `schema_version: 1`、`operation: "apply"`、`mode`
（`preview` 或 `execute`）、`status`、`source`、`scope`、`selected`、`required`、
`blockers`、`remaining`、`execution`、`candidates` 和 `plan`。
Source 标识固定的 Session、stage、Execution 和 generation；scope 标识项目或 rootfs 及目标。
`plan` 是不透明的确认 token，不是 CLI 选项。
`remaining.in_scope`、`remaining.outside_scope` 未知时为 null，不伪造为零。
执行证据包含 `apply_id`、`applied`、`ledger_confirmed`、`recovery_required` 和 `error`；
只有确认 intent 已提交后才报告 `applied` 数量。来源解析前的错误可将
`source`、`scope`、`execution` 置为 null。参数解析器报错使用 CLI 诊断。

| 退出码 | 含义 |
| --- | --- |
| `0` | 预览就绪、应用成功或没有匹配改动。 |
| `2` | 参数错误，或不满足选择、终端要求。 |
| `3` | 预检阻塞，包括冲突、缺少授权或锁、不支持的改动、pending apply。 |
| `1` | 执行或服务错误。 |
| `130` | 交互取消。 |

执行时没有匹配改动会打印 `No matching staged changes` 并成功退出，不扩大选择。
空 dry-run 返回 `ready`，所选改动为空。预检阻塞不写目标。
Pending apply 只会阻塞，不隐式恢复：保留 stage、已有 `apply-ledger.json` 和 recovery 证据，
供检视和显式协调处理。当前没有新的 recovery CLI，也不承诺重试会自动修复。
执行错误可能已写入部分目标；重试或 drop 前应检视执行证据并完成协调处理。
Apply 成功不会自动运行测试，项目结果须单独验证。

## Session 检查点管理

`spawn` 保持既有选项和默认行为。以下接口已支持停止 Session 的工作区检查点：

```bash
pvisor checkpoint create ./stage/task --request-id before-refactor --json
pvisor checkpoint list ./stage/task --json
pvisor checkpoint show ./stage/task CHECKPOINT_ID --json
pvisor review ./stage/task --checkpoint CHECKPOINT_ID --diff
pvisor inspect ./stage/task --checkpoint CHECKPOINT_ID -- ls
pvisor fork ./stage/task --state workspace --checkpoint CHECKPOINT_ID --stage ./stage/branch -- codex
pvisor checkpoint delete ./stage/task CHECKPOINT_ID --json
pvisor checkpoint gc ./stage/task --json
```

检查点属于指定 Session，默认类型为 workspace，保存 staged upper、前像、策略及来源 Execution。
其 lower 仍是外部路径引用；不会因此保存进程内存或保证外部 lower 不变。唯一 ID 前缀可以解析，歧义会报错。
创建请求可用 `--request-id` 重试；已经删除的结果不能通过重用同一 key 再捕获。
分叉保留来源 manifest 的硬链接引用，父子 stage 需要在同一文件系统；引用存在时删除拒绝。
`drop SESSION` 保留 Session、检查点和分支引用，`apply/drop` 必须显式指定 Session，并要求记录已确认停止。
`review` 的 JSON 区分已记录的执行证据与当前选定的文件视图；成功 apply/drop 后工作区 generation 递增。

已保存的工作区检查点的查看和分叉要求源 Session lease，因此源 Session 正在运行时会拒绝。

### 完整 VM 执行检查点 {#full-vm-execution-checkpoints}

对于支持原生保存的 VM，以下命令封存 CPU、RAM、设备和文件系统状态：

```bash
pvisor spawn --executor vm --rootfs /path/to/rootfs --overlaynet off --stage ./stage/task -- /bin/agent
pvisor checkpoint create ./stage/task --kind execution --ram-storage compressed --request-id save-1 --json
pvisor suspend ./stage/task --ram-storage raw --request-id pause-1 --timeout 2m --json
pvisor resume ./stage/task --request-id resume-1
pvisor fork ./stage/task --state execution --checkpoint CHECKPOINT_ID --stage ./stage/branch --request-id branch-1
pvisor checkpoint verify ./stage/task CHECKPOINT_ID --json
pvisor checkpoint gc ./stage/task --kind execution --json
```

`create --kind execution` 保存后继续运行。`suspend` 只有在检查点发布且原 VM 确认退出后才成功；超时仅结束等待，不能据此判断 VM 已退出。使用相同 `--request-id` 重试不会重复捕获。`resume` 只恢复当前 suspended head，保留 Session ID、生成新 Execution，并保留旧 Execution 的记录和 Bundle；原 stage 路径继续指向当前 Execution。恢复保持检查点中的 guest 环境，不继承发起恢复的 shell 环境。

execution fork 不接受替换命令。指定历史检查点时可以保持父 Session 运行；不指定时，对运行中父 Session 捕获后继续执行，对已暂停父 Session 使用当前 head。子 Session 拥有独立 RAM 和文件系统上层。`--ram-storage raw|compressed` 只影响新捕获，默认 compressed。`resume` 和 execution `fork` 支持 `--eager-ram`，在启动前完整读取 RAM；省略时按需加载。

当前支持 Linux x86_64 和 macOS ARM64 的原生无网络、私有 RAM profile；宿主根目录 `/`、联网设备、共享内存池、可写 RAM backing 和冷页压缩不在这个恢复合同内。`spawn` 不为保存能力自动关闭网络、DAX 或改变 rootfs；用 `status SESSION --json` 查看能力与拒绝原因。恢复要求相同宿主启动、pVisor binary 和固件。

当 stage 位于工作区内，检查点存储自动放在 guest backing 之外，并记录 Session 归属。必要时恢复副本也使用独立目录，Execution 记录保留路径供审查和 apply 使用。捕获保存 guest 可见文件，排除 guest 已隐藏的 stage 管理目录；可见文件的内容、元数据及硬链接校验仍然完整。

暂停期间拒绝 `apply/drop` 和工作区捕获；先 `kill SESSION` 可撤销恢复权，保留历史检查点，再处理文件变化。execution 检查点的 `list/show/delete` 与工作区检查点共用入口；删除会检查 suspended head、分支引用及存储租约。分支引用保守保留，尚无 Session 删除/归档接口来释放它们。GC 回收本 Session 存储中的未发布事务、删除残留和未引用 RAM 内容，不删除已发布检查点，也不是跨 Session 的全库清理，不清理 daemon 沙箱状态。

不可变基底管理可通过 `checkpoint import-base SESSION ROOTFS --json`、`checkpoint verify-base SESSION BASE_ID --json` 使用；导入结果给出独立 rootfs 路径，后续普通 `spawn --rootfs` 可以使用该路径。实现与验收见[Session 检查点设计](../design/session-checkpoint-cli.md#10-当前实现与验收边界)。

## `--safe` 参数预设 {#safe-参数预设}

```bash
pvisor spawn --safe -- claude
pvisor spawn --safe --vm --rootfs image=my-agent-image:latest -- codex
pvisor spawn --safe -- zcode
pvisor spawn --safe --overlaynet-allow inference.example.com:443 -- zcode
```

`--safe` 生成一组命令行参数补丁，经过同一个 CLI 解析器后应用，再应用用户显式参数。
预设按可执行文件名匹配 Agent，自动放行对应 API 的 HTTPS 目标。`--safe` 要求所选执行器落实隔离，不选择 executor。
优先级是 **显式 CLI > safe 预设 > 配置文件 > 普通默认值**。
支持普通命令和 TOML `--config`；已准备好的 JSON `--spec` 不接受该预设。

`--safe` 要求沙箱通过准入，拒绝回退到普通无沙箱 Host 进程。Linux Host 的选择性出口可以使用协作式代理，见下文。
不引入额外的 sandbox 命令行参数或配置项。`--strict` 仍是对全部请求能力的校验，
含资源限制等，和该隔离要求不同。

- macOS host：Seatbelt 安装所请求的文件系统控制，将 socket 限制在指定代理和获准的本地 IPC。
  Agent 使用私有 HOME。核对实际读、写和网络观察，并验证任务需要保护的路径。
  [执行器边界](../security/executor-boundaries.md)
- Linux host：`--safe` 要求 rootless namespace、synthetic root、chroot、Landlock
  和 HOME 写时复制视图。选择性出口和 Gateway
  通过 supervisor loopback proxy cooperative 转发，直接 socket 仍可能绕过；需要不可绕过
  网络边界时使用 VM 或 deny-all。启动器通过私有 stage 投影宿主 HOME；overlay deny 规则
  不会隐藏工作区视图之外原路径上的秘密文件。
- VM：要求现有 `auto` 网络边界；safe 不自动选择 VM。
- container：当前缺少完整强制边界，`--safe` 拒绝启动。

隔离安装失败会停止运行。`--safe` 不能与 `--overlaynet off` 同时使用。

预设仅自动放行下表中的 HTTPS 目标（443 端口），其他目标默认拒绝。

| 命令 | 默认放行目标 |
|---|---|
| `codex`、`bash`、`sh`、`zsh`、`fish` | `api.openai.com`、`chatgpt.com`、`ab.chatgpt.com` |
| `claude` | `api.anthropic.com` |
| `gemini` | `generativelanguage.googleapis.com` |
| `zcode` | `api.z.ai`、`open.bigmodel.cn` |

未知命令默认拒绝出站。通过 `--overlaynet-allow HOST:PORT` 显式设置授权（覆盖预设列表）；
已有拒绝规则和限速继续生效，Gateway capture 使用显式配置的路由。

未使用 `--safe` 时，Codex 状态和项目写入会到达宿主 lower。使用 `--safe` 时，
工作区进入可审查的 Run stage；HOME（及显式设置的 `CODEX_HOME`）使用单独的私有 stage。
HOME 状态改动在 Run 结束后丢弃，不包含在工作区 Run Bundle 中。

独立于 `--safe`，Linux rootless host 直接运行 `zcode` 时会应用兼容策略：继承宿主环境变量，
允许直接持久写入已存在的 `~/.zcode`、`$XDG_CONFIG_HOME`（或 `~/.config`）和
`~/.local/share/applications`。找到随包 Chromium setuid helper 时，pVisor 会隐藏它并加上
`--no-sandbox`，同时加上 `--disable-gpu`。这条路径会关闭 Chromium 自身沙箱，
但保留 pVisor 外层 rootless 边界。这些应用状态写入绕过工作区 stage，带 `--safe` 时也一样。
策略按直接可执行文件名匹配，shell 包装器不会触发。`zcode-bigmodel` Gateway profile
是独立的路由适配。

类型化预设在内部清空配置文件中的 `run.pass_env`；
`--clear-pass-env` 也可单独使用，之后的显式 `--pass-env NAME` 仍然生效。
直接运行 Codex 时保留宿主环境继承，以维持账号与路由配置；其他命令默认关闭继承，
凭据通过显式 `--pass-env NAME` 授予。
对应的显式 CLI 参数可以重新授予或覆盖。`--safe` 默认暂存工作区；
已有容器挂载和文件系统底层仍保留；项目 base、rootfs、executor 不变。
需要向 Agent 交付凭据时显式使用 `--pass-env`；使用已配置的 Gateway 可由可信侧持有上游 Key。

启动时会打印实际策略及覆盖提醒：

- 不使用 `--safe` 时，host/container 选择性代理仍可绕过。
- 域名规则无法区分同域名下的推理、遥测与上传 API，也无法阻止内容被夹带在模型请求中。
- 通配符规则覆盖 OverlayFS 视图；Linux 上投影的 HOME 可能仍暴露原路径上的敏感文件，显式授权的额外路径也需单独保护。
  文件名规则不能识别改名副本、源码中的密钥或 Git 历史中的内容，也没有批量读取或 tool-call 关联监控。
- 扩大共享范围或选择 `--rootfs host` 会增加可访问的数据；`--safe` 不能与关闭 OverlayNet 同时使用。

## 文件访问规则

```bash
pvisor spawn --safe --mount /opt/tool:read --access '**/.ssh:deny' --access '**/.env*:warn' -- my-agent
```

`--mount SOURCE:read|write` 是 host executor 的显式共享，分别授予只读或持久写入权限；
只读共享要求 `--safe`。`--mount SOURCE[:TARGET]:stage` 是工作区视图的底层组合。
`--access PATH-GLOB:deny|warn` 追加文件规则，不会替换默认保护；`--clear-access` 才会显式清空。
`warn` 仅告警，不是只读；文件规则覆盖视图内的检查、读取、修改和删除。

规则相对于挂载根目录匹配：`*` 不跨目录，`**` 可跨目录，匹配目录时覆盖全部后代。
为防止大小写不敏感文件系统上的别名绕过，匹配不区分大小写；绝对路径、空规则及 `.`/`..`
路径分量无效。deny 优先于 warn。命中 deny 的路径在目录枚举中隐藏，访问、创建和修改被拒绝；
warn 放行并在监督进程 stderr 打印路径，不打印文件内容。告警表示文件系统访问尝试（含元数据访问），
不是准确的内容读取计数；内核缓存可能合并访问。

`--safe` 的默认 deny 为任意层级的 `.ssh`、`.gnupg` 目录，以及 `id_rsa`、`id_dsa`、
`id_ecdsa`、`id_ecdsa_sk`、`id_ed25519`、`id_ed25519_sk` 文件。
默认 warn 为 `.env`、`.env.*`、`*.pem`、`*.key`、`*.pub`、`*.p12`、`*.pfx`、
`.aws/credentials`、`.netrc`、`.npmrc`。`.ssh` 内公钥也随目录被隐藏；目录外公钥只告警。
这不保证识别所有私钥；自定义文件名需要增加规则。

TOML 中对应：

```toml
[overlayfs]
stage = "../stage-001"
mount = [{ source = "/opt/tool", access = "stage" }]
access = [
  { path = "**/.ssh", level = "deny" },
  { path = "**/.env", level = "warn" },
]
```

显式 CLI 访问规则追加在配置文件与 safe 预设之后；deny 优先于告警。
规则随 Run 和 overlay 记录保存。

FUSE 与 VM virtio-fs 共用规则检查。开启 deny 时，本版保守拒绝所有多硬链接普通文件和新建硬链接，
避免通过别名读取；普通目录改名/交换/删除会检查受影响子树，含受保护文件时拒绝操作。
符号链接由挂载命名空间解析，文件打开不跟随最终符号链接到后端原始文件。
VM 对根视图也应用规则，并保护工作区原始路径和 overlay 后端目录。
这不替代执行器隔离：host 的环境读取权限、容器额外分享和未经该视图的凭据仍须单独控制。
底层目录应由可信监督进程管理，规则不承诺抵抗宿主其他进程同时改写底层文件的竞态。

## 回放一条 Agent 轨迹 {#replay-an-agent-trajectory}

`pvisor replay` 假定调用方已经正常创建了新 sandbox。它通过 `after_step`
回放完整 tool batch，用新鲜 observation 重建所选 Agent 原生上下文，然后
启动 live Agent：

```bash
pvisor replay \
  --agent claude-code \
  --trajectory /input/session.jsonl \
  --after-step 30 \
  --agent-entrypoint /usr/bin/claude \
  --boundary-user-prompt 'Review the fresh observation before continuing.'
```

OpenHands、mini-swe-agent、Pi agent、OpenCode、Codex 和 SWE-agent 使用环境中已有的模型端点
和凭据。Pi 要求精确的 `0.83.0` runtime，并接受包含核心 `read`、`bash`、
`edit` 和 `write` 工具的原生 RPC event JSONL。Claude Code 使用
SandboxReplay 拥有的临时 bridge，因为它的原生 resume 传输会插入 wake-up
消息。该 bridge 在转发模型请求前校验并去掉那份精确的 Resume Transport
envelope。它不启用 pVisor Gateway、不捕获模型流量、也不持久化 bridge
审计。续跑要求 Claude Code `2.1.119`、`2.1.154` 或更新的 `2.1.x`；更旧的构建、
其他版本线，或者不发送预期 resume nonce envelope 的构建，会在第一次上游请求前
fail-closed。仓库测试覆盖 legacy attachment 集合（无 names 的 skill_listing、
字符串和对象形式的 todo/task reminder），以及带 continue event 和不带
continue event 的两种 native resume envelope；版本门禁覆盖 2.1.119、2.1.154、
2.1.201、2.1.220 和 2.1.299。
另外用真实二进制抽查了 2.1.170、2.1.190、2.1.198、2.1.210 和 2.1.267。其他 2.1.x 构建会被接受，但如果
引入未知 envelope 事件或 attachment，仍可能在 prefix 工具已经执行后的
continuation-session 清理阶段 fail-closed。Claude 在 bridge 看到请求之前会把
已接受的 native attachment 转成 `<system-reminder>` 文本；pVisor 在 native
cleanup 阶段移除结构化 attachment 事件。nonce 消息中除 nonce 外只允许
`<system-reminder>` 文本；如果某个构建把 attachment 合并成裸文本或非 text
块，会在第一次上游请求前 fail-closed。

OpenCode 要求精确的 `1.17.7` runtime，轨迹格式为
`opencode run --format=json` 的事件 JSONL；Codex 要求精确的 `0.149.0` runtime，
轨迹格式为 Codex rollout `response_item` JSONL。两者均在新沙箱中重建原生前缀，
并调用各自的原生 resume 命令续跑。
Codex 的 native session ID 从轨迹 `session_meta` 提取；`session_id` 只作为模型
路由/Run 标识，不能覆盖该 native session。缺少 native session 时会 fail-closed。

等价的严格 replay TOML 是：

```toml
[replay]
agent = "claude-code"
trajectory = "/input/session.jsonl"
after_step = 30
agent_entrypoint = "/usr/bin/claude"
max_steps = 200
session_id = "task-291-execution-1"
replay_only = false
disable_thinking = true
boundary_user_prompt = "Review the fresh observation before continuing."
```

Pi 使用同一套 CLI/TOML 面。runtime 安装在 `/opt/pi-agent` 时，例如：

```bash
pvisor replay --agent pi-agent \
  --trajectory /input/pi-agent.events.jsonl \
  --after-step 30 \
  --agent-entrypoint /opt/pi-agent/bin/pi
```

Replay 有三种模式。默认回放前缀并继续；`--replay-only` 执行前缀并在模型
请求前停止；`--prepare-only` 构造前缀，不执行工具、也不要求 runtime。
`--max-steps` 是包含已回放动作的总动作预算：`--after-step 30 --max-steps 50`
最多留下 20 个续跑动作；replay-only 的预算必须覆盖前缀，续跑模式还必须
至少留下一个实时动作。
`--allow-stale-observations` 是显式的仅 Claude 逃生口。记录的前缀可以包含
`Agent`、`TaskCreate`、`TaskGet`、`TaskList`、`TaskOutput`、`TaskStop`、
`TaskUpdate`、`TodoWrite`、`WebFetch` 和 `WebSearch`。这些调用不执行，直接复用
原始 observation；每条复用的 observation 在 `observation-comparison.json` 和
`replay-events.jsonl` 中记录为 `stale`，v3 结果变为 `degraded`。只读或不产生
副作用的操作用 `stale_source_observation`；任务/todo 状态修改
（`TaskCreate`、`TaskStop`、`TaskUpdate`、`TodoWrite`）用 `stale_task_state`；
非 Explore 的 `Agent` 用 `stale_agent_side_effects`，表示子 Agent 的副作用
没有被重放。fresh 工具
（`Bash`、`Edit`、`Glob`、`Grep`、`MultiEdit`、`Read`、`Write`）会重新执行。
其他工具名和带 `run_in_background` 的 `Bash` 仍在执行前被拒绝。`prepare_only`
接受 stale 集合但不执行任何工具。

`--boundary-user-prompt TEXT` 在 boundary observation 之后、live 模型推理之前
追加一条用户消息。TOML 写法是 `replay.boundary_user_prompt`。pVisor 会把提示
作为 boundary user event 写入供 Claude resume 使用的 native session；bridge 在
每次模型请求中重新把它插到 boundary observation 之后，使续跑保持连续的模型历史。
结构化结果仍只记录一次逻辑注入；`native/reconstructed-prefix.jsonl` 保持
boundary-only，而 `native/continued-session.jsonl` 会包含这条 prompt event。
replay prefix（active chain）中出现 boundary prompt marker 时，任何模式（包括
prepare-only 和 replay-only）都不能再次把它作为新的 source prefix 使用；请使用
原始轨迹，或选择 marker 之前的 boundary。省略该选项则保持未修改的 replay
边界。结构化结果和 replay journal 只存储注入状态、长度和 digest；Agent 原生的
prepared 或 continued 轨迹可以包含这条用户消息。配置提示词后
`next-action-comparison.json` 的输入条件为 `boundary_user_prompt_appended`，
此时文本相似度与工具一致性仅供观察，不能解释为相同输入下的回放一致性。

结果 schema 是 `sandbox-playback.result/v3`：`phase` 为 `prepared`、
`replayed` 或 `continued`；`quality` 为 `verified` 或 `degraded`；
`agent_status` 区分 `not_started`、`completed`、`max_steps` 与 `failed`，
另带 state/output 位置、artifacts 和可选结构化失败。Claude 解析出 runtime 时，
`agent.version` 报告实际检测到的可执行版本；prepare-only 记录 profile 版本。
native format 为 `claude-code/native-jsonl-2.1.220`，profile 标识为
`claude-code/2.1.220/native-resume-v1`。失败结果保留已经生成的
日志和原生轨迹；即使 OpenHands 进程返回 0，只要控制器报告 fatal 状态，
结果仍为失败。
非 Claude 调用方使用 `prepare_only = true` 构造前缀，不执行 replay。

`disable_thinking` 属于 `[replay]`，也暴露为 `--disable-thinking`。Claude Code
由协议 bridge 将其应用到上游请求；OpenCode 设置后会省略 `--thinking`。该选项
不会打开 Gateway capture。可选的 `[run]`、`[overlayfs]` 和 `[overlaynet]` 段会
创建外层受管 `pvisor spawn`；它们不改变内部 replay 模型路径。replay 的文件系统
参数以 `pvisor replay --help` 为准，不能照搬 `spawn` 的 `--stage/--mount` 写法。

默认情况下，replay 的内部状态、WAL、manifest、新鲜 observation 比较和原生
工作文件留在 `/tmp/pvisor-sandbox-replay`，并随 sandbox 消失。Replay 不启用
pVisor Gateway、模型流量 capture store 或 Claude Resume Transport 审计。显式选择 `--state-dir` 或 `--output-dir` 的调用方拥有这些
文件。用 `--replay-only` 执行前缀并在 live 推理前停止，或用 `--prepare-only`
在不执行的情况下构造它。

## 一套配置模型

`pvisor spawn` 只有一份规范 `RunConfig`。CLI 覆盖常用字段，但 `run.inherit_env`
当前没有对应的直接 CLI 开关。而且 `apply_safe_defaults` 当前会在未指定 `--safe` 的
非 Codex CLI 命令上清除环境继承；直接 `zcode` 的 host 适配又会重新启用它。
这些 CLI 路径上的 TOML `inherit_env` 目前不能按配置值生效。
`--config` 读取显式声明的 TOML `RunConfig`；`--spec` 要求准备好的 JSON
`RunSpec` 用于委托执行，不能与其他 Run 覆盖项组合。pVisor 不会发现隐藏的项目配置文件。

```bash
pvisor spawn \
  --name my-agent \
  --stage ../stage-001 \
  --mount /opt/tool:stage \
  --access '**/.ssh:deny' \
  --overlaynet-allow api.openai.com:443 \
  --overlaynet-deny 169.254.0.0/16 \
  --overlaynet-limit 10mbps \
  --gateway-mode capture \
  --gateway-level dialogue \
  --gateway-route \
    'name="openai", provider="openai", upstream="https://api.openai.com/v1", api_key_env="OPENAI_API_KEY"' \
  --record-destination ./capture \
  -- my-agent
```

`--record-destination` 将 `pvisor_core::event::Event` 写入本地 Journal
`events.trace.jsonl`。Journal position 定义追加顺序，
`caused_by` 定义因果关系；`observed_at_unix_ms` 是观测元数据，不是顺序事实源。

等价 TOML 是：

```toml
# host（默认）或 sandbox；与 OverlayNet 和 OverlayFS 暂存相互独立
filesystem = "host"

[run]
agent = "my-agent"
executor = "host"
command = ["my-agent"]

[overlayfs]
stage = "../stage-001"
mount = [{ source = "/opt/tool", access = "stage" }]
access = [{ path = "**/.ssh", level = "deny" }]

[overlaynet]
mode = "proxy"
policy = "allowlist"

[[overlaynet.rules]]
host = "api.openai.com"
ports = [443]

[[overlaynet.deny]]
host = "169.254.0.0/16"

[[overlaynet.limits]]
bytes_per_second = 1250000

[gateway]
mode = "capture"
level = "dialogue"

[[gateway.routes]]
name = "openai"
provider = "openai"
upstream = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"

[record]
destination = "./capture"
```

用 `pvisor spawn --config run.toml` 运行。显式 CLI 标量替换 TOML 标量。网络和 Gateway
列表选项替换配置中的完整列表；文件系统的 `--mount` 和 `--access` 追加到配置条目。
`[overlayfs]` 的序列化字段 `stage`、`mount`、`access`、`max_size`
分别对应 `--stage`、`--mount`、`--access`、
`--overlayfs-max-size`。`--` 之后的命令替换 `run.command`。
大小限制在运行结束后检查，因此不限制 Agent 运行期间的峰值占用。

`--container-image IMAGE` 自动选择原生 OCI container executor；
`--executor container` 显式选择。pVisor 准备 OCI bundle，任务由 `process.args`
直接启动。宿主 Session 管理执行结果，并提供 OverlayFS 工作区与 Gateway 配置；
容器内不运行 pVisor。
`--container-rootfs PATH` 可直接指定已有 rootfs；否则 pVisor 使用自带 OCI
image store 准备 `--container-image`。运行时默认 `runc`，可用
`--container-runtime` 选择 `crun`。用户 mount 是可重复的 TOML inline table，例如：

```bash
pvisor spawn \
  --container-image example/codex-agent:latest \
  --container-platform linux/amd64 \
  --container-network none \
  --container-mount \
    'source="/host/cache", target="/cache", read_only=false' \
  -- codex
```

上方示例假设 Linux x86_64。`--container-platform linux/amd64` 或 `linux/arm64`
断言原生宿主架构；匹配时接受，跨架构值会被拒绝，即使提供了预制
`--container-rootfs`。host 和 VM 配置会拒绝此选项。它不启用模拟执行。
旧版 `--container-pvisor-binary` 仍可传入，但不再生效。参见[容器准备](../guides/executors/container.md)与
[配置取值](config.md#settings)。

进程内 Gateway 和显式 OverlayNet 代理当前要求 `container.network = "host"`，
因为它们注入的地址是 host loopback 端点。关闭这些 driver 时，`none` 模式有效；
`bridge` 需要外部 CNI 配置，当前会被拒绝。executor 记录 container 隔离，但不声称完整 capability
enforcement。

`--executor vm` 使用静态链接的 `pvisor-vm` 及其嵌入 init 启动最小 Linux guest。
`--vm-ram-backing FILE`（配置 `[vm].ram_backing`）指定尚不存在的私有 RAM
backing 文件。普通文件 backing 模式省略时，在用户缓存下创建并在正常退出时
删除临时文件；下方冷 pager 则使用匿名 RAM，没有 live backing 文件。
`--vm-ram-compression`（`[vm].ram_compression = true`）启用 PVZRAM v2 manifest
与不可变 Zstd Seekable base/delta sidecar 文件，
需要 Linux FUSE 或 macFUSE kernel backend；压缩在启动时选择。
使用下方 live VM 选项或 Rust `RunHandle::pause/resume/offload` 控制
live VM。offload 的新目标路径限于当前 backing 的同一文件系统。
回收结果是驻留页采样，不保证 RAM 全部消失。文件不是完整 VM 快照。
已有[存储/控制测试与压缩产物](../design/offload/index.md#experiments)
提供有限的实现证据，不证明 guest 端到端正确性或生产内存节约。
压缩模式退出时仍不提交新 generation：最后一次 resume 后的写入可能丢弃，
只留下最近一次 committed head。

### VM 内存与控制选项 {#vm-memory-options}

| Run 选项 | `[vm]` 下的 TOML 字段 | 默认值 / 用途 |
| --- | --- | --- |
| `--vm-control-socket PATH` | `control_socket` | 未设置：owner 使用 `/tmp/pvisor-host-<有效 UID>/sessions/<session-id>/<execution-id>/control.sock`（规范化 `/tmp`） |
| `--vm-ram-backing FILE` | `ram_backing` | 未设置：普通文件 backing 模式使用 execution 本地文件；只允许新文件 |
| `--vm-ram-compression[=BOOL]` | `ram_compression` | `false`；FUSE/macFUSE Seekable backing |
| `--vm-cold-ram-compression[=BOOL]` | `cold_ram_compression` | `false`；Linux x86_64 本地 live 冷 pager |
| `--vm-ram-dedup[=BOOL]` | `ram_dedup` | `false`；尽力而为的宿主去重建议 |
| `--vm-memory-pool SOCKET` | `memory_pool` | 未设置：外部池；Linux 物理共享或 sealed 压缩，后者要求 userfaultfd |
| `--vm-node-socket SOCKET` | `node_socket` | 未设置：同宿主 node 资源服务，提供不可变镜像/恢复 RAM |
| `--vm-snapshot-filesystem-pool DIR` | `snapshot_filesystem_pool` | 未设置：独立副本；可选的宿主管理不可变 lower 池，用于 Linux x86_64 无网络原生 checkpoint |

三个布尔选项接受裸标志（表示 `true`）、`=true` 或 `=false`；
单独的 `false` 参数不是布尔语法。省略时保留配置值，包括 `true`。
例如只覆盖去重，不清空其他设置：

```bash
pvisor spawn --config run.toml --executor vm --vm-ram-dedup=false -- /bin/sleep 600
```

省略 `--executor` 时，值为 true 的布尔选项或上述显式路径选项会选择 VM；
仅 `=false` 不选择 VM。不会悄悄替换显式 executor。
非 VM 执行不支持 live VM 控制；配置 control socket 且显式选择 host/container
executor 时会被拒绝。路径选项只替换对应字段，省略的路径保持不变。

本地冷 pager 用一个选项同时启用回收与实例本地压缩；没有分离的冷回收和
本地压缩开关。它与 backing/FUSE 压缩、去重、外部池、快照捕获/恢复、
快照文件系统池及整 VM offload 互斥。去重与任一种压缩模式及外部池互斥。
冲突在合并配置/CLI 后检查，因此按需使用显式 `=false` 覆盖。
文件系统池必须由宿主管理，处于 VM 可写根及快照 store 之外，并与 Session
位于同一卷；设置 node socket 不代表服务故障后可透明恢复。

### Live VM Execution 控制 {#vm-instance-control}

普通控制直接从 Session 记录读取规范的私有 owner 地址：

```bash
pvisor status last --json
pvisor suspend last --vm-pause
pvisor resume last
pvisor suspend last --vm-offload --vm-ram-file /private/vm-ram/offloaded.ram
pvisor resume last --vm-load
```

`status` 显示 Session 状态。`suspend --vm-pause` 暂停 vCPU；`--vm-offload`
使用更强的 CPU/设备静默边界，可选写入同文件系统的宿主私有 RAM 文件。
pause 与 offload 冲突，`--vm-ram-file` 要求 offload。活 `resume`（包括
`--vm-load`）继续同一 Execution，不恢复快照。普通 suspend 捕获执行检查点并
停止 Execution；已停止 Session 的 resume 恢复封存检查点。活状态转换返回包含
`status` 与 `value` 的 JSON。

`--vm-socket PATH` 是调试覆盖，要求同时提供 `--vm-session-id ID` 和
`--vm-execution-id ID`；位置 selector 必须匹配显式 Session ID。这些参数只在
status/suspend/resume 内有效。`--vm-control-socket` 在创建 VM 时选择路径。
CLI 与嵌入式自定义端点都必须位于规范的 `/tmp/pvisor-host-<UID>` 内
（macOS 通常为 `/private/tmp`），各级目录属于同 UID、不是符号链接、权限
`0700`，socket 为 `0600`。不覆盖已有 socket。默认路径为
`sessions/<session-id>/<execution-id>/control.sock`，Execution 结束时清除发现记录。
执行器将整个权限根目录排除在 Guest 访问范围外；这些是宿主记录，不是
Guest 发现文件。调试覆盖的取消限制见
[owner 控制边界](../design/architecture.md#host-limits)；协议见
[owner 协议](../design/architecture.md#host-wire)。

### VM 本地 live 冷压缩 {#vm-cold-ram-compression}

`--vm-cold-ram-compression` 设置 `[vm].cold_ram_compression = true`，
在 Linux x86_64 选择 VM 执行。默认值为 `false`；省略参数保留配置值。
runner 自动在私有匿名 RAM 上启动实验性 userfaultfd pager，使用有界
实例本地 `LocalColdRamStore`。它不需要 FUSE 或池，也不是
`--vm-ram-compression`。

必须具备 userfaultfd syscall 或 `/dev/userfaultfd` 的内核缺页权限；
编译支持不代表授权。缺少权限时启动失败，不回退，pVisor 不修改全局
sysctl。单用户 ACL 授权/撤销示例及受限映射、构建 feature 见
[实例内压缩](../design/memory-optimization/compression-local.md#direction)。
它拒绝 `vm.ram_backing`、`vm.ram_compression`、`vm.ram_dedup`、
`vm.snapshot_filesystem_pool`、快照捕获/恢复及整 VM offload。
Linux 外部 `vm.memory_pool` 协商物理共享（私有 COW 映射，无需 userfaultfd）
或 sealed 压缩对象（本地解码，要求内核缺页 userfaultfd）；
它与实例本地压缩二选一，并要求私有匿名 RAM。
guest 在短暂捕获/复核窗口之间持续运行，无需应用参与；这是驱逐/refault
探测，不是普通 pause 或真正的读访问热度检测器，不承诺生产密度收益。

### VM RAM 去重建议 {#vm-ram-dedup}

`--vm-ram-dedup` 设置 `[vm].ram_dedup = true` 并选择 VM executor。默认值为 `false`；省略该参数会保留配置值。这是对跨工作负载内容共享风险的显式启用，不承诺节省。它不能与 `--vm-memory-pool` / `vm.memory_pool`、`--vm-ram-compression` / `vm.ram_compression`、`--vm-cold-ram-compression` / `vm.cold_ram_compression` 或 `PVISOR_EXPERIMENTAL_MEMORY_POOL` 组合。

Linux 新 VM 在启用去重且未指定 `vm.ram_backing` 时使用私有匿名 RAM，能够接受 KSM 建议；此路径不支持整 VM offload。显式指定的可写 RAM backing 仍使用共享映射，会跳过去重建议。

runner 显式调用 `handle.advise_ram_dedup()`，将尽力而为的建议安装报告写入 stderr；建议失败不阻止执行。Linux 建议覆盖普通私有匿名 RAM 与恢复的私有 COW 映射。live `MAP_SHARED` RAM 被跳过，不转换映射；macOS 对其他条件合格的映射报告不支持。`accepted_bytes` 表示这些区间的建议被接受，不是已合并字节、节省或 KSM scanner 已启用。不修改宿主全局 KSM 参数，不需要新服务。资格检查、快照所有权和验证范围见[当前接入与验证基础](../design/memory-optimization/deduplication.md#direction)。

### VM 可用性预检 {#vm-check}

```bash
pvisor vm-check --json
```

此源码版命令返回 schema version 1，包含 `operation: "vm-check"`、
`platform`、`architecture`、`backend`、`can_create_vm`、`reason`、
`firmware`、`boot_verified` 和 `scope`。Linux 打开 `/dev/kvm`、要求
KVM API 12，并创建和关闭空 VM。Apple Silicon 尝试创建和销毁 HVF VM。
不改变设备权限，也不启动 guest。

Firmware 为 `embedded`、`bundled_unloaded`、`missing` 或 `unsupported`。
发现 bundled firmware 不等于加载成功；`boot_verified` 始终为 false。
Rootfs、guest 工具、暂存及生命周期能力需要单独检查。
报告虚拟化不可用仍属于成功查询（退出码 0），调用方需检查 JSON 字段，
不能仅看退出码。插件默认值与降级授权见
[插件策略](../guides/agents/plugins.md#execution-policy)。

### VM rootfs 与 executor 边界 {#vm-rootfs}

`--rootfs image=<IMAGE>` 选择该 executor，并直接拉取 OCI/Docker 镜像，不调用 Docker、
Podman 或 Buildah。未提供显式 rootfs 或镜像时，Linux 上默认通过 virtiofs 和
OverlayFS 使用宿主 `/`，保留宿主运行环境、PATH 和 HOME，不拉取镜像。
macOS 上需要显式提供 Linux rootfs 或镜像。
manifest 和 layer digest 会被校验，host 架构选择 `linux/arm64` 或
`linux/amd64`，解包后的 rootfs 成为 pVisor OverlayFS 的共享 lower。
`--image-store` 覆盖平台缓存目录。OCI 缓存目标被标为不可变，且该保护在逻辑
checkpoint/fork 后仍然有效，因此 `pvisor apply` 不能改写被其他 Run 共享的
rootfs。

在 Linux 上，`--rootfs host` 选择 host `/` 作为 VM rootfs lower，并在省略
`--executor` 时选择 VM executor。`--rootfs <PATH>` 使用准备好的目录，
`--rootfs image=<PATH>` 使用 OCI 镜像或镜像路径；三者互斥，host rootfs 在
macOS 上被拒绝。这是统一 rootfs 语法；
`--mount SOURCE[:TARGET]:stage` 为 guest 工作区组合额外底层，当前工作区是隐式底层；
read/write 显式宿主共享目前仅支持 host executor。工作区改动进入指定 stage 或默认 Session 存储，退出后保留；
VM 根目录其他写入使用临时 upper，并在 VM 退出时丢弃。

合并后的 rootfs 是 guest `/`，`/workspace` 成为 guest cwd。在 Linux 和
macOS 上，`pvisor-vm` 通过 virtio-fs 直接服务 pVisor 的 rootfs 与
工作区 copy-on-write union。VMM 从不重新导出 host FUSE mount，也不物化或
对账这两棵树。Linux 使用 KVM，Apple Silicon macOS 通过同一 executor 使用
HVF。Linux 静态 musl 和 macOS ARM64 产品构建都内嵌压缩 guest 内核，
运行时不需要固件共享库。Linux 静态构建拒绝 `--vm-library-dir`；
macOS 产品构建始终使用内嵌内核，不受该目录设置影响。源码构建通过 `mise run build` 或 `mise run fw -- build` 准备仓库维护的固件；
运行时只解析本地固件，缺失时报错，不下载或编译。
未指定构建时内核输入的独立 macOS Cargo 构建仍可用 `--vm-library-dir` 选择已有固件目录。OverlayNet `auto` 使用不可绕过的 VM smoltcp IPv4 TCP/DNS driver，而
Gateway capture 使用经 guest virtual router 的内部路由。Linux 另外用
namespace 和 Landlock 约束 VMM。macOS VMM 仍拥有调用用户的 host 权限，因此
尽管有 guest-kernel 隔离，第一版 OCI-image 也不应被当成敌对多租户边界。

在 host/container 执行上，四个可见 OverlayNet 策略标志和 Gateway capture
会自动启用代理 driver。`--safe` 默认暂存工作区，`--mount` 添加显式底层；
工作区写入去向见 [暂存与存储](#暂存与存储)。当 stage 嵌在 base 或 compose 层内时，pVisor 从合并视图
隐藏该子树，并拒绝 guest 重建它。VM Run 不创建 live host mountpoint，
防止 host indexer 递归进入 `<stage>/merged`。若 stage 包含 lower
层，则会被拒绝。在 pVisor 能安全物化完整 merged-vs-base diff 之前，组合 Run
拒绝随后的 `pvisor apply` 命令。
host/container 的选择性网络规则作用于经过显式代理的流量。host deny-all 使用
namespace 或 Seatbelt 阻止直接出口；容器离线使用 `--container-network none`。
在 pVisor VM 上，`auto` 使用 smoltcp IPv4 TCP/DNS，`off` 让 guest 离线；
deny-all 仍允许已配置的内部 Gateway 路由。各路径的范围见 [网络边界](../guides/policies/network.md)。

#### 使用封存 rootfs {#prepared-rootfs}

通过 Rust SDK 的 `SnapshotStore::prepare_rootfs` 将静止的独立 Linux rootfs
封存到私有 store，用返回基底的 `reference().id` 替换 `BASE_ID`。store 应位于
workspace、stage、所有 guest 暴露路径及 VM 可写 backing/control 路径之外。

```bash
pvisor spawn --vm --rootfs-base-store /srv/pvisor-bases --rootfs-base BASE_ID -- /bin/sh
```

首次准备包含复制、完整内容与元数据校验和持久 pin。
后续普通 CLI 由 Session owner 认证该对象，
取得运行期 lease 并接通 Immutable 物理 lower；不会每次重新封存。
默认工作区保持 live；可显式选择[封存工作区](#prepared-workspace)。

`--rootfs-base-store` 与 `--rootfs-base` 必须成对，与 `--rootfs` 和 OCI image
来源冲突；显式 host/container executor 和 JSON `--spec` 会拒绝。
TOML 对应 `vm.prepared_rootfs.store`、`vm.prepared_rootfs.base.id`，并需显式
选择 `[run] executor = "vm"`；已记录的 `vm.rootfs` 必须与认证结果一致。
store 的 pin 跨进程和 GC 保留，当前没有删除 prepared entry 的接口；外部
改写 store 不受支持。该来源当前不支持 execution checkpoint 捕获/恢复；
workspace 逻辑检查点仍独立。普通目录、OCI 和 lazy
投影的 apply 保护不自动授予这项物理所有权。

Linux x86_64 上，认证后的 prepared rootfs 在 fresh native 启动时，若宿主环境未设置
`PVISOR_VM_FS_READONLY_FLUSH_ELISION`，会自动向该 native child 请求只读 FLUSH 消除；
显式设为 `0` 保留原行为。guest 必须支持协商，且只有合格的本地 Immutable 只读 fd
才跳过 backend FLUSH；旧 guest 或不合格 fd 仍走原 FLUSH。未选择并认证 prepared
rootfs 的 SDK 调用（包括仅以 `with_rootfs_base` 提供 owner），以及 macOS，
在变量缺省时保持原 FLUSH 行为。负项缓存、WB 或 DAX 不因此开启。

#### 使用封存工作区 {#prepared-workspace}

通过 Rust SDK 的 `SnapshotStore::prepare_workspace` 将静止的项目封存到另一个
私有 store，再从真实项目目录运行。用返回基底的 `reference().id` 替换
`WORKSPACE_ID`，用封存 rootfs 的 ID 替换 `ROOTFS_ID`。

```bash
cd /srv/project
pvisor spawn --vm --rootfs-base-store /srv/pvisor-bases --rootfs-base ROOTFS_ID \
  --workspace-base-store /srv/pvisor-workspace-bases --workspace-base WORKSPACE_ID \
  --stage /srv/pvisor-stages/review-1 -- /bin/sh
```

首次准备复制并校验内容与元数据，持久 pin
跨进程退出和 GC 保留；后续 Session owner 重新认证 workspace catalog 并取得
运行期 lease，无需重新封存。

读取使用所选固定 generation，宿主项目的后续修改不会进入当前 Run 的快照读视图。
写入进入新的 stage；普通 `pvisor apply` 仍以原 live 项目为目标，对所选写入
路径核对快照基线并保留冲突。这不是对所有读取路径的串行化事务检查。
`apply --target` 已全局删除，prepared workspace 也不例外；写回使用记录目标。

两个工作区参数必须成对，且要求 prepared rootfs、native VM、新 stage 和单个
工作区 lower。TOML 使用 `overlayfs.prepared_workspace.store` 与
`overlayfs.prepared_workspace.base.id`。显式 host/container、JSON `--spec`、
compose、工作区逻辑 checkpoint fork/恢复与 execution checkpoint 捕获/恢复会被
拒绝；工作区 checkpoint 的创建和只读查看仍独立可用。两个 store 须彼此独立，并处于
项目、stage、guest 暴露路径和 VM 可写 backing/control 路径之外；不要外部改写
store。该入口沿用[prepared rootfs 的限定只读 FLUSH 默认](#prepared-rootfs)，
Linux 上的 Rust native guest 按文件复用不可变 lower 数据页，不要求封存整个工作区。
负项缓存、WB 或 DAX 不因此开启；可显式设置
`PVISOR_VM_FS_READONLY_FLUSH_ELISION=0` 保留原 FLUSH。

## Run 项目发现 {#run-项目发现}

当前目录是默认项目关联。`--mount` 指定额外宿主底层和可选的 Agent 可见路径。
每个 Run 在 pVisor 默认记录根目录下获得独立目录。若该根会落在
所选 OverlayFS base 或 compose 层内，pVisor 改用系统临时 Run 根，以保持
可写 stage 分离：

```text
project/                         # reusable workspace / default base

~/.pvisor/runs/
└── run-<uuid>/                  # one generated Run and default stage
    ├── run.json
    ├── run-bundle.json          # mode 0600; outcome + safety + changes + effects
    ├── overlay.json             # when OverlayFS is enabled
    ├── upper/
    ├── merged/
    ├── checkpoints/
    ├── lease.lock
    ├── control.sock             # while a live OverlayFS Run is available
    ├── .capture/                # when OverlayNet/Gateway is enabled
    └── events.trace.jsonl       # when --record-destination is set
```

`status`、`inspect` 使用的共享生命周期选择器接受 Run id、Run 目录、项目工作区、
`run.json`、upper 或 merged 路径。`apply` 只接受 Session ID、stage 目录或工作区选择器
（包括 `last`），不接受 upper 或 stage 内部路径。项目工作区选择其最新 Run；
apply 写回该 Run 的记录目标或绑定项目范围，不接受覆盖。
`--store` 选择查找存储，不改变写回位置：

```bash
pvisor status /path/to/project
pvisor inspect /path/to/project -- rg TODO .
pvisor apply /path/to/project --all
pvisor apply /path/to/project --path src --path tests/unit
pvisor apply /path/to/project --include 'docs/**' --exclude 'docs/generated/**'
pvisor apply /path/to/project --store /path/to/run-store --all --exclude 'build/**'
pvisor drop /path/to/project
```

`inspect` 创建单独的内核只读视图。`apply` 和 `drop` 拒绝改写 live Run。
过滤后的 apply 是依赖闭合且可重复的：未选路径保持 staged，不透明目录和
hard-link 组保持原子。每个成功 batch 持久化到 `apply-ledger.json`。
overlay 为每个被改写的目标路径记录 durable first-touch fingerprint。若所选
目标路径在 staging 之后发生变化，`apply` fail closed；已准备的 batch 向前
恢复，单个非目录替换用同目录原子 rename 提交。host 文件系统仍不为任意
多文件 batch 提供单一原子提交点。
提交全部剩余改动或丢弃 stage 是终态；`drop` 不能撤销已 apply 的 batch，
`apply` 也不能恢复已丢弃的改动。终态清理删除 `upper`、`work` 和其他一次性
staging 数据，但保留紧凑的 Run/Overlay 元数据、apply ledger 和 capture 产物。

### 共享镜像文件缓存

`pvisor-daemon serve --cache` 提供 OCI 镜像文件服务，默认使用用户缓存目录下的
`pvisor/cache.sock`。服务端可用 `--cache-image-store DIR` 指定已有 OCI store。
Rust 缓存客户端可通过 `PVISOR_CACHE_SERVER` 连接，并对分段读取进行 SHA-256 校验。
可移植镜像通过 `pvisor push --to` 发布。

sandbox 服务在启动时和之后每六小时自动回收 prepared 镜像存储。`--images-max-bytes N`
设置软目标；prepared 模板始终是根。controller 可带生命周期 API key 请求
`GET /v1/image-metrics`，获取池、GC 和可选 cache worker 计数。

VM 镜像启动会自动探测默认 socket；服务可用时，将远程镜像作为只读 lower 直接接入 virtio-fs 文件服务，不创建中间宿主 FUSE 挂载，
以 1 MiB 数据块按需读取并持久缓存。默认 socket 不存在或已失效时走本地 OCI 准备。
显式指定服务端后连接失败会报错；`PVISOR_CACHE_SERVER=off` 强制本地准备。
显式 rootfs 目录和原生 container executor 保持原有行为。
完整协议、限制和 SSH 远程访问方式见 [共享镜像缓存协议](shared-image-cache.md)。


通过 `pvisor-daemon serve --sandbox --memory-pool` 启用 daemon 自有实验池；独立 `memory-pool --directory DIR` 组件使用 daemon 准备的私有配置。原生 `pvisor spawn --vm-memory-pool SOCKET` 仍是带有平台／协议限制的显式运行时选项，不是服务启动器。

物理/legacy 池丢失会使依赖 VM 失败；Linux sealed 压缩客户端保留本地恢复，停止新发布，通过 daemon `--memory-pool-mode compressed` 选择。启用与预算见 [daemon 池](../guides/daemon/index.md#memory-pool)；历史 macOS 压缩池结果保留其[版本范围](../design/memory-optimization/proof-of-concept.md#v1-integration)。
