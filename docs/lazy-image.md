# pVisor 惰性镜像（Lazy Image）

## 1. 背景与目标

容器镜像动辄数百 MB 到数 GB。传统运行时在启动前要**下载全部压缩层并解包成完整的 rootfs**，之后每个镜像在磁盘上保留一棵完整的解包树。镜像越大，第一次启动越慢、占盘越多，而一次任务往往只用到镜像中很小一部分文件。

pVisor 的惰性镜像去掉了这两个"全量"：镜像以压缩的 **Image Pack** 格式存入本地**镜像池**，VM 把它作为只读下层（lower）直接挂载，文件内容在首次访问时才解压读取；写入进入每个容器私有的可写层（upper）。

| 目标 | 做法 | 效果 |
| --- | --- | --- |
| 更快启动 | 启动前只读取索引，内容按需读取 | 镜像已在本地时，启动时间与镜像大小基本无关；从远程分发点导入只需秒级 |
| 更省磁盘与带宽 | 池中只保留压缩内容，不保留解包树；相同内容对象跨镜像共享 | 本地占用约为压缩层体积，比解包树少一半以上 |
| 多实例共享 | 只读镜像层由所有容器共享，每个容器只写自己的可写层 | 同一镜像起多个 VM 不重复占盘 |

## 2. 工作原理

### 2.1 架构

```text
 发布侧（每个镜像一次）                               读取侧（每次启动）
┌─────────┐ 下载+解包 ┌──────────┐ 编码+校验 ┌──────────────────────┐
│ OCI 镜像 │ ────────▶ │ 解包目录 │ ─────────▶ │ 镜像池 image-pack-v1  │
└─────────┘           └──────────┘            │ （Image Pack V1）     │
                                              └──────────┬───────────┘
                                                         │ 只读 lower，按需读取
   pvisor run ──▶ VM ──virtio-fs──▶ 宿主文件服务 ──▶ 定位索引 → 取压缩帧 → 校验 → 解压
                     └── 可写 upper（每个容器私有，OverlayFS）
```

- **镜像池**是不可变内容的唯一来源。池中的镜像由固定句柄 `pvisor-image-pack:v1:<key>:<platform>:<revision>` 标识，运行中的容器始终绑定创建时的 revision，标签更新不影响已创建的容器。
- **VM 直接挂载**：宿主为每个 VM 生成一份私有元数据投影（目录、符号链接和稀疏占位文件），作为只读 lower 交给 virtio-fs；文件内容不落盘，由宿主在收到读请求时从池中解压提供。
- **写入隔离**：guest 的写入全部进入该容器私有的 upper 层，镜像池以只读方式打开。

### 2.2 Image Pack 格式要点

| 要素 | 说明 |
| --- | --- |
| 目录索引 | 每个目录一个独立压缩帧，过大时按名字哈希自动分裂。路径查找只加载沿途的帧，不读整个文件列表 |
| 小文件 | ≤64 KiB 的文件按目录聚合成 pack，减少对象数；同目录内相同内容只存一份 |
| 大文件 | 按 1 MiB 分块，各块独立压缩；读取时只取覆盖请求的块 |
| 压缩与校验 | 每帧独立 Zstd 压缩，带 SHA-256；从 revision 根记录到每个帧形成校验链，损坏时报错而不是返回错误数据 |
| 去重 | 内容按摘要寻址，字节一致的对象在镜像之间、版本之间共享 |
| 启动配置 | 保留原 OCI 配置（env、entrypoint、cmd），与 OCI 行为一致 |

### 2.3 一次文件读取

1. guest 读文件，请求经 virtio-fs 到达宿主文件服务。
2. 宿主按索引找到目录帧或大文件块树，只读取覆盖请求范围的压缩帧。
3. 校验长度与 SHA-256，在受限窗口内解压，交给 guest；guest 页缓存承接同一 VM 内的重复读取。
4. 宿主侧保留有界的内存缓存（索引与解压内容各有预算），热点数据不必重复解压。

因此每个 VM 内**首次**访问文件要多付"取帧 + 校验 + 解压"的成本，之后与普通文件读取相同。第 6 节给出了这项成本的量级。

### 2.4 镜像存放位置

Linux 默认在 `~/.local/share/pvisor/docker/images/image-pack-v1`，macOS 在 `~/Library/Application Support/pvisor/docker/images/image-pack-v1`。环境变量 `PVISOR_IMAGE_STORE`、`PVISOR_DOCKER_HOME` 依次覆盖默认位置；`pvisor spawn` 另有 `--image-store` 选项。目录必须属于当前用户且为私有权限（0700）。

## 3. 镜像来源与路径选择

`pvisor run` 会根据镜像是否已在本地，自动选择下表中的路径。所有路径对用户都是默认行为，不需要开关。

| 场景 | 触发条件 | 容器读取的 lower | 写入镜像池 | 说明 |
| --- | --- | --- | --- | --- |
| 本地已有镜像（默认） | 镜像已在池中 | 池，按需读取 | — | 最常见路径；启动与镜像大小基本无关 |
| 冷启动 `pvisor run` | Linux x86_64 上镜像不在本地 | 解包目录 | **后台异步** | 下载、解包后立即启动 VM；发布进池由独立进程在后台完成，不阻塞首条输出。发布完成后，容器下次启动自动切换到池 |
| 显式 `pvisor pull` | 用户命令 | — | **同步** | 命令返回时镜像已在池中 |
| 一次性运行 | `PVISOR_OCI_EPHEMERAL=1` | 解包目录 | 不发布 | 省去后台发布的 CPU 和池空间，适合只跑一次的镜像 |
| 远程导入 | `pvisor image pull NAME --from URI` | 远程发布点，按需 Range 读取 | — | 只下载索引和配置；内容首次访问时从 `file:///`、`s3://`、`gs://` 或 HTTP(S) 镜像站读取，并缓存在用户缓存目录（`~/.cache/pvisor/`）下 |
| 缓存服务 | `pvisor-daemon serve --cache` | 共享池 | 服务端 prepare | 多个客户端共用一个池；客户端通过 Unix socket 或 loopback TCP 访问 |
| daemon 预制模板 | `pvisor-daemon prepare-image` | 池，固定 revision | 预制时同步 | 创建沙箱时不访问 registry、不解包镜像 |

补充说明：

- 冷启动的后台发布与 VM 并行，容器在发布完成前一直读取解包目录；发布失败会记录在导入目录中，不影响正在运行的容器。
- 旧的预发布格式 `pool-v2` 只能读取，不会原地转换；需要从 OCI 重新拉取到新池。

## 4. 使用方式：CLI

### 4.1 默认行为

惰性加载默认开启，无需任何参数：

```bash
pvisor run --rm python:3.12-slim python3 -c 'print("hello")'
```

第一次运行某个镜像时走冷启动路径：下载、解包后立即启动，随后台发布进池。之后再运行同一镜像就直接从池中启动，`pvisor image df` 可以查看池中的占用。

### 4.2 常用命令

| 命令 | 作用 |
| --- | --- |
| `pvisor pull IMAGE` | 下载 OCI 镜像并同步发布进本地池 |
| `pvisor run IMAGE [CMD]` | 运行容器；镜像不在本地时自动冷启动 |
| `pvisor push IMAGE --to URI` | 把本地镜像发布到 `s3://`、`gs://` 或 `file:///`，输出含固定 `source` 的 JSON 回执 |
| `pvisor image pull NAME --from SOURCE` | 从发布点导入镜像（只取元数据）；`--refresh` 允许替换已有同名镜像 |
| `pvisor image df` | 报告池的格式、revision、对象数和占用 |
| `pvisor image prune` | 回收未被引用的 revision、内容对象、废弃导入和过期投影 |
| `pvisor image verify` | 读取并校验所有可达内容对象，损坏时报错 |
| `pvisor image stats` | 本地存储用量；加 `--endpoint` 时读取缓存服务的请求计数 |

### 4.3 跨机器分发

在能访问镜像的机器上发布，再到目标机器导入。导入只读取索引和配置，内容在运行时按需获取：

```bash
# 发布端
pvisor pull python:3.12-slim
SOURCE=$(pvisor push python:3.12-slim --to s3://your-bucket/images | jq -r .source)

# 运行端
pvisor image pull python:3.12-slim --from "$SOURCE"
pvisor run --rm python:3.12-slim python3 -c 'print("hello")'
```

`--to file:///ABSOLUTE/PATH` 生成离线目录，可直接被同一台或共享文件系统上的机器导入，也可以放到任意支持 Range 请求的静态 HTTP 服务上。S3 使用 SigV4，发布者需要 `s3:GetObject` 与 `s3:PutObject`，读取者只需要 `s3:GetObject`。

### 4.4 维护

```bash
pvisor image df                      # 池占用
pvisor image prune --dry-run         # 查看可回收内容
pvisor image prune --keep-storage 20GB --until 24h
pvisor image verify                  # 完整性校验
pvisor image prune-staging           # 清理进程崩溃遗留的导入暂存目录
```

`prune` 以标签和运行中/已停止容器固定的 revision 为根，默认保留 24 小时内产生的未引用数据，`--all`、`--until`、`--keep-storage` 和 `--dry-run` 控制范围；被引用的数据永远不会删除。

### 4.5 相关环境变量

| 变量 | 默认 | 作用 |
| --- | --- | --- |
| `PVISOR_IMAGE_STORE` | 未设置 | 本地镜像目录，优先级高于 `PVISOR_DOCKER_HOME` |
| `PVISOR_DOCKER_HOME` | 未设置 | 隔离的 pVisor 数据根目录，镜像位于其下 `images/` |
| `PVISOR_OCI_EPHEMERAL` | 未设置 | `1` 时冷启动不发布进池，只保留解包目录供本次运行 |
| `PVISOR_CACHE_LOCATION` | 未设置 | 远程仓库 URL；`file:///`、`s3://`、`gs://` 可读写，`http(s)://` 只读镜像站 |
| `PVISOR_CACHE_SERVER` | 未设置 | 缓存服务端点（`unix://` 或 loopback `tcp://`）；`off` 强制使用本地池 |
| `PVISOR_CACHE_TOKEN` | 未设置 | TCP 端点的共享密钥，至少 16 字节 |
| `PVISOR_CACHE_READ_ONLY` | HTTP 后端为 `true` | 让客户端只读，不刷新也不填充远程仓库 |
| `PVISOR_IMAGE_BLOB_TARGET_MIB` | `32` | 新池的打包目标，只允许 `32` 或 `64`；已有池保持初始化时的策略 |

存储凭据（`AWS_*`、`GOOGLE_APPLICATION_CREDENTIALS`、`PVISOR_CACHE_*`）不会传入 guest 环境。

## 5. 使用方式：daemon

### 5.1 预制模板与创建沙箱

daemon 在创建沙箱时不拉取、不解包镜像。运维人员先准备模板，模板会固定一个池中的 revision；之后每次创建沙箱都直接打开这个 revision，按需读取。

```bash
# 准备模板：下载基础镜像、写入 daemon 的共享压缩存储，并固定 revision
pvisor-daemon prepare-image --name py --image python:3.12-slim --images-dir /srv/pvisor/images

# 启动 sandbox 服务
export OPEN_SANDBOX_API_KEY="$(openssl rand -hex 32)"
pvisor-daemon serve --sandbox \
  --images-dir /srv/pvisor/images \
  --cgroup-root /sys/fs/cgroup/pvisor \
  --listen 127.0.0.1:8080 \
  --state /run/pvisor/daemon \
  --images-max-bytes 21474836480   # 模板存储软目标，单位字节（此处 20 GiB）
```

SDK 用模板名创建沙箱，创建请求返回时沙箱已可执行命令：

```python
import asyncio
import os
from opensandbox.config import ConnectionConfig
from opensandbox.sandbox import Sandbox

async def main():
    config = ConnectionConfig(
        domain="127.0.0.1:8080", protocol="http",
        api_key=os.environ["OPEN_SANDBOX_API_KEY"], use_server_proxy=True)
    sandbox = await Sandbox.create("py", connection_config=config,
                                   resource={"cpu": "1", "memory": "512Mi"})
    try:
        result = await sandbox.commands.run("python3 -c 'print(1+1)'")
        print(result.logs.stdout[0].text)
    finally:
        await sandbox.kill()
        await sandbox.close()

asyncio.run(main())
```

需要 `opensandbox==1.1.0`。模板目录也可以通过 `pvisor image pull NAME --from SOURCE --images-dir /srv/pvisor/images` 从发布点导入（发布点由 `pvisor push --images-dir DIR NAME --to URI` 生成），同样只取索引。

### 5.2 自动维护与指标

`serve --sandbox` 启动后立即执行一次镜像回收，之后每 6 小时一次。所有 `images_dir/<name>.json` 中的模板都是回收的根，不会因为"当前没有沙箱使用"而被删除；回收对象只有未引用的 revision、内容对象、废弃导入和过期投影。`--images-max-bytes` 给模板存储设定软目标，被引用的数据永远不会为满足目标而删除。

```bash
curl --fail-with-body -H "OPEN-SANDBOX-API-KEY: ${OPEN_SANDBOX_API_KEY}" \
  http://127.0.0.1:8080/v1/image-metrics
```

返回的 JSON 包含 `pool`（池占用）、`gc`（回收次数、上次回收量、是否超出配额）以及启用 `--cache` 时的 `cache`（缓存服务请求与命中计数）。

### 5.3 缓存服务

`pvisor-daemon serve --cache` 单独提供一个共享的镜像池服务，供同机或经 SSH 隧道连接的多个 `pvisor` 客户端使用。客户端设置 `PVISOR_CACHE_SERVER` 后，`pvisor spawn --executor vm` 等入口会自动通过它读取镜像；服务端在 `prepare` 时完成下载和解包，客户端仍然只按需读取。

```bash
# 服务端
pvisor-daemon serve --cache --cache-listen tcp://127.0.0.1:7447

# 客户端经 SSH 隧道访问
ssh -N -L 7447:127.0.0.1:7447 server
export PVISOR_CACHE_TOKEN='<至少 16 字节的随机密钥>' PVISOR_CACHE_SERVER=tcp://127.0.0.1:7447
```

TCP 端点只接受 loopback 地址并要求令牌；令牌拥有全部缓存操作权限，应视为可信的共享服务，而不是公开的多租户接口。

## 6. 性能与成本

### 6.1 测试方法

- **构建**：pVisor 0.4.0，`main` @ `5cd27173`（2026-12-01），musl 静态二进制，内嵌 Linux 6.12 guest 内核。
- **机器**：单台 x86_64 服务器（AMD EPYC，KVM，Ubuntu 24.04，内核 6.8）。采样期间 1 分钟负载最高 7.8，主要来自测试自身的 VM 和排序进程。
- **镜像**：`busybox`、`ubuntu:22.04`、`python:3.12-slim`、`golang:1.22-bookworm`、`elasticsearch:8.17.4`（linux/amd64）。
- **镜像源**：本机 loopback 上的 HTTPS registry（eager）和 HTTP 镜像站（lazy）。这把网络延迟压到最低，对 eager 最有利；真实网络下 eager 的下载时间会更长，lazy 的首条输出时间基本不变。
- **VM**：2 vCPU / 1024 MiB，`--network none`。冷启动每轮绑定 2 个 CPU，热启动绑定 8 个 CPU。
- **采样**：冷启动每臂 10 轮；热启动每个负载 3 次预热后 30 轮，轮内各臂顺序随机。下文报告 P50。
- **冷启动指标**：从命令开始，到 VM 内负载打印出第一行标记（读取 `/etc/os-release` 并输出）的墙钟时间。lazy 臂包含 `pvisor image pull --from` 的导入时间。
- **有效性**：每轮都以容器退出码 0 和标记出现为准，冷启动 150 轮、热启动 2,244 轮全部有效；同一负载在各臂上的输出逐字节一致。

### 6.2 磁盘占用

同一镜像在三种形态下的占用（MiB，`du` 可见大小）：

| 镜像 | 压缩层 | 解包目录 | 镜像池 | 池相对解包目录 | 文件数 |
| --- | ---: | ---: | ---: | ---: | ---: |
| busybox | 2.2 | 4.2 | 2.1 | −50% | 442 |
| ubuntu:22.04 | 29.2 | 74.5 | 30.6 | −59% | 3,518 |
| python:3.12-slim | 42.1 | 110.3 | 43.4 | −61% | 5,570 |
| golang:1.22-bookworm | 285.8 | 781.1 | 280.0 | −64% | 32,363 |
| elasticsearch:8.17.4 | 654.5 | 1,242.5 | 537.9 | −57% | 5,617 |

镜像池的占用与压缩层相当，比解包目录少一半以上；elasticsearch 的池甚至小于压缩层，因为 Image Pack 的 Zstd 帧比原有 gzip 层压得更紧。传统运行时通常同时保留压缩层和解包快照，实际差距更大。

### 6.3 冷启动：到首条输出的时间

本机没有该镜像，从命令开始到第一行输出（P50，ms；每臂 10 轮）：

| 镜像 | eager：全量下载 + 解包 | lazy：导入 | lazy：首条输出 | lazy 合计 | eager ÷ lazy | 源流量 eager → lazy |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| busybox（2 MiB） | 484 | 259 | 699 | 958 | 0.5× | 2.2 → 2.1 MiB |
| ubuntu:22.04（29 MiB） | 1,913 | 260 | 723 | 983 | 1.9× | 29.2 → 1.2 MiB |
| python:3.12-slim（42 MiB） | 2,855 | 260 | 689 | 948 | 3.0× | 42.1 → 1.2 MiB |
| golang:1.22-bookworm（286 MiB） | 16,183 | 260 | 644 | 904 | 18× | 285.8 → 1.1 MiB |
| elasticsearch:8.17.4（654 MiB） | 13,614 | 261 | 1,240 | 1,502 | 9× | 654.5 → 1.7 MiB |

- eager 的时间随镜像体积增长（下载 + 解包）；lazy 只取索引和配置，导入约 0.26 s，首条输出在 0.7–1.2 s，与镜像大小基本无关。
- 运行一个 shell 只需传输镜像约 4%（ubuntu）到 0.3%–0.4%（golang、elasticsearch）的内容。
- busybox 只有 2 MiB，直接下载比"导入 + 20 多次按需请求"更快。小镜像不必依赖远程导入，用 `pvisor pull` 放进本地池即可。

### 6.4 发布的开销：同步、后台与一次性运行

把镜像写进池需要遍历解包树、分块、压缩和计算摘要，开销主要取决于文件数。三种方式的区别在于这项开销何时支付（P50）：

| 镜像 | `pvisor pull`：下载 + 解包 + 同步发布 | 冷启动 `pvisor run`：首条输出 | `PVISOR_OCI_EPHEMERAL=1`：首条输出 | 后台发布的 CPU 时间 / 持续时间 |
| --- | ---: | ---: | ---: | --- |
| ubuntu:22.04 | 4.11 s | 1,913 ms | 1,843 ms | 4.0 s / 4.1 s |
| python:3.12-slim | 6.37 s | 2,855 ms | 2,794 ms | 6.7 s / 6.5 s |
| golang:1.22-bookworm | 41.7 s | 16,183 ms | 16,305 ms | 42.6 s / 44.9 s |
| elasticsearch:8.17.4 | 34.7 s | 13,614 ms | 13,742 ms | 34.9 s / 34.8 s |

- 冷启动的 `pvisor run` 不等发布：首条输出比同步 `pull` 早 2–25 s，发布由独立进程在后台完成（单核，CPU 时间与持续时间相当），不影响交互。
- 一次性运行用 `PVISOR_OCI_EPHEMERAL=1` 完全跳过发布，省下这部分 CPU 和池空间；代价是下次运行要重新下载解包。
- 发布完成后容器下次启动自动切到池，解包目录随后被回收。发布与运行并行期间，解包目录和池同时存在。

### 6.5 热启动与首次读取

镜像已在本地。四个臂用相同的选项创建容器，只有镜像 lower 不同：**解包目录**是冷启动首个容器读取的解包树，作为非 lazy 的参照；**池**是默认路径；**远程 lazy** 从 HTTP 发布点导入、内容命中本地缓存；**全新 `run --rm`** 是每轮新建容器的生产入口。除全新 `run` 外，每轮都重启同一个容器。

热启动（宿主端到端，从 `pvisor start` 到负载输出；ms，P50）：

| 镜像 | 解包目录 | 池（lazy） | 远程 lazy | 全新 `run --rm` |
| --- | ---: | ---: | ---: | ---: |
| ubuntu:22.04 | 223 | 302 | 303 | 314 |
| python:3.12-slim | 282 | 364 | 363 | 414 |
| golang:1.22-bookworm | 242 | 323 | 322 | 364 |
| elasticsearch:8.17.4 | 273 | 344 | 344 | 414 |

首次读取（guest 内读取阶段，每个 VM 内的首次访问；ms，P50）：

| 镜像 / 负载 | 解包目录 | 池（lazy） | lazy ÷ 解包 | 远程 lazy |
| --- | ---: | ---: | ---: | ---: |
| ubuntu：遍历 `/usr`（2,748 项） | 357 | 809 | 2.3× | 799 |
| ubuntu：读 `/usr/bin` 下 271 个文件 | 267 | 540 | 2.0× | 435 |
| python：遍历 `/usr`（4,566 项） | 472 | 1,228 | 2.6× | 1,204 |
| python：读 `/usr/bin` 下 240 个文件 | 182 | 597 | 3.3× | 437 |
| python：`import json, hashlib, ssl` | 208 | 423 | 2.0× | 348 |
| python：顺序读 6.6 MB 的 `libpython3.12.so` | 48 | 168 | 3.5× | 110 |
| python：mmap 扫描标准库两遍（1,262 个文件，25.6 MB） | 1,374 | 3,078 | 2.2× | 2,770 |
| golang：遍历 `/usr`（30,789 项） | 2,933 | 7,791 | 2.7× | 7,560 |
| golang：读 `/usr/bin` 下 403 个文件 | 1,005 | 1,816 | 1.8× | 1,360 |
| golang：顺序读 35 MB 的 `cc1plus` | 201 | 283 | 1.4× | 206 |
| elasticsearch：遍历 `/usr`（4,419 项） | 512 | 1,265 | 2.5× | 1,263 |
| elasticsearch：读 `/usr/bin` 下 291 个文件 | 281 | 577 | 2.1× | 471 |
| elasticsearch：顺序读 188 MB 的 `libtorch_cpu.so` | 930 | 1,159 | 1.25× | 958 |

- **启动多付 60–100 ms**（26%–35%）：lazy 的 VM 启动多 40–60 ms（打开固定 revision、建立元数据投影），第一个 shell 多 20–50 ms。启动时间与镜像大小无关。
- **首次读取的代价取决于访问方式**：纯元数据遍历约 2.3–2.7×，小文件读取 1.8–3.3×，大文件顺序读只有 1.25–1.4×（188 MB 的文件约 160 MB/s，解包目录约 200 MB/s）。差距来自每个文件、每个块的取帧、校验与解压固定开销，文件越小越明显。
- **全新 `run --rm`** 与重启容器相比只多 20–70 ms 的建容器开销，读取阶段一致，因此重启容器的数据可以代表 `pvisor run`。
- **远程 lazy** 命中本地缓存时，内容读取比池快 18%–35%，元数据遍历与池相同，启动时间也相同；代价是未命中时要走网络。
- 这些都是每个 VM 内**首次**访问的成本。同一 VM 内重复读取走 guest 页缓存，与解包目录没有差别。各臂的输出与校验和逐字节一致。

### 6.6 daemon：从预制模板创建沙箱

daemon 路径下镜像始终来自池（或远程发布点），创建沙箱不下载、不解包：

| 模板 | `prepare-image` 耗时 | 创建沙箱（5 轮 P50） | 删除沙箱 |
| --- | ---: | ---: | ---: |
| ubuntu（29 MiB） | 9.6 s | 3.8 s | 0.20 s |
| python（42 MiB） | 15.2 s | 3.8 s | 0.20 s |
| golang（286 MiB） | 98.2 s | 3.9 s | 0.20 s |
| elasticsearch（654 MiB） | 77.9 s | 3.8 s | 0.20 s |

- 创建延迟与镜像大小无关：29 MiB 到 654 MiB 的模板都在 3.8 s 左右，这是 VM 启动和 guest 引擎就绪握手的时间，镜像内容在执行命令时才读取。
- `prepare-image` 是运维侧的一次性成本，包含下载基础镜像和构建模板。模板与基础镜像的内容对象在池中共享，四个模板的存储共 896 MiB，与四个镜像各自建池（892 MiB）相当。
- 模板也可以从发布点导入：另一台机器上 `pvisor image pull NAME --from URL --images-dir DIR` 导入 python 模板用时 264 ms，目录只有 60 KB；之后创建沙箱同样约 3.8 s，每个沙箱按需从发布点拉取 0.2–0.7 MiB。
- 服务启动时自动执行一次回收（1.9 s，模板全部被引用、回收 0 字节），`GET /v1/image-metrics` 返回池占用、回收状态和缓存计数。

### 6.7 如何选择

| 场景 | 建议 |
| --- | --- |
| 镜像已在本地、反复启动 | 默认即可，启动时间与镜像大小无关 |
| 大镜像、只用其中一小部分（工具链、SDK、模型依赖） | 惰性镜像收益最大；用 `pvisor image pull --from` 从发布点导入 |
| 小镜像（几 MiB）且网络很快 | 直接 `pvisor pull` 进本地池，导入的固定开销不划算 |
| 只运行一次、不重复使用 | `PVISOR_OCI_EPHEMERAL=1`，省去后台发布 |
| 任务会读遍整个镜像 | 预期比解包目录慢（见 6.5）；可以把结果写到可写层或挂载卷，而不是每次重读镜像 |
| 多节点部署同一组镜像 | 发布到 S3 / GCS / HTTP 镜像站，各节点只导入索引，内容按需拉取并缓存 |

## 7. 限制与注意事项

- **首次访问有额外成本。** 每个 VM 内第一次读文件要多付取帧、校验和解压的时间。只访问镜像一小部分的任务收益最大；每次都读遍镜像的任务（例如全量扫描、对大文件整体计算摘要）会比解包目录慢。
- **冷启动的瞬时磁盘。** 下载、解包与后台发布并行期间，下载的压缩层、解包目录和池会同时存在，峰值可达镜像解包后体积的 2.7 倍；容器退出且发布完成后，解包目录被回收。
- **全量读取场景。** copy-up、完整导出、全量校验会读遍文件内容；`pvisor image verify` 会读取所有对象。
- **不支持的元数据。** 任意 xattr、ACL、安全标签和设备节点不被表示，含这些内容的镜像在导入时会被拒绝而不是静默丢失。
- **缓存不是配额。** 宿主侧内存缓存有界，但本地池和远程块缓存没有自动的磁盘配额；本地用 `pvisor image prune`，远程仓库需自行管理生命周期。
- **信任边界。** 校验链保证内容与固定 revision 一致，不证明发布者身份；请只使用信任的发布点和镜像。缓存服务令牌和 daemon 的 API 密钥都属于服务凭据，不要放进镜像或日志。
- **平台范围。** 冷启动的后台发布路径目前只在 Linux x86_64 启用；其他平台冷启动时同步发布后再启动。

## 8. 延伸阅读

- [共享镜像缓存与存储后端](src/zh/reference/shared-image-cache.md)：本地镜像目录、后端选择、线格式与验证
- [pVisor Image Pack V1 设计](src/zh/design/experimental/image-pack/index.md)：格式、打包规则、读取边界与迁移
- [Lazy Image 基准测试](src/zh/benchmarks/lazy-image-startup.md)：与原生 Docker 的磁盘、冷/热启动与内存对比
- [运行单机 daemon](src/zh/guides/daemon/index.md)：daemon 的安装、SDK 接入与自动维护
- [CLI 参考](src/zh/reference/cli.md)：发布懒加载镜像与维护本地镜像池
