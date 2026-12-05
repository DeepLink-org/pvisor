# pvisor-vm

Guest launch/control/exit contracts come from `pvisor_guest::api`. Host code
uses `GuestValidation` for admission; executable command construction stays in
the guest supervisor.

pVisor 的 Rust VM 运行时。VMM、设备、架构支持和虚拟化后端在同一个 crate 中编译，对外使用统一的 Rust API。

## 实验性 Rust native kernel

Linux 固件保持默认。`PVISOR_GUEST_KERNEL=rust-native` 显式选择
根目录 [`pvisor-kernel`](../../pvisor-kernel/README.md) 的内置裁剪源码构建。
Linux x86_64/aarch64 和 macOS aarch64 的产品构建同时内嵌 Linux 与 Rust native 两个压缩内核，
运行时只需设置该选择变量，不读取外置 bundle，也不查找可执行文件旁的内核。
`mise run build` 自动准备并同时嵌入两个载荷，没有用户侧 bundle 路径配置，
也不在构建时选择内核。独立 Cargo 构建若未嵌入该载荷，选择实验内核会明确报错，
不下载、不编译、不回退到 Linux。实验内核不接受 `set_firmware_path`。

实验 profile 只支持全新 VM。Linux x86_64/KVM 支持 1–64 vCPU，内存下限为
16 MiB 与每 vCPU 1.5 MiB（向上取整）中的较大值；实际工作负载可能需要更多。
Linux aarch64/KVM 和 macOS aarch64/HVF 仍限于单 vCPU、至少 256 MiB。两种架构都
不支持 EFI、TEE 和快照/恢复。idle handoff 仅支持 Linux x86_64/KVM 的单 vCPU Rust guest。继续使用同一
virtio-MMIO、virtio-fs `/dev/root` 和 guest supervisor；启动时仅补充
实验 x86 内核需要的 ACPI CPU/IRQ/reset 描述。原有 Linux 启动路径不写入这些表。
aarch64 沿用既有 FDT、GICv3、timer 和 PSCI；镜像从 `0x80200000`
的 ARM64 Image 头启动，FDT 仍通过 `x0` 传入，并避免内核覆盖 RAM 尾部的 FDT。
ARM KVM 不为实验内核回退到 GICv2。Apple Silicon 上已验证 ARM64 Rust guest 在 HVF 下启动、共享目录读写和 supervisor 退出码。ARM KVM 的实际负载仍待验收。
bundle 元数据、物理地址、长度和 SHA-256 在编译嵌入前验证；摘要检测损坏，
不证明来源可信，构建者仍须信任本地构建输入。内核在进程内按需解包并共享。

Linux x86_64/KVM 的 Rust guest 默认启用空闲停 tick 和按需抢占，不要求 idle handoff。
单 vCPU 使用区间计账并移除忙时 1 kHz 记账 tick。KVM 提供 steal time 时扣除宿主调度等待，
缺少该能力时直接使用 TSC。aarch64 Rust guest 从架构计数器结算运行区间，周期中断继续处理
墙钟、抢占和 CPU 定时器。`PVISOR_DIAG_NATIVE_TICKLESS=0` 可切回周期采样对照。验收方法见
[Rust native kernel](../../pvisor-kernel/README.md#multi-vcpu-idle-tickless)。

Linux x86_64/KVM 的冷页 pager 可在全新 VM 的 ready 回调中注册。
注册期间 CPU 继续停在启动屏障，由运行时在回调完成后首次恢复；
其他暂停状态不能注册。Rust guest 的宿主内存能力按
[KVM 内存验收](../../pvisor-kernel/README.md#kvm-memory-acceptance) 分项验证。

Linux x86_64/KVM 的全新 Rust native VM 默认尝试使用宿主透明大页。
设 `PVISOR_DIAG_NATIVE_THP=0` 可恢复原 RAM 布局。普通私有匿名 RAM 中的完整 2 MiB 区间使用 GPA 和宿主地址均
对齐的 memslot，并向 Linux 请求 `MADV_HUGEPAGE`；首尾余量、嵌入内核和
共享设备窗口不请求。无法对齐或请求失败时使用原 RAM 布局。文件背书和恢复
路径不使用此开关。不预留 hugetlb 页、不主动 fault-in RAM，也不修改宿主
THP 策略。日志中的 `advised_bytes` 只是请求范围，不是宿主实际大页驻留量，
也不是 KVM 二阶段大页覆盖率。此开关不改变 guest 空闲页报告行为。

Linux/KVM 的 Rust native guest 空闲页回收按实际宿主 RAM 映射分段，只在同一
映射内合并相邻或重叠区间；允许一条报告跨越连续的匿名 RAM memslot。报告
必须使用可写描述符并覆盖完整宿主页；跨越空洞、设备窗口、只读、文件背书
或 hugetlb RAM 的描述符不回收。回收建议完成后才更新 used ring；确认
不代表宿主实际释放了页面。由 pager 接管的报告不走这条路径。
Linux x86_64/KVM 上的 Rust native guest 默认启用发送端，设
`PVISOR_DIAG_NATIVE_FREE_PAGE_REPORTING=0` 可关闭。Linux 固件不收到该启动参数，
沿用原接收路径。

## 设备支持范围

产品构建选择默认 `init-blob` 和可选 `net`，使用 KVM/HVF/WHP、
virtio-fs/console/vsock、网络和 RAM/快照能力；具体限制见各平台说明。
不提供 `gpu`、`snd`、`input` 或 `virgl_resource_map2` feature；
不支持的公开操作返回 `Unsupported`。

Guest kernel/init 诊断通过 `init_or_kernel` debug 日志转发，不作为宿主错误写入
容器命令的 stderr。需要排查启动时显式设置
`PVISOR_KRUN_LOG=1 RUST_LOG=init_or_kernel=debug`；
工作负载的 stdout/stderr 和真正的 VMM 错误不受影响。

`blk` 用于 Windows 原生容器的独占 ext4 磁盘。
`tee`、`amd-sev`、`tdx`、`aws-nitro`、`efi` 是内部可选实现，
不属于已验收的产品 profile。

## Deferred OverlayFS root

`VmConfiguration::deferred_root` boots Linux x86-64/KVM with a virtual-only
`/dev/root` containing built-in init and its mountpoints. PID 1 mounts a
separate `pvisor-rootfs` share. Its first FUSE INIT runs the caller's one-shot
callback on a filesystem worker; no OverlayFS backend or writable stage is
opened by the VM before then. The callback can wait for assignment and supply
the request's `OverlayConfig` and `GuestConfig`. PID 1 enters that mount before
reading launch JSON or running workload code.

The runner must bound the callback's wait and keep the selected image/overlay
owners alive through teardown. Failure aborts the guest launch; the slot is
not reusable. Snapshot/restore, guest-idle handoff and non-Linux firmware
profiles are unsupported. Existing `overlay` attachments remain eager.
The daemon uses this primitive for its [opt-in VM pool](../pvisor-daemon/README.md#opt-in-vm-warm-pool).

Run the hardware regression with trusted Linux firmware and the
`x86_64-unknown-linux-musl` Rust target installed:

```sh
PVISOR_CASE_VM_FIRMWARE_PATH=/absolute/path/to/libkrunfw.so \
  mise run test -- pvisor-vm -- --test deferred_root --run-ignored only
```

## Unix FS 环境设置

FS 环境变量名称、默认值和解析规则集中在私有 `src/env.rs`。
Unix virtio-fs 在 VMM attach 构造边界一次读取并验证 Host FS 环境设置，
由私有不可变 profile 传给设备、worker 和 overlay；激活和恢复只消费该 profile。
恢复的请求队列数量仍由快照覆盖构造时的 `PVISOR_VM_FS_WORKERS` 默认拓扑。
`PVISOR_VM_FS_WRITEBACK` 使用三态规则：仅字符串 `0` 显式关闭，
其他 UTF-8 值启用；未设置或非 Unicode 在新 session 关闭，但允许恢复快照的 WB 状态。
共享 OPEN 的非法设置仍仅在创建 OverlayFS 时拒绝，不影响 passthrough/null FS。
directory-names、prepared-copy-up、object-read-barriers、
logical-directory-cache 和 logical-data-cache 实验也由同一 profile
在构造时解析；全部保持默认关闭，显式值仅接受 `0` 或 `1`。
诊断开关 `PVISOR_FS_PROFILE` 不参与此行为配置，不声称所有 FS 相关环境都被冻结。
此 profile 不进入公开 API 或快照，也不改变 Windows 独立 FS 的设置读取行为。

Linux 的 FUSE mmap 写回始终使用 guest 指定的文件偏移，即使内核选中了
`O_APPEND` 打开的 handle。此路径通过固定 native FD 取得独立的非 append
描述符，不临时修改普通写入或 exported FD 共用的 flags，也不重新解析 guest
文件名；重新打开失败会返回 I/O 错误。普通 append 写仍保留宿主原子追加语义。
这与是否启用 guest writeback cache 无关；macOS 原有 positional I/O 路径不变。

Linux 私有 OCI rootfs 的符号链接和 Unix socket 无法依赖 native user xattr
保存 guest 所有者。两者共用现有的隐藏 inode metadata catalog，按固定的
device/inode/birth-time 身份保存 UID/GID/mode；目录仍使用原有的保留名字，
不改变已有 socket 记录。`lchown` 只更新链接本身，不能跟随目标或改变宿主
所有者；rename 和同一 rootfs 的重启保留身份，同名新 inode 不继承旧记录。
catalog 损坏、不支持 birth time 或持久化失败仍返回错误，不忽略 chown 失败。
inode 元数据和快照捕获/恢复共用不跟随最终 symlink 的 descriptor pin。
Linux 直接使用 `open(O_PATH|O_NOFOLLOW|O_CLOEXEC)`，避免 musl 的
`O_ACCMODE` 包含 `O_PATH`、导致 Rust `OpenOptions::custom_flags` 过滤掉
该标志而将合法 symlink 误报为 ELOOP；macOS 保留 O_SYMLINK 语义。

私有 virtual-owner rootfs 和管理卷不支持 POSIX access/default ACL xattr，
get/set/remove 返回 `EOPNOTSUPP`，list 不公布这些 native ACL。直接写宿主
ACL 既不能执行 guest UID 语义，也不能同步虚拟 mode，可能让 GNU `sed -i`
报告成功却保留 mode 0000。明确的 unsupported 结果让 GNU 工具正常回退到
chmod，仍保留 guest 所有者和 mode；其他 user xattr 和普通 native host
backing 的 ACL 行为不变。不将此修复称为完整 POSIX ACL 支持。

## Windows x86_64 / WHP

Windows 后端参考 microsandbox 使用的 Super Rad libkrun 分支，保留在本 crate
的私有 `src/windows/` 实现中，不依赖另一个公开 libkrun SDK。来源、固定提交、
后续时钟修复与本地适配见 [Windows backport 记录](provenance/WINDOWS.md)。
Unix 后端继续使用原有实现；入口始终是 `pvisor_vm::api`。

纯字节序转换由两套私有组装层共用 `src/utils/byte_order.rs`，Windows
通过 `#[path]` 复用，调用路径仍为内部 `crate::utils::byte_order`。
其有符号转换保留 x86_64/test 条件，大端写入只供单测使用；Windows
支持范围仍为 x86_64。virtio 的 bindings、FUSE、descriptor 和 queue
使用平台实现，包含宿主 ABI、协议扩展、内存租约和快照语义差异。

支持 `x86_64-pc-windows-msvc`、默认 `init-blob` 或 `--no-default-features`。
需要启用固件中的硬件虚拟化以及 Windows **Windows Hypervisor Platform**
可选功能，启用后重启；运行于虚拟机时还需要宿主允许嵌套虚拟化。
`capabilities()` 返回 `Hypervisor::Whp`，仅描述已编译能力，不检测机器权限。
不支持 Windows ARM64、TEE、GPU、音频或 EFI profile。

| 能力 | Windows 实现 |
| --- | --- |
| Linux 启动 | WHP 分区、x86 寄存器与 APIC、SMP、PIT/TSC 时钟；配置允许 1–64 vCPU、1–65536 MiB，实际在线 CPU 还受固件限制 |
| 文件共享 | virtio-fs 普通目录与宿主侧只读检查，零 DAX；宿主目录必须是绝对 UTF-8 路径 |
| 虚拟文件 | 根目录层级的只读字节、一次性启动配置、当前 pVisor Rust supervisor；嵌套路径返回 Unsupported |
| 生命周期 | ready 回调前暂停，显式 pause/resume；失败清理先停止并回收 vCPU、设备和 PIT 线程，再释放 WHP 分区 |
| 退出 | 与 Unix 相同的 root/PID 1 token 协议；旧退出/删除根目录 ioctl 被拒绝，缺少认证结果或 vCPU 异常退出 125 |
| 控制台 | 默认输出到 runner stdout；也可配置命名输出文件或本地双向命名管道；空 RX 队列在 shutdown 时检查停止标志，不依赖 guest 再提交描述符 |
| 原始块盘 | `blk` feature 下可附加独占、扇区对齐的普通文件，按附件顺序映射为 `/dev/vda` 等；不是快照或共享块设备 |
| 网络 | `net` feature 下接收独占的 overlapped 双向 byte pipe；与 Unix 共用 4-byte 大端长度加 Ethernet 帧协议，guest 使用静态 IPv4；网络策略与连接由调用方拥有 |
| 未支持 | Overlay/managed filesystem、DAX、快照/恢复、冷 RAM、idle handoff、vsock、DHCP、自定义 guest command、task stdio FD；配置返回 Unsupported 且不破坏已有附件 |

Windows 文件模式与 uid/gid 为合成的 Linux 元数据；宿主 ACL 仍生效，POSIX
chmod/chown 不提供完整语义。共享树由调用方管理，不要允许其他不可信宿主进程
并发改写它的目录结构。此支持范围是 `pvisor-vm`，不表示 executor、Gateway、
Core、OverlayFS 或完整 pVisor CLI 已能在 Windows 上构建和运行。
产品 CLI 通过 Docker 兼容命令及支持平台上的 Agent Session 选择 VM 后端，
不单独提供直接 VMM 执行命令。普通 rootfs/只读共享与 supervisor 的底层诊断
使用测试 example `vm_api_case`，不作为产品命令安装。

退出认证仅在协商了 FUSE `ALLOW_IDMAP` 时接受内核省略的 UID，规则与 Unix
后端一致；内核 PID 必须仍为 1，其他显式 UID、伪造 token 和重复报告均拒绝。
FUSE server 构造的 CRT errno 在回复前转换成 Linux wire 编号；例如 Windows
`ENOSYS=40` 必须回复 Linux `ENOSYS=38`，不能被 guest 误认为 `ELOOP`。

Windows 构建与不依赖 WHP 的原生验证（Git Bash）：

```bash
mise exec -- rustup target add x86_64-unknown-linux-musl
mise exec -- cargo build --locked -p pvisor-vm --lib --example whp_smoke
mise run test -- pvisor-vm -- --lib --tests
RUSTDOCFLAGS='-D warnings' mise exec -- cargo doc --locked -p pvisor-vm --no-deps
```

内嵌 supervisor 通过 Rust 的 Linux musl target 和 `rust-lld` 交叉编译，不需要
Windows 上的 C 交叉编译器。固件从本仓库 `fw/` 在 Linux 构建，见
[固件 Windows 构建说明](../../fw/README.md#windows-cross-compilation-from-linux)。
使用 `make OS=Windows KERNEL_BUILD_TARGET=vmlinux` 得到 `libkrunfw.dll`，
通过 `set_firmware_path` 传入其绝对路径；也可通过 `embedded_kernel` 提供字节。
固件发现不会搜索 PATH 或下载上游 DLL。

### Windows CI 和真实 WHP 验收

[windows-vm.yml](../../.github/workflows/windows-vm.yml) 由主 CI 在每次 PR/push
调用，使用 `windows-2025` 做 MSVC 编译、Core/guest 单测、原生 Win32/文件系统
单测、默认与无 `init-blob` 两种配置的 VM 公共契约和 rustdoc 检查。
默认 VM 契约显式启用 `net,blk`，不依赖与 containers 合并构建时的 feature
叠加。原生分组检查在其他分组失败后仍执行，失败不会被标为成功；nextest
`windows-ci` profile 提供 180 秒单测死锁保护，不修改测试自身的更短期限。
分组输出保留于 `windows-native-contracts` 制品。
Windows 原生检查失败会使主 CI 门禁失败，不再依赖单独 workflow 的路径过滤。
真实 WHP 验收同样随 PR/push 自动运行，也可手动启动整个 workflow，
不需要仓库变量或自托管 runner。

Linux 托管 runner 每次构建本仓库固件 DLL、静态 Linux probe 和 ext4 模板，
Windows 原生构建上传 `whp_smoke.exe`、`vm_api_case.exe` 与 `pvisor.exe`。三个独立的临时
`windows-2025` runner 并行执行 smoke、共同 VM API 负载及两轮产品容器验收；
任一组失败不取消其他组。容器组涵盖默认网络、peer TCP、管道 stdin、
ConPTY、Ctrl+C、退出与控制台恢复。
测试记录镜像版本、hypervisor 状态和 HypervisorPlatform 功能状态，必要时
尝试启用功能（不重启），然后实际启动 guest。托管镜像能否提供所需 WHP
能力由运行结果确认；缺少能力、需要重启、固件错误、错误结果和超时均不会
被当作通过或静默跳过。即使原生契约测试失败，也继续尝试已有制品的 WHP 验收。
固件构建失败时下游作业跳过，但 Windows workflow 和主 CI 仍失败。
证据写入未缓存的 `RUNNER_TEMP`，记录运行镜像与输入哈希，上传为
`windows-vm-whp-smoke`、`windows-vm-whp-vm-api` 和
`windows-vm-whp-containers`。容器失败只复制每个诊断文件最后最多 1 MiB，
标明原始大小与偏移，不上传 4 GiB root disk 或镜像 blobs。
收尾记录 hypervisor 事件及残留进程；只终止该 job 的制品目录下的进程，
发现残留仍使验收失败。

这里的门禁不是完整产品的 Windows 支持声明。上层 `pvisor` 仍依赖 Unix/FUSE
运行时，不能以 VM crate 的通过替代 executor、CLI、OverlayFS、网络或
stage/review/apply 的验收。Windows 构建仅选择 `--lib --tests` 和 `whp_smoke`；
其他平台专用的 probe examples 不属于 Windows 构建集合。

`whp_smoke` 为每个场景启动独立 runner，每次限时 60 秒：回调拒绝后的资源回收、
单/双 vCPU 在线状态、100 ms guest 定时器、文件读取与写回、只读 share、暂停/恢复、
旧退出 ioctl 拒绝及认证退出 0/7/255。CI 保存控制台日志。
手动执行：

```powershell
.\target\debug\examples\whp_smoke.exe C:\firmware\libkrunfw.dll C:\probes\whp-guest
```

`whp-guest` 可在安装 Linux musl stdlib 的开发机上编译：

```bash
mise exec -- rustc --edition=2021 --target x86_64-unknown-linux-musl -C linker=rust-lld \
  crates/pvisor-vm/src/probes/whp_guest.rs -o whp-guest
```

## 必须遵守的 API 边界

1. **唯一对外入口是 `pvisor_vm::api`。** `lib.rs` 只公开 `api`；其他模块属于私有实现，不允许其他 crate 直接访问，也不通过另一个公开模块绕过这个边界。
2. **`api` 只放接口和调用契约，不放实现。** 对外的数据结构、trait、类型与接口导出在这里集中定义。**全部公开方法签名在 `api.rs` 的 trait 中声明**，不允许在私有模块通过 `impl Struct { pub fn ... }` 另行增加公开方法。私有模块直接实现这些 trait；方法体、后端分派、校验、资源管理和系统调用留在内部。
3. **`api` 不做条件编译。** 不以操作系统、CPU 架构、硬件后端或 Cargo feature 改变公开类型、字段、方法或签名。所有支持平台使用相同的数据结构定义和方法定义。
4. **差异由 crate 内部消化。** aarch64/x86_64 的启动布局与 HVF/KVM 的运行能力分别建模；后端 trait、泛型和条件编译用于内部实现；公开契约 trait 在 `api.rs` 中统一声明。调用方通过统一能力描述了解支持范围；不可用操作返回明确的不支持错误，不要求调用方复制后端条件。
5. **契约必须写清楚。** 接口文档说明输入校验、资源所有权、调用顺序、生命周期、线程与同步要求、错误后的状态，以及快照冻结、发布和恢复的职责边界。
6. **底层验证也守住边界。** 需要访问寄存器、设备队列或内部状态的测试放在本 crate 内；其他 crate 的测试使用公开 API。不能为了测试重新公开实现模块。

公开 API 的缺失文档由 `#![deny(missing_docs)]` 强制拒绝；`mise run lint-api-docs`
对 VM、OverlayFS 与 Journal 运行 warnings-denied rustdoc，并由 CI 执行。

API 中的 `PermissionSemantics`、`RamReclaim`、`RamMappingSnapshot` 和内存回调类型也是内部运行时使用的唯一类型定义；内部不复制等价记录。快照恢复验证和 COW 映射共用 RAM 清单及文件大小校验，映射过程另外检查拓扑和宿主页对齐。

统一的 Rust API 不表示不同架构之间可以互相恢复快照，也不表示机器已具备虚拟化权限。能力描述、运行时安装证据和持久化兼容性校验是不同契约。

## 调用方与运行时的职责

### Standalone snapshot probe bootstrap

The raw `guest_linux` snapshot probe supplies its own PID 1 instead of the
production guest supervisor. Its libc constructor mounts devtmpfs when standard
descriptors are missing, before Rust's runtime tries to reopen `/dev/null`.
An empty root can otherwise abort before Rust main, after which the firmware's
PID 1 exit patch reboots and the VMM correctly reports missing workload status
as 125. This does not change guest-exit authority or permit success without a
completion receipt. The production guest already has its own pre-std repair.

`mise run test-environment-snapshot` includes a real-HVF regression. A standalone
no-std trampoline closes all three standard descriptors and execs the probe in
an initially empty root; the probe must reach main and record the initial mask
7. The driver `boot` mode isolates this startup contract from snapshot device
eligibility. The separate full save/exit/restore test retains its content,
identity, corruption, lease and independent-backing assertions and deadlines.
No retries or relaxed exit-code checks are used to pass either contract.

### Guest 退出来源

普通 Rust supervisor 在启动 workload 前，通过根 virtio-fs 设备的
`_IOR('v', 3, [u8;16])` 领取随机 128-bit token。宿主只接受 guest 内核
提供的 root/PID 1 请求，其他 share、inode 和旧 `0x7602` 均不授权退出。
PID 1 禁用普通 dump，token 仅存在于 PID 1 内存，不写 launch JSON 或环境，
也没有可继承的 token 文件描述符。最终 reap/syncfs 后，PID 1 用固定 20-byte
`_IOW('v', 4, [u8;20])` 提交 token 与 little-endian `0..=255` 退出码。
宿主验证并单次提交；错误 token、越界、重复提交均不改变退出状态。

快照将 token 与对应根设备状态保存在宿主私有快照中，和 PID 1 的 RAM 一起
延续同一个能力；恢复不会轮换 guest 内存尚持有的 token，快照仍需原有的独占
所有权与可信存储。已提交退出的设备拒绝捕获/恢复。新冷启动领取新 token。
该协议依赖可信 guest 内核与 PID 1，不能抵抗接管 PID 1 或内核的 guest 权限。
自定义 init 必须实现同一协议，旧无认证退出报告不再兼容。
缺失认证状态的正常停机以 125 失败；宿主 vCPU 异常优先于 guest 成功结果，
不会通过退出码截断将非法数值转换为成功。真实 HVF/KVM 验收与协议单测分别报告。

退出来源真实回归使用 `guest_exit_case`，只创建临时空 rootfs 并注入静态 workload。
在 Apple Silicon 构建 workload 和宿主用例：

```sh
rustc --edition=2021 --target aarch64-unknown-linux-musl -C linker=rust-lld \
  crates/pvisor-vm/src/probes/guest_exit_guest.rs -o /tmp/guest-exit-probe
cargo build --locked -p pvisor-vm --example guest_exit_case
```

按现有 `crates/pvisor/macos-hypervisor.entitlements` 签署宿主 example，再运行
`target/debug/examples/guest_exit_case ABSOLUTE_FIRMWARE /tmp/guest-exit-probe`。
Linux x86_64 将 guest target 替换为 `x86_64-unknown-linux-musl`，需要 KVM 权限。
用例确认 guest-root workload 无法 claim/report 或使用旧 ioctl，并核对 0、7、255；
它不证明被接管 PID 1 的安全性，也不替代真实整机快照恢复验收。

调用方负责独立 runner 的监管、宿主沙箱安装、继承描述符校验、rootfs 的独立副本、快照存储事务、host/boot/build 兼容性与单次执行所有权。

Fresh KVM/HVF VMs now keep every vCPU parked through `on_ready`; CPU execution
starts only after the callback and backend worker setup succeed. Restored VMs
retain their explicit-resume contract. HVF acknowledges the initial parked state
for both fresh and restored CPUs, including secondary CPUs not yet sent CPU_ON.
Callback rejection does not automatically resume a fresh machine.

`tests/ready_before_execution.rs` is an explicit real-hardware check: isolated
1/2-vCPU children assert initial pause, unchanged RAM across a bounded ready
callback, and the original rejection error. It needs trusted local firmware:

```sh
PVISOR_CASE_VM_FIRMWARE_PATH=/absolute/path/to/libkrunfw.5.dylib \
  mise run test -- pvisor-vm -- --test ready_before_execution --run-ignored all
```

Use the platform's local `.so` firmware path on Linux/KVM. This check does not
replace full environment restore qualification. The existing guest exit and environment snapshot probes exercise
successful fresh release and explicit restore resume respectively.

HVF startup errors now retain and join every installed vCPU thread, including
partial initialization failures. Owner drop disconnects both control directions,
kicks `hv_vcpu_run`, then waits for thread-local CPU destruction. VMM fields drop
CPU handles before the native VM and guest RAM; `HvfVm` releases its configuration
object on every constructor result and destroys only its successfully created
VM instance. An initial-register failure also destroys its newly created CPU.
Darwin poller clones share an owned kqueue descriptor, released with the last
clone instead of leaking the raw descriptor on each failed boot.

`tests/ready_abort_hvf.rs` uses the public production API in dedicated child
processes with a 30-second watchdog. For both 1 and 2 vCPUs, one process attempts
device setup with an invalid profile, rejects a paused ready callback, rejects
after explicit resume, then retries again. After every error, exact open-FD and
thread-ID sets must match the pre-VM baseline; network peers must see EOF,
caller-owned RAM backing must remain writable and retained control handles must
be stale. Callback errors retain their original kind and message. Run explicitly:

```sh
PVISOR_CASE_VM_FIRMWARE_PATH=/absolute/path/to/libkrunfw.5.dylib \
  mise run test -- pvisor-vm -- --test ready_abort_hvf --run-ignored all
```

This qualifies local HVF startup cleanup and same-process retry, not recovery
from arbitrary runtime failure. Joining cannot bound a stuck host kernel, page
fault or device I/O; the caller still supervises and can terminate the runner.

Linux/KVM 的 ready callback 返回错误时，已安装的 vCPU 线程在退出状态接收端
随 owner 释放后直接结束，不因发送失败 panic，也不等待已不存在的 owner
终止进程。Linux vCPU owner 释放时先断开双向控制通道，再 kick 并 join vCPU；
仅断开通道不能唤醒仍在 `KVM_RUN` 内的线程，否则它持有的设备总线、网络连接和
RAM backing 会继续存活。已报告退出的 vCPU 等待 owner 通道断开，不再永久等待
进程退出。正常退出仍先交付原始状态，再通知 VMM；控制 handle 不延长 VM 生命周期。
运行循环在每次软件 idle 等待和 KVM 进入前读取控制通道；空且断开的通道同样表示
取消，不能只用队列非空或一次性 kick 判断。这样无定时器的 event-only offer、
已 claim 的 lease 和双 CPU standby 不会阻塞 owner 的顺序回收；idle PIO 完成
清除 `immediate_exit` 后也会先重新检查取消。
owner teardown 同步等待 vCPU 退出；无法为卡住的宿主内核、page fault 或设备 I/O
提供完成时限，调用方仍须监管 runner，并在这种情况下终止它。
无硬件回归覆盖接收端断开与正常状态/事件通知；真实 guest 启动和后续 boot
须另行验证，不能由这些通知测试推导。

真实 Linux/KVM 回调拒绝回归使用生产 library，通过公开 API 连续启动两个
256 MiB、单 vCPU VM（不并行），核对原始错误、失效的弱 handle、网络 EOF 和
进程自身 fd/thread 集合恢复，并保留调用方 RAM 文件所有权：

```sh
PVISOR_CASE_VM_FIRMWARE_PATH=/absolute/path/to/libkrunfw.so.5.6.2 \
  mise run test -- pvisor-vm -- --test ready_abort_kvm --run-ignored all
```

该用例要求真实 KVM 权限和已有本地固件，不下载依赖；不代表完整 Linux guest
成功运行。统一资格入口同时执行 ready 屏障与失败清理回归：

```sh
PVISOR_CASE_VM_FIRMWARE_PATH=/absolute/path/to/libkrunfw.so.5.6.2 \
  mise run test-vm-lifecycle
```

Linux x86_64 选择 `ready_before_execution` 与 `ready_abort_kvm`；Apple Silicon
选择 `ready_before_execution` 与 `ready_abort_hvf`，使用本机可信 `.dylib` 固件。
Linux 客体固件必须是已有绝对文件路径。Linux x86_64/KVM 也可设置
`PVISOR_GUEST_KERNEL=rust-native` 和 `PVISOR_BUILD_NATIVE_KERNEL_BUNDLE`，使用构建时
内嵌的 Rust 内核，此时不得设置 `PVISOR_CASE_VM_FIRMWARE_PATH`。
入口只串行执行这些 ignored 硬件用例；无测试、缺固件或 hypervisor 不可用都失败。
Linux CI 的 pvisor shard 对两种固件分别运行并保留日志。Hosted macOS 不提供真实
HVF 覆盖；在具有权限的 Apple Silicon 主机使用 Linux 客体固件运行同一入口。
私有 KVM microtests 另外覆盖无定时器 idle、claimed 后 wake 和双 CPU standby
的有界回收；这不是完整 SMP guest 验收，也不覆盖卡住的宿主内核/设备 I/O、
冷 RAM pager 或其他平台。

运行时负责配置所有权、架构启动布局、设备和 CPU 生命周期、事件循环与 VM 控制。虚拟文件持有自身字节，网络持有自身描述符。恢复机器先保持暂停；冻结或设备排空失败后保持停止推进，调用方必须终止失败的 runner。

源码来自 libkrun 1.19.3 组件及仓库已有适配；来源、许可证和既有同步记录保存在 `provenance/`。底层操作系统 FFI 与固件数据 ABI 仍是私有边界，不属于公开 VM 控制接口。

VM 文件系统经 guest virtio-fs 和 virtqueue 直接调用宿主 runner 内的
`pvisor-overlay-core::service::FilesystemService`。host FUSE 使用同一服务；
VM staged 和 lazy image 均不建立中间宿主文件系统 FUSE 挂载。lazy 镜像的
元数据、按块校验读取和缓存由 `pvisor` 的 `image/cache/backend.rs` 提供，
通过私有元数据投影保留现有本地 FD、路径检查与快照合同。该投影没有挂载，
文件内容通过后端读取；copy-up 和完整快照导出会补齐所需内容。
协议 inode/handle 表和平台权限仍留在入口适配器中。

Guest supervisor 的内嵌构建使用相对当前 crate 的源码和产物依赖；多个 checkout
共享 `CARGO_TARGET_DIR` 时也必须重建并嵌入当前 checkout 的 guest，不能复用
旧目录的启动协议实现。产品构建在 Linux x86_64 musl 和 macOS ARM64 上都将
选定的 guest 内核压缩后内嵌进可执行文件，首次使用时解压到共享的只读字节所有权，
再为 VM 分配私有内核映射；macOS 发布包不再携带 `libkrunfw.5.dylib`。
构建输入可以是宿主可加载的 libkrunfw 库，也可以是含 `kernel.bin` 和
`kernel.json` 的原始内核目录。输入缺失或损坏时，已选择的内嵌构建直接失败。
`mise run build` 和 wheel 构建自动准备该输入；直接 Cargo 构建 macOS crate 且未设置
任何固件输入时仍保留原有的显式动态固件路径，便于独立 crate 测试与自定义调用方。

普通 READDIR 的仅名称快照使用非零的 unknown-inode 占位值（与 libfuse
`FUSE_UNKNOWN_INO` 一致）；零值会被 glibc 当作已删除目录项跳过。真实对象
身份仍由 LOOKUP/READDIRPLUS 建立，目录 cookies、名称/类型快照和 hard-link
身份关系保持不变。

## 核心接口模型

所有定义集中在 `src/api.rs`，实现集中在私有适配器中。文件系统配置使用 `PathBuf`，UTF-8 校验及内部设备格式转换由运行时完成。

| Trait | 实现 struct | 契约 |
| --- | --- | --- |
| `RuntimeSupport` | `VmPlatform` | 能力、日志、本地固件发现及冷 RAM 诊断 |
| `VmConfiguration` | `VmBuilder` | 在启动前接收配置与资源所有权 |
| `VmRuntime` | `VmBuilder` | 消费配置，启动一个独立 runner 的 VM |
| `VmControl` | `VmmHandle` | 查询、暂停、恢复、RAM offload；可用于动态分派与 mock |
| `SnapshotControl` | `VmmHandle` | 在完整冻结窗口执行带类型返回值的动作 |
| `SnapshotCapture` | `FrozenMachine` | 捕获 CPU、RAM 和设备状态；冻结 guard 不可逃逸 |
| `ColdRamControl` | `VmmHandle` | 冷 RAM worker、冻结、驻留查询和缺页处理 |
| `RamDedupControl` | `VmmHandle` | 显式 Linux KSM advice 与逐映射安装结果 |
| `ColdRamStore` | 宿主存储适配器 | 不可变 block 的发布、校验恢复和引用释放 |
| `RamFileMapping` | `RamFileMount` | mmap 兼容 RAM 文件与 FUSE 生命周期 |
| `RamFileStore` | 宿主存储适配器 | 有界暂存 I/O，与代际发布区分 |
| `FrozenMemory` | `FrozenMachine` | 冻结窗口内的内存操作 |
| `SnapshotState` | `MachineSnapshot` | 快照清单查询和文件系统副本绑定 |
| `RestoreState` | `MachineRestore` | 恢复校验和私有 RAM 映射 |
| `RamAccess` | `RamBlock` | RAM 块访问与 unsafe 前置条件 |

`VmConfig` 表达 CPU 与 RAM 配置；`Capabilities` 统一描述架构、虚拟化平台及可用原语。`MachineSnapshot`、`MachineRestore` 与 `RamMappingSnapshot` 表达快照边界；`OverlayConfig` 与 `PermissionSemantics` 表达文件系统输入。所有 trait 仅声明方法，不提供默认实现。

`VmBuilder.inner` 仅保存内部状态，不承担对外接口定义。`VmmHandle` 直接保存私有运行状态，在 `handle.rs` 实现 `VmControl`。Rust 不支持无方法体的固有方法声明，因此接口使用 trait 声明，私有适配器使用 `impl VmConfiguration for VmBuilder` 等实现。调用方显式导入所需契约：

```rust
use pvisor_vm::api::{VmBuilder, VmConfig, VmConfiguration};

fn configure() -> std::io::Result<VmBuilder> {
    VmBuilder::from_config(VmConfig { cpus: 2, memory_mib: 256 })
}
```

## 运行时与存储边界

### Apple Silicon 共同启动内核基底（实验）

`VmConfiguration::shared_kernel_base(DIR)` 将同一固件的初始内核字节发布到
宿主私有、内容寻址、只读文件。普通冷启动将该范围映射为 `MAP_PRIVATE`，
其他 RAM 仍使用原来的匿名或实例私有文件 backing。未修改页可以共享物理页；
guest CPU 和设备写入通过宿主 COW 私有化，不修改共同基底。它不克隆运行中的
guest，也不共享启动后形成的堆、文件缓存或应用页；运行期页合并使用下述独立的物理池模式。

目录必须绝对、已存在、归当前用户所有且不向组/其他用户开放，并由调用方排除
在 guest rootfs、bind mount 及其祖先之外。缓存按内核内容 SHA-256 命名；原子
发布前写入并同步，读取时检查文件类型、只读权限、长度和完整字节。并发发布
复用同一 inode，内容不符立即失败。缓存文件目前无自动 GC，不能人工修改或
截断；映射持有只读文件描述符，因此删除路径、另一个 VM 或 daemon 退出不会
撤销健康 VM 的映射。共享内核磁盘文件及页缓存不计入冷压缩池的 payload 预算。

首版仅支持普通 Apple Silicon/HVF bundled-kernel 冷启动，拒绝额外 firmware、
DAX/GPU 等设备窗口、受保护虚拟化和 snapshot profile；其他平台返回明确
Unsupported。整机 offload 保留对私有 COW RAM 的拒绝。与冷压缩组合时，pager
仅接管普通可写文件 backing，跳过共同内核和其他私有 COW 基底；被切分区域的
不足一块尾部保持驻留，绝不打洞共同基底或丢弃私有修改。

`mise run test -- pvisor-vm` 覆盖外部 API 的校验、失败后状态、平台拒绝、snapshot
互斥和导出边界，以及内部映射、损坏缓存、引用生命周期与 cold-token 排除。
真实双进程 HVF gate 使用生产映射路径，验证 guest 读取后的 Mach 对象/偏移
身份、CPU 写入、设备式 GuestMemory 写入隔离、原基底不变与 unlink 后存活：

```sh
mise run test -- pvisor-vm -- \
  -E 'test(hvf_two_processes_share_baseline_and_isolate_cpu_and_device_writes)' --run-ignored only
```

身份不是 PFN，也不是宿主净物理内存测量；不由此承诺节省比例。真实 Linux
容器与压缩池组合的验收入口见 daemon README。

### Apple Silicon 运行期物理页合并（实验）

`ColdRamOptions { page_granular: true, share_resident: true, .. }` 选择 HVF
物理池模式；受保护虚拟化、EFI、GPU、sound/input 构建明确拒绝。
调用方提供普通可写文件 RAM 和返回只读、固定槽位的
`ColdRamStore`；每个 native 16 KiB 页分别处理，共同内核等私有 COW 基底排除。
扫描只查询驻留对象身份，不读取稀疏容量；与 Linux 物理池共用
`cold_ram_scan.rs` 的区域遍历、自适应配额、批次选择和休息策略。每批最多
64 份页副本（1 MiB），采样和提交各使用最多 8 ms 的软工作预算；完整扫描
轮次之间休息 250 ms，未完成轮次的批次间休息 1 ms。初始冷却 1 秒，发布
拒绝后冷却 250 ms，live-byte 复核失败后冷却 30 秒；这些与 Linux 一致。
采样、合并、首次观察到的 COW 和复核失败均反馈给公共调度器，诊断使用
相同的 `pvisor-shared-scan` 字段。Mach 查询和 HVF 映射替换仍由 macOS 实现；
Linux 的 virtio-fs READ 提示和 balloon 协同回收尚未接入此后端。

所有复制和映射替换都停驻 CPU、排空设备引用。发布不持有该屏障，提交时逐字节
复核 live RAM；变化或拒绝保留原内容。相同页映射为 `MAP_PRIVATE`，读取共享，
CPU/设备写入由宿主 COW 隔离。共享对象一直持有到替换完成；发现 COW 后若不能
重新合并，先复制为匿名私有页，去掉对原文件的 shadow 关系，才释放旧槽。
首次替换后在屏障外回收原 RAM 文件范围。错误映射转换终止 runner。

不依赖 macFUSE、userfaultfd、KSM 或 Linux memfd。物理池不做压缩，也不与同一
VM 的冷压缩 pager 同时运行。Apple Silicon 的宿主页为 16 KiB，当前 guest
内核页为 4 KiB；相同应用数据的物理排列不同，可能不能组成相同的 16 KiB 块。
不能据应用内容相同或 pinned 字节数推导全部应用内存共享或宿主净节省。

原生 `hvf_live_remap_preserves_cpu_device_cow_and_instruction_reads` 测试覆盖
运行后替换、CPU/设备 COW、源内容与释放 shadow 后槽位重用；daemon 的四实例
验收使用四个 512 MiB guest、每个 64 MiB 确定性随机数据、完整读回、25%/100%
私有写入及 survivor 校验。复现与测量口径见 daemon README。

CLI 执行器、containerd shim、暂停/恢复、快照、checkpoint、RAM pager、示例和 guest-init 基准均使用本模块的契约。核心运行时组件只在本 crate 内编译；调用方使用 `pvisor_vm::api` 的 Rust 契约，不使用 C context/裸指针配置入口。内部硬件探针和设备测试归属 `pvisor-vm`，不要求外部访问私有模块。

RAM 文件的 FUSE 挂载、readiness、mmap 缓存 I/O 和卸载顺序由私有 `ram_file` 模块管理。`RamFileStore` 接收宿主的暂存存储实现；`RamFileMount` 只公开所有权与挂载契约。压缩代际提交和持久化发布由宿主存储层负责。

Linux 增量 RAM 捕获在完整冻结期间按 pagemap 区分 COW/换出页。
变化块的干净字节直接从固定的不可变基底文件读取，只有私有页通过 live
映射读取，避免文件 fault-around 把未修改基底带入 live 页表。跨 region 的
同一变化块仍完整补齐，清零页也必须列入增量。临时页标记每宿主页一字节，
64 GiB RAM、4 KiB 页时最多 16 MiB；块缓冲至多 1 MiB。无法证明基底和
页面归属时，保留完整捕获回退。测试在支持 THP 的内核上禁用大页，未编译
THP 的内核直接保持基页；驻留页、完整字节与稀疏输出断言相同。

冷 RAM pager 的状态机、采样/发布窗口、回收线程及 CPU/设备缺页恢复也在本 crate 内。`ColdRamStore` 是宿主存储适配契约：pVisor 负责实例本地 store 或受支持平台的 pool 授权、传输和诊断目录，VM 指针与映射状态不越过边界。`ColdRamOptions`、`ColdRamControl` 在所有平台都存在；不支持的后端返回明确错误，重复启动同一 VM 的 pager 会被拒绝。

Linux x86_64 支持实验性的 runtime-owned userfaultfd pager，由默认关闭的 `VmSettings.cold_ram_compression` / `--vm-cold-ram-compression` 自动启动，使用 pVisor 的 `LocalColdRamStore`，不是 FUSE `vm.ram_compression`。`ColdRamControl::start_cold_pager` 使用相同 API；Linux 的缺页与静止窗口由 runtime 内部持有，外部 `install_ram_fault_handler`、`with_ram_quiesced`、`experimental_ram_residency` 及 `FrozenMemory::experimental_ram_blocks` 返回不支持。编译能力不代表权限：必须具备 syscall 或 `/dev/userfaultfd` 的内核缺页授权，缺少授权时启动失败，不回退或修改全局 sysctl。

pager 仅接受 4 KiB 宿主页上的普通私有匿名可写 RAM；严格匹配身份与拓扑后排除 builder 授权的不可变 raw 固件，拒绝未知 raw、文件/COW、shared 和 hugetlb RAM，排除设备窗口。`tee`、`aws-nitro` 构建及已有 device prepare/dedup advice 被拒绝。实例本地及 daemon sealed 压缩使用 64 KiB 块，Linux daemon 物理池使用独立的 4 KiB 页；压缩模式每批最多暂存 4 MiB；两次 CPU 停驻/设备 lease 排空窗口分别捕获与复核，编码发布期间 guest 继续运行。持有校验对象后才 discard；refault 校验长度、checksum 与完整 `UFFD_COPY` 后唤醒访问。UFFD 压缩的 balloon 空闲页报告仍确认但不 discard；物理共享模式的协同回收见下文。此策略是驱逐/refault 探测，不是真正的读访问热度检测器，也不是普通 pause。

Linux pager 在进入采样窗口前，仅持有 pager 锁检查 cold 状态与 cooldown；没有候选时不进入 CPU/设备 barrier，但仍检查 VM 退出，并在锁与屏障外调用 store stats 处理延后的引用释放。首次 barrier 仍必须停驻 CPU 并排空设备 lease，才能安全复制 live RAM；存储编码/发布不持有 barrier，全部发布被拒绝或批次为空时跳过提交窗口，拒绝后的 cooldown 只更新元数据。成功发布仍在第二次 barrier 内复核 live bytes 后才 discard。缺页查找按宿主地址排序的块做二分查找（不是 guest 地址顺序），并检查块长度，拒绝映射间隙及不足一个块的尾部之外的地址。这里描述实现与正确性契约，不声明实测性能收益。

缺页恢复持有 pager 锁后才进入 store；发布必须先释放 store 锁，再更新
pager 的 cooldown，包括不可压缩或容量不足的拒绝路径。禁止持有 store
锁等待 pager，否则发布拒绝和缺页恢复会互相等待。

快照捕获/恢复、整 VM offload、文件/FUSE backing、`ram_dedup` 与此模式互斥；Linux 外部 `memory_pool` 使用相同 pager，由 daemon 持有有界跨实例 store。完整权限、存储预算与剩余提案见[实例内压缩](../../docs/src/zh/design/memory-optimization/compression-local.md)。

Linux daemon 物理共享模式使用同一采样/复核屏障，但不注册 userfaultfd：
宿主 store 提供只读、大小封印的文件与被引用固定的 4 KiB 槽位；发布后复核
live bytes，再以 MAP_PRIVATE 替换原位置映射。读取保持共享，写入由内核 COW
隔离；pagemap 的 present/file 位用于跳过仍共享的页并发现已写入的私有页，
不读取 PFN。共享模式每批最多暂存 1 MiB；驻留状态只查询选中的最多 2 MiB
连续区域，逐页采样/复核仍在屏障内。跨实例重复候选进入物理池，独有候选只保留
有界摘要；写入成为私有页后，发布前释放旧池引用，即使新页被拒绝。
已共享页的 present/file 状态按同一最多 2 MiB 区域批量读取 pagemap，
每次最多暂存 512 项，不为每个已共享页单独 pread；仅解析状态位。
候选调度直接使用同一次查询的 present 位，不再另外对整个区域执行
mincore；没有 present PTE 的稀疏 RAM 或已缓存文件页都保持惰性，
不为发现候选而触发缺页。屏障内复制前的驻留及 file 状态复核保持不变。
发布期间也只有 present 且为匿名页的 PTE 才能证明 COW 并释放旧池引用；
缺失的文件 PTE 仍可能从原槽位缺页读回，因此保持 authority 到映射替换完成。
该批量结果只用于候选调度，进入采样屏障后仍逐页核对实际状态和内容。
替换后才释放仍被映射的旧引用；worker 退出仍保留映射，连接断开由池通过
pidfd 确认进程退出后释放引用，不能把断连当作可安全复用槽位的证明。
该模式不压缩独有页，也不要求 userfaultfd；前述 UFFD 驱逐/恢复契约适用于
实例本地及 daemon sealed 冷压缩。快照、offload 与 KSM advice 仍互斥。

Linux 物理池默认接收 virtio-fs 成功 READ 的调度提示：数据 Writer 与回复头分离，
只在成功后登记实际写入字节前缀中的完整页；相邻 descriptor 片段可合并，
EOF、错误、取消或越界完成数不登记。提示只包含宿主地址范围，不持有数据或
共享权限；原 device lease 保持到完成/取消，pager 自身固定并验证 RAM 映射。
每 VM 队列最多 4096 个范围（64 KiB 范围存储），满时丢弃最旧提示，
不会影响普通读写和后台扫描。关闭、KSM 和压缩模式没有此队列或捕获分配。

候选最多一半来自文件提示；与后台候选交替，后台先获得采样机会，
启动/改写冷却中的提示延后，稀疏页和映射外范围跳过。原完整内容哈希、
两次 CPU/设备屏障、live-byte 复核及槽位引用合同继续决定是否共享。
因此可变 rootfs 的普通库读取也能驱动候选发现，不需要把文件声明为不可变，
也不绕过 Core 的读取授权或把文件身份当作内容相等的证明。
宿主私有实验变量 `PVISOR_MEMORY_FILE_HINTS=0` 关闭提示以便同制品 A/B；
未设置或 `1` 开启，其他值在预留 pager 之前拒绝。该变量只在物理池模式读取。
诊断 `file_hint_candidates_total` 统计被选为优先候选的次数，包含重访，
不代表实际成功合并、文件命中数或内存节省。

物理页扫描借鉴 [UKSM 的区域分层设计](https://www.usenix.org/system/files/conference/fast18/fast18-xia.pdf)，
Linux 与 Apple Silicon 共用私有 `cold_ram_scan.rs`，每个 RAM mapping 分成
最多 2 MiB 的区域，区域不会跨越映射边界。四级配额按字节为每轮
64 KiB / 256 KiB / 1 MiB / 2 MiB：Linux 4 KiB 页对应 16/64/256/512 页，
macOS 16 KiB 页对应 4/16/64/128 页，初始最低级。至少采样 32 KiB
（Linux 8 页、macOS 2 页）、成功合并比例达到 10% 且变化数低于合并数一半时升一级。
观察到 COW、发布复核失败或共享页提前释放，会增加变化计数；变化数达到
合并数一半时回最低级，其余低收益轮次降一级。已全部共享的区域也会降频。
每个区域保留最低平均探测配额，带随机起点和互质步长的遍历在重复前覆盖
区域所有页；这不保留逐页随机排列数组。按区域轮转，每次最多取 256 KiB
（Linux 64 页、macOS 16 页），单批最多考察 16 MiB 的页索引
（4096/1024 个），选择阶段保留 8 ms 软时间预算；即使 hint 阶段因调度暂停耗尽预算，
也至少访问一个有界后台区域，避免整轮跳过后台扫描。完整轮次之间
至少休息 250 ms。低优先级区域的实际发现延迟仍取决于 RAM 大小、冷却期
和 VM/IPC 调度；这些参数是当前策略常量，不是实测 CPU 百分比保证。
512 MiB RAM 额外区域元数据不超过 32 KiB，不改变既有逐页状态大小。

完整 2 MiB 区域走完首次遍历后，最低级将每轮 64 KiB 合为每四轮 256 KiB
（Linux 64 页、macOS 16 页）；其余三轮不查询该区域的页面状态。两端仍在
任意连续 32 轮覆盖该区域所有页，
首次探索、高收益区域和不足 2 MiB 的尾部保留原节奏。这样减少整区域
元数据查询而不延长完整遍历的轮次上界；不是按无限指数退避跳过低收益区域。
来自文件提示的成功反馈可直接提升区域并取消等待。上述轮次仍受实际
工作耗时和 250 ms 休息影响，不等于固定墙钟 SLA。

Linux 快照分支的物理页扫描器按 VM 记录连续有采样但未提交合并的批数。
达到 2、4、8、16 批后，相邻扫描批次的开始时间至少间隔 32、128、1024、8192 ms。
空批保留零合并计数，连续两批未采到页时，最小间隔取当前档位与 8 秒的较大值。
重新采到页即解除空批限制，成功提交合并即清零零合并计数。检查退出和处理 guest 空闲页报告先于
扫描间隔判断。长时间低收益后出现的新重复页可能等到后续探测才被发现。

这份 Rust 策略独立实现区域调度，没有移植 UKSM 内核补丁或 APH 部分页哈希。
完整内容哈希、字节比较、两阶段发布及 COW 所有权契约继续决定能否合并。
`PVISOR_EXPERIMENTAL_MEMORY_METRICS=1` 增加 `pvisor-shared-scan` 诊断，记录
区域级别、探测、成功合并、COW 和变化计数；计数不等于净物理节省。
确定性测试覆盖两种页大小的完整遍历、公平性、升降级、负载变化、字节预算
一致性、查询错误传播与元数据上限；已有真实
映射测试也断言 COW/复核失败的反馈。双 VM correctness driver 的 `--physical`
模式见 [daemon README](../pvisor-daemon/README.md#validation)。

daemon sealed store 的编码、IPC 和描述符校验在 pVisor 中；本 crate 仅持有
`ColdRamStore` 引用。对象交付后 restore/release 不执行 IPC，池丢失停止新发布但
保留本地恢复能力。无候选时的 store stats 也会处理延后释放。store 互斥锁仍可能
让恢复排在在途发布之后；这不构成恢复优先调度或尾延迟验收。

共享模式将 balloon free-page reporting 交给 pager：每个设备最多保留一条
未确认的 descriptor chain，仅暂存 guest 地址/长度与完成状态，不保留 device
lease。guest 在 used-ring 确认前不能复用报告页。worker 在 CPU 停驻和设备排空
窗口校验完整 RAM 范围（含对齐、溢出、区域间隙及固件/设备排除），替换为稀疏
私有匿名零页；旧池引用在窗口外释放，然后通知队列 owner 发布 used ring。
不能直接对私有文件页使用 MADV_DONTNEED，否则 backing 字节可能再次出现。
报告页重新分配/写入后继续参与普通共享扫描。暂存报告使 snapshot capture
明确拒绝，不把未完成队列状态当成可恢复设备状态。

逐页状态只保存池对象指针和单调毫秒 cooldown，地址/长度从有序 RAM 区间
推导；512 MiB / 4 KiB 的基础状态数组为 2 MiB（不含少量区间记录）。恢复
checksum 表仅在 UFFD 压缩模式分配，共享模式提交时仍完整比较 live bytes 和
被引用固定的 backing 页。传输对象的 session 身份按连接共享，offset 使用紧凑
可选值；每条共享页 authority 为 64 字节，不含分配器和池侧索引开销。这些是
结构大小与所有权合同，不能直接当作整组物理内存节省的实测结论。

`RamDedupControl::advise_ram_dedup()` 仅显式登记适合的普通私有 RAM（匿名映射及私有文件 COW 候选），跳过 shared、hugetlb 和设备窗口，不替换映射、不更改全局 sysfs，也不自动启用。`RamDedupReport` 逐映射区分 accepted、skipped、unsupported 和 error；`accepted_bytes` 只表示本次建议被接受的区域长度，不是已合并字节或实际节省。macOS 对候选报告 unsupported。调用与 VM transition 串行化，任一登记成功后，本 VM 生命周期内拒绝启动冷 pager 或安装 device prepare；反向也跳过已启动 pager/prepare 的 VM。建议不可用不暂停或破坏健康 VM；共享信任域和侧信道授权由调用方负责。现有私有 COW RAM 的 reclaim 拒绝逻辑保持不变。

`GuestCommand` 配合禁用 implicit init 的自定义 init；普通 Rust supervisor 继续使用 `/.pvisor-guest.json`。参数和环境不会继承宿主值，拒绝不支持的引号、控制字符、保留环境键及超长命令。`NetworkOptions` 显式控制自定义 init 的 DHCP，请求不会开启 TSI。`network` 默认关闭 DHCP。

Rust supervisor 的可选私有 tmpfs 契约见 [pvisor-guest](../pvisor-guest/README.md)。容量属于已有 guest RAM 预算，工作区 stage 与临时 RAM 数据面分别管理；执行器默认策略不改变本 crate 的跨平台 API 定义。

静态 x86_64 musl 的内核提取、无损打包、加载全部在本 crate 内完成；既有 `PVISOR_KRUNFW_PATH` / `PVISOR_KRUNFW_KERNEL_BUNDLE` **构建输入**保持兼容。`VmPlatform::embedded_kernel` 提供不可变共享字节和启动地址用于身份绑定。已配置内核或带内核布局的快照不重新加载固件；默认启动顺序在所有平台一致：构建内置内核优先，其次 `VmConfiguration::set_firmware_path(&mut self, PathBuf) -> io::Result<()>` 显式选择的文件，最后可执行文件旁的打包固件，缺失返回明确 `NotFound`。

`RuntimeSupport::resolve_firmware_path(directory: Option<&Path>) -> io::Result<PathBuf>` 仅解析本地平台固件名：`Some` 严格使用指定目录，不回退；`None` 使用当前可执行文件旁的目录。结果必须为 regular file，并 canonicalize 为绝对路径。setter 拒绝相对路径，在替换旧选择前校验并 canonicalize 文件；调用方负责信任文件并保持其可用直到启动，解析不固定文件内容。动态加载向 `KernelOwner` 传递所选绝对文件路径，不使用 basename、`LD_LIBRARY_PATH` 或 `DYLD_LIBRARY_PATH` 选择固件。静态 musl 不支持动态库加载。

运行时不下载、编译、校验发行版、维护固件缓存或提供版本/准备 API；固件构建、获取和打包属于仓库构建工具与 Python packaging。调用方使用本地 resolver，并通过 setter 把精确文件交给 runner，负责宿主隔离和证据存储。

为保持 Run/证据协议兼容，部分记录标识、trace stage、环境变量和 runner 参数使用 `krun` 命名；VM 控制通过 Rust API 实现。基准证据只描述其实际测量的实现，不能作为其他实现的验证结果。

硬件专名（如 `EAX/EBX/ECX/EDX`、`RTC`）、诊断含义明确的错误名称和持久化协议不因 lint 告警而改变；必要的局部豁免须说明理由。生成的 ABI 定义、跨平台 libc 字段宽度和 FUSE 协议签名须保持兼容。

## EXP-001 M0：observe-only vCPU 观测

`api::VcpuObservationControl` 由 `VmmHandle` 实现，默认关闭，所有平台公开
同一接口。实验调用方可在 ready callback 中启用，然后由自己的采样线程
读取；collector 不创建线程、不积累事件队列、不调用 pause/offload/resume。

```rust
use pvisor_vm::api::{VcpuObservationControl, VmmHandle};

fn sample(handle: &VmmHandle) -> Result<(), String> {
    handle.set_vcpu_observation(true)?; // 重复启用不会清空本 session
    let snapshot = handle.vcpu_observation()?;
    println!("{snapshot:?}");
    Ok(())
}
```

快照是 collector 锁下的一致视图，保存每个配置 CPU 的当前状态、局部和全局
sequence、hypervisor 来源、转换/等待进入退出计数与累计等待时间。`sampled_at` / `since` /
`all_waiting_since` 为本 VM 的单调时间偏移，不是 guest 时钟。`sampled_at`
与 CPU 记录在同一 collector 锁内采集/复制，不在解锁后给旧视图补时间戳。
全 CPU 实际等待才能打开 `idle_epoch`；任一退出等待、控制停驻、Unknown
或退出都会关闭窗口。`online` 指注册后端 CPU 未停止，不代表 guest Linux
CPU online；尚未 PSCI boot 的 HVF secondary 保守阻止全等待聚合。
VM 退出/CPU drop 登记 Stopped 并推进 topology generation，不复活停止的 CPU。
当前拓扑固定、不支持热插拔。关闭再启用会新建 session 并清空 session 计数，
旧 epoch 不复用；中途启用不会 kick CPU，既有 wait/park 保持 Unknown，直到
下一个可观察接点。关闭观测时，以同一时间截断逐 CPU wait 和全等待窗口，
将活动 wait 标为 Unknown；`wait_exits` 包含此类观测区间截断，不等同于后端
wake 次数。禁用期间 Stopped 仍登记生命周期/topology，但不累计不可观测的
等待时长。调用方绑定自己的 Execution、源码及 binary/firmware 身份。

HVF 只在 `should_wait` 通过且真正进入 WFE/timeout channel select 前采集
WaitingForEvent，离开 select 即关闭；已过期或有 pending interrupt 的路径
不生成等待窗口。KVM 执行入口记录 Executing 接点，整个 `KVM_RUN` 内是
Unknown，返回后是 HandlingExit。不以调用未返回、低 CPU、抢占或 HLT
判断 idle；HLT/shutdown 保持原 Stopped/退出语义。控制停驻（包括快照及 RAM
维护）是 ManualPaused，绝不是 guest idle。HostDescheduled 预留但未推断。

内存为 O(配置 CPU 数)，只存一份当前记录；每次采样返回同样有界的副本，
调用方自行限制保存样本的容量。关闭时普通接点只有原子读取，不获取锁或
读取时钟（退出清理仍登记拓扑）；启用时每个接点序列化更新 collector。
这只是实现层面的开销边界，尚无真实任务开销测量。
`rejection` 区分 Disabled / TopologyIncomplete / Unknown / NotAllWaiting；
即使 all_waiting 也恒为 WakeDeadlineUnavailable：M0 **没有完整 deadline、
clock conversion 或 wake latch，不能自动卸载，也不证明 Linux runqueue 空闲**。
真实 HVF 任务、SMP guest 和性能验收仍需对应宿主实验，不以单测替代。

**验证状态：**现有真实 KVM 实验仅覆盖其冻结的 binary/source，不覆盖
当前 collector 的锁内时间戳采集、关闭时等待区间截断及禁用期间退出记账。
当前源码尚无对应的真实 KVM 实测通过记录；macOS/HVF 尚未实际编译或运行
验证。后续实测须使用独立制品和收据，不覆盖已有 binary、receipt 或实验数据。

## Overlay protocol correctness

The injected-file adapter looks up names by parent with borrowed names and
shared access. Ordinary LOOKUP misses and RELEASE do not take the virtual
namespace write lock. A one-shot LOOKUP rechecks and removes its name under
exclusive access, and the flat snapshot representation is unchanged.

On Linux private/virtual-metadata overlays, MKNOD for ordinary files and Unix
socket nodes uses the same host-owner backing policy as CREATE/MKDIR. It records
the guest creator, parent setgid inheritance, type and masked mode in the existing
private identity xattr; guest lookup/access/chmod continue to see that identity,
including after reopening the overlay. Native socket nodes stay real socket
nodes, not regular-file stand-ins. Essential metadata failures fail creation
and attempt to remove the unpublished node. FIFO and character/block-device
creation retain their existing native credential/capability checks; no host
setuid privilege or additional guest capability is granted by this rule.

Guest READ/READDIR/READDIRPLUS reply descriptors shorter than the 16-byte FUSE
header return a transport error without invoking the filesystem or panicking.
SETATTR validates a selected mode against the supported 16-bit range before
dispatch and replies with Linux EINVAL on overflow; unselected mode bytes are
ignored. These malformed requests do not terminate the VMM's filesystem workers.

Guest OPEN flags are Linux wire values. The adapter translates access mode,
APPEND and TRUNC before passing them to the native-flag Core service; native
passthrough adapters still receive the original wire flags. In particular, Linux
APPEND must never activate macOS TRUNC copy-up. Unsupported SYNCFS replies use
Linux ENOSYS (38) on every host, so the guest can apply its ordinary fallback.
This fallback does not establish host-media durability.

Regular-file hardlink aliases share a guest nodeid and follow the current upper
object after copy-up. Writable opens materialize known aliases, and removing or
replacing an upper name preserves surviving known aliases before publication.
The same-inode rename regression covers lower aliases, aliases copied up through
protocol OPEN, and upper aliases. NOREPLACE returns Linux EEXIST; ordinary rename
then destination unlink must preserve cached source GETATTR/OPEN/READ, without
an intervening source LOOKUP that could repair lost adapter state. A no-op must
not retain a detached replacement. This is an in-process protocol-adapter check,
paired with the host FUSE wire and real FSKit mount traces; it does not qualify
all partial materialization histories or a real guest kernel on every backend.
Already-open read-only lower descriptions keep their original lower binding.
Snapshots save additional names in optional `node_aliases`, validate their shared
identity, and rebuild native identity indexes, including not-yet-looked-up lower
aliases from existing copy-up origins. Older records without the field remain
readable.

The merged Overlay owns one guest mount identity. It neither negotiates native
`SUBMOUNTS` for its backing layers nor forwards `ATTR_SUBMOUNT` in projected
entries, including entries from restored layers. A host mount boundary can
disappear when its ancestor copies up; exposing that boundary would change
guest `st_dev` between pathname `stat` and open-FD `fstat` for the same nodeid,
causing ordinary tools such as GNU `cp` to report a replaced input. Ordinary
passthrough shares retain their existing native submount behavior.

Nested guest overlayfs (for example dockerd's overlay2 graph driver on the
shared rootfs) is supported at the FUSE contract level. Guest char(0,0) nodes
use host-safe regular files carrying private `user.pvisor.virtual_node` metadata;
lookup/getattr/readdir project char type and zero device number. They do not
require host CAP_MKNOD. Other device numbers keep native capability checks.

Mandatory metadata is completed in a reserved, guest-invisible temporary file
before MKNOD or RENAME_WHITEOUT publishes it. Preparation uses native RAII file
ownership and acquires no passthrough handle or lookup reference; its errors
cannot leak those resources. Core retains a replaced rename target until the
whiteout is installed and restores both names on installation failure. A second
I/O error during rollback is explicit and retains recovery backups; no crash-
atomic multi-name transaction is claimed. Invalid virtual-node records and
unexpected xattr-read errors fail replies rather than presenting ordinary files.
Native lower permission-denied xattr probes retain native stat metadata: ordinary
mode `0000`/`0200` files remain lookup/getattr/readdirplus-visible without granting
read access. Imported lower virtual-node records must be host-readable for type
projection. Managed upper metadata permission errors still fail closed.
Tests inject EIO/ENOSPC/unsupported metadata errors, verify original names/types/
contents and retry, and retain same-inode rename no-op behavior.

Core's own `.wh.` markers stay reserved and hidden. Guest
`trusted.overlay.*`/`user.overlay.*`/`user.fuseoverlayfs.*` control xattrs map to
the private `user.pvisor.overlay.*` stored namespace and back. Direct guest
access to stored controls is rejected; these attributes cannot forge Core's
merged-view whiteouts or opaque state.

## Physical lower stability contract

`api::OverlayConfig::lower_mutability` uses the shared
`pvisor_overlay_core::LayerMutability`, ordered like `lower_dirs`. New public API
attachments expand empty declarations to all Immutable; transparent/live sources
must explicitly declare Mutable. Older serialized private adapter configurations
with empty declarations retain mutable behavior on restore. A nonempty
length mismatch is `InvalidInput` before builder configuration replacement and
is also checked during private adapter construction/restore. API shape remains
unconditional and no API method bodies are added. The private adapter passes the
promises into `OverlayLayout::with_lower_mutability`; caches are newly constructed,
not serialized into machine snapshots. Rebinding copies downgrades declarations
to mutable; only explicitly retained, unchanged lower owners keep old promises.

Immutable is a caller-owned lifetime guarantee of physical contents, metadata,
namespace, parent and mount identity, including hardlink aliases, not proof from
a read-only mount or `frozen_baseline`. Do not declare a merged upper immutable.
The Core cache is bounded and never bypasses merged precedence, upper markers,
policy, hardlink checks or baseline read observations. Guest TTLs are unchanged;
root-device data-page retention is described below. Set
`PVISOR_DISABLE_IMMUTABLE_LOWER_CACHE=1` in the host runner
before device construction for the same-contract uncached A/B control; unset
for caching. `PVISOR_FS_PROFILE=1` reports Core hit/miss/eviction counters; the
shared Core README specifies bounds and exact measurement names. No real guest
performance claim is made by these contract tests.

## Rootfs data-cache default

The root Overlay device (`/dev/root`) defaults to the selected `root-data`
profile: retain guest data pages across read-only regular-file OPENs only when
the selected physical lower has an explicit `LayerMutability::Immutable`
declaration. The default does not promote host `/`, arbitrary prepared rootfs,
OCI extraction, lazy physical projections or frozen baselines to immutable.
`rootfs_immutable`'s apply restriction alone is not this lifetime guarantee.

Host OPEN still resolves merged precedence, checks policy/aliases and permissions,
records the baseline observation and acquires its normal native descriptor.
Without writeback, writable or privilege-changing OPENs, copy-up and reads from
upper/mutable layers retain the original cache-invalidating OPEN behavior.
This root-only setting does not change workspace OPEN flags. The independent
[data-object protocol](#independent-immutable-lower-data-objects) can retain
qualified bytes in a separate guest cache on either kind of mount.
The root-data setting itself leaves metadata TTLs and FUSE no-open negotiation
unchanged; directory images and deferred opens follow the separate contract below.
New VM writeback and
DAX remain default-off; existing explicit choices and saved writeback sessions
keep their documented behavior.

Before constructing the serving host runner, set
`PVISOR_VM_CACHE_EXPERIMENT=off` for the uncached control or `root-data` for this
profile; unset also selects `root-data`. The old frozen experiment's metadata,
combined and no-open values are rejected rather than silently enabled. This
variable controls admission to the optimization, not physical immutability.
No per-request environment lookup is added.

## Read-only local FLUSH experiment

`PVISOR_VM_FS_READONLY_FLUSH_ELISION=1` opts into a Linux host/guest experiment;
unset or `0` keeps the existing path. Other values fail before filesystem owner
construction. Host and patched guest negotiate `FsOptions::PVISOR_LOCAL_FLUSH`
(INIT bit 43); qualified OPENs return `OpenOptions::PVISOR_LOCAL_FLUSH` (bit 29).
Old guests do not negotiate it and keep ordinary FLUSH, including snapshots.
It requires guest cache, LinuxComplete permissions, no DAX window, no
host-owned or negotiated guest writeback, and no remote POSIX/flock locks.
Each OPEN qualifies its selected backing: an explicitly Immutable physical lower,
or the exclusively owned upper of a stage configured with an apply target and
a preimage journal. Mutable lowers and other uppers retain ordinary FLUSH.

Normal Core resolution, authorization, baseline observations and native OPEN
still run. Only a read-only, non-privilege-changing regular-file open can
qualify. The actual pinned native descriptor must be O_RDONLY and regular; its
fstatfs must report EXT (EXT2/3/4 share `0xef53`), XFS, Btrfs or tmpfs. Unknown
and remote native filesystems retain FLUSH. This tests the actual native
filesystem, not the origin of its content: an attached remote-content backend's
local projection can qualify when its native descriptor meets these conditions;
that backend currently has no FLUSH method and the original callback only
dup/closes the native projection descriptor. The quick experiment uses actual
local sealed inputs.

The new flag does **not** use standard FOPEN_NOFLUSH, whose early return skips
guest checks. The guest still runs write_inode_now, fuse_sync_writes and
filemap_check_errors, then skips only the backend FLUSH RPC. Ordinary RELEASE,
descriptor leases, local guest lock lifetime, writable handles, data caching and
metadata validity are unchanged. Eliminating the backend dup/close naturally
eliminates its internal resource errors such as dup's EMFILE; this is not a claim
that backend close errors are identical with and without the capability. It preserves the guest's
data/locking error boundary and does not fix lower/upper shared-page-cache issues.

Sessions actually negotiating the new capability reject capture with Unsupported;
restore rejects records containing bit 43. No new snapshot fields are introduced,
and requesting the feature with an old, non-negotiating guest preserves snapshots.
DESTROY clears active session state so a subsequent INIT may fall back normally.
Profiles emit `readonly_flush_elision_requested` units 0/1 and
`readonly_flush_elision_enabled` units 0/1 (whether this owner has ever negotiated
the contract, counted once across DESTROY/INIT). Fresh single-session diagnostics
therefore report actual negotiation. `readonly_flush_elision_open_flags` counts
qualified OPEN replies; it is not a count of skipped guest RPCs.

Focused private tests cover parsing, negotiation/fallback, native descriptor and
filesystem qualification, normal OPEN/RELEASE, policy denial, snapshots and
DESTROY/INIT. The independent guest `review-flush` probe has eleven cases:
root/stable/Mutable/upper bound and unbound descriptors, each with dup and explicit
close checks (eight); lower close with an upper writer, local flock duplication
and lifetime, and mmap readability after close (three). Both probe mounts are
unmounted at the end. Existing `review-pages` cases remain separate evidence;
FLUSH elision makes no claim to repair their data-mapping behavior.

The `stage-upper-flush` guest metadata probe uses a live lower and a journaled
stage. Run it with Linux firmware and `PVISOR_FS_PROFILE=1`, switching
`PVISOR_VM_FS_READONLY_FLUSH_ELISION=0/1` between fresh VMs. It reads and closes
the lower, copies it up through a writable open, syncs the write, and reads and
closes the upper. Compare final protocol counters: only the upper read-only
close should lose its `FLUSH`; `FSYNC` and `RELEASE` must remain.

The `stage-private-scratch` probe uses the supervisor's bounded guest tmpfs
for intermediate writes and overwrites. It copies the final bytes to a stage
temporary file, syncs it, renames it into place, and syncs the parent directory.
The host checks the published bytes and that the intermediate file never
entered upper. The guest also checks that an existing reader observes
truncation through an upper hardlink. Upper ownership alone does not make
these writable objects eligible for immutable read caching.
Use the VM session's provisioned `TMPDIR` for rebuildable intermediates when
available. Keep artifacts intended for `review/apply` in the staged workspace;
the tmpfs mount itself is volatile and does not participate in apply.

The preference adds no serialized cache object or handle field. Restore keeps
the existing backing identity/content checks and guest RAM pages. Future OPENs
use the newly constructed device's preference and saved lower declarations;
legacy mutable declarations and copies downgraded during rebinding cannot
qualify. Unit tests cover cache flags, unchanged TTLs, denied OPENs, writable
copy-up/old-FD ownership, live mutable reads, mixed lower order and snapshot
round trips. Frozen engineering A/B results apply to their owned inputs; the
new stricter default has no independent end-to-end performance measurement.

## Standard negative-entry experiment

`PVISOR_VM_FS_NEGATIVE_ENTRY_CACHE=1` enables a separate default-off host
experiment; unset/`0` preserves ordinary lookup, and other values fail before
filesystem construction. Setting `1` explicitly promises that upper namespace,
roots, physical ancestors, mounts and relevant directory permissions remain
owned for this filesystem owner's entire lifetime. All changes must use this
VM's filesystem connection and its normal mutation/VFS paths; external writers
and new overlapping metadata-backend attachments are unsupported.

Eligibility additionally requires LinuxComplete permissions, guest cache,
WB=0, DAX=0, every lower explicitly Immutable and default authorization rules.
Session/view audit bindings do not change default rules. Actual
upper/lower directory FDs must be on EXT/XFS/Btrfs/tmpfs; failed/unknown native
filesystem evidence retains the old path. Any active ancestor/descendant backend
attachment disables eligibility, using a read-only registry query rather than
querying attributes of a possibly missing name. The registry is checked again
before a promise; a late attachment prevents further promises but cannot cancel
already valid guest dentries and violates the ownership contract.

Each selected ordinary miss uses Core's checked optional backing lookup. Only
successful merged absence after required observation publication returns a
standard successful FUSE Entry with nodeid=0, entry TTL=1 second and attribute
TTL=0. It allocates no inode or lookup/forget reference. Errors, including
ENOENT from exclusions, backend or journal failures, are not converted to
cached absence. Positive replies keep their old timeouts, metadata checks and
inode ownership. Core-validated exclusion prefixes and worker-provided synthetic
names protect their entire subtrees **and their ancestors**: those paths always
retain ordinary lookup, including missing ancestors and names consumed by
one-shot injection. Unrelated paths in the same owner can qualify. In particular,
ordinary VM rootfs host-authority exclusions remain hidden by Core's original
ENOENT; they do not disable caching for unrelated rootfs misses. Prefix comparison
uses path components, so an excluded `tmp/private` does not protect `tmp/private2`.
Existing COMPLETE directory-image negatives remain separate guest-side behavior.

This negative-entry experiment adds no new kernel protocol or capability bit. Profiles emit explicit
`negative_entry_cache_requested`/`negative_entry_cache_enabled` units 0/1 for
each Overlay owner. Enabled describes configured ownership/qualification;
`negative_entry_cache_replies` counts returned cacheable negative Entries,
including zero, and `negative_entry_cache_fallbacks` counts enabled-owner
lookups declined for protected names or new/unknown backend evidence. These
are response decisions, not measured guest hits or successful transport writes.

Once a valid negative Entry has been returned, capture and restore on that
owner return Unsupported. The monotonic fence is checked under the exclusive
operation lock and survives DESTROY/INIT. Configuration, protected names and
the fence are not snapshot fields; a new restored owner starts without them
and is configured again by the worker. A snapshot from this experiment cannot
contain its negative replies because capture after the first reply is rejected.
Before any such reply, the prior capture/restore path remains available.
An enabled negative-cache owner also rejects a saved WB=1 native session under
that lock before restoring any layer or namespace state, including when an unset
writeback environment otherwise permits WB=1 snapshot restoration. Disabling
this preference retains that existing compatibility; WB=0 restores remain valid.
Private tests cover qualification, unchanged positive TTLs and errors, real
exclusions and their existing/missing ancestors, protected subtrees and unrelated
sibling misses, no negative inode allocation, create/link/rename/unlink behavior,
backend overlap/late fallback, journal overlap and snapshot lifetime; positive
eligibility fixtures use Linux `/dev/shm` tmpfs. Real guest cache invalidation
and independent performance runs remain required before any benefit/default claim.

## Independent immutable-lower data objects

Linux-hosted Rust native guests automatically request immutable data objects on
overlay devices, including mixed stacks; no prepared-root or workspace selector
is required. `PVISOR_VM_FS_LOWER_DATA_CACHE=0` disables automatic selection.
Linux firmware still requires explicit opt-in (`1`). Other values fail before
filesystem owner construction. LinuxComplete permissions, guest cache, WB=0, no DAX window and
no negotiated POSIX/flock remote locking are required. Qualification is per
opened lower; upper, Mutable, direct-I/O, privilege-changing, nonregular and
multiply-linked native files fall back. Attached remote-content projections
never qualify by their placeholder inode: an exact-root lease on a stable content
provider can instead identify the selected logical object. Synthetic guest configuration/init files do not disable
unrelated ordinary lower files.

Host and guest negotiate `PVISOR_DATA_OBJECT` (INIT bit 44). Only `FUSE_OPEN`
then returns a fixed 24-byte payload: the standard 16-byte `OpenOut` prefix
(`fh:u64`, `open_flags:u32`, `backing_id:u32`) followed by little-endian fixed
physical size `u64`. Qualified OPENs set bit 28 and a nonzero object ID; fallback
OPENs return ID/size zero and clear bit 28. Unnegotiated OPEN, CREATE and OPENDIR
retain their standard reply lengths; CREATE/OPENDIR always clear the new flag.
This does not negotiate standard FUSE passthrough or export host descriptors.

Every OPEN still performs ordinary Core resolution, authorization, baseline
observations and native OPEN. The optional receipt uses the captured handle,
not a new namespace lookup: its pinned native FD must be O_RDONLY, regular,
nlink=1, without O_DIRECT, on the supported EXT/XFS/Btrfs/tmpfs native filesystem
set. The default classifier checks fstat metadata against complete statx
identity/mount/size evidence; the optional same-OPEN classifier below reuses
complete FD statx instead of issuing duplicate metadata queries. A table assigns
stable IDs by the fixed layer generation and actual
FD device/inode/mount/size. The caller must preserve the Immutable physical
owner, including roots, ancestors and mount identity, for the device lifetime.
No FD is retained by this table and IDs grant no access by themselves.

At most 4096 identities are retained per OverlayFs owner. IDs are never evicted
or recycled, including across DESTROY/INIT; new identities at capacity fall back,
while registered identities can still be reused. Final owner teardown frees
the table. Each new guest open still owns its normal namespace nodeid/FH and
RELEASE, while the patched guest uses the ID for a distinct immutable-data
mapping with the supplied fixed EOF. Copy-up and upper truncation therefore do
not change the old lower mapping's size or place upper bytes in its pages.
The namespace inode's current size is never used as an old lower size receipt.
The existing root-only KEEP_CACHE preference is separate; this experiment does
not turn on ordinary workspace KEEP_CACHE for shared merged-inode data pages.

The Rust native guest requests the extended OPEN format only on devices
advertising the dedicated pVisor virtio-fs feature (bit 19). This does not
negotiate READINDEX, grant a directory TTL, or skip host OPEN. Turning off
READINDEX does not disable file-data reuse. Its
[per-mount retention policy](../../pvisor-kernel/README.md#immutable-lower-data-in-the-rust-guest)
does not require a patched Linux firmware. Linux firmware experiments with
directory mirrors, lazy OPEN or writeback are separate from this read path.

Negotiating this experimental contract makes capture/restore unsupported for
the remaining host owner lifetime, including after DESTROY; server restore
rejects saved bit 44. The ID table is not serialized. Requesting it with an old,
non-negotiating guest leaves snapshots unchanged. Profiles emit
`lower_data_cache_requested` and `lower_data_cache_enabled` as explicit units
0/1; enabled means ever negotiated once per owner (actual negotiation for fresh
single-session diagnostics). `lower_data_cache_open_flags` counts qualified
OPEN replies, `lower_data_cache_object_registrations` counts assigned IDs,
`lower_data_cache_object_reuses` counts repeated receipts for registered IDs,
and `lower_data_cache_object_rejections`/`lower_data_cache_capacity_rejections`
count fallback receipt executions/its capacity subset. All are diagnostic work
counts, not bytes saved, elapsed time or a performance result.

Focused private tests cover strict parsing, old-peer and incompatible-session
fallback, exact OPEN/CREATE/OPENDIR framing, zero/invalid receipts, fixed lower
EOF across copy-up, normal OPEN denial, nlink and native FD qualification,
release without permanent FD pins, bounded IDs, and snapshot/lifecycle rules.
Real guest byte/page/mmap/exec probes and independent profile-off timing remain
required before interpreting this candidate as a speedup.

## Same-OPEN qualification experiment

`PVISOR_VM_FS_SHARED_OPEN_QUALIFICATION=1` selects a default-off private Linux
host experiment. Unset/`0` retains separate DATA and readonly-FLUSH classification;
other values, including non-UTF-8, fail before Overlay filesystem creation.
macOS validates the setting but retains its existing path. There is no new
guest capability, public API, wire field, handle field or snapshot field.

Server still owns negotiated/request eligibility, including readonly flags,
O_DIRECT/O_PATH, killpriv and write-open filtering. The private `OpenReply`
checks actual returned options/handle for both adapter paths, excluding DIRECT_IO
and passthrough. `AugmentFs` forwards ordinary OPEN responses explicitly and
retains synthetic-file handling. Only the server OPEN response path can share
native evidence; direct private `open`/`lower_data_object` calls retain their
fresh separate checks.

After ordinary Core authorization/alias checks, baseline observation, native
lookup and successful native OPEN, the shared qualifier pins that new native
descriptor and samples F_GETFL, complete FD statx and fstatfs once. DATA still
requires actual readonly regular nlink=1, TYPE/NLINK/INO/SIZE/MNT_ID result bits,
nonzero mount ID, representable fixed EOF, no O_DIRECT/O_PATH, selected Immutable
lower ownership and the native local-filesystem whitelist. Unsupported or
incomplete evidence declines optional DATA without failing OPEN. FLUSH retains
its broader rules: multiple hardlinks and failed/incomplete statx do not remove
its qualification; missing TYPE evidence falls back to its original fstat check.
FLUSH-only sessions retain their original three-query classifier.

The native decision moves once through a stack-owned OPEN result. Receipt
assembly still acquires its FileIoLease, validates the handle/inode/lower and
rechecks the selected-path backend before assigning/reusing an object ID.
No evidence is cached on handles or reused by a later OPEN; status flags and
native identity are sampled again for each new FD. Snapshot capture/restore,
old-peer fallback, RELEASE and the DATA/FLUSH lifetime contracts remain unchanged.

Linux Overlay profiles explicitly initialize every measurement, including zero:
`shared_open_qualification_enabled` is the effective host preference (not guest
negotiation), and `open_qualification_fgetfl_executions`,
`open_qualification_fstat_executions`, `open_qualification_statx_executions`, and
`open_qualification_fstatfs_executions` count only actual qualification query
executions, including failures. They exclude native lookup/getattr and other
operations' metadata syscalls. `_shared_executions`, `_legacy_flush_executions` and
`_legacy_data_executions` with the same `open_qualification` prefix count classifier
entries. `_receipt_hits` counts request-local decisions consumed after the second
backend check, including negative decisions; `_receipt_misses` counts fresh
legacy DATA classification there. Existing flag, registration, reuse and
rejection counters retain their meanings. Missing measurements/owner records
are incomplete evidence, never inferred zeros; these native counters are not a
macOS diagnostic contract.

On the successful combined source path, seven qualification query sites become
F_GETFL+statx+fstatfs, while DATA-only goes from four to three. These are static
call counts, not measured syscall totals or elapsed speedup. Focused private
tests compare real pinned descriptors and profile executions, independent DATA/
FLUSH fallback, incomplete statx masks/unsupported statx, nlink/status flags,
copy-up/old lower EOF, second backend checking, fresh later receipt calls,
release, default parsing and snapshot schema. Independent real guest and
profile-off timing remain required before a performance claim.

## 独占 upper 物理不存在缓存实验

宿主 runner 可显式设置 `PVISOR_VM_FS_EXCLUSIVE_UPPER_ABSENCE_CACHE=1`；
`0` 或未设置默认关闭。worker 在创建任何文件系统前严格校验 `0|1`，
非法值（含非 UTF-8）拒绝启动。Overlay 仍要求 `LinuxComplete`；物理 upper
缓存不依赖 lower 不可变或 guest cache 协商，透明 rootfs 也可以使用。
普通 passthrough 不启用。

启用者承诺 upper 命名空间独占，以及 upper 根目录、物理祖先
及 mount 身份在整个设备生命周期内保持稳定；宿主不得绕过 VM 改动 upper
命名空间或目录权限等会改变路径检查结果的元数据。该显式承诺不能从只读挂载、
frozen baseline 或某个 lower 的稳定性推导。Core 校验 preimage journal 与
upper 的 canonical 物理路径，重叠（相同、祖先或后代）时拒绝启用，避免读观察
在读操作期间修改同一个 upper 树。默认配置不作这个额外承诺。

缓存只保留当前稳定 upper 命名空间 epoch 内的物理 `MissingLeaf` 和
`UnavailableParent`，不缓存错误、upper 属性、合并赢家、whiteout/opaque
判断、权限或日志决定。每个修改操作先持有原 VM 独占 operation lock，再建立
Core mutation guard；整个修改期间禁用命中与填充。guard 在锁释放前清空并
恢复缓存，成功、失败和展开退出均走同一 Drop 顺序。capture、restore、INIT
和 DESTROY 使用同样的边界；原生 descriptor I/O admission、copy-up、对象绑定
及其他串行化规则保持不变。

配置和缓存不进入 filesystem snapshot schema；恢复 worker 按当前宿主配置
重新设置。`PVISOR_FS_PROFILE=1` 的 overlay 记录
`exclusive_upper_absence_cache_requested`（请求值 `0|1`），Core 的
`exclusive_upper_absence_cache_enabled` 才是实际生效值；暂时 mutation 禁用
不会改变配置值。hit/miss、MissingLeaf/UnavailableParent 分类和失效计数用于
诊断宿主物理查询变化，不代表少了 FUSE 请求或已经测得时间收益。
guest 属性与 entry TTL 保持原值；本实验不修改内核、KEEP_CACHE、WB 或 DAX，
也不把未测候选作为默认优化。

## 普通只读目录

普通 passthrough（可写或只读）默认 entry/attribute TTL 为零，避免同一宿主
目录经多个挂载或 VM 共享时，重新打开文件仍读取旧内容或旧长度。容器 shim
通过 `VmConfiguration::filesystem_with_metadata_ttl` 为它独占的 `/dev/root`
任务根文件系统显式选择 1 秒 TTL（与 virtiofsd `--cache=auto` 默认一致），
共享目录、卷、只读目录和 managed share 仍为零。该显式选择要求调用方保证
目录在 attachment 生命周期内不被其他挂载、VM 或宿主写入改变。数据保留
close-to-open 策略与 mmap 支持；这不提供跨 VM 已打开映射的一致性协议，
并发写与映射仍由调用方同步。该独占 root 还会协商同步 killpriv：guest
省略每次写前的 `security.capability` 查询，backing write 同步清除 file
capabilities，suid/sgid 仍由 guest 的 `file_remove_privs` 处理；共享目录、
managed share、overlay 和 writeback 不启用。Overlay 的缓存策略不受此影响。

`VmConfiguration::read_only_filesystem(tag, path)` 在宿主适配器拒绝所有
文件系统修改请求，供容器只读 bind mount 使用。所有平台使用同一声明；
TEE/Nitro 返回 `Unsupported`。目录必须存在、绝对且可表达为 UTF-8，tag
须非空且唯一；校验失败不改变已有 attachment。调用方保持目录根及挂载
身份到 VM 退出；宿主内容可以变化，按普通 passthrough 可见性处理。

该接口不创建 DAX 窗口、不承诺物理不可变、不启用不可变目录缓存，也不
引入 DAX 的快照限制。guest remount 不会解除宿主只读限制。只读 OPEN
检查始终使用 Linux wire 的 TRUNC/APPEND/TMPFILE 标志，不能使用 macOS
本地标志解释 guest 请求。外部 API 测试验证输入、重复 tag 和快照兼容；
私有协议测试覆盖读写打开标志。

## Linux 受管理目录

`VmConfiguration::managed_filesystem(tag, path, read_only)` 用于调用方独占管理的
私有目录树。根必须是当前宿主账号拥有的绝对路径目录，不能是符号链接；调用方
必须排除外部写入、宿主敏感文件和跨权限域硬链接。多个 VM 共享时由调用方同步
命名空间操作，属性和目录项有效期均为零，重新打开可观察其他 VM 的更新。

普通文件和目录的 guest UID/GID/mode 持久保存在 inode 的
`user.containers.override_stat` xattr 中。未标注 inode 初始显示 guest 0:0 和
原生 mode；导入目录须先设置所需 guest 所有权，再交给非 root 任务使用。
创建或变更受管理元数据后，宿主文件仍由启动账号拥有，物理权限为文件 0600、
目录 0700；guest VFS 按虚拟属性检查权限。元数据更新通过 inode flock
跨 VM 串行化。guest 的 xattr 操作不能读取、覆盖或删除该内部属性。损坏属性、
不支持 xattr 的后端和写入失败均返回错误；失败的创建可能保留已创建的宿主 inode。
普通 `filesystem` 的本机权限和 chown 行为不变。特殊文件仍仅能表示 guest root
所有权，非 root 创建或所有权变更返回明确的不支持错误。

Linux symlink 不能存储 user xattr，因此其 guest UID/GID 保存在卷内私有的
`.pvisor-managed` 目录，以 native device/inode/birth-time 标识，跨重命名、硬链接
和 VM 重开保留。新建链接总是初始化所有权，不能继承已删除 inode 的旧记录。
不跟随链接，不修改 target 或宿主 symlink 所有权；非 root 变更仍执行 guest
所有权检查。symlink 时间戳仍使用 native 属性，虚拟 chown 本身不推进 ctime；
不宣称这一路径已提供完整 POSIX 时间戳语义。后端必须提供 inode birth time 和目录 xattr。
birth time 查询与 passthrough 共用 Linux statx wire layout，并直接调用 syscall，
不依赖 glibc 专有的 libc 绑定；GNU 和静态 musl 使用同一实现与布局测试。
目录内记录兼容原有的 UID:GID 编码，新记录同时保留 mode。这个私有 inode
catalog 也用于 Linux 私有 rootfs 的 Unix socket：较旧宿主内核不允许 socket
上的 `user.*` xattr，因此 socket 保持原生类型和宿主 owner/0600，guest 身份及
权限存放在 upper 的 `.wh..pvisor-socket-metadata` 控制目录。该目录使用 Core
已有的保留 whiteout 命名空间，guest lookup、创建和目录遍历不能访问它。
socket 记录以 device/inode/birth time 标识，重命名、硬链接和重开保留；
历史无引用记录同样保留至私有 backing 删除，不假装已实现独立 GC。
这个根目录名称是保留名：lookup/readdir 不暴露，所有 guest 命名空间写入均拒绝。
已存在但无版本标记的目录、损坏记录或不支持的后端返回错误，不把失败假装成成功。
目录初始化和元数据更新由根目录 flock 跨 VM 串行化；记录以 fsync + 原子替换提交。
删除 symlink 后保留其记录直到卷删除，以支持仍被 pin 的 inode；目前没有独立 GC，
大量创建/删除链接会积累元数据。宿主直接编辑这些私有目录不在支持契约内。

此接口仅支持 Linux，其他平台及 TEE/Nitro 返回 Unsupported。不能用于 DAX、
snapshot/restore profile；正反调用顺序均拒绝组合，设备 capture/restore 也拒绝。
`read_only` 由宿主只读适配器强制执行。无效参数或重复 tag 不改变已有配置。

## 不可变只读文件的 DAX

`VmConfiguration::immutable_filesystem(tag, path, window_size)` 为独立的、
物理内容不可变的目录建立只读 virtio-fs share。当前支持 Linux x86_64/KVM，
不支持 TEE/Nitro；其他平台通过相同 API 返回 `Unsupported`。调用方须在
VM 生命周期内持有目录的不可变所有权，包括 metadata、目录结构、祖先、
挂载身份与 hardlink 别名；guest 的 `ro` 挂载本身不构成这个保证。

DAX 默认关闭。普通 `filesystem(..., 0)` 与 `overlay(..., 0)` 不创建 DAX
窗口；CLI 的 staged rootfs 和 workspace 使用此默认路径。保留
`immutable_filesystem` 作为显式启用入口，只有调用它才为独立不可变 share
配置 DAX 窗口。

显式不可变 share 的目录项及 LinuxComplete 属性 TTL 为 60 秒，guest 使用
`dax=never` 时同样生效。普通只读 share 的 metadata TTL 为零，可写 Overlay 保留原 TTL；
LinuxSimplified 的属性仍不缓存，以保持请求 uid/gid 的语义。
数据缓存策略保持原配置。

```rust
use pvisor_vm::api::{VmBuilder, VmConfiguration};
use std::path::Path;

fn attach_tools(vm: &mut VmBuilder, leased_directory: &Path) -> std::io::Result<()> {
    vm.immutable_filesystem("tools", leased_directory, 128 << 20)
}
```

guest 内核需要 virtio-fs DAX 支持，挂载使用
`mount -t virtiofs -o ro,dax=inode tools /opt/tools`。同一 share 可使用
`ro,dax=never` 关闭 guest DAX，走普通 READ；此时仍保留已配置的窗口及
该 attachment 的生命周期、快照限制。只对宿主 regular backing
file 返回 inode DAX hint；虚拟文件继续走普通 READ，不能对含虚拟文件的
share 强制 `dax=always`。OPEN 和 metadata 仍经过 virtqueue；建立映射后，
文件的 read/mmap 数据经共享窗口访问。窗口由 guest 按需回收和重映射，
不把整个目录预读到 RAM。

映射复用 OPEN 的原生 FD。Linux 的 SETUPMAPPING 使用 `fh=-1`，因此从
该 inode 的活跃只读 handle 取得 Arc lease；没有活跃 handle 时拒绝新映射，
不重新按路径打开文件。映射自身固定 backing，关闭 FD 不立即撤销已有映射。
setup/remove 检查地址溢出、页对齐、窗口边界与重叠；批量 remove 先验证全部
范围，移除后以匿名零页替换，不留下不可访问地址。尾部整页超出 EOF 时也
使用零页，避免恶意物理地址读取引发宿主 SIGBUS。

KVM 将整个窗口登记为只读 memory slot，使正常读取保持宿主文件页共享，
guest 物理写入产生 MMIO exit。宿主映射保留 MAP_PRIVATE 的 COW 保护，
设备 descriptor 若引用窗口也不能改写宿主 backing。guest 的 MAP_PRIVATE
写入只改变自己的匿名页。窗口要求 2 MiB～1 GiB、以 2 MiB 为单位；它占用
额外 guest 地址空间，resident 文件页和 COW 页仍计入宿主内存预算。

可写 merged OverlayFS、普通 writable passthrough 的非零 `shm_size` 明确
返回 `Unsupported`。DAX 与 snapshot profile、restore、freeze/capture 互斥，
不通过省略映射状态生成不可恢复快照。该阶段只提供显式不可变 share 的
数据路径，不声明现有 CLI 工作负载或启动时间已经加快。

## Guest 目录镜像

Linux 宿主的 Rust native guest 默认对启用 lower 数据缓存的 overlay 逐层检查：
只有注册了 exact-root 固定版本的内容后端才取得逻辑数据租约。混合层和 live
journal 不要求目录镜像，首次访问仍由 host OPEN 记录。`PVISOR_VM_FS_LOGICAL_DATA_CACHE=0`
可单独关闭逻辑对象资格；显式 `1` 可独立请求逻辑对象实验。Linux 固件默认关闭，
仍要求既有逻辑目录租约资格、无 journal/host 写缓存、guest 缓存开启及 DAX/guest WB 关闭。
复用既有独立lower-data inode协议，但key使用固定layer租约内backend对象ID
与逻辑长度，不使用占位文件的native身份作为内容证明。OPEN仍做原授权、
native FD形态核验，READ仍校验源内容；native与逻辑key不共用域，upper不能
取得lower数据ID。未知backend、direct/write FD、旧peer保留普通路径。
已协商会话拒绝capture，所有值只接受0/1。

`PVISOR_VM_FS_LOGICAL_DIRECTORY_CACHE=1` 可在 fresh、无 preimage/apply journal
的镜像视图上启用逻辑目录镜像；默认或 `0` 关闭，其他值拒绝。每个物理
Mutable lower 必须持有 exact-root、可信固定 revision 的 backend lease，
且注册表禁止覆盖该租约的父/子附件。物理 Immutable 的现有资格保持。
该开关不修改 lower mutability、native 属性/数据缓存或 DAX 资格；启用的
owner 拒绝 capture/restore。普通 live share、未声明稳定性的 backend 和
live stage 不因此获得长期缓存。source/projection 的私有存储仍由调用方保活。

宿主实验变量 `PVISOR_VM_FS_DIRECTORY_NAMES_CACHE=1` 为物理 lower 全部
Immutable 的 overlay 保留最近一个目录的名称/类型快照，供分页 READINDEX
复用；未设置或 `0` 关闭，其他值拒绝。缓存不含属性、授权或 lookup 引用，
保留的名称数组、类型数组和路径按分配容量限制为约 4 MiB，超限不缓存。
所有 namespace/metadata 修改在独占 operation guard 内先失效，失败也失效；
已经打开的目录仍持有各自 Arc 快照。capture/restore/destroy 经过同一屏障，
缓存不序列化；Mutable/lazy 物理投影不扩大资格。该实验默认关闭，性能
证据必须将目录导入与完整工作负载分开，不以减少枚举次数推导耗时收益。

名称缓存统一采用上述保守失效规则，不提供按修改范围保留其他目录快照的模式。
访问策略、guest rename 镜像协议和已打开目录的快照生命周期不变。

在宿主 runner 启动前设置 `PVISOR_VM_GUEST_CACHE=0`，可整体关闭 guest
目录元数据镜像和惰性只读 open；`1` 或未设置默认开启。该开关对所有
virtio-fs attachment 生效，在 worker 构造时读取，非法值会导致启动失败。
关闭时宿主不协商 `FUSE_PVISOR_META`，同一份已打补丁的固件回到普通
FUSE 查询和打开路径。1 MiB 请求窗口与预读、宿主 root-data 策略、TTL
及 writeback/DAX 配置保持一致，用于隔离目录镜像和惰性 open 的整体收益。
已有快照恢复保留保存的协商状态；A/B 应分别启动新 VM。

```bash
PVISOR_VM_GUEST_CACHE=0 pvisor spawn --executor vm --safe -- YOUR_COMMAND
PVISOR_VM_GUEST_CACHE=1 pvisor spawn --executor vm --safe -- YOUR_COMMAND
```

协商 `FUSE_PVISOR_META`（init flag bit 41）后，guest 可以把宿主合并后的目录
页缓存在 virtio-fs 内部。Overlay 的全部物理 lower 必须显式声明为
`Immutable`，或由已启用的逻辑目录缓存为每个非物理不可变层取得固定命名空间租约；
upper 的命名空间修改只通过该 VM 的文件系统连接进行。
独立 `immutable_filesystem` share 和虚拟-only 文件系统也支持目录镜像。
任一 lower 缺少物理声明和逻辑租约、普通 passthrough 或仅只读的挂载都在枚举前对
`READINDEX` 返回 `ENOSYS`，guest 在连接上记住拒绝，后续目录不再重试，
并保留普通 FUSE lookup/readdir 和原有元数据期限，避免永久隐藏宿主新增文件。
惰性只读 open 独立于此资格，目录镜像被拒绝时仍可使用。

[Rust native kernel](../../pvisor-kernel/README.md#experimental-selection) 只移植正项
`READINDEX`，对符合条件的挂载默认开启；`PVISOR_VM_FS_RNGK_READINDEX=0` 单独关闭。
额外协商 virtio-fs bit 24，避免把普通 FUSE 的 bit 41（io_uring）误认为
pVisor 协议。无 DAX 共享区和宿主写回时，物理 lower 均为 `Immutable` 或显式请求
逻辑目录缓存的 OverlayFS 会通告该协议；通告不代表成功取得租约，服务端仍在枚举前检查。
下面的完整目录、负项、`readdir` 和惰性 `OPEN`
行为仍是 Linux FW 的能力。

已导入且完整的目录上，lookup、getattr 所依赖的
dentry、readdir，以及普通文件和目录的只读 open，都在 guest 内核内完成。
单文件首次 lookup/stat 使用原生 FUSE 缓存；同一目录积累一定数量的不同名字后才
尝试导入一页；以已有目录大小作准入提示，门槛限制在 4–64 次不同名字的
缺页，目录大小不被当作准确项数。初始窗口为四个客机页（当前固件 16 KiB）。只有该窗口包含
请求的名字，且已访问计数达到窗口项数的四分之三，后续缺页才扩到协商预算；
导入时已存在的正 dentry 立即计入，其他 inode 只计首次访问，避免大目录反复取小页。
未命中或利用不足就停止该目录的推测性预取，回到按需查询。重复访问同一
名字不推进首次准入。显式枚举仍可完整导入目录。
装载期间的并发 lookup 直接回退宿主，避免等待预取或消费尚未完成引用归属
处理的目录项。命中计数只接触 inode 状态，支持 RCU 路径，不延长镜像寿命。
尚未完整导入时发生 create/unlink，丢弃镜像并回退宿主，避免分页 cookie 错位。
一次请求使用协商得到的 FUSE 页预算，
最大 1 MiB（256 个 4 KiB 客机页）。宿主用一次 `readdirplus` 填满这次预算，
并在返回前关闭这次目录句柄。只有带 `COMPLETE` 的页能证明某个名字不存在。这一页包含
`synthetic_entries` 里的注入文件（例如 `/init.pvisor` 和
`/.pvisor-guest.json`）；它们不在底层目录的 `readdir` 结果中，但完整镜像
仍必须能按名字找到它们。
一次性注入文件保留零 entry/attribute 缓存期限；guest 只记录其名字，
不预先创建 dentry，也不在 readdir 中列出，查找仍交给宿主 LOOKUP
消费名字。RELEASE 同时移除注入 inode 和残留名字，不能被完整镜像复活。
注入名字使用稳定 inode cookie，底层 cookie 使用独立的正数区间；
分页之间消费注入文件不会使后续目录项跳过或重放。
顺序读取的 readahead 使用同一个页预算，大文件的 `READ` 以最多 1 MiB 往返。
旧宿主若通告更少的 `max_pages`，guest 按那个较小预算请求。
文件字节、可写 open、create、unlink、rmdir 和 copy-up 仍到宿主。create
和 unlink 成功后，guest 在本地目录镜像里记下新名字或 whiteout，后续
lookup 不再为这个名字询问宿主。rename 直接丢弃相关目录镜像，下一次
lookup 回到宿主。

只读普通文件的宿主句柄延迟到第一次 I/O；guest 保存其原始打开凭据，
在 unlink、rename、copy-up 或属性修改前绑定仍未使用的 fd，关闭与绑定串行化。
因此 `open → unlink → read(fd)` 和覆盖重命名仍读取原对象。实际绑定
失败时取消该次修改，已经成功绑定的 fd 仍然有效；原始凭据在绑定或关闭时释放。
绑定遵守宿主的 data-cache flags，不把可变对象强制改为 KEEP_CACHE。
协商 bit 45 的会话中，`fstat` 和 `SEEK_END` 不主动绑定未使用的句柄：
未绑定时使用命名空间属性，若查询期间绑定则重新检查并对标记为 lower 的句柄查询原文件。
已协商 immutable data object 的会话仍可由 `SEEK_END` 触发绑定。
`SEEK_SET/CUR` 保持本地操作。稀疏文件
`SEEK_DATA/HOLE` 仍先绑定。目录镜像不持有子 dentry 的强引用，目录可随
正常 inode 回收释放其镜像。

真实 guest 回归探针覆盖惰性打开、unlink/覆盖 rename、copy-up、并发读取与关闭、
冷扫描与反复 open/read 竞争、部分镜像的缺页/创建/枚举、预取触发项的读句柄、
可变 lower 的外部原子创建，以及扫描后卸载稳定目录：

```bash
rustc --edition=2021 --target aarch64-unknown-linux-musl -C linker=rust-lld \
  crates/pvisor-vm/src/probes/guest_metadata_guest.rs -o /tmp/metadata-guest
cargo build --locked -p pvisor-vm --example guest_metadata_case
target/debug/examples/guest_metadata_case ROOTFS FIRMWARE /tmp/metadata-guest full
```

Linux x86_64 使用 `x86_64-unknown-linux-musl`；macOS 必须给宿主探针签名，
使用 `crates/pvisor/macos-hypervisor.entitlements`。ROOTFS 须为调用方保持
不变的 Linux 根目录；探针写入独立临时 upper。设置 `PVISOR_FS_PROFILE=1`，
分别运行 `baseline` 和 `warm`，可核对重复 1,000 次 open/stat/普通 seek
没有增加宿主 OPEN/GETATTR/FLUSH/RELEASE 请求；这不是性能基准。
固定其他设置后，也可分别设置 `PVISOR_VM_GUEST_CACHE=0/1` 运行同一个
`warm` 探针，核对关闭后 `READINDEX` 为零且普通 OPEN 等请求恢复。
计时对比应关闭 profiling；上述请求统计用于确认两组实际走了不同路径。

`atime` 模式使用现有固件诊断 read 后的属性失效，须设置
`PVISOR_FS_PROFILE=1`。它对 root lower、root upper、Immutable share lower
和 Mutable share lower，分别执行 `SIZE|MTIME`、`ATIME`、`BASIC_STATS`
三种精确 `statx` 请求；每种请求比较不读、首次读和同 fd 的缓存读。
每次先以 `AT_STATX_FORCE_SYNC` 刷新完整基本属性，再用同步诊断 ioctl
分别包围 prime、read、首次 stat 和重复 stat，总计 36 个 `ATIME_CASE`、
144 段和 288 个 token。输出包含各段 token、实际返回的属性和
`prime_to_first_ns`，可核对 GETATTR、READ、OPEN 的差分并辨别属性期限到期；
不睡眠、不修改内核或挂载的 atime 策略，也不把插桩耗时作为性能结果。
token 在整个探针中唯一，`scope` 指定该段所属设备；只有该设备输出该 token。
其他模式的 fixture 与固定计数保持不变。

未打补丁的 guest 不置该 flag，行为与逐请求 FUSE 相同。旧宿主不回该
flag，或对 `FUSE_READINDEX` 返回 `ENOSYS` 时，新 guest 关闭目录镜像。
该镜像不解析 Lazy Image 的页格式，也不把元数据放进 DAX 窗口。固件需
重新执行 `mise run fw -- build` 后，guest 才会带上这部分 FUSE 改动。

公开 API 的真实 guest 正确性用例为 `readonly_dax_case`：

```bash
cargo build --locked -p pvisor-vm --example readonly_dax_case
target/debug/examples/readonly_dax_case ROOTFS FIRMWARE IMMUTABLE_DIRECTORY
```

ROOTFS 须包含 `/usr/bin/python3`，FIRMWARE 是支持 DAX 的 libkrunfw 文件；
输入目录须含 `payload`，大小超过 6 MiB，第 i 个字节等于 `i % 251`。
用例将 rootfs 写入隔离到临时 overlay；DAX 窗口仅 2 MiB，检查 inode hint、
顺序/并行读取、mmap/私有 COW、关闭文件后的映射、虚拟文件普通读取和
写入拒绝。PASS 是正确性结果，不是性能 benchmark。

## 验证入口

`mise run test -- pvisor-vm` 运行设备、快照和接口契约测试；macOS 自动使用仓库既有 Hypervisor entitlement 签署测试程序。真实 HVF/KVM 和本地 socket 测试需要宿主权限。Linux 测试中创建 VM 的用例需要可用 `/dev/kvm`。

`repository_boundary` 检查所有工作区 manifest 与外部 Rust 调用者，保证 VM 核心组件只在本 crate 内编译。`api_contract` 保证 API 无条件编译、无方法体，并禁止私有适配器另设公开固有方法。

外部源码扫描覆盖 `crates/` 和 `benchmark/`，包括迁入 guest 的 allocator reclaim；
不依赖已退役的顶层 `tools/`。临时仓库回归同时检查缺少该目录仍能扫描，
以及 guest preload 中引入旧 VM runtime 时仍会失败。

真实 Linux guest 的独立 rootfs/RAM 保存与恢复验证使用 `mise run test-environment-snapshot`，整机冷恢复使用 `mise run test-linux-cold-restore`（均为 Apple Silicon HVF 的私有专项入口）。报告保存到 `${CARGO_TARGET_DIR:-target}/vm-validation/`，可传 `--report PATH` 覆盖；固件需先通过 `mise run fw -- build` 准备，并将 `PVISOR_CASE_VM_LIBRARY_DIR` 指向生成的 dylib 目录，默认读取构建目录的 `release/`。guest 探针在 `src/probes/guest_linux.rs`，readiness 使用原子 rename 发布，避免把探针写文件的中间状态误判为恢复失败。底层 CPU/RAM 与 VMM-thread CPU/RAM/GIC 检查分别使用 `mise run test-hvf-cold-restore` 和 `mise run test-vm-snapshot-state`，它们的报告只描述各自覆盖的范围。mise 负责编译、签名与签名校验；Python 只运行已构建的探针并检查状态和报告。环境快照验证仍为源进程与恢复进程复制同一个已签名 runner 到私有目录。

## Stage snapshot rebinding

`api::SnapshotState::rebind_filesystem_stage` relocates independently verified
upper/work/preimage copies while retaining explicitly leased immutable lowers.
The host coordinator imports and pins bases, validates stage inventories, and
holds leases until VM exit. The runtime validates overlay topology and saved
inodes/handles; writable stage roots cannot be retained as immutable lowers.
Topology validation does not open a journal writer or repair its log. Snapshot
capture syncs the current owner's journal; actual restore acquires a new writer
and replays it. Restoring the same private stage requires dropping the old owner
first; independently copied stages can coexist.
Legacy full-tree/layer rebinding remains separate. The trait is available with
the same signature on every platform; unsupported backends return an error.
Layer selection uses Core's checked metadata layer index, including nested lower
roots, rather than inferring it from physical path prefixes. Selection retains
policy/I/O errors and the ordinary metadata resolver's absence observations.
Restore can add the new Execution's private authority paths through
`rebind_filesystem_exclusions`. It preserves every existing exclusion, rejects
absolute/escaping paths and additions that hide saved inode paths, and leaves
other topology checks intact. This keeps new control sockets and storage hidden
without treating their changed names as a change to the captured workload.


## virtio-fs 并发与冻结契约

宿主实验变量 `PVISOR_VM_FS_PREPARED_COPY_UP=1` 将 writable OPEN 的普通
lower 文件复制准备移出 namespace 独占锁；未设置或 `0` 关闭，非法值拒绝。
独立 mutation admission 串行化修改、capture 和 teardown，准备期间允许
metadata/read-only OPEN；发布仍在原 namespace 写锁内验证 Core receipt、
执行 scoped I/O fence 和原有权限/原像处理。receipt 取消完成后才释放 mutation
admission；非普通文件、upper 和退休对象保留原路径。该实验不提供并行修改、
异步 OPEN 或跳过 lazy 完整物化，默认关闭。

设备提供一个 hiprio 和多个普通 request queues；默认普通队列数为宿主
可用 CPU 数，上限 4，guest 可只初始化其中一部分。每个已初始化队列由
专有线程直接取请求、执行和发布完成。hiprio 线程只处理 FORGET、
BATCH_FORGET 和 INTERRUPT，不承担普通 I/O，也不参与 work stealing。
INTERRUPT 当前不执行实际取消，独立队列不表示阻塞 syscall 可立即取消。

普通线程通过自己的 epoll/kqueue 直接等待和消费 guest kick，并直接
执行、发布请求；普通请求没有协调线程到 owner 的唤醒交接。线程优先
服务自己的队列，空闲时只认领重操作持续至少 2 ms 的 owner ring 中
尚未执行的请求，轮换 victim。READ/WRITE、同步和可能 copy-up 的修改
操作属于候选；LOOKUP/GETATTR 等短操作不会仅因 busy 被偷取。
2 ms 是耗时启发式，不证明宿主线程处于内核阻塞状态。

控制线程只等待 stop，并每 2 ms 检查长操作与真实 ring backlog；有积压
才唤醒一个已初始化的空闲 thief，不消费或转发普通 kick。队列线程空闲
时无限期等待，不周期轮询；控制线程有上述周期检查成本。认领时在
ring 锁内重新检查当前执行时长，拒绝过期救援提示。认领和 used-ring
发布使用队列短锁，I/O 在锁外执行；已执行请求不迁移，完成回写原队列。
没有中间工作列表或完成 channel，每个执行线程至多持有一个在途请求。
所有普通线程都阻塞时没有额外救援线程。

执行线程持有已校验的 descriptor 地址与长度，在执行线程内创建借用的
Reader/Writer，保留 RAM access lease 直到 used ring 发布完成。禁止通过
延长 VolatileSlice 的生命周期或新增 unsafe Send 绕过这个契约。
FUSE header 只解码一次；INIT/DESTROY 独占 session guard。

descriptor plan 在认领时校验全部输入、输出范围与累计长度；header
按捕获地址读入固定大小对象，不构造临时 Reader/Writer。执行线程仅为
body 与 reply 建立一次借用 consumer，不重新读取 opcode。每方向最多两个
描述符的 plan 使用内联存储；更长的链保留完整地址并回退到堆存储。队列主动
drain 时保持 guest kick 通知关闭，仅在空队列时 enable/recheck 后休眠；
控制线程独立检查长操作和 backlog，因此仍可救援正在执行的 owner。

Linux x86_64/KVM 的普通非托管、非 DAX 目录共享支持同步 metadata doorbell。
Rust native 单 vCPU 或旧单普通队列路径支持 `LOOKUP` / `GETATTR`；两种 guest
协商 bit 25 后，多 vCPU 路径可内联前台同步 `GETATTR`，Rust native 另协商 bit 26
以使用相同机制处理 `LOOKUP`。这些位仅在共享根的
宿主文件系统类型为 ext 系列、XFS、Btrfs 或 tmpfs 时提供，不适用于 OverlayFS。
`PVISOR_VM_FS_INLINE_METADATA=0` 可关闭。目标队列须只有一个待取请求且没有未发布的完成
（含其他 worker 认领的请求）。当前宿主 vCPU 线程在 MMIO 和 ring 锁之外做 I/O；
成功时不发 IRQ，不能认领时唤醒普通 worker，不重新提交请求。旧 guest/host
组合保留已协商的旧行为。共享文件的属性仍按原 TTL 校验；打开的 fd 不构成独占权。

Linux 固件在 `pVis` MMIO 设备上协商 bit 23；未协商 bit 25 时仅在一个 guest CPU
在线时使用。内联过程不改变宿主队列数或共享文件可见性。宿主文件系统类型检查不是
延迟保证：任意阻塞的查询仍会停住发起请求的 vCPU。
两种 guest 都可协商 bit 22，一次读取并确认中断原因。`PVISOR_VM_FS_IRQ_READ_ACK=0`
恢复标准中断协议和 vendor ID；Linux 此时也不使用专用 metadata kick。`WRITE` /
`FSYNC` 始终等待实际完成。恢复快照时按保存的 offer 重建设备，旧快照不必改环境。
见[固件验证步骤](../../fw/README.md#linux-virtio-fs-notifications)和
[Rust native 工程对照](../../benchmark/evidence/native-guest-file-io.md)。

**单 vCPU split-ring handoff。** `PVISOR_VM_FS_QUEUE_HANDOFF` 未设置或为 `1` 时，
符合条件的连接使用强制有界轮询；`auto` 显式选择自适应策略，`0` 关闭。
Linux x86_64/KVM 的可写、非托管、非 DAX
passthrough `/dev/root` 在启用 read-to-ack、可用并行度大于一且初始 CPU
亲和掩码包含至少两个可识别的不同物理核心时才提供私有 bit 20（auto）或 21（强制）。仅允许同核的
SMT 线程或无法确认核心分组时，保留普通通知；宿主不预留核心或跟踪后续绑核。
Rust native 单 vCPU 在现代 `pVis` MMIO 上选择；两端还须选 bit 22 和
`VERSION_1`，不选 `EVENT_IDX`。不协商所提供 bit 的 guest 保留普通通知路径。
`auto` 在空闲后的首个请求走原路径（包括已协商的内联 metadata）。同队列上相邻的
`LOOKUP`、`GETATTR` 或 `WRITE` 提交间隔不超过 100 µs，且没有其他在途请求时，
guest 才短暂轮询；宿主 worker 仅在该完成实际抑制 IRQ 时轮询下一项。
宿主轮询只读 available 游标，不持队列锁；实际取请求仍使用原有通知复查和同步。
`PVISOR_FS_PROFILE=1` 分别记录命中和未命中的等待。连续两次
未等到完成，接下来八个相邻请求退回普通路径；空闲间隔重置历史。
写确认、缓存期限和 `fsync` 不变；时间窗口不是对宿主调度延迟的保证。
强制轮询在稀疏请求或宿主争用时可能增加等待；可显式切换 `auto` 或 `0`。
见[边界与复现](../../benchmark/evidence/native-queue-handoff.md)。

OverlayFs 的普通 READ/不变更权限的 WRITE/FLUSH/FSYNC 直接在 handle map 和
I/O admission 短锁内取得原生 Arc lease，不取得 namespace operation guard。
原生文件锁协调该 handle 的读写与同步。需要清除虚拟 setuid/setgid 的 WRITE
先取得 metadata operation guard，
再沿固定的原生 inode 更新虚拟 mode；它不按旧路径寻找对象。
namespace mutation、copy-up 和 writable OPEN 仍串行，但只关闭受影响 handle 的 admission
并等待其在途 I/O：路径范围覆盖相关文件、目录子树和已知原生对象别名，
RELEASE/RELEASEDIR 使用 namespace 读锁，允许无关元数据查询继续；RELEASE
只等待被释放的 handle。FH GETATTR/LSEEK 的原生调用同样持有 admission
lease，关闭不会撤销它们正在使用的 mapping；目录枚举持有 Arc 快照。
scope 屏障保持到修改完成，失败也会释放。
没有受影响 handle 的路径屏障不取得 admission 锁，也不通知等待者。
普通 I/O 完成只在全局排空或本 handle 的屏障已登记时通知；屏障关闭和
排空检查仍在同一 admission 锁内，避免 close/freeze 丢失唤醒。
等待时不持有 handle map 或 admission 锁，无关 handle 的新 I/O 仍可进入。
LOOKUP/GETATTR 和目录元数据查询仍遵循 operation guard 的 namespace
串行约束。capture/restore/destroy 使用全局 admission 屏障并排空全部
lease，普通 namespace 修改不使用 mount-wide I/O drain。
普通 I/O lease 通过 Arc 共享不可变的 open 元数据，WRITE/FLUSH/FSYNC
不再逐请求分配并复制保存路径。原生 descriptor lease 与 admission 屏障
继续保护 I/O、release 和 freeze；快照保留原有 File handle 的序列化格式。
GETATTR 与 backing attributes 的重复查询只在同一请求内复用，不缓存
可变 backing 的跨请求结果。
携带 FH 的大小变更沿已打开的 upper 文件句柄执行，保留 unlink/rename
后的 ftruncate 语义，不重新解析旧路径或修改同名替代文件。句柄必须匹配
overlay inode；lower 文件句柄不能通过这条路径写入。截断前排空同一物理
文件所有打开句柄的已准入 I/O，包括删除后的别名句柄。回归覆盖删除、替换、
跨句柄 I/O 排空和 inode/handle 不匹配，以及无效、只读 upper 和 lower 句柄拒绝。
rootless OCI 的 virtual metadata 模式下，新建目录记录 guest 创建者的
UID/GID，并从虚拟父目录继承 setgid；不把宿主 UID 当成 guest 所有者返回。
虚拟 OCI upper 的 CREATE/MKDIR 在 guest VFS 完成权限检查后，使用当前
宿主身份创建私有 backing，不尝试切换成未映射的 guest UID/GID。回复和
持久化的虚拟属性保留原 guest 创建者；普通宿主 share 保留原生凭据规则。
虚拟 mode 与私有宿主 backing 的可访问权限分开保存。CREATE/OPEN/非空 WRITE
收到 `kill_priv` 时清除虚拟 setuid/setgid，SETATTR 截断同样清除这些位；
普通重开保留已有 mode。WRITE 沿
保留的原生 inode 更新元数据，删除后继续写旧句柄不会改变同名替代文件。
新建普通文件的 CREATE 在同一次节点表加锁中发布 inode、upper 绑定和 guest lookup 引用。
CREATE 命中已有 lower 文件时先 copy-up，普通/追加打开保留原内容，仅
`O_TRUNC` 清空；`O_EXCL` 在创建 upper 之前返回 EEXIST，不修改 lower。
SYMLINK、MKNOD 和 MKDIR 在同一 namespace 写锁内复用原生创建属性组装
回复，仍合并 virtual metadata、分配 overlay inode 并取得 guest lookup 引用，
不再为刚创建的 upper 对象重走 Core 与原生查找。重命名目标探测保留 Core
的策略及 I/O 错误，不把失败当成目标不存在。
Linux 回归通过临时目录检查这些行为及普通 metadata、排除路径，不依赖
OCI 镜像、外部模型或 guest 启动。
新目录句柄的普通 READDIR 仅返回名称、类型和稳定 cookie，inode 编号为未知
非零 unknown-inode 占位值（`FUSE_UNKNOWN_INO`），不登记子 inode，也不随后续 LOOKUP 改变回复。LOOKUP、READDIRPLUS
和 READINDEX 继续分配真实 overlay 编号并保留引用；旧快照的已物化目录句柄
仍使用保存的编号。分页、名称校验、类型快照与恢复验证保持原有规则。
Linux regular-file LOOKUP 和无 FH GETATTR 保留 Core 的 namespace、
父目录、hardlink 与策略检查，再通过原生父目录的强引用 FD 对最终名称
执行 no-follow fstatat。每次查询重新读取属性，省去仅用于 metadata 回复
的叶子 O_PATH FD、native inode 插入与 forget。ROOT_ID 继续绑定初始化时
的根 FD；目录、符号链接、其他类型、macOS、OPEN 和 FH GETATTR 保留
原生路径，virtual metadata 的回复处理保持原有规则。
目录缓存用 `Arc` 持有原生 lookup 引用，借用者在缓存锁外执行 backing I/O；
淘汰、失效和 clear 仅移除缓存所有权，最后一个借用者离开后才 forget。
原生 inode 表在同一个 map 锁窗口内固定引用或仲裁插入，防止并发 lookup
替换已返回的 inode，以及 final forget 与引用固定之间的竞争。

freeze/reset 停止所有队列接收新请求，等待已认领请求发布 used ring，join
hiprio 和普通线程后才能返回。未认领请求保留在 guest ring；不以丢弃在途
请求缩短冻结。thaw/restore 主动扫描 available ring，不依赖
guest 再发 kick。正在执行的请求不序列化进入快照；超时由现有 runner
失败契约处理。公开 `api` 的结构和方法不随平台或 worker 数改变。

恢复机器在注册 MMIO/eventfd 前，从保存的队列清单恢复普通队列数，
不重新按宿主 CPU 数推导拓扑。原有单普通队列快照仍按其原拓扑恢复。

宿主诊断变量 `PVISOR_VM_FS_WORKERS=1..8` 现控制普通队列数量；`1`
仍有独立 hiprio 线程。`PVISOR_FS_PROFILE=1` 记录 `virtio-fs-dispatch`
的 direct、hiprio 和 stolen 请求数；
带 profiling 的运行只用于诊断，不作为性能验收。

`PVISOR_FS_PROFILE=1` 还启用私有同步诊断 ioctl `0x400876f1`
（Linux `_IOW('v', 0xf1, u64)`）。guest 在工具调用前预打开根与工作区的目录
fd，传入恰好 8 字节 little-endian token；宿主在回复前复制该设备的 protocol、
dispatch、overlay 与 Core 累计计数，并输出单行 `pvisor-fs-profile-phase`。
根设备 scope 为 `rootfs`，其他设备保留 virtio-fs tag。请求使用独占 session
guard，等已进入宿主的操作结束；它不触发 flush、capture 或额外物理查询。
关闭 profiling 时保留普通未知 ioctl 的 ENOTTY 行为，没有新公开 API。
已退役的 [`phase_profiles.py`](https://github.com/DeepLink-org/pvisor/blob/555e750105e8072e0b85030dfb36226c66dae206/benchmark/pvisor/phase_profiles.py) 严格核对各设备的每个 token/实例及全部
注册实例的最终记录，原始差分保留，并另行扣除标记自身的一个 IOCTL、
80 个请求字节和一个 direct dispatch。区间包含整个 `checked()` 的子进程
启动及原有校验，不能解释为精确的 `worker_ms` 边界；内核异步 FORGET 等
生命周期工作仍可能跨界。该诊断使用独立封存 rootfs，计时批次不插入标记。

staged OverlayFS 的新会话默认不协商 FUSE_WRITEBACK_CACHE；构造前设置
`PVISOR_VM_FS_WRITEBACK=1` 可显式开启，`0` 可显式关闭。未显式覆盖的
恢复会话保留快照中已协商的模式、guest 脏页与原生 handle 模式；首次
或 DESTROY 后再次 INIT 按当前新会话策略协商。显式 `0` 仍拒绝恢复
已开启 writeback 的快照，backing、handle 与 session 一致性校验不变。
直接共享宿主目录的 passthrough 保持默认关闭。开启后工作区内容和元数据须由 guest
独占修改，不能依赖宿主并发修改的即时可见性。O_WRONLY 的原生 FD
转换为 O_RDWR 以支持部分页回读，O_APPEND 由 guest 计算 offset，原生 FD
清除 O_APPEND。未协商批量扩展时，close/fsync 和 guest 后台回写使脏数据
到达宿主；文件写入错误可能延后报告。协商状态随 backing 和 FUSE session 保存并校验，完整
机器快照保留 guest 脏页，不声称排空 virtqueue 已把 guest 脏页刷到 stage。
恢复仍拒绝 exported descriptors/DAX 等既有不支持状态。

### Host 大粒度写缓存基础

`PVISOR_VM_FS_OBJECT_READ_BARRIERS=1` 是默认关闭的窄实验，非法值拒绝：
仅 host-writeback 会话的 READ 按被固定的原生 upper 对象等待已接收写入 cut，
不同FD/硬链接共享对象身份；旧lower FD不等待upper写，但仍检查sticky错误。
单FIFO worker及全局metadata/OPEN/FLUSH/FSYNC/RELEASE/capture屏障保持，
不提供并行写、可越过同对象写的读取或完整IOCP。pending对象索引不超过
已接收任务预算，完成即移除；关闭开关不维护该索引。

Linux staged virtio-fs 可用实验变量 `PVISOR_VM_FS_HOST_WRITEBACK=1` 开启
host 拥有的异步写缓存；未设置或 `0` 关闭，其他值（含非 UTF-8）拒绝。
首版要求 guest `PVISOR_VM_FS_WRITEBACK=0`（默认）、DAX 关闭；macOS、
DAX 和恢复 guest-writeback 会话明确不支持。直接共享目录的 passthrough
不使用此缓存。该机制不需要新增固件补丁或公开 VM API。

每个连接的 host payload 预算是 **64 MiB**，最多 **1024 个预留/排队/执行项**。
先取得预算、完整复制 guest 输入并保留 native 对象/文件 I/O lease，再回复 WRITE。
后台项不保存 guest Reader、descriptor chain 或 RAM lease。相邻、同一打开
句柄、相同 killpriv 语义及连续 offset 的写最多聚合 **1 MiB / 64 chunks**，
最老待处理写入达到 **10 ms** 或同步屏障到来时也提交；以一次 `pwritev` 执行。
单 FIFO 保证多 FD/硬链接已接收写的顺序，后续可在此合同上增加对象级并行。

私有工程变量 `PVISOR_VM_FS_HOST_WRITEBACK_CONFIG` 接受严格 JSON object，
未知/重复字段、错误类型与越界值在连接建立前拒绝；未设置使用上述默认值。
字段为 `capacity_mib`（4–256）、`sessions`（1–4096）、`batch_kib`（4–4096，
不超过容量）、`chunks`（1–64）和 `delay_us`（0–50000）。单个大请求不为
满足合批大小而拆分，单独执行；`chunks=1,delay_us=0` 是不合并的异步对照。
资格检查在保留 File 的同一个 HandleLease 中查询固定 FD，不等待后台 native
I/O 锁；每次实时核对 flags、export 和 statx，不缓存可变资格。后台仍持
native 写锁并再次核对资格。不提供恢复旧资格锁或在回复前强制排空 worker
的消融模式；旧 `qualification_lock`、`synchronous` JSON 字段按未知字段拒绝。
这些参数不写入 snapshot；DESTROY 后 INIT 沿用当前连接的配置。
队列诊断包含预算内预留/排队/执行项高水位、实际批次数和预算等待；每队列
退出后只记录一次，跨重连的 peak sum 不能当单次最大值。

只缓存 upper 的普通可写 native FD；请求与实际 FD 的 direct/sync/append
形态、导出 FD 和 DAX 文件保留同步路径。后台再次核对 FD 条件，保留原有
CAP_FSETID 行为。预算包含尚在复制和正在执行的数据；超预算反压，控制屏障
不消费数据额度。64 MiB 限制 payload，句柄、队列元数据和分配器另有开销。

READ、metadata/OPEN、namespace 修改、FLUSH、FSYNC、RELEASE 和机器
capture/restore 等待相应已接收前缀或已有 I/O fence。短写、EIO/ENOSPC 与
worker 异常作为 sticky error 保留到会话销毁；同步与捕获不能掩盖失败，
RELEASE 即使返回错误也完成句柄清理。DESTROY 排空并 join，新的 INIT
创建新队列；普通 owner drop 同样等待后台退出，不留下越过 stage 生命周期的写。

新缓存会话实现 FUSE_SYNCFS，并由 AugmentFs 转发：排空接收的写与文件 I/O，
同步 preimage，再对 upper 所在宿主文件系统执行真实 `syncfs`。PID 1 既有
最终同步由此能观察后台错误；该调用也可能同步同一宿主文件系统的其他写入。
未启用新缓存的会话保留原 ENOSYS 行为，不能据其 syncfs 成功宣称 backing 耐久。

首版主要覆盖保持打开文件的连续写入。WB=0 的 close 仍通过 FLUSH 排空，
大量小文件 write-close 不会因此自动跨文件合并。它提前释放已接收 WRITE 的
guest RAM 引用；后续 READ/SETATTR/FLUSH 等阻塞请求仍可能持 RAM 引用，
完整 Agent IOCP 与阻塞存储期间的 VM offload 尚未实现。设计见
[EXP-003](../../docs/src/zh/design/experimental/agent-io-completion/index.md)。

### 文件 I/O 的合版验收线

文件 I/O 先作为独立机制验收，再接入 Execution 调度、Gateway 与 RAM
offload/resume。及格不要求所有 FUSE 请求异步，也不以 WRITE 提前返回
或单个吞吐数字代替生命周期正确性。首个候选范围是 Linux staged overlay、
独占 upper、guest writeback=0、DAX=0、host writeback=1。

| 合同 | 当前状态与剩余验收 |
| --- | --- |
| 输入接管 | 先验证、预留预算、完整复制并固定 native 对象，再确认接收；后台不得持 guest descriptor、Reader/Writer 或 RAM lease。 |
| 完成与错误 | 区分 accepted、completed 与 durable；已确认的短写、ENOSPC、EIO、worker 异常必须在同步和最终收尾暴露。当前有 FIFO 前缀屏障和 sticky error，尚无供调度器使用的非阻塞完成通知。 |
| 顺序与可见性 | 覆盖同一对象的不同 FD、硬链接，以及 read/getattr/open、truncate、rename/unlink、release。当前采用保守屏障，metadata 仍会全局排空；不能声称已支持对象级独立推进。 |
| RAM 静止 | 已确认 WRITE 的后台完成不得访问或唤醒 guest RAM；在途 READ/SETATTR/FLUSH 与预算反压仍可能阻塞冻结。后续合版必须能证明这些请求已排空，或增加 host 拥有的延迟回复机制。 |
| 封存与恢复 | RAM offload 不等于快照或 stage 封存；快照/封存须排空所需写入并检查错误，或明确拒绝。正常 guest 最终 syncfs 已有错误回传；仍须验证真实 runner 收尾期间无晚到写入、失败不能发布成功结果。 |
| 有界与控制路径 | 字节和任务预算包含预留、排队及执行；队列满、后台失败和销毁时不能遗留等待者。当前控制屏障不占 payload 预算，阻塞宿主 syscall 仍不可立即取消。 |

`write_buffer::tests::owned_input_completes_with_guest_ram_gate_closed` 验证
descriptor 引用释放、guest 输入被复用和 RAM gate 关闭后，host 队列仍以
原始字节完成。Linux 的
`host_buffer_protocol_write_detaches_guest_ram_before_backing_completion`
进一步经过真实 FUSE WRITE 解码和 OverlayFs 接管路径，分别验证成功与
延迟 ENOSPC，后台完成不修改此前的 guest 回复。
这两项是所有权边界测试，不等于真实 VM offload/restore 验收。

合版前仍须在 Linux/KVM 跑通受阻 backing 下的暂停/恢复、完整收尾与错误
注入；待处理请求、恢复后唤醒和 stage 生命周期也须联测。guest writeback=1
的历史 close→unlink→syncfs ENOENT 已有独立的宿主对象生命周期修复与 SDK
正确性证据，见下文；这不属于 host 写缓存或完整 Agent IOCP 的验收。
DAX、并行写 worker 和更大预算不作为补齐验收线的前置优化。

### Overlay 只读旧句柄

带有 0061 补丁的固件可以在缓冲读会话中协商 FUSE INIT bit 45。Overlay 对实际打开的
lower 普通文件在只读 OPEN 时标记 bit 27，来宾按已打开的句柄读取文件属性与内容。
旧句柄跨 copy-up、rename 和恢复后继续指向打开时的文件。每个这类打开的句柄按需分配
自己的页缓存。写回、DAX 和既有的 immutable data object 会话沿用各自的协议。

### Guest 跨文件异步回写

Guest writeback 仍为新会话默认关闭的显式选项：构造前设置
`PVISOR_VM_FS_WRITEBACK=1` 开启，`0` 关闭。它与
`PVISOR_VM_FS_HOST_WRITEBACK=1` 互斥；二者不能同时接管写入。
以下新固件与宿主修复的实际验证范围为 Linux x86_64/KVM，未据此验收 macOS。

固件在合格 writeback 会话中协商 `FUSE_PVISOR_WRITEBACK`（bit 42），
独立于 `PVISOR_VM_GUEST_CACHE`，继续复用原生 guest 页缓存与 FUSE WRITE。
0048 以 backing device 的实际 `WB_RECLAIMABLE` 脏页和 FUSE 自行记账的
临时 `WB_WRITEBACK` WRITE 页为依据，不再累计用户 write 字节；同页覆盖、
不同 fd 或 hardlink 别名不会重复消耗一份操作字节额度。干净页缓存不在这个计数中，
内存元数据和句柄也另有开销，不引入第二份文件内容缓存。

每个连接/BDI 的软压力目标为 guest `totalram_pages()/8`，截在 **16–256 MiB**。
它使用内核实际可用页数，不以 VM 配置的名义内存推算固定字节；协商生效后可读取
`/sys/module/fuse/parameters/pvisor_wb_budget_bytes` 查看当前目标。
该诊断参数只有只读 getter，不能经 sysfs 或 boot argument 调参。
生产者在写入 folio 解锁、释放后检查脏页加临时 WRITE 页，达到目标便唤醒原生
BDI flusher 并等待推进；错误或断连结束该等待。目标是背压水位，不是整个 guest
页缓存或 RAM 的硬上限；独立 rootfs/workspace BDI 可各占一份目标，Linux 原有
全局 dirty、回收和内存压力规则继续约束总量。

每连接最多保留 **256 个句柄 lease**，包括排队、提交与等待完成的对象。
0049 将提前提交提示设为压力目标页数的 **1/4，截在 1–16 MiB**；512 MiB guest
通常对应16 MiB提示，单次协商的 FUSE WRITE 上限仍为1 MiB。小量写入继续由首笔
待处理工作的 **10 ms** timer 推进，句柄上限和显式同步也能提前推进。
入队前在连接锁外读取近似脏页数，仅用于调度提示；不再逐次求完整 per-CPU 和，
也不重复执行写返回后的背压检查。逐 folio 的实际压力检查保持不变；入队路径只在
pending 非空时调度提交，完成线程负责把再次写脏的句柄重新入队。
0049v2 还在启动每个 request virtqueue 前预分配有界 scatterlist 与指针数组，
在原有 VQ 锁内构造并提交描述符后复用，消除满1 MiB WRITE 的瞬时16 KiB
`GFP_ATOMIC` scatterlist 分配。scratch 只存传输元数据；文件页与独占请求
argbuf 保持原有完成期所有权，其他原子分配和原生内存压力边界仍然存在。
独立完成队列先等待已提交的临时 WRITE，再执行可能发送 SETATTR 的数据完整性
回写，最后再次等待新提交 WRITE，再做 FLUSH/RELEASE。
一个 inode 的完成等待不占用提交工作队列；重新写脏会重新排队，
保持原 inode/handle 引用到最终释放。timer 是调度目标，实际延迟可能更长；
宿主准入与后端阻塞仍可能串行化实际请求，不等于非阻塞全链路 IOCP 或多文件原子事务。
宿主协商的后台请求上限仍为64，
拥塞阈值48，原生请求背压继续适用。

固件解除 FUSE 默认1%的最大脏页份额，并向原生 BDI 尽力申请 **16 MiB**
最低份额；它独立于 RAM 比例压力目标。BDI 的字节设置转换为当时的 dirty 比例，
并非持久绝对字节保证。全局最低份额不足或低内存时申请可失败并记录警告；
FUSE 严格记账及临时回写页记账保持，不能重新开启默认 WRITEBACK_ACCT 而双计。

可写普通文件的 close 不逐个等待数据完成，队列持 inode 和宿主句柄引用到收尾。
只读 close 恢复原生 FLUSH 及原有写同步/错误检查，不以 WB 协商代替本地后端资格。
显式 fsync/fdatasync 和 O_SYNC 保留同步语义；syncfs/卸载排空提交与完成两队列。
异步错误在连接中保持 sticky，后续同步及关闭可见；PID1 在报告成功前同步所有
virtio-fs 挂载，任一失败以125退出。宿主读取 stage 前须经过该边界，但它不单独
证明宿主介质耐久；仅排空 virtqueue 也不证明 guest 脏页已回写。
后台 WRITE 的短写仍为错误，不能以成功回复丢弃尾部。DAX、direct I/O 与远程锁
保留原路径；共享 mmap 脏页继续使用 Linux 原有的回写与同步，没有新增 fault 等待。

宿主在所有会话成功 unlink 或 rename-overwrite 后，按原 guest nodeid 保留已退休的
普通文件身份，直到最后一个 guest FORGET。upper 保留 native lookup 引用，
macOS 另外固定可读取的文件描述符；尚未完成的 OPEN 仍能读取被覆盖的原对象。
lower 保留原只读对象和逻辑属性墓碑，时间戳回写不修改物理 lower。关闭所有 fd 后，纯 MTIME/CTIME SETATTR
仍能绑定原对象，不重新打开旧名字，也不吞未知 ENOENT。guest LOOKUP 引用精确
跟踪到 FORGET，未发布的 READDIRPLUS/READINDEX 引用须回滚，最后一个引用释放
退休对象。仍有 detached/orphan 引用时 snapshot 返回 Unsupported，不能序列化为
失效路径。新 snapshot 保存已知引用；旧 snapshot 缺少计数时，仅其有限旧节点
集合保守保留到 DESTROY，新节点仍正常计数，不能推断它们已收到 FORGET。

真实 guest 回归（固件和输入路径使用绝对路径）：

`guest_metadata_case` / `guest_metadata_guest.rs` 的 `review` 模式另外验证
只读 fd 在时间戳、setxattr、removexattr 和 hard-link 引发 copy-up 后仍读原 lower；
`review-time`、`review-setxattr`、`review-removexattr`、`review-link` 可分别复现。
`review-poll` 注入 deferred OPEN 的 ENOENT，验证 poll 只返回 POLLERR。
`bench` 在同一显式 Immutable share 内执行三轮 stat256、scan300 和 open10000；
它属于 B-FS-ENG 独立 SDK 计时，不与普通 CLI 工作区的结果合并。
`review*` 与 `full` 是正确性探针，不使用其运行耗时作为性能结果。固件 0045 修复保留原生 parallel
lookup/目录 alias 协议、regular-file mutation 与 deferred-open 发布的串行化区间，
以及 auto-submount 的同步最终 RELEASE；性能需独立比较修复前后固件。

writeback 预算探针按目标挂载的 `st_dev` 定位 BDI，分别检查根与附加 share 的
strict limit、最大份额和最低字节预留，避免把无关 loop 设备当成 virtio-fs。
2026-10-16 的历史 supervisor 复测记录了普通 CLI 在 WB 开启后
close→unlink→syncfs 返回 ENOENT，旧0044/0045固件均可见；旧制品与失败现场保留。
2026-10-17 的新宿主 SDK 回归在新0048与旧0047固件上均通过完整探针，
包括 fd 已关闭的 unlink/rename-overwrite 后 syncfs；这验证宿主对象退休修复
不依赖新压力算法。新宿主+0048的 backing EIO 用例也通过，PID1 以125报告失败。
本地[正确性收据](../../benchmark/filesystem/.data/guest-writeback-correctness-20261017/receipt.json)
关联三组成功与旧组合失败日志，保留为0048历史证据。

0049v2 的[独立正确性收据](../../benchmark/filesystem/.data/guest-writeback-tuning-correctness-v2-20261017/receipt.json)
关联新固件 FULL、故障注入 ERROR、同 inode 多 FD、7项固件合同及当时50项
filesystem Python 合同；511项 Rust 通过与8项跳过明确复用未变化的宿主实现范围。
原失败写入历史随后在512 MiB guest／2 GiB父预算下由5个全新 guest 完成，
[压力验证](../../benchmark/filesystem/.data/guest-writeback-memory-v2-20261017/verification.json)
保留225行、guest与host全字节校验及原分配错误未复现的记录。
新的四臂 N5 曲线完成20个环境、900行；普通 CLI 则以同一0049v2固件对照
WB0/1，PRE、独立诊断与 N5正式环境均通过。CLI七工具整体及 Ready 未检出收益，
逐工作负载结果与回退点见[独立实验](../../docs/src/zh/lab-notes/filesystem-io-performance-analysis.md#guest-writeback-tuning)
和[普通 CLI 数据](../../docs/src/zh/lab-notes/filesystem-io-performance-analysis.md#guest-writeback-cli)。
探针时间不作为性能样本，新会话默认仍关闭 guest writeback。

```bash
rustc --edition=2021 --target x86_64-unknown-linux-musl -C linker=rust-lld \
  crates/pvisor-vm/src/probes/guest_writeback_guest.rs -o /tmp/writeback-guest
cargo build --locked -p pvisor-vm --example guest_writeback_case
PVISOR_VM_FS_WRITEBACK=1 target/debug/examples/guest_writeback_case \
  ROOTFS FIRMWARE /tmp/writeback-guest full
PVISOR_VM_FS_WRITEBACK=1 target/debug/examples/guest_writeback_case \
  ROOTFS FIRMWARE /tmp/writeback-guest error
```

上述命令对应 Linux x86_64 新验证路径。父进程拥有临时 upper，并校验
空闲定时回写、256文件关闭重开、rename/unlink、截断、关闭后立即卸载和最终提交。
当前 full 探针还写入128 MiB以越过该小内存 guest 的压力目标，对同一4 KiB页
覆盖16384次，并核对 O_SYNC 与8 MiB共享 mmap/msync及完整内容。故障用例用
独立 runner 的文件大小限制模拟后台写失败，要求最终125。旧macOS/HVF入口仍需
原有 entitlement；没有本次0048/宿主修复的对应新验证。PASS仅表示所述正确性范围。

新增同 inode 多 FD 回归使用4线程独立打开同一文件，三代重写互不重叠的1 KiB
字节区间；这些区间共享4 KiB页，部分写跨页。文件为2 MiB加256字节，累计写入
6 MiB，交错114次 checked-close/reopen，并在写线程仍活动时短暂空闲15 ms，
给提交 timer 推进机会。最后显式 fsync、syncfs，guest 与宿主分别核对完整长度及
全部字节。该新增 full 探针已在0048基线上通过；[独立调用记录](../../benchmark/filesystem/.data/guest-writeback-tuning-correctness-20261017/full-baseline-0048.invocation.json)
与原0048性能批次分开。0049v2 的新 FULL 也通过该用例，记录在上方的新正确性收据中；
该正确性结果不用于推导性能收益。

本次只修改 VM virtio-fs 执行路径，不改宿主 FUSE 的 dispatch。
回归覆盖直接 kick/stop、短操作不偷取、长操作 backlog 原 ring 完成、
同对象屏障、无关 namespace 修改及等待期间新 I/O admission，并保留
hiprio、RAM lease、冻结与 writeback 恢复覆盖。性能结果使用独立冻结
release 制品与正式配对批次，不由并发单测推导收益。

设计参考 [virtiofsd 的线程池和 EVENT_IDX 处理](https://gitlab.com/virtio-fs/virtiofsd/-/blob/main/src/vhost_user.rs)
及 [passthrough 的资源持有方式](https://gitlab.com/virtio-fs/virtiofsd/-/blob/main/src/passthrough/mod.rs)。
并发调度使用 pVisor 内部实现，不复制上游代码；不提供 vhost-user 或
上游的工作目录切换。只读 DAX 使用上文的独立权限、缓存和冻结契约。

## Guest idle handoff and conditional offload (experimental)

`VmConfiguration::guest_idle_handoff` opts a fresh Linux/KVM x86-64 VM into the
matching guest's `pvisor_idle=1` protocol. It accepts one or two vCPUs with
patched Linux firmware, or one vCPU with the embedded Rust native kernel, and
rejects larger topologies, snapshot profiles and optional unaudited device features. `GuestIdleControl` arms one bounded
acquisition execution, reads/waits for copied `GuestIdleStatus`, conditionally pauses by epoch,
and retires that epoch. Arming alone never authorizes pause. A missing guest
patch simply supplies no idle offer. Optional `offload_guest_idle(epoch)` reuses
native writeback/reclaim after conditional pause; unconditional `offload_ram()`
is still rejected in this profile. The single-CPU path below requires ABI-v2
firmware; the dual-CPU extension uses ABI v3 as described below.
The [Rust native guest](../../pvisor-kernel/README.md#single-vcpu-idle-handoff)
uses ABI v2 with a one-shot deadline. Linux-only PSI, watchdog and compaction
policy does not apply to it; a request to disable compaction is rejected.

Native-only acquisition can register a fixed BSP wake vector via 32-bit PIO
on `0x5054`. The host acknowledges registration only on an eligible KVM
profile with MSI injection. An arm then injects one LAPIC interrupt, including
on resume-and-arm. It is a request to recheck idle, not an offer or pause.
If the host armed before registration, the guest's first idle probe still
observes that arm. Unnegotiated guests keep their existing acquisition behavior.

The guest's synchronous PIO probe/offer uses port `0x5050`, ABI magic
`0x50564902` and a 32-bit millisecond delta rounded down. `U32_MAX` explicitly
means no programmed timer; finite values saturate at `U32_MAX - 1`. The at-most-
one-second arm timeout bounds acquisition only (`handoff_timeout`). Acceptance
replaces it with the actual timer deadline (`guest_timer`), or no timer deadline.
The Host probe time precedes the guest's clock sample; a 2 ms margin advances
timer wake conservatively. VMM
completes the PIO transaction with immediate-exit before checking pending CPU
interrupts and LAPIC IRR. Offers with at most 2 ms remaining are rejected.

An accepted offer keeps the vCPU at that idle handoff until revocation or an
atomic pause claim. A claimed handoff stays parked even after revocation until
normal serialized `VmControl::resume`; this prevents wake-before-pause-ACK from
letting guest instructions execute in the wrong control state. Transition errors
require terminating the runner. Device callbacks only revoke the lease; they
never call pause/resume. The device RAM gate covers access start/completion, and
MMIO virtio interrupt delivery plus network socket readability also revoke it.
Existing device workers continue during ordinary pause. Pause alone reclaims no
RAM. Conditional offload requires writable shared file-backed RAM, an acknowledged
pause and an open device RAM gate; an already closed gate is an error so a repeated
call cannot reopen a prior offload's barrier. It tries to close the gate without
waiting for retained buffers, then rechecks the claimed epoch under the idle lock.
A revoked/expired/previously admitted lease or insufficient timer budget skips reclaim.
The gate is reopened on a lease denial; busy-device denial leaves it unchanged.
A denial retains pause; the owner continues monitoring wakes and resumes before delivery. Admission is linearized against wake/retire;
that short lock is released before backing I/O, keeping notifications serviceable.
Once admitted, native writeback/reclaim and caller-owned backing publication must
finish before resume opens the device gate. Wake does not interrupt that work or
unpark a claimed vCPU. A timer is an admission/wake deadline, not a writeback-time
bound. Errors require termination; this is not a crash-recovery protocol.

A controller must independently service `wait_guest_idle`, wake on expiration or
external activity, and resume its claimed pause. Waiting is bounded to 100 ms and
shortens to the armed deadline. The pvisor runner uses a separate notification
socket/thread for this; its control socket remains the only transition path.
This is a cooperative protocol (ABI v2 single CPU; ABI v3 two CPUs as below),
not a security proof about arbitrary
kernels or a hard real-time timer guarantee. An accepted no-timer handoff remains
valid until revocation. A revoked epoch is never renewed. The native runner
exchanges independent 500 ms heartbeats; three seconds of controller silence,
EOF or malformed control messages terminate the runner instead of leaving an
unmanaged pause. Health checks do not resume a healthy VM.
The offload regression cases passed the focused Linux tests on 2026-10-17.
The pvisor `vm_reasoning_rounds` engineering probe exercised repeated offload,
timer/network revocation and stream delivery with the matching single-vCPU
Linux/KVM firmware. Actual reclaim was observed, together with timer delays
when wake raced with admitted writeback; this does not establish hard-real-time
wake behavior, production density or support for other platforms.

Host-owned filesystem reads also expose `pending_host_reads`. READ (at most
1 MiB per response) and read-only OPEN may detach their captured descriptor plan
only after all RAM views are dropped. The backend continues into Host-owned
buffers; completion revokes the handoff before reacquiring the RAM gate and
publishing the response/used ring. Read-only OPEN includes baseline fingerprint
fetches. Write/copy-up and kill-privilege OPEN retain their original path. This
is not whole-device suspension or a bound on cache/process memory. Optional
2 ms rescue scans defer while a handoff is probed/offered/claimed; real queue
kicks, completions and external network events retain their normal wake paths.

### Host-selected idle maintenance and reclaim budget

`VmConfiguration::guest_idle_handoff_with_policy(disable_proactive_compaction,
offload_minimum)` enables the same restricted profile. The existing no-argument
method uses `false` and one second. A true flag adds the maintained Linux kernel's
native `sysctl.vm.compaction_proactiveness=0` boot parameter before init starts.
It disables proactive kcompactd polling, not demand-driven compaction. No Agent
header, guest program change or new idle PIO ABI is required. Other/custom
firmware must support the sysctl; this is configuration, not attestation or a
restriction on privileged guest changes. High-order allocation latency may grow.

The minimum must be strictly greater than 2 ms and at most 24 hours. Under the
idle lock, after acquiring transition/VMM locks and closing the device RAM gate,
reclaim requires strictly more remaining real timer budget than the minimum.
No-timer offers bypass only this duration check. Short budgets reopen the gate,
keep the same claimed pause/deadline and increment `offload_deadline_skips` in
`GuestIdleStatus`; `offload_minimum_ns` records the configured threshold. Skips do
not admit RAM writeback. Expiry and external events remain independently latched.
This minimum is a conservative admission policy, not an I/O latency upper bound;
slow writeback can still overrun a longer accepted deadline.

`GuestIdleStatus.offer_sequence` identifies the accepted PIO OUT by its boot-local
ordinal, including preceding rejected offers. It stays available after wake and
retirement and is cleared on a new arm. This observation-only field correlates
optional firmware timer diagnostics with the Host epoch. It grants no control
permission and does not alter ABI-v2 payloads or interrupt checks. Old serialized
statuses without the field deserialize with `None`; notification semantics are
otherwise unchanged.

### Optional offload decision diagnostics

`PVISOR_DIAG_OFFLOAD=1` additionally emits `pvisor-memory-phase` stderr records
for each backed RAM region's `msync`, `madvise` and file-cache advice. Offsets,
lengths, completion flags, monotonic elapsed times and wall timestamps separate
writeback from mapping/cache reclamation. The same syscall ordering, gate,
publication and resume requirements apply; diagnostics neither cancel nor
subdivide admitted reclaim. A failed phase records `complete=false` on unwind.

Engineering runs may set Host-only `PVISOR_DIAG_OFFLOAD=1` before runner startup.
Structured `pvisor-offload-diagnostic` stderr records contain the exact admission
epoch, offer ordinal, remaining budget, minimum, rejection/admission reason and
native reclaim duration. Device-gate rejection is separate. Disabled by default;
stderr is diagnostic I/O and may perturb timing, so compare equally instrumented
runs. No records authorize a transition. `PVISOR_DIAG_GUEST_PSI=0|1` explicitly
adds `psi=0|1` only to a fresh idle-profile guest command line for engineering A/B.
Unset preserves the normal kernel default; other values fail boot configuration.
Disabling PSI removes pressure accounting/triggers and is not a default policy.

The idle profile enables the maintained PSI quiescence and timestamped replay
patches. Pressure accounting, registered triggers, real timers and external wakes
remain active; unsupported or ambiguous cases keep normal aggregation. See
[firmware contracts and regression tests](../../fw/README.md#psi-idle-restart-quiescence).

### Atomic resume and next idle acquisition

`GuestIdleControl::resume_and_arm_guest_idle(old_epoch, maximum)` requires a
paused VM and its matching retired claim. Under the native transition lock it
clears the old claim, creates a fresh bounded acquisition and resumes devices
and vCPU without ordinary resume clearing the new arm. The ACK returns the new
epoch; the caller must own notification/retirement before release. Validation
failure has no effect; resume failure revokes acquisition, poisons control and
requires termination. A fresh guest PIO offer and pending-interrupt check remain
mandatory. Stale retirement cannot affect the next epoch. The acquisition timeout
is still at most one second; accepted offers retain actual timer/event wake.
Offload minimum, cooldown ownership, PSI firmware and Agent interfaces are unchanged.
Optional `PVISOR_DIAG_IDLE=1` emits epoch/offer-linked transition/probe diagnostics;
release-begin precedes native release but is not an exact KVM_RUN observation.

### Proven-empty TX watchdog checks

The restricted idle profile now passes `pvisor_watchdog_defer=1` to maintained
firmware patch 0055. Host-only `PVISOR_DIAG_WATCHDOG_IDLE_DEFER=0|1` selects a
same-firmware engineering A/B; invalid values fail configuration. No Agent,
model protocol, PIO ABI, PSI setting, offload minimum or cooldown is changed.

The guest can park a future watchdog check only at authenticated idle entry,
with one possible CPU, no stopped/frozen TX queues, no qdisc work and an explicit
virtio driver proof of zero outstanding descriptors. Unreclaimed completions
still count as outstanding. The original timer is restored on all handoff return
paths before interrupts/tasks run, including rejected offers; it is never renewed
with a fresh timeout. All RX, TX completion, TCP, application and other device
wakes retain their paths. Other devices/unknown states keep their watchdogs.
This is conditional guest maintenance scheduling controlled by Host policy,
not Host execution of the guest network stack. See [firmware contracts and tests](../../fw/README.md#conditional-watchdog-deferral-at-idle-handoff).

### Fixed dual-vCPU idle and offload profile

The idle builder accepts one or two vCPUs on Linux x86-64/KVM. Two CPUs negotiate
ABI v3; old firmware never authorizes a dual-CPU offer. The VMM records a separate
probe anchor and timer per CPU. Each completed PIO parks only its issuing CPU;
a partial handoff is never permission to pause the VM. In the opt-in dual profile,
CPUs may report idle before Host arms a model wait. The VMM retains these standby
witnesses instead of letting an early CPU fall into an unobserved KVM halt. Real
timers, pending IPIs and external events release standby CPUs without requiring
a controller or an active acquisition. Standby never authorizes whole-VM pause.

Arming keeps still-parked CPUs and their original deadlines, clears incomplete
probes and all validation tickets, and requires both CPUs to recheck interrupts
under the new epoch. Acquisition expiry still releases the partial rendezvous;
new standby reports cannot reuse that expired epoch. The single-vCPU ABI-v2
path, memory reclaim/pager and the KVM ENOMEM workaround are unchanged.

After both CPUs park, both vCPU threads re-read KVM pending events and LAPIC IRR
under an epoch/generation ticket before the VMM publishes an offer. This catches
IPIs sent while the peer was still running. Before publication, an interrupt
releases the whole partial rendezvous and invalidates its validation generation;
a fresh rendezvous may retry within the original acquisition deadline. After
publication, interrupts revoke the entire lease. The earliest finite deadline governs the VM; only
two explicit no-timer reports permit an event-only wait. Device events invalidate
partial and complete handoffs. Claimed handoffs stay parked through a racing wake
until explicit serialized resume, including resume-and-rearm. Host fault detection
is unchanged. Partial-park interrupt polling is bounded to the existing 1 ms host
wait tick; it does not run guest code or discard pending interrupts.

Dual-CPU optional RAM reclaim uses the same acknowledged all-vCPU pause,
nonblocking device RAM gate closure and backing writeback/discard path as one CPU.
Admission rechecks the claimed epoch, both parked/checked masks and the earliest
CPU deadline against the existing offload minimum (default one second). A wake
before admission skips reclaim; after admission, it is latched while both CPUs
stay paused until writeback/publication completes and serialized resume reopens
the device gate. Repeated reclaim in the same epoch is denied. The existing
cooldown, failure termination and unsupported backing/pager/device checks remain.
Normal PSI and TX-watchdog paths remain:
the Host does not set single-CPU maintenance flags or the diagnostic PSI-disable
selector for this profile, and the firmware retains its single-possible-CPU guards.
CPU topology changes and more than two configured CPUs are outside this profile.
`PVISOR_DIAG_IDLE=1` records parked/checked masks, rendezvous generation and
per-CPU remaining timer budgets alongside the existing whole-VM epoch.

### Overlay root inode references

Native overlay path resolution borrows the root inode without acquiring a lookup
reference. Metadata, xattr and open/release paths must not forget that borrowed
reference, including on errors. Non-root lookup references retain their existing
release semantics. Repeated root operations must leave subsequent child lookups,
creation and rename usable; Linux regressions cover these lifetimes without a VM.

### Rootless Linux passthrough ownership

Plain writable shares map guest-root CREATE and CHOWN requests to the invoking
host UID/GID when the server cannot switch identities. This permits managed
volume initialization without host root privileges. Native host ownership remains
visible; arbitrary unmapped owners still fail rather than silently losing metadata.
Overlay-backed image files use their separate virtual metadata contract.
In that mode Linux CHOWN updates the upper inode's virtual identity without
changing host ownership. Guest root may assign arbitrary virtual owners; other
callers must own the file, retain its UID and retain its group or select their
primary group. Linux idmapped FUSE's omitted-credential sentinel delegates guest
authorization to the VFS, which checks SETATTR before sending the request.
Supplementary-group changes with explicit credentials are not supported by this path.
Copy-up preserves the immutable lower, hardlinks observe the same identity,
and CHOWN clears regular-file setuid/setgid bits.
Linux image overlays keep guest CREATE/MKDIR/CHMOD modes in the existing virtual
metadata, including `000` and guest umask/setgid inheritance. Their private host
regular files remain owner-readable/writable and directories owner-traversable,
so a guest-root cold read does not accidentally fail on the host's DAC checks.
Guest VFS/access checks still use the requested virtual mode and reject other
guest users. Plain host shares and non-virtual stages retain native permissions.

Linux native host-root overlays (apply target `/`, exactly one lower `/`) also
explicitly select Core's private backing before root metadata initialization.
This fixes rootless serving of host roots/copied directories such as UID 0 mode
0555 without changing guest-visible ownership or permissions. The upper root
persists `user.pvisor.private_backing=1`; copied directories/files stay owned by
the host server with 0700/0600, while override_stat retains logical identity.
Repeated initialization and snapshot reopening retain that identity, including
an empty upper; unmarked existing nonempty backing is not implicitly converted.
Legacy unmarked native host-root snapshot restore requires migration outside this
path and fails rather than silently changing saved identities. Other native
image/host FUSE defaults and the public `api` boundary are unchanged.

The existing virtual CREATE/MKDIR/CHMOD path retains guest mode, umask, setgid
and ownership checks. Guest xattr operations cannot read, list, overwrite or
remove the two private metadata controls in virtual mode. Guest VFS/access still
enforces logical DAC; private host-owner access is not guest write authority.
Review/apply consumes logical metadata and filters control xattrs; raw backing
snapshots must preserve both physical metadata and controls (see overlay-core's
README). Symlink and special-file ownership retains existing native limitations.

### Unix/vsock connection retirement

Terminated Unix/vsock proxies retain their existing five-second protocol-id
tombstones, but release their host socket immediately after removing its polling
registration. Descriptor-number reuse cannot delete another connection's poll
entry. Late credits/responses cannot reactivate a retired socket. Half-close
still retains the socket until terminal release, so pending responses can drain.
High request churn therefore does not retain one open fd per completed request
for the tombstone interval; process descriptor limits are unchanged.

Connected Unix proxies keep the host socket nonblocking. Unwritten bytes stay
in one ordered queue per connection, bounded by its existing advertised 8 MiB
credit window. Only writes accepted by the host socket advance the credit
counter. Writability drains the queue without waiting on the peer, and a guest
write shutdown is forwarded after the queue drains.

### Two Rust native guests over vsock

On Linux x86_64/KVM, the ignored `native_vsock_peer` hardware test wires two
independent VMM processes to the same private Unix stream path using
`VmConfiguration::vsock_port`: the server publishes a listener and the client
connects to it. Both applications use `AF_VSOCK`; neither VM has virtio-net.
The host path is outside both guest roots and no userspace relay is needed.
The test holds the first connection unread while a second connection completes
a 256-byte echo and transfers 1 MiB in each direction. It then drains and
verifies the first connection's 4 MiB payload. This is not an `AF_INET` fast
path, a routable peer network, or a performance test.

From the repository root, build the native kernel with `mise run kernel build`,
then use the absolute bundle path it prints:

```sh
mkdir -p target
cc -O2 -Wall -Wextra -Werror -static pvisor-kernel/tests/vsock_peer.c -o target/vsock-peer-guest
PVISOR_CASE_VSOCK_PEER_GUEST="$PWD/target/vsock-peer-guest" \
PVISOR_BUILD_NATIVE_KERNEL_BUNDLE=/absolute/path/to/bundle \
  mise run test -- pvisor-vm -- --test native_vsock_peer --run-ignored only --nocapture
```

### Experimental direct IPv4 stream

The Linux x86_64/KVM Rust native hardware probe can connect a single
preconfigured IPv4 tuple across two VM processes. Applications at both ends use
ordinary `AF_INET` stream sockets. A matching client uses the existing IPv4 port
allocator to reserve the configured source port; a matching server uses its
ordinary `AF_INET` listener for both packet and direct connections. The direct
connection is established over the internal virtio stream before `connect()`
reports success. It carries neither a TCP handshake nor TCP payload frames.
Routes absent from the diagnostic configuration continue to use TCP.

The launcher opts in with `PVISOR_DIAG_NATIVE_DIRECT_INET=listen,<local>,<peer>`
or `connect,<local>,<peer>`, using private `IPv4:port` endpoints on both sides.
It must explicitly pair VMMs at reserved virtio stream port `0x50564950` using
one fresh host Unix socket path per pair, outside both guest roots and in a
private directory. The Rust kernel keeps this port private to the transport;
applications cannot open it as an `AF_VSOCK` endpoint. The caller must use
mirrored IPv4 tuples and avoid reusing the Unix socket path across instance
generations. This is a diagnostic, not an OverlayNet policy or discovery
integration: one active connection, exact bind address only, and no claim of
TCP-specific option fidelity. A matching route never falls back to TCP when
the peer is unavailable.

Build the updated native kernel, then run the probes using the bundle path:

```sh
mkdir -p target
cc -O2 -Wall -Wextra -Werror -static pvisor-kernel/tests/inet_peer.c -o target/inet-peer-guest
PVISOR_CASE_INET_PEER_GUEST="$PWD/target/inet-peer-guest" \
PVISOR_BUILD_NATIVE_KERNEL_BUNDLE=/absolute/path/to/bundle \
  mise run test -- pvisor-vm -- --test native_vsock_peer --run-ignored only -E 'test(native_inet_peer)'
```

The probes check address reporting, nonblocking connect with `epoll` and
`SO_ERROR`, a request followed by write-half-close and a reply, listener
refusal, and zero emitted bytes on either virtio-net device.

#### Shared-ring data path

On Linux x86_64/KVM, set `PVISOR_DIAG_NATIVE_DIRECT_RING` in both paired VMMs
to the same caller-owned, new zero-filled `memfd` (an absolute `/proc/<pid>/fd/<n>`
path works). The fd must be writable, exactly 2 MiB plus one 4 KiB page, and
sealed against growing, shrinking, and adding seals. The VMM maps a dedicated
KVM memory slot at 4 GiB outside guest RAM. A conflicting RAM or device mapping
rejects startup. The launcher must keep both the Unix path and the memfd private
to the pair and allocate fresh ones for any new pair or VM generation.

One `AF_INET` connection uses two 1 MiB rings, one in each direction. Guest
kernels copy payload through the rings; the existing internal virtio stream
carries only connection setup and disconnect events.
The VMM rejects guest payload submissions on that control stream. Both
applications use `AF_INET` regardless of workload. The guest kernel copies
between the application buffer and the ring without a staging buffer.
This diagnostic shares the ring pages with both guests: enable it only for a
trusted pair. The ring is single-use per boot; it is not a multi-tenant,
restartable, or snapshot-capable peer fabric.

Use the `inet_peer.c` build above and run:

```sh
PVISOR_CASE_INET_PEER_GUEST="$PWD/target/inet-peer-guest" \
PVISOR_BUILD_NATIVE_KERNEL_BUNDLE=/absolute/path/to/bundle \
  mise run test -- pvisor-vm -- --test native_vsock_peer --run-ignored only -E 'test(native_inet_shared_ring)'
```

The test forces `EAGAIN` at 1 MiB while the peer is not reading, then verifies
more than 3 MiB in each direction with vectored I/O, ring wraparound,
`MSG_PEEK`, write-half-close, and both the cursors and payload in the shared
backing file.

The VMMs automatically pair the doorbells by the shared memfd's device and
inode, over a one-shot same-UID Unix rendezvous. The launcher does not pass
eventfds. KVM routes each guest's doorbell write directly to the other guest's
interrupt. The client waits up to five seconds for the listener's offer;
missing or already paired offers fail startup without a notification fallback.
Shared ring requires the in-kernel irqchip and no DAX/device memory windows.

### Framed virtio-net transport

The connected stream is configured with `O_NONBLOCK` before the backend is
published, preserving its other status flags. Setup failure aborts backend
creation. Cloned descriptors share this status; callers must not reset it.
This also prevents Darwin stream sends from blocking on a full buffer, where
`MSG_DONTWAIT` alone is insufficient. Backpressure tests use bounded I/O, and
the maximum-frame receive fixture writes concurrently rather than relying on
the host's default socket capacity.

The Unix-stream backend retains a bounded read-ahead buffer (at most 65,566
bytes) across RX calls. Incomplete length prefixes and payloads return without
blocking the device worker; coalesced frames are parsed from the same read.
Zero/oversized lengths and truncated EOF fail closed without growing the buffer
or spinning. The four-byte big-endian framing and public network API are unchanged.

RX checks the negotiated event index before interrupting a guest that is already
polling. A deferred frame completed after queue replenishment also participates
in notification. Queue kicks are armed when a deferred frame needs buffers, with
the standard availability recheck closing the race after rearming. Private tests
cover bytewise stream fragmentation, coalescing/compaction, maximum frames, EOF,
notification suppression and deferred completion. Linux/KVM real-guest peer
experiments are described in the [archived peer manual](https://github.com/DeepLink-org/pvisor/blob/555e750105e8072e0b85030dfb36226c66dae206/benchmark/peer/README.md); HVF performance requires
separate measurement.

Stream TX gathers at most 32 already-available frames into one `sendmsg`.
Reusable owned buffers retain each frame independently (each at most 65,562
bytes including the virtio header); guest RAM is copied before publishing its
used descriptor, and no RAM lease survives socket backpressure. A byte cursor
preserves partial prefixes, payloads and frame boundaries. Pending batches finish
before accepting another batch; EAGAIN resumes on socket writability without
waiting to fill a batch. Malformed TX descriptors complete without emitting wire
bytes. Datagram and TAP backend TX retain their existing per-frame paths.

## 启动耗时诊断

`PVISOR_STARTUP_PROFILE=1` 默认关闭，启用时向 stderr 写出 schema=1 的
`pvisor-startup-profile` JSON 行。保持现有内核初始化/复制记录，新增：
`vm.runtime_configure`、`vm.build`、`vm.ready_callback`、`vm.start_worker`，以及
VMM 的 payload 校验/选择、guest memory 创建与内核加载、hypervisor/CPU/legacy device
构建、通用设备、virtio-fs、剩余设备、boot system/restore、boot prefault、vCPU 启动。
`vm.build` 包含内部 `vmm.*`，各阶段成功结束为 `ok`，失败/展开保留 `unknown`，
不记录 guest 参数、环境或文件内容，不改变 API 或 guest 协议。

每条记录标识 PID 和 `epoch=vm-runtime`；时钟起点是本进程首次 VM profile，不能
直接与宿主 runtime、frontend 或 guest 时钟对齐。阶段间日志写入的成本不归入下一阶段，
外层 span 仍包含内层日志成本。诊断会扰动启动，重叠阶段不能相加；未启用时不采集时钟。
这些阶段覆盖 VMM 准备，guest/application Ready 必须通过独立输出 observer 确认。
采集和汇总见 [启动诊断工具](../../benchmark/startup/startup_profile.py)。

## Linux compressed RAM session shutdown

After all legitimate mapped and file consumers close, dropping the RAM mount
explicitly wakes and joins its FUSE serving thread. Copies inherited into
unrelated mount namespaces do not extend the serving lifetime. Active-use
writeback and generation publication are unchanged. macOS retains its existing
shutdown path. The ignored namespace-retention regression test requires Linux
FUSE and permitted user/mount namespaces; run it explicitly on a suitable host.

### Protected workspace seed normalization

`SnapshotState::prepare_protected_workspace_seed` removes only redundant
single-lower target/baseline aliases in a private snapshot copy, preserving the
effective audit baseline and observation behavior. Distinct targets, private-root
overlap, copied hard-link topology and writable saved lower handles are refused.
Failure leaves the original state unchanged. The coordinator must independently
verify a clean captured upper, pin the complete immutable lower, enforce runner
read-only access and retain apply protection for the restored stage lifetime.
This method grants no apply authority; ordinary shared-lower validation is unchanged.
The subsequent existing rebinding validates saved inode/content identities and
keeps upper/work/journal private. No snapshot wire schema is changed.

### Authenticated anonymous-zero snapshot RAM

Linux local indexed Raw restore can derive full 64 KiB zero extents from the
already authenticated block index. The runtime FUSE view contains only nonzero
blocks; it is a virtual view, not another RAM file. Nonzero reads retain block
SHA-256 verification and use an independent O_DIRECT descriptor to avoid source
file readahead into zero ranges. Unsupported direct I/O fails explicitly. Capture,
publication checks, durable Raw format, filesystem apply and isolation are unchanged.

`MachineRestore.ram_extents` is caller-authenticated runtime geometry. Empty uses
the original file. A nonempty plan covers logical RAM exactly with aligned zero
and contiguous compact-file extents. The VM reserves the original memory regions,
keeps zeros private anonymous, and maps nonzero runs MAP_PRIVATE inside them before
exposing guest memory; KVM memory-slot topology is unchanged. Invalid plans fail
before mapping. Nonzero COW writes and anonymous writes remain branch-private.
Local indexed Raw with a short block tail, no zero blocks, or more than 8192 runs,
node-owned views, compressed snapshots and other platforms retain their previous
path. This optimization does not enable offload on restored COW memory and does
not promise a measured total-memory saving before workload validation.

## Shared VM API contracts and Windows directory rename

Windows directory rename updates cached paths for the directory and all
known descendants, retaining inode IDs and lookup counts. A native
regression checks nested inodes and a no-op rename; the shared guest workload
checks the directory move. Full POSIX rename/open-unlinked semantics on Windows
remain unverified.

`tests/vm_api_contract.py` drives the test-only `vm_api_case` example through
the public API with the same static Linux workload on KVM, HVF and WHP.
Product CLI coverage remains in the container and Session suites. Windows CI
retains the existing WHP API smoke. See the [platform matrix](../../docs/src/en/reference/platforms.md)
for supported features, inputs and results.

## Snapshot allocation regression measurements

The shared-RAM capture regression synchronizes source fixture writes before and
after capture's allocation comparison, so delayed filesystem allocation is not
attributed to capture. Byte contents, file offsets, unchanged source allocation
and sparse destination checks remain enforced. KVM entry-failure diagnostics
distinguish the host CPU returned by KVM from the runtime's vCPU ID; entry
failures remain fatal.

## Apple Silicon 的空闲页实际释放

这条实验路径默认关闭。仅在创建 VM 前为宿主 VMM 进程设置
`PVISOR_GUEST_RECLAIM=1` 才启用；未设置、`0` 或其他值均沿用原来的
`MADV_FREE` 建议，不创建这条路径的延迟报告队列，不执行 HVF 重映射。
开关在 VM 的 RAM gate 注册时读取，运行中修改环境变量不改变既有 VM。
它不启用 guest allocator preload；后者仍须显式配置 `process.allocator_reclaim`。

启用后，普通匿名私有 RAM 的 virtio-balloon free-page reporting 通过事件循环中的
映射事务处理。设备先保留描述符链，不提交 used ring；回调返回、释放设备租约后，
运行时复用同一个控制锁暂停全部 vCPU，并通过 RAM gate 排空设备访问。只对报告
范围内完整的宿主页解除 HVF GPA 映射，用 MAP_FIXED 匿名零映射替换原 HVA，再建立
HVF 映射。HVA 所有权和地址保持不变，空闲页不复制、不写回。事务完成并恢复运行后
才确认报告，guest 在此之前不能复用这些页。

这条实验路径不使用 MADV_FREE_REUSABLE 的 reusable 账本标记，也不只依赖
MADV_FREE 建议：新零映射会实际丢弃原驻留/压缩页面，guest 后续访问按需分配并正常
计费。相邻/重叠报告先合并，不跨 RAM region；范围溢出、越界或跨 region 的报告
保守拒绝。未被完整报告的 16 KiB 宿主页边缘不会被改动。

文件/COW backing、不可变内核/设备窗口、启用 RAM preparation/cold pager 或去重
advice 的实例保留原有所有权策略，不进入匿名零映射替换。设备忙时通过已有事件
通知重试，预算两秒；持续暂停/繁忙则跳过本次 advisory discard 并归还报告，避免
无限占住 guest 空闲页。不添加轮询线程或空闲定时器。HVF unmap、零映射替换或 remap
中途失败会终止独立 runner，绝不继续执行部分变更的映射。Linux 的既有 discard
策略不变；建议调用失败现在有日志。

工程验证及 64/256 MiB 整个 VMM 的 footprint/RSS 对照见
[allocator reclaim 实验](../../benchmark/memory/README.md#pid-1-allocator-reclaim-and-whole-vmm-memory)。

VM MKDIR delegates directory namespace publication to Core's `create_dir_with`.
Deleting and recreating a lower directory keeps its old children hidden through
LOOKUP, GETATTR, READDIRPLUS and reopening the backing. Recreation takes exclusive
namespace admission through opacity/identity publication; fresh directories keep
disjoint-parent creation concurrency. Native security contexts, guest ownership,
umask and setgid handling stay in the adapter. No guest entry is published by the
creating request until Core completes directory initialization.

For a same-host live fork, the VM owner captures branch state on Linux x86-64.
The caller retains the RAM backing, binds each child's filesystem and guest
control listener, and starts each child through the live-fork restore path.
The caller must keep the immutable filesystem projection available to each child.

`machine_restore_with_branch_offload` configures a Linux x86-64 restored
VM with an exclusive sparse delta. Under the CPU and device barrier, offload
classifies private pages, saves them before replacing the mappings, synchronizes
previously mapped delta pages and drops resident mappings. The shared snapshot
remains read-only. If the branch would exceed 4,096 delta runs, offload copies
the smallest one- or two-page gaps within each RAM region until the runs fit.
Padding across all offloads is limited to 10% of the non-padding delta pages.
The backing-byte counters include these copied pages. If the limits cannot be
met, offload fails before writing new pages. On transition failure the runner
must terminate.


On Linux x86-64 a restored branch can use a physical page pool together with
its private offload delta. The scanner admits resident anonymous CoW pages and
rechecks ownership and contents under the CPU/device barrier before remapping.
The pool keeps clean shared mappings valid across offload. Rewritten shared
pages enter the branch delta on offload. Delta-backed pages are excluded from
subsequent scans. Compressed pools and external fault handlers are unsupported
in this profile.

## Linux vCPU scheduler enrollment

`VmConfiguration::require_pvisor_fair` opts an individual VM into the attached
Linux policy before boot. Each new KVM vCPU thread enrolls itself before its
startup acknowledgement and checks its effective class and the pinned scheduler
generation. VMM and I/O workers are not changed. The default path does not read
scheduler sysfs. Enrollment rejects non-default policies, legacy CPU controllers
and visible finite cgroup-v2 CPU quotas. Use a dedicated uncapped node: the VMM
cannot enforce limits hidden above its cgroup namespace or limits added later.
Policy removal after boot is subject to normal Linux fallback.
