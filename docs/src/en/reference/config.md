# Configuration files

Save a working command as TOML to reuse its settings locally, in CI, and in batch sessions. Start with the local example below: it keeps output in a Stage so you can inspect it before writing changes back to the project.

Use the [CLI reference](cli.md) for command-line options and the [policy reference](policy.md) for file and network rules.

## Configuration entry points available today

`--config` reads TOML `RunConfig`; `--spec` reads resolved JSON `RunSpec`. They are different formats. Run files are explicit inputs; a project `run.toml` is not auto-loaded. Workspace `policy.toml` is automatic; see [policy fields](policy.md).

This host task writes a staged result outside the project and captures stdio:

```toml
filesystem = "sandbox"

[run]
executor = "host"
command = ["/bin/sh", "-c", "printf 'ready\n' > result.txt"]
timeout_ms = 30000
stdio = "capture"

[overlayfs]
stage = "../stage-config-001"
max_size = 67108864

[overlaynet]
mode = "proxy"
policy = "deny"
```

```bash
pvisor spawn --config run.toml
pvisor status --review ../stage-config-001
pvisor inspect ../stage-config-001 -- cat result.txt
```

Proxy deny applies to traffic reaching the proxy; this example does not establish mandatory offline execution. Add `--overlaynet-deny-all` to block ordinary egress through a mandatory boundary. Staging and filesystem sandboxing are independent.

## Experimental feature settings {#features}

Use boolean values under `[features]` in an explicitly loaded Run configuration:

```toml
[run]
executor = "vm"
command = ["/bin/sleep", "10"]

[features]
workload-aware-memory-offloading = true
```

`features.workload-aware-memory-offloading` defaults to `false` and enables EXP-001 M0 native VM observation. It requires a VM executor on Linux x86_64/KVM or Apple Silicon macOS/HVF; automatic offload is not implemented and HVF runtime validation remains outstanding. Unknown feature keys and non-boolean values reject loading.

`--feature workload-aware-memory-offloading` enables the feature after configuration merging, including when the configured value is `false`. Omission preserves the configured value. Feature settings are passed explicitly to the native runner and retained with the saved Run configuration. `pvisor feature` lists registry defaults and current CLI enables without loading this file. See [feature commands](cli.md#features).

## Daemon configuration {#daemon}

`pvisor-daemon serve` accepts command-line settings, not this native `RunConfig` TOML or resolved `RunSpec`. Set `OPEN_SANDBOX_API_KEY` to a protected secret of at least 32 bytes. See [daemon startup](../guides/daemon/index.md#install).

| Option | Default / meaning |
| --- | --- |
| `--images-dir PATH` | Required: trusted directory of local `<key>.json` manifests |
| `--images-max-bytes N` | Optional soft target for the prepared image store; automatic GC reclaims unreferenced data and never deletes referenced templates |
| `--cgroup-root PATH` | Required: writable delegated cgroup v2 with CPU/memory/PID enabled and `cgroup.kill` |
| `--listen ADDRESS` | `127.0.0.1:8080` |
| `--public-endpoint HOST:PORT` | Externally routed authority without scheme/path; required behind a proxy and for wildcard/port-zero listeners |
| `--state PATH` | `.pvisor/daemon`; resolves to canonical runtime state. Use a short absolute private path, e.g. `/run/user/1000/pvd` |
| `--max-sandboxes N` | 32 local sandboxes |
| `--cpu-millis N` | 4000; sum of admitted hard CPU limits, thousandths of one CPU |
| `--memory-bytes N` | 8589934592; sum of admitted hard memory limits, not node-wide physical memory |
| `--max-timeout-seconds N` | 86400; maximum creation TTL, configurable from 60 seconds to one year |
| `--memory-pool` | Off by default; enable daemon-owned detached pool; reserve host memory outside sandbox admission |

Old `[controller]`, `[[workers]]`, Worker profiles and Cluster task JSON are not daemon inputs. The Rust cache client remains independent; node runtime protocols have no daemon acquire/release adapter. NativeRuntime is VM-only; checkpoint/fork, stage/apply, global DAG and distributed lease APIs are absent.

`serve` constructs NativeRuntime with the required `--images-dir` and `--cgroup-root` options. Cargo links `pvisor`/`pvisor-core`, and synchronous internal VM dispatch runs before argument parsing or Tokio. The hidden supervisor command is implemented. Images/cgroup paths are canonicalized; relative state resolves against the startup working directory and runtime state is canonicalized. Use short absolute paths in deployments and keep them unchanged on restart.

Keep all runtime paths absolute and unchanged on daemon restart. Per-sandbox `control.sock` must be shorter than 104 bytes; vsock Unix sockets also have path limits. `/run/user/1000/pvd` is a short state example, not a promise of persistence across logout/reboot. VMs cannot survive host reboot.

## Field navigation (current implementation)

| TOML path | Type/default | CLI / purpose |
| --- | --- | --- |
| `features.workload-aware-memory-offloading` | Boolean, `false` | `--feature workload-aware-memory-offloading`; native VM observation |
| `features.pvisor-fair` | Boolean, `false` | `--feature pvisor-fair`; require the active `pvisor_fair` scheduler for this Linux VM's vCPUs |
| `filesystem` | `host` (default) / `sandbox` | `--filesystem`; top-level string, not a `[filesystem]` table |
| `run.executor` | `host` (default) / `container` / `vm` | `--executor` |
| `run.command` | String array, empty | Command after `--`; required to execute |
| `run.agent` | String, `agent` | `--name` |
| `run.timeout_ms` | Optional integer, milliseconds | `--timeout` takes duration strings |
| `run.stdio` | `inherit` / `capture` | `--stdio` |
| `run.policy` | `observe` / `enforce` | `--strict` requests mandatory admission |
| `run.inherit_env` / `run.pass_env` | Boolean / string array | CLI command adapters and safe rules resolve inheritance again; TOML alone does not prove credential projection |
| `run.resource_limits` | Optional integer budgets | `memory_bytes`, `processes`, `cpu_time_ms`, `open_files`, `file_size_bytes`; check effective evidence |
| `overlayfs.stage` / `max_size` | Optional path / bytes | `--stage` / `--overlayfs-max-size`; an overlayfs table requests staging |
| `overlayfs.mount` / `access` | Arrays of tables | `--mount` / `--access`; [file policy](../guides/policies/files.md) defines grammar |
| `overlaynet` | Mode, policy and rules | `mode` defaults to `auto`, `listen` to `127.0.0.1:19081`, `policy` to `public` |
| `gateway` | Optional capture/routes | Default mode `off`; capture requires Gateway feature |
| `record.destination` | Optional path | `--record-destination`; file or directory |
| `policies.session/workspace/user` | Policy layers | Strictest intersection |
| `container` | OCI settings | Default runtime `runc`, network `host`; image or rootfs |
| `vm` | VM settings | `memory_mib = 2048`, `cpus = 2`; macOS requires Linux rootfs/image |

Definitions come from `crates/pvisor/src/config.rs`. Internally resolved and `serde(skip)` fields are not configuration interfaces.

## Overrides and common mistakes

- Explicit CLI scalars replace config values; the command replaces `run.command`.
- Repeated list options generally replace the configured list. `--mount` replaces the entire mount list; `--access` appends; `--clear-access` clears preset/config rules.
- `--safe` presets sit between config and explicit CLI and clear configured pass_env; explicit `--pass-env` then applies.
- Unknown fields reject loading. Use `filesystem = "sandbox"`, not `[filesystem] mode = "sandbox"`.
- There is no general config-directory-relative path guarantee. Start from the intended workspace and use absolute paths across environments.


`[vm].memory_pool` selects an experimental external pool socket, unset by default. CLI uses `--vm-memory-pool SOCKET`; Rust SDK uses `VmSettings.memory_pool`. Linux negotiates physical-page sharing or sealed compressed objects; compressed mode requires kernel-fault userfaultfd and retains local recovery after service loss. Apple Silicon retains its legacy remote pool. See [daemon pool modes](../guides/daemon/index.md#memory-pool).

## Fields in commonly used groups {#settings}

### Run and resource limits

`[run].command` is a string array without automatic shell expansion. For pipes or redirection, explicitly use `/bin/sh -c`. Defaults are `executor = "host"`, `stdio = "inherit"`, `policy = "observe"`, and no `timeout_ms`.

`[run.resource_limits]` accepts the following optional integers. Omitting a field requests no limit for that dimension in the configuration.

| Field | Unit | CLI |
| --- | --- | --- |
| `memory_bytes` | Bytes | `--memory` |
| `processes` | Process/thread count | `--max-processes` |
| `cpu_time_ms` | Milliseconds of CPU time | `--max-cpu-time` |
| `open_files` | File descriptor count | `--max-open-files` |
| `file_size_bytes` | Bytes per file | `--max-file-size` |

Enforcement depends on the executor. Check requested, effective, mechanisms, and limitations under `resources` after execution. CPU time and wall-time timeout are separate settings.

### Files and networking

`[overlayfs].mount` and `access` are arrays of tables. Mount entries have `source`, optional `target`, and required `access`; access rules have `path` and `level`. Levels are `deny`, `read`, `warn`, `stage`, and `write`. See [File policies](../guides/policies/files.md) for usage.

`[overlaynet].mode` accepts `auto`, `off`, or `proxy`; `policy` accepts `public`, `deny`, or `allowlist`. `allow` is an array of destination strings; `rules`, `deny`, and `limits` are structured table arrays. Lists default to empty. See [Policy fields](policy.md) for port, transport, and address rules.

### Container and VM

| Table | Fields and defaults |
| --- | --- |
| `container` | `runtime = "runc"`, `image = ""`, `network = "host"`, `read_only_rootfs = false`, `mounts = []` |
| Optional `container` fields | `rootfs`, `pvisor_binary`, `platform`, `workdir`, `user` |
| Each `container.mounts` entry | `source`, `target`, `read_only = false` |
| `vm` | `memory_mib = 2048`, `cpus = 2`, `rootfs_immutable = false`, `ram_compression = false`, `cold_ram_compression = false`, `ram_dedup = false` |
| Optional `vm` fields | `rootfs`, `prepared_rootfs`, `image`, `image_store`, `library_dir`, `control_socket`, `ram_backing`, `memory_pool`, `node_socket`, `snapshot_filesystem_pool` |

`container.platform` accepts `linux-amd64` or `linux-arm64` as an optional native host architecture assertion. Matching values are accepted; cross-architecture values are rejected even with a prepared `container.rootfs`. Host and VM configurations reject a configured platform. It does not enable emulation. See [container setup](../guides/executors/container.md). `container.network` accepts `host`, `bridge`, or `none`, but `bridge` is currently rejected without implemented CNI support.

#### VM control and memory overrides {#vm-control-memory}

All control/memory fields have CLI equivalents; see the [option table](cli.md#vm-memory-options).
`--vm-ram-compression`, `--vm-cold-ram-compression` and `--vm-ram-dedup`
accept bare flags (`true`) or `=true` / `=false`. Omitted flags preserve TOML
values; explicit `=false` disables a configured `true`. Only true boolean
options infer VM execution, while explicit control/backing/pool/node paths
also select VM when `--executor` is omitted. Set `[run].executor = "vm"`
when relying on TOML memory settings; a `[vm]` table alone is not an executor
selection. A configured `control_socket` also selects VM through the CLI, but
never overrides an explicit non-VM executor, which is rejected for this setting.

For debugging a live VM with dedup enabled and a fixed control path:

```toml
[run]
executor = "vm"
command = ["/bin/sleep", "600"]

[vm]
control_socket = "/tmp/pvisor-host-1000/ctrl.sock"
ram_compression = false
cold_ram_compression = false
ram_dedup = true
```

```bash
install -d -m 0700 /tmp/pvisor-host-1000
pvisor spawn --config vm-control.toml
pvisor spawn --config vm-control.toml --vm-ram-dedup=false
```

Save the TOML as `vm-control.toml`; run the commands sequentially after the
previous Execution releases its socket. This Linux example assumes effective UID
`1000`; substitute your effective UID and canonical `/tmp` (usually
`/private/tmp` on macOS). `vm.control_socket` is an optional host-only debug
creation path, unset by default. When omitted, the owner binds
`/tmp/pvisor-host-<effective-UID>/sessions/<session-id>/<execution-id>/control.sock`
and publishes its address and identity in the Session's `live_control` record before
executor startup, clearing it at terminal state. Both CLI and embedded custom
paths must stay inside that canonical authority root. Existing parent directories
are checked individually for the same UID, no symlinks and exactly `0700`.
Sockets are `0600`; existing paths are never overwritten. Executors exclude the
whole authority root from guests, including host-rootfs VMs.

[Normal live VM commands](cli.md#vm-instance-control) discover the owner from the
Session record without copying an address from startup output: `status SESSION`,
`suspend SESSION --vm-pause` / `--vm-offload` (optional `--vm-ram-file PATH`), and
`resume SESSION`. `--vm-socket PATH` is a debug override requiring `--vm-session-id`
and `--vm-execution-id`; see [owner control limits](../design/architecture.md#host-limits)
for its current cancellation limitation. These command-local options follow the
supported command and are not `[vm]` fields. `ctrl` is not a compatibility alias.
Live `resume` (including `--vm-load`) continues the same Execution, without snapshot
restart or eager RAM prefaulting. Ordinary stopped-Session resume restores a sealed
checkpoint. Non-VM controls are unsupported.

`--vm-node-socket SOCKET` overrides `vm.node_socket`;
`--vm-snapshot-filesystem-pool DIR` overrides `vm.snapshot_filesystem_pool`.
Omitted path flags preserve config. The snapshot pool must be host-owned,
outside VM-writable roots and snapshot stores, and on the Session's volume; its
Linux x86_64 no-network profile is not general VM snapshot support. The local
cold pager's single option enables both reclaim and compression, not independent
toggles. It conflicts with backing/FUSE compression, dedup, external pools,
snapshot capture/restore, snapshot filesystem pools and whole-VM offload.
Dedup conflicts with both compression modes and external pools. Linux external
pools select physical sharing or sealed compression as described above. Conflicts
apply to the merged config, not just CLI flags.

VM memory is measured in MiB and CPU count is a positive integer. `ram_backing` retains a RAM file; `ram_compression` enables the corresponding compressed backing. Compressed backing and shared pools on macOS have additional FUSE requirements; see [Memory-sharing proof of concept](../design/memory-optimization/proof-of-concept.md).

`[vm].cold_ram_compression = true` (`VmSettings.cold_ram_compression`) enables
experimental Linux x86_64 instance-local live compression when using the VM
executor; `--vm-cold-ram-compression` also selects that executor. It defaults to
`false` and uses private anonymous RAM, without a live backing file, FUSE or an
external service. It is distinct from `ram_compression`. Kernel-fault
userfaultfd syscall or `/dev/userfaultfd` authority is required; compiled support
is not permission and missing authority fails startup without fallback or global
sysctl changes. Admission rejects `ram_backing`, `ram_compression`, `ram_dedup`,
`snapshot_filesystem_pool`, snapshot capture/restore and whole-VM offload;
Instance-local compression rejects `memory_pool` and `PVISOR_EXPERIMENTAL_MEMORY_POOL`; external sealed compression is a separate store selection.
See [local compression](../design/memory-optimization/compression-local.md) for
ACL commands, mapping/build restrictions, bounded budgets and validated refaults.
This is ongoing guest-independent eviction/refault probing, not ordinary pause
or a read-access heat detector, and does not promise production density.

`[vm].ram_dedup = true` requests best-effort host RAM dedup advice when using the VM executor; `--vm-ram-dedup` also selects that executor. It conflicts with `memory_pool`, `ram_compression`, `cold_ram_compression` and `PVISOR_EXPERIMENTAL_MEMORY_POOL`. Linux advice targets ordinary private anonymous RAM and restored private COW mappings; live `MAP_SHARED` RAM is skipped without conversion. macOS reports unsupported for otherwise eligible mappings. The runner reports installation to stderr and continues on advice failure; `accepted_bytes` is not merged bytes, savings or proof that scanning is enabled. No global KSM settings or services change. Review [deduplication boundaries and sharing risks](../design/memory-optimization/deduplication.md#direction) before opting in.

`[vm].snapshot_filesystem_pool` opts into immutable lower references during native capture of initial and restored VMs, including the first capture of different VMs. After the first seal, the live control connection retains verified owners; subsequent captures authenticate complete original lowers and reuse their sealed pool trees without broader runner access. Native callers should use an absolute host-owned path on the same volume as Session stores, outside all VM-writable roots and snapshot stores. The first miss creates one pool copy per immutable id; concurrent misses serialize per id and hits create no temporary lower copies. Opt-in native v5 snapshots retain private file contents as independently owned 64 KiB compressed frames, reusing unchanged content; restores rebuild private writable inodes with complete metadata and hard-link topology. Live frame owners survive parent retirement/GC. Sealing checks decoded-content identities before compression, fully verifies pool hits and encodes only misses; this also applies to full compressed RAM sealing. Native capture encodes authenticated frozen private roots directly, without an intermediate private-tree copy; import, restore and suspended artifact export never open their recorded original paths. Complete data validation remains; latency/density benefits require measurement. This profile excludes networking, shared memory pools, ordinary and live cold RAM compression, and explicit RAM backing. Retain the pool with its Session stores or export complete snapshots.

### Sealed rootfs {#prepared-rootfs}

`vm.prepared_rootfs` selects a physical base durably retained by
`SnapshotStore::prepare_rootfs`. Set `[run] executor = "vm"`, provide `store` in
`[vm.prepared_rootfs]`, and put the prepared result's `id` in
`[vm.prepared_rootfs.base]`. The paired CLI overrides are
`--rootfs-base-store STORE --rootfs-base ID`; see the
[sealed-rootfs commands](cli.md#prepared-rootfs).

Initial preparation copies and fully verifies a quiescent, independent Linux
rootfs. On reuse, the Session owner and `VmExecutor::new` authenticate small
records, the seal and persistent pin, retaining a GC lease throughout execution
without copying or auditing the whole tree. If `rootfs` is also present, it must
exactly match the authenticated base. `image` and non-VM executors are rejected.
This source currently rejects execution checkpoint capture and restore;
workspace logical checkpoints remain independent. Keep the store independent of the workspace, stage,
writable mounts and VM backing/control paths. There is currently no prepared-entry
removal API: the pin survives process exit and GC. External store edits are
unsupported.

This selector authenticates physical ownership of the rootfs lower; the workspace
remains live by default. Ordinary paths and OCI/lazy projections retain their existing
declarations; `rootfs_immutable` still controls only apply restrictions.
On Linux x86_64, a fresh native launch with an
authenticated prepared rootfs automatically requests read-only FLUSH elimination
for that native child when the host environment omits
`PVISOR_VM_FS_READONLY_FLUSH_ELISION`; explicit `0` preserves the original
behavior. Older guests and fds that do not meet local Immutable read-only eligibility retain the
original FLUSH. SDK calls without a selected and authenticated prepared rootfs
(including calls supplying only a `with_rootfs_base` owner), and macOS retain their
previous FLUSH behavior when the variable is absent. This selector does not enable
negative caching, WB or DAX. Measure preparation separately from
execution performance.

### Sealed workspace {#prepared-workspace}

`overlayfs.prepared_workspace` selects a fixed generation durably retained by
the workspace catalog, using `store` and `base.id`. The paired CLI overrides are
`--workspace-base-store STORE --workspace-base ID`; see the
[sealed-workspace commands](cli.md#prepared-workspace). Rootfs and workspace
reuse the same selector shape but authenticate their own purpose-specific
catalogs; their records cannot substitute for each other.

This source requires prepared rootfs, a native VM, a fresh stage and one
workspace lower. Reads use the selected snapshot, while the stage/apply target
remains an independent live project. Apply checks the snapshot baseline for
selected written paths and retains host conflicts. Later host edits do not
enter the current Run's snapshot read view; this does not provide serializable checks
over the entire read set. `apply --target`, compose, JSON `--spec`, non-VM
executors, logical workspace checkpoint fork/restore and execution checkpoint
capture/restore are unsupported. Creating and reading workspace checkpoints
remain independently available.

Keep the two stores independent of each other and outside the project, stage,
guest-visible paths and writable VM backing/control paths. Initial preparation
copies and fully verifies the source. Subsequent authentication reads small
records and holds leases without sealing it again. Persistent pins survive
command exit and GC; external store edits are unsupported. This field inherits
the [scoped prepared-rootfs read-only FLUSH default](#prepared-rootfs). On Linux,
Rust native guests automatically reuse immutable data for eligible lower files
without this selector, including in mixed workspaces. This does not enable
negative caching, WB or DAX, or change live directory visibility. Explicit
`PVISOR_VM_FS_READONLY_FLUSH_ELISION=0` preserves the original FLUSH. Measure
preparation costs separately from execution time.

### Capture and recording

`[gateway]` defaults to `mode = "off"`; capture uses `capture`. Other defaults are `admin_listen = "127.0.0.1:9876"`, `level = "dialogue"`, `session_header = "x-pvisor-session-id"`, `debug = false`, `routes = []`. The optional `profile` currently accepts `zcode-bigmodel`; `zcode_builtin_config` points to that integration's configuration. Configure routes and capture levels using the [Gateway guide](../guides/capture.md).

`[record].destination` is an optional path. Gateway model-traffic records and Trace Event journals have different responsibilities; retain the artifacts you need as described in [Sessions and storage](../concepts/sessions.md).

## Complete configuration field reference {#all-fields}

Each row names a serialized field, its Rust type, its raw TOML/SDK default, and its purpose. `Option<T>` means optional; TOML omits the key instead of writing `null`. `Vec<T>` means an array; structs use tables. `required` applies when creating an array entry. Defaults shown here precede CLI presets and resolution.

`network_rule`, `bandwidth_limit`, `policy_layer`, and `network_layer` below are reusable entry shapes, not literal top-level TOML tables. Use network rules inside `overlaynet.rules`, `overlaynet.deny`, or a scoped network layer; limits inside their `limits` arrays. Each of `policies.session`, `policies.workspace`, and `policies.user` uses `policy_layer`.

Field names and types are checked against the Rust serde structures during the documentation build. Defaults and CLI behavior are reviewed separately; the coverage check does not replace that review.

<!-- config-fields:start -->
| TOML path / entry field | Rust type | Default | Purpose |
| --- | --- | --- | --- |
| `features` | `crate::features::FeatureSettings` | `{}` | Runtime experimental feature settings |
| `features.workload-aware-memory-offloading` | `bool` | `false` | EXP-001 M0 native VM observation; `--feature workload-aware-memory-offloading` enables |
| `features.pvisor-fair` | `bool` | `unset` | Omitted when false. When true, require vCPU enrollment at startup; does not install or load a host scheduler |
| `run` | `RunSettings` | `{}` | Command and process settings |
| `container` | `ContainerSettings` | `{}` | OCI executor settings; used when selected |
| `vm` | `VmSettings` | `{}` | VM executor settings |
| `filesystem` | `FilesystemMode` | `"host"` | `host` or `sandbox`; access control independent of staging |
| `overlayfs` | `Option<OverlayFsSettings>` | `unset` | Omitted: direct writes; even an empty table requests staging |
| `overlaynet` | `OverlayNetSettings` | `{}` | Network driver and base policy |
| `gateway` | `GatewaySettings` | `{}` | Model capture and routing |
| `record` | `RecordSettings` | `{}` | Trace Event journal destination |
| `policies` | `pvisor_core::SessionPolicies` | `{}` | Additional session, workspace and user restrictions |
| `run.agent` | `String` | `"agent"` | `--name`; CLI derives command name when left at default |
| `run.executor` | `RunExecutorKind` | `"host"` | `--executor`: host, container, vm |
| `run.profile` | `pvisor_core::RunProfile` | `"default"` | `default` or `safe`; safe requests sandbox admission and the CLI safe preset, without implying non-bypassable selective proxy networking |
| `run.timeout_ms` | `Option<u64>` | `unset` | Wall time in ms; `--timeout 30s` |
| `run.stdio` | `RunStdio` | `"inherit"` | inherit or capture; `--stdio` |
| `run.policy` | `RunPolicy` | `"observe"` | observe or enforce; `--strict` selects enforce |
| `run.inherit_env` | `bool` | `true` | Raw TOML/SDK default; CLI sets true only for command basename codex |
| `run.pass_env` | `Vec<String>` | `[]` | Environment names; `--pass-env KEY` replaces the list |
| `run.filesystem` | `Vec<FilesystemCapability>` | `[]` | Host capabilities outside the workspace; entry fields below |
| `run.resource_limits` | `ResourceLimits` | `{}` | Requested limits; compare effective values in the Bundle |
| `run.command` | `Vec<String>` | `[]` | Argument vector; command after `--` replaces it; no shell expansion |
| `container.runtime` | `PathBuf` | `"runc"` | OCI runtime executable; `--container-runtime` |
| `container.image` | `String` | `""` | OCI image reference; `--container-image` |
| `container.rootfs` | `Option<PathBuf>` | `unset` | Prepared rootfs instead of image; `--container-rootfs` |
| `container.pvisor_binary` | `Option<PathBuf>` | `unset` | Legacy field accepted but ignored; `--container-pvisor-binary` |
| `container.platform` | `Option<ContainerPlatform>` | `unset` | Native architecture assertion: linux-amd64 or linux-arm64; container only; `--container-platform` |
| `container.network` | `ContainerNetwork` | `"host"` | host, bridge, none; `--container-network` |
| `container.workdir` | `Option<PathBuf>` | `unset` | Container cwd when no Run cwd is mounted; `--container-workdir` |
| `container.user` | `Option<String>` | `unset` | uid, uid:gid, or name; `--container-user` |
| `container.read_only_rootfs` | `bool` | `false` | Read-only image root; `--container-read-only-rootfs` |
| `container.mounts` | `Vec<ContainerMount>` | `[]` | Bind mounts; repeated `--container-mount` replaces list |
| `container.mounts[].source` | `PathBuf` | `required` | Host path |
| `container.mounts[].target` | `PathBuf` | `required` | Container path |
| `container.mounts[].read_only` | `bool` | `false` | Read-only bind mount |
| `vm.control_socket` | `Option<PathBuf>` | `unset` | Host-only live Execution endpoint; default automatic private socket; existing same-UID 0700 parent and new path required; `--vm-control-socket` |
| `vm.ram_backing` | `Option<PathBuf>` | `unset` | New RAM backing path; existing files rejected; `--vm-ram-backing` |
| `vm.ram_compression` | `bool` | `false` | Seekable compressed backing; `--vm-ram-compression` |
| `vm.cold_ram_compression` | `bool` | `false` | Experimental Linux x86_64 local live pager; kernel-fault userfaultfd authority required; no FUSE/pool; `--vm-cold-ram-compression` selects VM |
| `vm.ram_dedup` | `bool` | `false` | Opt-in best-effort host RAM dedup advice; `--vm-ram-dedup` selects VM; conflicts with memory pool/compression; accepted advice is not savings |
| `vm.memory_pool` | `Option<PathBuf>` | `unset` | Experimental Linux physical/sealed-compressed or macOS legacy pool socket; `--vm-memory-pool` |
| `vm.snapshot_filesystem_pool` | `Option<PathBuf>` | `unset` | Host-owned immutable snapshot lower pool; Linux x86-64 no-network private-RAM profile; `--vm-snapshot-filesystem-pool` |
| `vm.node_socket` | `Option<PathBuf>` | `unset` | Same-host node resource socket; restored shared read-only RAM stays pinned until native VM exit; `--vm-node-socket` |
| `vm.rootfs` | `Option<PathBuf>` | `unset` | Linux directory; CLI defaults to host `/` on Linux; `--rootfs` |
| `vm.prepared_rootfs` | `Option<PreparedRootfs>` | `unset` | Durable sealed-rootfs selector; VM only; omitted keeps previous behavior |
| `vm.prepared_rootfs.store` | `PathBuf` | `unset` | Required when selected; private SnapshotStore, resolved from execution caller cwd and persisted canonically; `--rootfs-base-store` |
| `vm.prepared_rootfs.base` | `BaseReference` | `unset` | Required when selected; base identity durably pinned by the store |
| `vm.prepared_rootfs.base.id` | `String` | `unset` | Required when selected; 64 lowercase hexadecimal SHA-256 seal identity; `--rootfs-base` |
| `vm.image` | `Option<String>` | `unset` | OCI image instead of a rootfs directory; `--rootfs IMAGE` |
| `vm.image_store` | `Option<PathBuf>` | `unset` | OCI cache path; `--vm-image-store` |
| `vm.rootfs_immutable` | `bool` | `false` | Reject applying changes into the rootfs lower |
| `vm.library_dir` | `Option<PathBuf>` | `unset` | Firmware directory; musl embeds firmware and rejects it; `--vm-library-dir` |
| `vm.memory_mib` | `u32` | `2048` | Guest RAM in MiB; CLI `--memory` also sets a process budget |
| `vm.cpus` | `u16` | `2` | vCPU count; `--cpu` |
| `overlayfs.mount` | `Vec<FilesystemMount>` | `[]` | Unified mounts; repeated `--mount` replaces list |
| `overlayfs.access` | `Vec<FilesystemAccessRule>` | `[]` | Access rules; repeated `--access` appends; `--clear-access` clears |
| `overlayfs.stage` | `Option<PathBuf>` | `unset` | New durable Stage outside project; `--stage` |
| `overlayfs.prepared_workspace` | `Option<PreparedBase>` | `unset` | Sealed-workspace selector; requires prepared rootfs, a fresh native VM stage and an independent live apply target |
| `overlayfs.prepared_workspace.store` | `PathBuf` | `unset` | Required when selected; independent private SnapshotStore, workspace catalog authenticated at execution; `--workspace-base-store` |
| `overlayfs.prepared_workspace.base` | `BaseReference` | `unset` | Required when selected; base identity durably pinned by the workspace catalog |
| `overlayfs.prepared_workspace.base.id` | `String` | `unset` | Required when selected; 64 lowercase hexadecimal SHA-256 seal identity; `--workspace-base` |
| `overlayfs.durability` | `pvisor_core::overlay::StageDurability` | `"checkpoint"` | `checkpoint`, `strict`, or `ephemeral`; `--stage-durability`; ephemeral skips durable completion and rejects apply/checkpoint/reuse |
| `overlayfs.recording` | `pvisor_core::overlay::StageRecording` | `"on"` | `on` or `off`; `--stage-recording`; off requires a fresh ephemeral stage and omits observation journals/fingerprints/preimages; normal I/O and explicit fsync remain |
| `overlayfs.max_size` | `Option<u64>` | `unset` | Aggregate staged bytes; `--overlayfs-max-size` |
| `overlayfs.mount[].source` | `PathBuf` | `required` | Host source path |
| `overlayfs.mount[].target` | `Option<PathBuf>` | `unset` | Agent-visible mount path; normalization supplies it when omitted |
| `overlayfs.mount[].access` | `FilesystemAccessLevel` | `required` | deny, read, warn, stage, write |
| `overlayfs.access[].path` | `String` | `required` | Agent-visible path/rule; use the file policy guide grammar |
| `overlayfs.access[].level` | `FilesystemAccessLevel` | `required` | deny, read, warn, stage, write |
| `overlaynet.mode` | `OverlayNetMode` | `"auto"` | auto, off, proxy; `--overlaynet`; auto uses smoltcp in VM |
| `overlaynet.listen` | `String` | `"127.0.0.1:19081"` | Proxy address; CLI chooses a free port for this default; `--overlaynet-listen` |
| `overlaynet.policy` | `OverlayNetPolicy` | `"public"` | public, deny, allowlist; `--overlaynet-policy` |
| `overlaynet.allow` | `Vec<String>` | `[]` | Legacy destination string grants; prefer structured rules |
| `overlaynet.rules` | `Vec<NetworkAccessRule>` | `[]` | Structured grants; network_rule fields below; `--overlaynet-rule` replaces |
| `overlaynet.deny` | `Vec<NetworkAccessRule>` | `[]` | Structured denials; `--overlaynet-deny` replaces |
| `overlaynet.limits` | `Vec<NetworkBandwidthLimit>` | `[]` | Bandwidth entries; bandwidth_limit fields below; `--overlaynet-limit` replaces |
| `overlaynet.peers` | `Option<PeerNetworkSettings>` | `unset` | Explicit same-host VM network membership; requires auto mode and unrestricted policy |
| `gateway.mode` | `GatewayMode` | `"off"` | off or capture; `--gateway-mode` |
| `gateway.profile` | `Option<GatewayProfile>` | `unset` | zcode-bigmodel; `--gateway-profile` selects capture |
| `gateway.zcode_builtin_config` | `Option<PathBuf>` | `unset` | Zcode integration configuration path |
| `gateway.admin_listen` | `String` | `"127.0.0.1:9876"` | Admin address; CLI chooses a free port for this default; `--gateway-admin-listen` |
| `gateway.level` | `CaptureLevel` | `"dialogue"` | summary, dialogue, full; `--gateway-level` |
| `gateway.session_header` | `String` | `"x-pvisor-session-id"` | Session correlation header; `--gateway-session-header` |
| `gateway.debug` | `bool` | `false` | Gateway debugging; `--gateway-debug` |
| `gateway.routes` | `Vec<ModelRoute>` | `[]` | Model route entries; `--gateway-route` replaces list |
| `record.destination` | `Option<PathBuf>` | `unset` | Trace Event file/directory; `--record-destination` |
| `run.resource_limits.memory_bytes` | `Option<u64>` | `unset` | Bytes; `--memory` |
| `run.resource_limits.processes` | `Option<u64>` | `unset` | Process/thread count; `--max-processes` |
| `run.resource_limits.cpu_time_ms` | `Option<u64>` | `unset` | CPU milliseconds; `--max-cpu-time`; distinct from wall timeout |
| `run.resource_limits.open_files` | `Option<u64>` | `unset` | File descriptors; `--max-open-files` |
| `run.resource_limits.file_size_bytes` | `Option<u64>` | `unset` | Bytes per file; `--max-file-size` |
| `run.filesystem[].path` | `String` | `required` | Host path outside the staged project |
| `run.filesystem[].access` | `FilesystemAccess` | `required` | read or read_write |
| `network_rule.host` | `String` | `required` | Hostname, wildcard suffix, IP or CIDR; no URL scheme |
| `network_rule.ports` | `Vec<u16>` | `[]` | Port numbers 1–65535; empty means all ports |
| `network_rule.transports` | `Vec<NetworkTransport>` | `[]` | http, https, tcp_tunnel; empty means all transports |
| `network_rule.allow_private_ips` | `bool` | `false` | Allow hostname resolution to private/loopback addresses |
| `bandwidth_limit.host` | `Option<String>` | `unset` | Omitted matches every intercepted destination |
| `bandwidth_limit.port` | `Option<u16>` | `unset` | Omitted matches every port |
| `bandwidth_limit.bytes_per_second` | `u64` | `required` | Positive byte rate; matching limits stack |
| `gateway.routes[].name` | `String` | `required` | Model pattern: exact, prefix*, *suffix, * |
| `gateway.routes[].provider` | `Option<String>` | `unset` | openai, anthropic, gemini, vertex, bedrock, azure, copilot, custom |
| `gateway.routes[].upstream` | `Option<String>` | `unset` | Upstream API base including prefix, e.g. /v1 |
| `gateway.routes[].upstream_anthropic` | `Option<String>` | `unset` | Anthropic API base; falls back to upstream |
| `gateway.routes[].api_key_env` | `Option<String>` | `unset` | Host variable name holding a key; avoids a literal in TOML |
| `gateway.routes[].api_key` | `Option<String>` | `unset` | Literal upstream key; configuration must be kept private |
| `gateway.routes[].forward` | `Option<String>` | `unset` | Exact route name to forward to; rewrites model |
| `policies.session` | `PolicyLayer` | `{}` | This Session's additional policy layer |
| `policies.workspace` | `PolicyLayer` | `{}` | Explicit layer or defaults from .pvisor/policy.toml |
| `policies.user` | `PolicyLayer` | `{}` | Explicit layer or defaults from user configuration |
| `policy_layer.network` | `Option<NetworkPolicyLayer>` | `unset` | Optional network_layer table; absent adds no scoped constraint |
| `policy_layer.filesystem` | `Option<FileAccessPolicy>` | `unset` | Optional deny/warn/allow glob arrays; see policy reference |
| `network_layer.default_action` | `Option<NetworkDefaultAction>` | `unset` | allow or deny; absent denies unmatched targets when this layer exists |
| `network_layer.allow` | `Vec<NetworkAccessRule>` | `[]` | network_rule grant entries |
| `network_layer.deny` | `Vec<NetworkAccessRule>` | `[]` | network_rule denials; deny wins |
| `network_layer.limits` | `Vec<NetworkBandwidthLimit>` | `[]` | bandwidth_limit entries |
<!-- config-fields:end -->
