# PolicyVisor (pVisor)

OCI registry requests and token realms require HTTPS. A plain-HTTP blob
redirect is denied unless the target host and optional port are listed in
`PVISOR_OCI_INSECURE_BLOB_HOSTS`; the redirect must also leave the original
endpoint, the HTTP client drops credentials on cross-host redirects and the
bytes are digest-verified. An empty allowlist denies every plaintext redirect.
Unsafe token realms are rejected before attaching credentials or dispatching a
request.

Workspace snapshots distinguish Run storage by a versioned lease marker, not
by the `lease.lock` filename. Acquisition writes the marker before native work;
interrupted marker writes can be retried under the same exclusive lock. Legacy
empty leases require a valid Run record bound to that directory for exclusion.
Opening an initialized legacy Run preserves its lease bytes, permissions and timestamps.
Ordinary project locks and symbolic links remain in the snapshot. The marker
identifies internal storage; it is not authority against another same-UID process.


Guest launch/control/exit contracts come from `pvisor_guest::api`. Host code
uses `GuestValidation` for admission; executable command construction stays in
the guest supervisor.

Linux aarch64 builds retain common filesystem-snapshot records and VM control
framing. Native VM checkpoint/restore and its raw-RAM readiness channel remain
limited to their existing backend profiles; compiling these common records
does not enable ARM KVM capture/restore. Rust native kernel selection and
workload limitations are documented in `../../pvisor-kernel/README.md`.

Network data-plane callers use `pvisor_overlaynet::api` and its declared traits;
policy records remain owned by `pvisor_core::network`.

**Run a coding agent in a staged workspace, review its file changes, and apply
only what you keep.**

PolicyVisor (pVisor) manages execution for Agent CLIs, scripts, and automation
commands. The **p** stands for **Policy**: connect requested capabilities,
effective runtime controls, and reviewable results.

Owns one Session, its internal Run record and Executions, capability admission,
filesystem Effects, and execution placement. It is an embeddable library, not
an application frontend. The host CLI (`pvisor`) lives in
[`pvisor-cli`](../pvisor-cli/README.md). The runtime can
place Sessions on host, native OCI container, and `pvisor-vm` executors while preserving one
Run contract.
It is not an Agent framework, an OCI runtime, or an operating system.

OverlayFS, OverlayNet, Gateway, and AgentCtl are pVisor runtime drivers.

For Linux safe Host Sessions, live workspace mounts that would sit under a
projected HOME or XDG state root use a private temporary mount directory.
Session records and staged writes remain in their configured storage.

### Session authority capacity

Every persisted Session is bounded to the reader's 64 MiB limit; an oversized
replacement leaves the previous authority intact. Task capture/reuse, resume,
fork and store admissions reserve 64 KiB for lifecycle recovery plus 64 KiB per
unresolved capture before dispatching native work. New work reports
`SESSION_CAPACITY` when this budget is exhausted; existing request identities
remain retained. Capture error receipts retain at most 4096 Unicode characters;
the caller still receives the original error. Capacity refusal does not erase
idempotency receipts or prevent recording an already accepted result.

### Backend capability admission

`RunExecutor::capability_plan` declares request-dependent installation intent.
Custom executors default to their descriptor's explicit plan; wrappers delegate
this method to retain a wrapped backend's controls. Isolation labels do not
imply Seatbelt or a Linux network namespace. Completion observations still require
successful installation evidence, independently of admission.

Linux Landlock-only confines filesystem access on the host view and creates no
network namespace. Requests requiring network isolation (including deny-all)
are rejected before workload launch, including in audit mode. Ambient or
cooperative proxy traffic retains host network access; use the full rootless
or VM backend for non-bypassable network controls.

### Host process-group cleanup

Host process-group teardown observes leader exit with `waitid(WNOWAIT)` and
keeps that child unreaped through TERM/grace/KILL, then reaps it. The reserved
leader PID prevents a cached PGID from being reused by an unrelated group while
cleanup still signals it. An already reaped or mismatched child cannot authorize
a group signal. Exit observation preserves exit codes, signals, stdin EOF and
the existing exit/cancel/deadline priority. Linux checks `/proc` for live group
members once the leader is a zombie, including the thread count when a main
thread has exited before its workers; macOS uses libproc's group census and
process states. A zombie-only group receives its final KILL without consuming
the grace. Unknown process state retains the configured grace (2 seconds by
default). The leader stays unreaped through that final signal. Other Unix
platforms retain the group-existence check. Descendants that leave
the group still require the existing namespace/cgroup boundary.

### Live Host Session exec

Linux filesystem-isolated Host Sessions create a private exec broker inside
their original PID namespace. Authenticated owner requests start additional
processes under the existing mount/user/network namespaces, Landlock policy,
cwd, environment and limits. No host `nsenter` or relaunch is involved.
Workloads do not inherit the control descriptor. At most four exec jobs run
at once. Each has its own subreaper; disconnect cleans its descendants without
stopping the main workload. Main-workload exit ends the namespace and all jobs.
Paused, stopped, VM, non-Linux and Landlock-only Sessions are unsupported.
The Linux synthetic root uses `pivot_root` and detaches its inherited host
mount tree. A still-running sibling sandbox must not pin another Session's
FUSE mount and prevent independent stop/drop. Failure to establish this root
boundary aborts setup rather than falling back to chroot.

`SessionService::lifecycle_status` reports identity, execution phase and
`exec_supported` without traversing upper files, checkpoints or apply ledgers.
It omits inventory counts rather than inventing zero. Offline completion still
reads and validates the recorded Bundle; this is not an O(1) history index.
`pvisor-core` defines Operations, Events and cross-component contracts. This crate
owns Session lifecycle, scheduling, policy adaptation and execution. The
`pvisor-cli` application owns Session lifecycle commands, the per-Session owner
bootstrap, terminal/rendering code and companion discovery.
Cache storage, CacheClient and the optional node resource client remain runtime
components. `pvisor-daemon serve --cache` owns the server entry point.
Dockerfile builds have a separate, user-private RUN checkpoint cache under
`PVISOR_DOCKER_HOME/build-cache-v1`. Its identity includes the native base digest,
instruction prefix, in-scope arguments, selected COPY inputs, execution settings,
and preceding RUN output digests. Successful checkpoints are sealed OCI layers;
metadata-only publication reuses the sealed filesystem. Build-wide shared leases
and per-key exclusive locks coordinate concurrent builds with `builder prune`.
Pruning takes an exclusive lease, waits for builds, and never removes published
image pool data. This is not the shared image cache service. See the
[build command profile](../pvisor-cli/README.md#vm-isolated-image-builds-experimental)
for invalidation, cleanup controls and compatibility limits.
Native Sessions and Docker-style VM launches authenticate and negotiate a selected
RAM pool before constructing the VMM, then transfer that same owned session to
the pager. A dead or invalid pool rejects startup without booting a guest,
reconnecting, deleting its socket or replacing pool ownership. Pool loss after
VM entry still terminates dependent runners; it is not automatic recovery.
Container logs remain cumulative across restarts, while startup errors include
only the current generation's stderr (up to 32 KiB), not earlier workload or
pool-loss diagnostics. Attached start opens log descriptors under launch admission
before spawning the next generation and stops streaming at that generation's
completion boundary.
The detached container owner and VM process load their Session directly by its full ID
during startup. Both check the requested execution generation. The owner also checks
the starting phase under the store lock before supervising the VM.
Container stop-signal names/numbers use `pvisor-guest::control::parse_signal`,
shared with the Windows frontend; host signal numbering does not select the
Linux guest signal.
Compose service `stop_signal` overrides are validated before storage and retained
in the admitted container configuration, without rewriting image metadata. All container stop
paths use that override unless a caller explicitly supplies another signal.
Empty/null Compose values inherit the image default rather than the image
parser's legacy empty-spelling SIGTERM fallback.
Docker-style workloads use the generic guest's pipe/PTY output adapter rather
than inheriting exclusive-open virtio-console ports. Standard-stream path opens
therefore reach captured output instead of failing with EBUSY; PID 1 drains the
existing relays before reporting workload completion.
With `run -t` and no `-i`, all three workload descriptors use the PTY, but no
host-input attachment is opened. Non-TTY closed stdin still receives EOF.
Session commands use `pvisor`; `pvisor-daemon` owns cache and sandbox services and its optional
pool. Replay is a
Session frontend, not a runtime dependency. Cross-node placement and distributed scheduling
belong to external orchestrators, not this crate.
Guest injection uses the core `pvisor` execution runtime.

The private Agent adapter owns client compatibility policy, preset routes,
catalog schemas and client-specific proxy environment. Gateway configuration
keeps its serialized fields and public `GatewayProfile` contract. Execution
preparation passes the bound listener to the adapter without interpreting
provider profiles or catalogs. Catalog copies are Run-local; credentials,
installed catalogs and personal model selections remain client-owned.

The public lifecycle is a Session. `Session<Profile>` owns one stable identity,
current Execution, supervisor epoch and durable phase. `TaskProfile` retains
native execution/staging/checkpoint inputs; `docker::ContainerProfile` retains
the pinned image, writable environment and resource references.
Docker containers are not linked to a second Session: their compatibility
`Instance` values are derived snapshots of this aggregate.
`Session` retains durable continuation state;
`SessionService` coordinates lifecycle and workspace operations, and `SessionRun`
owns managed completion. Executors receive an `ExecutionContext` for the current
execution. Its `execution_id` changes across restored executions so stale replies
cannot affect a successor. Teardown releases live resources while retained stages
remain available for review, apply and drop.

### Task and container Session records

Managed tasks (including Host) and container instances use
schema 4 `session.json`, written/read by the same Session implementation.
These bounded private records use compact JSON. Offline status reconciles and
projects one freshly leased Session snapshot, without caching file authority or
carrying that snapshot into later mutations.
Repeated reads may reuse pure parsing of identical bytes for one task record of
at most 256 KiB. The current file, permissions, link count, byte bound and root
binding are still checked on every read; larger records are parsed without caching.
Container start/restart selects a new Execution while keeping Session identity;
automatic retries retain one owner epoch. Compose membership is resource
ownership metadata, not another lifecycle or the owner of health configuration.
Task checkpoint transitions remain private to their profile. Review/apply do not
become mandatory for ordinary container writable layers.

On Linux, a duplicate task checkpoint request watches for atomic replacement of
the Session record and rereads it under the execution lease. Notifications are
wakeups, not completion evidence; periodic reconciliation covers missed events.

Task and container profiles select their backend execution drivers, control
transports and storage roots. `execution-session-root.json` links a stage to
the Session root.

```mermaid
flowchart TD
    Entry[CLI / PVisor API] --> Session[Session: persistent state]
    Core[pvisor-core contracts and policies] -.-> Session
    Session --> Context[ExecutionContext: current execution]
    Context --> Executor[Host / OCI container / pvisor-vm]
    Context --> Drivers[OverlayFS / OverlayNet / optional Gateway]
    Session --> Records[Run record / Run Bundle / optional Event Journal]
    Records --> Review[status / inspect / apply / drop]
```

| Product area | Current responsibility |
| --- | --- |
| Run lifecycle | One logical `Run`, currently one `Execution` per execution, cancellation, deadlines, terminal publication, and parent lineage |
| Agent control | Host AgentCtl v2 for typed Session CLI authority; isolated optional Guest AgentCtl for client state, directives and cooperative quiescence |
| Capabilities | Models, tools, filesystem read/write, network, secrets, subprocess, and resources, with evidence recorded per dimension |
| Filesystem effects | Copy-on-write staging, classified review, logical checkpoint/fork, repeated selective apply, terminal apply/drop, and an apply ledger |
| Network and model access | Gateway capture plus OverlayNet policy; enforcement strength depends on executor and is never inferred from a product label |
| Execution placement | Host process, native OCI container executor, or `pvisor-vm` (Linux KVM / macOS HVF) using an OCI image, prepared rootfs, or Linux host rootfs |
| Evidence | Run Bundle, lifecycle events, capability enforcement, filesystem changes, network counters, AgentCtl observations, output, and artifact references |

With `--stage PATH`, the product loop is `RunSpec → admission → Execution →
RunResult + private Run Bundle + staged Effects → review/apply/drop`. Ordinary
host Sessions without staging write through to the workspace. `--safe`
retains the workspace stage in Session storage by default; `--stage PATH` selects
another location. HOME and VM rootfs writes have separate lifetimes; see
[staging and storage](../../docs/src/en/reference/cli.md#staging-and-storage).
Capture is a Gateway capability, not a second product.

Linux Host safe Sessions also support a stage inside the workspace (for example
`--stage ./experiment`). The stage and its merged backing remain hidden from
the staged workspace; Landlock grants the rebound workspace rather than a hidden
backing path. This does not expose Session management files or permit recursive
backing layouts.

New Executions use Run record schema 3, Bundle schema 6 and completion protocol 2.
Older readers reject these schemas instead of bypassing the completion check.
Schema-1 Run records and schema-4 Bundles remain readable with their legacy rules.
ExecutionContext durably prepares the Bundle and terminal Run projection, then atomically
publishes `completion.json` binding the typed result to the Bundle's BLAKE3 digest.
Only after that receipt commits does it publish the Completed fact and terminal
run event. An unconfirmed receipt suppresses both notifications and retains the
stage for reconciliation; a possibly committed receipt is never rewritten as a
failure after a lost acknowledgement. Identical receipt commits are idempotent;
a different result cannot replace one. Without retained storage, event publication
retains its existing failure semantics.

Completion publication errors preserve the observed workload state, exit code,
failure and timestamps. `RunResult.completion_error` separately identifies the
Run-projection/receipt/task phase and Rejected/Unknown publication; it never
permits rerunning the workload. No terminal fact/event is emitted after that
error, and the immutable Bundle/receipt is not rewritten. Managed Sessions remain
Unknown until leased receipt reconciliation. A visible matching receipt is not a
durability acknowledgement: identical commit retries and reconciliation perform
a new parent-directory barrier before claiming persistence success. Missing
receipts stay Unknown and do not authorize apply or workload retry. Executions
without retained storage omit this field too; omission alone is not durability.

Event delivery is separate from committed execution: rejected/unknown terminal
appends never replace a committed result or publish a contradictory terminal.
Post-commit audit gaps appear in the returned result's warnings, without rewriting
the immutable Bundle/receipt. They are not appended to the committed Bundle;
automatic event backfill after a crash is not implemented.
Readers reject missing/changed Bundles and
foreign Execution receipts. An offline Execution without a receipt is `Unknown`,
with its stage retained and workspace mutation refused. `status` reconciles stale
Run/Session projections under their metadata and Execution leases; it never takes a live
Execution's lease or infers success from owner death. Review and mutation readers
also validate completion after acquiring their own Execution lease; that lease is
not evidence of another live execution. Review returns a typed `ReviewUnavailable`
for uncommitted completion; corruption and unsupported schemas remain errors.
Legacy records without the
protocol marker retain their original read rules. This is local crash consistency,
not authentication against another process with unrestricted access as the host UID.
Session metadata lock waits are bounded to five seconds and preserve uncertain outcomes.
Publishing a sealed execution snapshot appends a new immutable object and can
coexist with readers restoring an earlier snapshot from the same store. Atomic
no-replace publication keeps partial objects invisible; live writer leases and
the shared store gate still exclude deletion and garbage collection. Readers
continue to pin the store against destructive operations until released.
Completion and Bundle reads reject symlinks/nonregular files and are capped at
64 MiB each. Very large captured results or file inventories can exceed this bound
and fail finalization while retaining the stage.
Readers reserve the bounded size reported by the opened file to avoid repeated
small reads and buffer growth. That size is only an allocation hint; a bounded
read and final length check still reject growth beyond the limit.
Each load, including after locking, opens current files and verifies the receipt's
protocol, record identity and Bundle digest. A process retains at most one pair of
receipt/Bundle BLAKE3 hashes and the validated Bundle's optional project scope to
reuse successful, deterministic Bundle semantic validation for identical bytes.
Every load compares the current record's scope against that exact-byte binding,
including absent scopes, without reopening or reparsing the Bundle. Changed bytes
require full validation; file metadata,
record projections, leases and authorization are never cached. This memo is neither
persisted nor shared between processes.

Local sandbox evidence comes from individual control installation receipts on a
parent-retained inode. The launcher unlinks its pathname and closes the descriptor
before workload execution. A ready marker or admission mechanism list cannot
substitute for these receipts.

An embedded Linux safe process with a prepared overlay must also supply its
workspace binding (`RunSpec.metadata["pvisor.workspace"]`) as an existing
directory. The CLI supplies this binding. A runtime-owned overlay mounted
directly at that workspace is projected as-is; a distinct merged mountpoint is
bound over the workspace inside the sandbox. In both layouts runtime preparation,
not caller-supplied implant metadata, supplies the actual mounted source.
An `OverlayHint` alone does not authorize binding the merged view over an
arbitrary host directory: a missing or invalid binding fails before launching
the workload, rather than silently running write-through. Explicit safe process
runs without an overlay may still write through to their declared workspace.
The Bundle's `filesystem_changes_staged` describes the retained stage state,
not a receipt proving that every process write was staged; confinement evidence
and explicitly writable capability roots are separate.

`RunSpec.runtime.profile` is the shared `RunProfile::{Default, Safe}` request.
Safe requires sandbox admission before workload start; its selective host network
proxy may still be cooperative. `PolicyMode::Enforce` independently requires
non-bypassable controls. Bundle `safe_profile_requested` comes from this typed
request. `RunConfig.run.profile = "safe"` selects the CLI preset.

`SessionService::apply_command(context, request)` is the only runtime Session
apply service. It separates read-only planning from execution; terminal interaction
and picker policy belong to the frontend, not the runtime. There is no compatibility
apply adapter or target-override execution path. The effects mutation response is
used only by drop (`Dropped` / `AlreadyDropped`).

`ApplyCommandRequest` contains `session: SessionSelection`, `rootfs: bool`,
`selection: ApplySelection`, `all: bool`, `dry_run: bool`, and
`expected_plan: Option<String>`. There is no `target` request field: destinations
come exclusively from the recorded project/system-root scope or the ordinary
workspace's existing owning overlay-target contract. Paths and globs
must be scope-relative without absolute paths or `..`. Execution needs `all` or a
positive path/include; `all` permits exclusions but not paths/includes. Empty and
exclude-only selections are permitted for picker preview, not implicit interactive
execution. Without `all` or positive paths/includes, preview only inventories
candidates: it never interprets an empty selection as an all-changes plan. Glob matching uses scope-relative coordinates before mapping to exact
root-overlay paths, retaining exclusions through dependency closure. Hardlink or
other dependencies cannot enlarge project authority or revive excluded paths.

Apply sources are Session IDs, stage directories or registered workspaces (including
the normal-workspace owning target). `last` and omitted selectors keep their
workspace-local resolution. An upper directory, any path inside it, or a symlink
alias into it is not an apply source, even if review/status can resolve that path.
Internal record files and merged/workspace child paths are not explicit apply
sources either. This admission check runs after resolution to form a structured
blocked response, but before mutation locks or target writes. The shared resolver
retains its wider compatibility for other commands.

The schema-1 `ApplyCommandResponse` is serializable JSON:

- `operation = "apply"`, `mode = "preview" | "execute"`, and
  `status = "ready" | "applied" | "no_changes" | "blocked" | "error"`;
  successful previews, including picker and zero-match previews, are `ready`;
- `source { session_id, stage, execution_id, generation }` pins the resolved Execution;
- `scope { kind, target }` identifies the `project` or `rootfs` authority (target
  may be null when authorization failed);
- `selected`, `required`, and `candidates` contain scope-relative `ChangeEntry`
  values; required dependencies are not presented as user-selected paths;
- `blockers` carries admission/planning failures, and
  `remaining { in_scope: Option<usize>, outside_scope: Option<usize> }` uses null
  when counts cannot be confirmed. Successful preview counts describe what would
  remain after the actual selected and required paths, not the starting inventory;
  candidate-only preview leaves the starting counts unchanged;
- `execution: Option<ApplyCommandExecution>` contains `apply_id`, `applied`,
  `recovery_required`, `ledger_confirmed`, and `error`. Counts come only from
  confirmed committed ledger intent, including when Run publication later fails.
  A typed apply failure retains its attempt ID and requires stage reconciliation
  even after Committed when backup cleanup remains. `ledger_confirmed` requires
  reading the matching record, never just the error's last-confirmed phase;
- `plan: Option<String>` is a confirmation token bound to source, generation,
  target identity, candidate inventory and upper contents. Preview a candidate
  universe, then submit explicit picker paths with its token. A changed plan
  returns blocked with the new preview rather than expanding the selection.

Rootstage project apply requires explicit launch-time opt-in: capture
`ProjectApplyScope::capture(root)` and serialize it into RunSpec metadata key
`pvisor.project_apply_scope`. Version 1 records an existing canonical absolute,
non-symlink, non-`/` directory plus its device/inode. The runtime validates it at
Execution preparation, requires its root to match the recorded workspace, persists
`RunRecord.project_apply_scope` and the same optional
field in the completion-bound Run Bundle, and compares that binding on reads even
when Bundle semantic validation was memoized. Workspace/cwd does not grant
rootstage project apply authority. A replaced root or symlink ancestor fails closed.

Only rootstage project apply uses OverlayCore's scoped boundary API: the original
`/` overlay, upper, preimages and schema-3 root-coordinate ledger remain in place;
no subtree is copied into a synthetic stage. Fresh writable workspace stages
automatically record the original directory identity in the same completion-bound
field, without expanding the overlay scope. Preview checks the binding, and
explicit and automatic apply recheck it under the target lock. Older ordinary
stages without the field retain path-based apply; recreate them to get the
identity check. No caller can redirect writeback to an override path.
System-root apply still needs explicit `rootfs`, effective UID 0, same-UID Session
ownership and root-controlled storage; sudo of user stages is not authorized.

Planning and execution share the same preflight with identity/admission checks
repeated under exclusive locks. Lock order is Session-directory `session.lock`, optional
ExecutionSession `execution-operation/lease.lock`, then Execution `lease.lock`. Preview
uses read-only descriptors and exclusive nonblocking flock on **existing** inodes:
it does not create directories/files, write diagnostic owners, truncate on drop,
or sync lock files. These locks exclude the same mutators as execution without
initializing anything in a project that contains its own stage (for example
`./experiment`). Execution retains its diagnostic-owner and mutation lock APIs.

New staged workspace preparation initializes the Session-directory and
ExecutionSession observation locks while holding the new Execution lease, before
publishing the Run record. This includes ordinary workspace stages without an
explicit project scope, so their first preview does not require a prior review.
The Execution lease is already created by launch. Unstaged Sessions do not
initialize these observation locks. Existing stages missing any required lock
still fail preview closed with an existing-lock error; preview never initializes
or repairs missing locks. Recreate such a stage to obtain the launch-time locks.
Ordinary workspace records retain their recorded apply target; initializing locks
does not grant rootstage project authority or change target validation.

Dry-run does not recover pending intent, create ledgers, consume upper/preimages
or create scope/target directories. Reads can update atime; file/directory contents,
mtime and lock owner records remain unchanged. This entry point conservatively
blocks **both** preview and execution while any pending
intent exists; it never uses project authority to recover unrelated system-root
work. Recovery is an explicit lower-level core operation, not an implicit runtime
Session apply or drop action. Failures retain staged intent
and expose execution uncertainty instead of inventing “no changes”. Completion
receipts are still required for new stopped Executions, including failed/cancelled
ones; missing, unknown or contradictory completion is not review approval.

Admission carries the final network configuration into every Execution driver;
preparation does not re-resolve policy from mutable Run metadata or configuration.
Guest workspace overlays require `RunExecutor::supports_guest_workspace_overlay`
(default false), independently of VM network attachment support. Executor names
remain persisted descriptions, not runtime capability checks.

Containers use the host architecture. `--container-platform` (configuration:
`container.platform = "linux-amd64"` or `"linux-arm64"`) optionally asserts that
native platform; an explicit non-native selection is rejected before execution,
including with a prepared rootfs. It does not enable
cross-platform emulation or artifact auto-discovery. A configured platform also
requires the container executor rather than being ignored by host/VM execution.
Without the option, image preparation and container execution use the native platform.

The native OCI executor puts the resolved workload argv in `process.args` and
starts it directly with `runc` (or explicitly selected `crun`). The host Session
owns OverlayFS staging, any OverlayNet/Gateway proxy, stdio, cancellation,
deadlines and completion. The container receives the mounted workspace view and
proxy configuration; proxy use in `host` network mode remains cooperative.
The OCI bundle and runtime state are host-private. No pVisor executable, Session
control socket, or result handoff directory is mounted. `container.pvisor_binary`
remains readable for compatibility but is ignored. The runtime's init PID file
distinguishes launch failure from a workload exit; no workload file is accepted
as outcome or enforcement evidence.

## Explicit runtime experiments

Runtime feature names and metadata live in `src/features.rs::REGISTRY`, with
`name`, `stage`, `default` and `description`. This registry does not imply
upstream Codex behavior or compatibility. Runtime features are not Cargo build
features.

```bash
pvisor feature                       # name / stage / default / enabled / description
pvisor feature list --json           # same list as a JSON array
pvisor --feature workload-aware-memory-offloading feature --json
pvisor --feature workload-aware-memory-offloading spawn --executor vm -- /bin/sleep 10
pvisor spawn --executor vm --feature workload-aware-memory-offloading -- /bin/sleep 10
pvisor --feature workload-aware-memory-offloading --executor vm -- /bin/sleep 10
```

On a dedicated Linux/KVM node with `pvisor_fair` already loaded, `pvisor spawn
--executor vm --feature pvisor-fair -- COMMAND` requires the VMM to enroll its
own vCPU workers before startup acknowledgement. This is independent of tool
dispatch permits and incompatible with native CPU QoS. For ordinary image VMs
use `pvisor run --sched-ext IMAGE COMMAND` instead. No enrollment occurs by
default. See the [scheduler limits](../../examples/pvisor/10-cpu-scheduling/README.md#原型边界).

`--feature NAME` is global, repeatable, accepts comma-separated names and rejects
unknown names. Arguments after `--` belong to the guest and are never feature
options. Feature queries run locally without starting a Session or contacting its
owner. Their `enabled` column means registry defaults plus this invocation's
CLI enables, not a live VM status or a scan of personal/project config files.
Global enables are supported by `spawn` and feature queries, not other Session actions
or extensions; extension arguments and help requests are forwarded to
companions. Companion help also supports leading feature options, without
forwarding those options as runtime enables; use `pvisor help COMMAND` or
`pvisor COMMAND --help`.

Run TOML supports strict bool keys in a centralized table:

```toml
[run]
executor = "vm"
command = ["/bin/sleep", "10"]

[features]
workload-aware-memory-offloading = false
```

Run configuration and personal Agent defaults are loaded during Run resolution;
omitting `--feature` preserves their value, while CLI enables override `false`.
There is no CLI disable switch yet. VM-only features require the resolved VM
executor (`--executor vm`, `--vm`, or existing VM inference/config); otherwise
execution is refused, never silently ignored or switched from host/container.
Host-only delegated JSON `--spec` cannot enable this feature.

The registered name `workload-aware-memory-offloading` (workload aware memory
offloading) registers **EXP-001 M0**, stage `experimental`, default `false`.
The former CLI/config name is rejected; there is no compatibility alias.
It travels as serialized `RunArgs.features` in the internal typed
Host request, resolves into `RunConfig.features`, and is explicitly passed through
`VmExecutor::with_features()` into `RunnerSpec.features`. Resume/execution-fork
retain the stored Run feature settings. Embedded callers use public
`features::Feature::WorkloadAwareMemoryOffloading`,
`features::FeatureSettings::workload_aware_memory_offloading` and
`VmExecutor::with_features()`; a stored RunConfig alone does not configure an
independently constructed executor.

The native runner calls `pvisor_vm::api::VcpuObservationControl::
set_vcpu_observation(true)` on the built VM handle. Failure aborts VM startup;
default-off runs do not call the observer control. Supported builds are Linux
x86_64/KVM and Apple Silicon macOS/HVF; other builds reject enabling it. This
only turns on the runtime's wait observation: it neither samples/exports
observations through CLI status nor decides guest idleness, wake deadlines, cold
reclamation, or automatic offload. Embedded callers query observations through
`vcpu_observation()`; there is no Host VM observation operation. Cold/memory
flags are independent and are not implicitly enabled. Parser/config/control unit tests are not
real-guest, macOS platform, energy/density, or upstream validation evidence.

## Session owners and AgentCtl

`pvisor spawn` starts a terminal frontend and one owner over an inherited private
socketpair. The owner stays in the original session, in its own process group;
Linux makes it the subreaper and retains pidfd-based descendant cleanup. For an
interactive Session the frontend gives the original controlling terminal to the
owner/workload, so terminal Ctrl-C can reach the workload, and restores the
foreground group at exit. Pipes inherit their descriptors directly. The owner
installs signal handlers before unblocking SIGINT/SIGTERM/SIGHUP. Frontend
cancellation and disconnection are handled by the owner. No user-wide Session
listener or per-command worker is required. Once the Execution has published
terminal status, owner escalation allows the runtime's bounded RAM/macFUSE
resource teardown to finish before forced exit and Session completion publication.

For macOS Host staging with macFUSE 5.4.0's FSKit backend, a dead or
unresponsive filesystem server can leave pending requests, mount inspection
and unmount commands blocked in kernel I/O
([upstream #1201](https://github.com/macfuse/macfuse/issues/1201)).
A process timeout or delivered signal does not prove mount detachment.
A pending unmount can temporarily hide its entry from the cached mount table,
so absence there is not cleanup proof
([upstream #1228](https://github.com/macfuse/macfuse/issues/1228)).
If teardown leaves completion uncommitted, treat the Session outcome as `Unknown`;
retained files alone do not authorize apply or drop.

Each running Session publishes `live_control` in its host-only Run record before
executor entry. It contains the canonical path, device/inode, protocol
`pvisor-instance-control-3`, owner PID, executable path and BLAKE3 digest:

```text
/tmp/pvisor-host-<UID>/sessions/<session-id>/<execution-id>/control.sock
```

The root and every directory are owned by the effective UID, non-symlink and
`0700`; sockets are `0600`. Long Session/Execution paths are accessed through a checked
directory descriptor rather than truncating the canonical address. Clients check
socket identity before and after connecting and authenticate the peer UID.
Executors exclude the entire private authority root from guest projections.
Guest AgentCtl tokens do not authorize Host operations. Terminal publication
clears the record and the owner removes its own socket. Embedded runs with
retained storage publish the same discovery record; runs without it are visible
to the CLI only through durable state.

Live status, kill, VM pause/resume/offload, execution checkpoint/suspend and live
inspect connect to the recorded owner. Operations execute in the binary that
started the Session. Compatible protocol versions allow a different caller binary;
an incompatible Session protocol reports that owner's binary without blocking other
Sessions. The socket accepts no terminal descriptors. It uses the existing correlated
Host envelopes and newline JSON codec, with a 1 MiB frame limit and at most eight
accepted connections. Existing native operation locks serialize transitions.
The process-local owner table holds weak references keyed by exact Session/Execution identity.
The actual Execution task registers and unregisters its owner; retained handles do
not prolong discovery after completion.

Once a status query selects a local owner, filesystem and activity samples use
that same retained owner rather than rediscovering it between a ping and a read.
Concurrent teardown can remove discovery without invalidating this read-only
selection. The owner still validates the current Session/Execution/stage binding;
changed identities and corrupt workspace records remain errors. This does not
extend discovery, retain writable mounts, or authorize apply/drop after shutdown.
The synchronized teardown regression checks discovery removal between selection
and sampling, plus changed-identity and malformed-overlay rejection.

The instance socket is the only host control listener. Same-process status,
workspace observations/inspect and native capture call that Execution's owner
objects directly, including when external instance control is disabled. The old
Overlay listener, stage `control.sock` discovery link and `execution.sock` listener
are removed. Both local and external inspect share one bounded mount table,
closed before writable workspace teardown. Capture retains request receipts,
Session locks and detached operation ownership after frontend timeout. Guest
AgentCtl retains its separate guest-facing trust boundary. Its listener and
active connection waits poll the same private stop descriptor; shutdown can
interrupt silent or partial requests without waiting for the two-second I/O
timeout. Idle listeners have no periodic wake timer.

Each owner-held inspect entry owns its unique mount directory. Explicit unmount,
table teardown and failed construction release the read-only mount before
best-effort removal of only its empty invocation directory; shared stage contents
and nonempty or still-mounted directories are never recursively removed.

Stopped status, review, apply, drop and inspect execute in the calling process.
Checkpoint restoration/fork starts a new owner directly. Durable operations take
exclusive `flock` on the Session root's `session.lock`: same UID, `0600`, one hard link,
no symlink. Its diagnostic record names the lock protocol, PID and operation;
unknown disk schemas refuse mutation. Different compatible binaries share this
lock. Stopped status/review use `SessionDirectoryLock::acquire_read`: the same
exclusive lock and owner validation, but no diagnostic owner write, truncate or
fsync. A missing legacy lock inode may be initialized. Existing residual owner
bytes are preserved, and required completion reconciliation remains durable.
Residual lock metadata is cleared only after its process has died and no
valid live owner remains. Apply/drop refuse a valid owner that still holds stage;
the Execution lease remains an additional fence. Read-only inspect uses the stage's
ordered lower-mutability declaration; absent or rebound declarations use Mutable.
Read-only sharing does not guarantee freshness.

The frontend verifies its loaded image before self-executing the owner. Linux
hashes `/proc/self/exe`; macOS checks the loaded Mach-O UUID against the opened
executable before hashing. This is not byte-for-byte loaded-memory attestation.
macOS retains its existing birth-identity/polling limitations: numeric signals
are not atomic pidfd operations, and already-reparented orphans missed by
discovery are not guaranteed contained. Moving the listener does not establish
new macOS isolation guarantees.

Lost responses, timeouts and cancellation may follow accepted effects.
Record-based CLI control reports uncertainty and does not automatically retry.
The explicit `--vm-socket` debug path uses a separate asynchronous exchange:
Ctrl-C does not interrupt its response wait, and disconnect errors may omit that
warning. Unifying this path is pending. Reconcile state before
resubmitting; scoped checkpoint receipts are not universal exactly-once delivery.

Before replacing an installation, drain Sessions and stop `--pvisor-internal-host`
using its owning executable. CLIs never connect to `<generation>.sock`.
Records without `live_control` expose disk state only; their running VMs are not
automatically discovered. The daemon supervisor has separate listener, framing
and admission contracts.

### Shared runtime implementation

`Execution` owns Execution status, cancellation, history and live VM controls.
`ExecutionContext::execution()` and `RunHandle::execution()` select that same owner;
RunHandle retains completion, checkpoint and event-subscription ownership.
Executors report `starting`/`ready` directly to Execution, and frontends use its
status, subscription and control methods. There are no RunControlHandle,
RunCancellation or ExecutionService compatibility types or RunHandle control aliases.
The old M0 native-wait adapter and header-declaration switch are removed; built-in
model waits use the single Host-observed coordinator.

Session lifecycle and live VM controls share that Execution-local execution owner.
One transition function applies typed lifecycle, queued/dispatched control,
success/failure and completion facts. The watch snapshot is its projection; no
executor or control adapter writes that channel directly. Existing VM transition
locks, model-wait arbitration and guest idle epochs still order native effects.
The state retains at most 32 unfinished controls, not completed request history.
Cancellation remains latched and does not wait behind an unfinished VM operation.

`Execution::snapshot()` synchronously reads the last coherent projection of status,
pending controls, uncertainty and applied journal position. `subscribe()` publishes
that same `ExecutionSnapshot`; subscribers read its `status` field. Publication
occurs under the transition lock, so local queries need neither socket I/O nor
waiting on journal writes. The independently sampled progress accessor is removed. Controls record their manual/model-wait origin. Only Execution decides
failure policy: known manual rejection preserves the live Execution; uncertain
effects or an automatic pause that cannot be released latch cancellation. The
wait coordinator retains arbitration, not a second generic-error cancellation rule.

`Session` owns durable continuation transitions across Executions. Its phase
is private and queried with `state()`; capture admission/acknowledgement/failure,
restore admission/start/rollback, completion recovery and continuation withdrawal
apply typed transitions before storage writes. The old storage-owned Session type and
mutable phase field are removed. Journal, metadata and Execution lease boundaries
are unchanged. Run record reads and locked reconciliation both validate completion
receipts then use the same pure execution projection; missing receipts remain
Unknown and an old Execution cannot overwrite a successor or withdrawn continuation.

Retained Executions write `execution-EXECUTION_ID.jsonl` through `pvisor-journal`;
unstored Executions use a memory journal. Each record has its own event identity
and ordered journal position. Accepted commits retain both append and projection
ownership after their caller stops waiting. Replaying transition facts rebuilds
state without invoking a backend. Incomplete operations are not automatically
retried after owner loss. Existing completion and capture receipts remain the
authority for durable outcomes; this journal is not a replacement receipt or an
automatic VM recovery engine. A failed native exchange with possible effects
blocks further controls until reconciliation or cancellation. Preparation errors
before native transmission retain a known non-dispatched result. A complete
runner rejection with a confirmed healthy live state records that state and
allows later controls.
Failed history writes do not prevent resource teardown or replace a confirmed
native result; local progress explicitly marks the history gap.

Session status is schema 3 and uses a dedicated summary rather than RunRecord and
historical maps. Its top-level `state` is projected by the execution query model:
`paused` means a live vCPU pause, `hibernated` means confirmed native termination,
and missing authoritative observations remain `unknown`. Liveness is separate;
CLI text and JSON render the same projected state. It returns checkpoint/request/apply counts, at most five path
or destination samples of 512 UTF-8 bytes each, and a command excerpt of at most
32 arguments / 512 bytes each. Shortened samples and commands are marked.
Observations identify live versus durable sources; absence means unavailable,
not zero. Owner responses include bounded execution progress and the applied
journal position. Base summaries are capped at 256 KiB before the 1 MiB Host
envelope limit. Text/JSON rendering uses the same summary. Full launch settings,
request receipts and per-path observations remain in their owning records.
Protocol 2 rejects old live owners explicitly; offline record/completion schemas
are unchanged. Status still reads existing Session/checkpoint/apply storage to count
records; this step bounds the response, not all collection/recovery work.

`runtime/session_service.rs::SessionService` provides typed persisted-Session status,
review, apply/drop, workspace checkpoint mutations, native capture and execution
resume/fork operations without CLI argument or rendering dependencies. Request-local
`ServiceContext` hooks retain cancellation and exact Session/Execution/generation fences;
mutations recheck admission under their leases. Capture rechecks before sending,
not after an effectful request has been sent. Scoped receipts and lost-response
ambiguity remain; this is not a universal exactly-once dispatcher.

`lookup_run_id` performs strict, read-only discovery across the selected storage
and default Session roots. Only `Ok(None)` permits trying another selector namespace;
corrupt records/indexes, conflicting owners, duplicate IDs and discovery I/O
failures return `RunLookupError`. The result is not a lock or reservation.
Ordinary `resolve_run` retains its path, workspace and `last` behavior.

The CLI explicitly registers accepted launches in its selected default Run home,
including stages stored elsewhere. `RunRecord::register_discovery(root)` publishes
the existing RunIndex format atomically without choosing HOME or changing Run
authority. Same-ID/same-canonical-stage registration is idempotent; conflicting
entries are not replaced. Missing stages are ignored by ordinary latest-workspace
discovery, while strict ID lookup retains its explicit error semantics. Bare
record writes and embedded launches do not acquire default-home side effects.
Registration failure after CLI acceptance cancels/drains the Execution and reports
the retained explicit stage; it does not claim that workload effects were absent.

Apply responses retain schema 1 and add `picker`: an optional admitted inventory
whose `excluded` entries are zero-based indices into that response's `candidates`.
Indices preserve non-UTF-8 path identities without a second path encoding.
The inventory remains available when a selected set conflicts, but is absent on
admission failure, including pending apply and discarded stage. It is not apply
authorization: every preview and execution repeats validation and execution
still checks the expected-plan token.

Ordinary Session execution uses `SessionService::start_managed()` and
`SessionRun`. The runtime retains the actual Execution completion task, installs
the durable execution Session server for VM Executions and publishes its completion
after native teardown. The server binds to the runtime's prepared record, not a
frontend selector or caller-supplied stage metadata. Non-VM Executions retain their
Session-owned record/Bundle publication without creating an execution checkpoint
ledger. Managed VM starts require durable Run storage.

`SessionService::prepare_managed(&visor, spec, config)` returns an opaque,
consumable `PreparedSession`. Preparation resolves the executor and policy once,
reads and validates continuation inputs, and starts no drivers or workload. Its
`spec()` and `config()` accessors expose the admitted inputs read-only; `start()`
consumes that exact plan without selecting the executor or resolving policy again.
`start_managed` performs these same two steps directly. Preparation does not
reserve storage; startup retains its normal ownership checks and leases.

For VM Sessions, the caller must select `executor = "vm"` in the restoration
configuration. VM settings and features are captured from the actual selected
executor through `RunExecutor::continuation_settings`; network/Gateway settings
come from the built runtime, and invocation/policy inputs come from the admitted
RunSpec. The caller's unrelated settings cannot replace these captured inputs.
Executors returning no continuation settings are rejected by managed VM admission
before startup; bare `PVisor::run` remains available. Managed Sessions support the
Host, OCI and VM kinds represented by `RunConfig`; Wasm/Remote descriptors use bare
Execution startup rather than persisting an unrelated executor selector.
Executor wrappers must forward
this method, as the CLI's terminal observer does. Frontend restoration selections
are still validated against owned prepared-workspace resources.

### Typed VM inputs and executor attachments

Construct `VmExecutionInputs` and call `apply_to(&mut spec)` for guest cwd,
workspace target, environment removals and attached process IO (`VmStageStdio`).
The adapter validates before updating the request and preserves the existing
RunSpec JSON/Session encoding. Existing metadata requests for these four keys
remain readable; admission decodes and validates them once. Invalid names, paths,
terminal dimensions or JSON types fail before driver/workload startup. Executors
read `ExecutionContext::vm_inputs()`; prepared callers can inspect the same value
through `PreparedSession::vm_inputs()`. General annotations, Agent-specific policy
and existing orchestration/restore records retain their current contracts; this
is a focused VM-input change, not a new RunSpec schema.

External `RunExecutor` implementations can opt into two runtime-owned attachments:

- `supports_guest_workspace_overlay`: read `ExecutionContext::workspace_overlay()`
  and install its `GuestOverlay` layers, lower mutability, exclusions, effective
  file policy and preimage journal in a guest filesystem adapter. This avoids a
  host FUSE mount. The view is borrowed for the execution; stop guest/adapter IO
  before returning. Runtime retains stage leases, sealing and review/apply/drop.
  Caller-supplied `pvisor.vm.workspace_overlay` metadata is refused: only runtime
  preparation can publish this attachment. Native runners reuse the same geometry
  type instead of serializing the handoff through RunSpec metadata.
- `supports_vm_network_attachment`: read `vm_network_config()` before claiming
  the owner with `take_vm_network()`. Exactly one caller receives a
  `VmNetworkAttachment`; later claims return None. Use `guest_config()`,
  `mac_address()` and `guest_stream()` to configure the guest network device.
  The stream carries Ethernet frames with a four-byte big-endian length prefix
  (14..=65535 bytes, excluding the prefix); partial IO is allowed. Retain the owner
  through guest exit, close all duplicated streams, then consume it with
  `shutdown()`. Drop also stops/joins the backend. `is_enforcing()` describes the
  backend, not proof that the executor installed it as the guest's network path.

Unsupported attachments are absent. VM network admission still requires explicit
opt-in. An independent executor does not automatically gain native checkpoint or
live-control support; descriptor capabilities and actual installation observations
must remain accurate. The prepared-baseline `with_workspace_base` profile retains
its exact-native-executor restriction. `tests/executor_contract.rs` exercises an
external backend using the public interfaces, a real shared filesystem service
and a local ARP round trip, without booting a VM or connecting to an external host.

`Session` keeps identity, active Execution/stage, continuation head, configuration
and request/reference ledgers private. Public accessors return values or immutable
references. Raw persistence and stage-link publication are internal; callers use
SessionService for mutations. Runtime-owned transitions update related state
together; serialized Session fields and schema remain unchanged. Native checkpoint deletion is owned by
`SessionService::delete_selected_execution_checkpoint`, including Session leases,
caller revalidation, suspended-head/child-reference checks, store-reader fences and
request tombstones. The CLI only selects the checkpoint and renders the result.

Restored execution uses `RestoredExecution::start_with()` to project the captured
environment and restore metadata, then enters the same managed completion path.
`ManagedRestoredRun` remains a compatibility alias for `SessionRun`. Frontends
supply runtime configuration, terminal/cancellation adapters and rendering; they
do not install or finish the execution Session server. Failed handoff cancels and
drains the accepted Execution; partially published Session state is retained for
reconciliation rather than forged into a completed receipt. Frontend wait errors
and early success cannot bypass native teardown or hide publication failures.
Dropping the managed run or its wait future requests cancellation; the completion
task retains publication ownership while its Tokio runtime remains alive. This
does not keep the completion task alive after process/runtime shutdown. Resume/fork
do not report `Finished` solely because a launcher callback returned success.

Managed starts with durable storage also retain a private, versioned
`workspace-launch-policy.json` derived from runtime-resolved policy, not the
caller's restoration `RunConfig`. Workspace fork reconstructs supported network,
filesystem, resource and environment-projection policy without loading current
user/workspace defaults. It does not retain environment values or Gateway
credentials, and it is not an enforcement attestation. The reconstruction path
currently supports standard host execution with an OverlayNet proxy; legacy Sessions
without this snapshot and unsupported VM/container/custom executor, Gateway or
unrepresentable controls are refused before checkpoint/stage mutation rather
than silently downgraded.

Bundle validation checks identity and safety-summary consistency against recorded
executor observations; it does not authenticate the producer or prove artifact
contents. Wall-clock timestamps can move backwards and are not a monotonic audit
clock. Capture completion and replay tool receipts have narrower scopes than a
complete-run capture or an exactly-once external side-effect guarantee.

New durable Executions write Run schema 3 with `completion_protocol = 2` and Bundle
schema 6. After native teardown, the runtime writes the Bundle, commits a private
`completion.json` binding the exact Bundle BLAKE3 digest and terminal RunResult,
then publishes completion notifications. Once committed, Bundle bytes and the
completion result are immutable; later audit publication failures are returned
as warnings and do not replace the terminal outcome. Completion reads are bounded
to 64 MiB and reject symlinks, FIFOs and other non-regular files.

Stopped status reconciles Run and active Session projections from the receipt under
their mutation leases; it never re-executes the workload or overwrites a successor
Execution. Before a receipt is confirmed, an owner lost to a crash is `Unknown`:
retained files are not approved, and review/apply/drop/checkpoint refuse mutation.
A Bundle or terminal Run record alone does not prove completion. A failed final
sync may leave a receipt visible; reopening validates its full binding before
projecting it. Legacy Run schema 1 and Bundle schema 4 remain readable with their
original guarantees. These local receipts do not make remote side effects or
event delivery exactly once, and are not power-loss acceptance evidence.

The private completion/status regression also obstructs Session JSON replacement
after a valid completion receipt commits. It exercises the publication step
directly, not a live VM completion callback. Restoring the saved stale Session
allows repeated status reconciliation from the unchanged receipt and Bundle;
reconciling the old Execution leaves both restoring and running successor Session
bytes unchanged. This covers a local rename failure, not crash or fsync faults.

The private `sealed_storage_without_completion_receipt_refuses_recovery_and_reuse`
regression completes a compact-journal storage stage and writes its Bundle before
obstructing `completion.json` with an owned directory. Receipt preflight rejects
that nonregular destination; this does not simulate a rename or fsync failure.
After removing the obstruction, repeated storage reopen stays read-only while
runtime status remains Unknown and apply, drop, checkpoint and fresh Run storage
reuse refuse admission, retaining candidate identity, bytes and observations.
An explicit completion-owner retry can bind the original result; reopening alone
never creates a receipt. This fixture does not launch a process, FUSE mount or VM.

The lower-level `PVisor::run()` and `SessionService::start()` still return a bare
`RunHandle`. Embedded Execution callers and daemon detached supervisors retain their
own lifecycle and resource ownership; they are not implicitly enrolled in the
managed Session/checkpoint server.

`Execution` is the shared state owner and in-process dispatcher for live status, termination
and native controls. Host VM and daemon supervisor endpoints adapt their own
command/authentication contracts to it. Termination requests cancellation, not
reaping, cgroup absence or resource-release proof. CLI `SessionCommand` and daemon
Sandbox registry/lifecycle remain separate; Guest AgentCtl remains isolated.
The daemon does not acquire checkpoint/fork or apply/drop API support merely by
linking these services.

## Per-instance VM controls and memory CLI

By default every native VM Execution gets a host-only Unix control endpoint, even
for embedded runs without retained Session storage. Embedded owners with their own
authenticated control endpoint may use `PVisorBuilder::instance_control(false)`;
a custom `control_socket` combined with this setting is rejected at admission.
Native control authority remains available through the handle/service. The daemon disables the extra instance endpoint because it already owns a
supervisor endpoint. Ordinary CLI controls discover the owner from the Session:

```bash
pvisor spawn --executor vm -- /bin/sleep 600
pvisor status last --json
pvisor suspend last --vm-pause
pvisor resume last
pvisor suspend last --vm-offload --vm-ram-file /private/vm-ram/offloaded.ram
pvisor resume last --vm-load
```

The live VM flags are command-local: `status` accepts only `--vm-socket`,
`--vm-session-id` and `--vm-execution-id`; `suspend` accepts those identity flags plus
`--vm-pause`, `--vm-offload` and `--vm-ram-file`; `resume` accepts the identity
flags plus `--vm-load`. Place them after the command. Root-prefixed live VM
flags and live VM flags on other commands are rejected.

`--vm-socket` is a debugging override and requires explicit `--vm-session-id` and
`--vm-execution-id`; a positional selector must match that explicit Session ID. Its
path must remain inside the private authority root. Normal commands need none
of these addressing options. Pause/offload are mutually exclusive;
`--vm-ram-file` requires offload. Live resume continues the same Execution. When
there is no valid live owner, ordinary resume restores a sealed execution
checkpoint. Ordinary suspend captures an execution checkpoint and stops the
Execution; `--vm-pause` pauses without capturing.
Pause stops vCPUs; offload uses the
stronger CPU/device quiescence boundary. Successful live replies are JSON;
typed Host errors and transport/parsing failures exit nonzero but need not
produce JSON. Non-VM controls are unsupported, not signal emulation.

Core's `host_protocol` defines `HostVmCommand` and `HostVmResult`; this crate
exports them with the Host envelopes and `host_vm_exchange` for embedded callers.
The exchange takes an `AgentCtlHostRequest<HostVmCommand>` and returns an
`AgentCtlHostResponse<HostVmResult>`. Successful CLI output contains the result's
`status` and `value` fields.

| Run CLI | `[vm]` field | Default |
| --- | --- | --- |
| `--vm-control-socket PATH` | `control_socket` | Unset: owner uses `/tmp/pvisor-host-<effective-UID>/sessions/<session-id>/<execution-id>/control.sock` (canonical `/tmp`) |
| `--vm-ram-backing FILE` | `ram_backing` | Unset: execution-local file in ordinary file-backed mode |
| `--vm-ram-compression[=BOOL]` | `ram_compression` | `false`; FUSE/macFUSE backing |
| `--vm-cold-ram-compression[=BOOL]` | `cold_ram_compression` | `false`; Linux x86_64 local cold pager |
| `--vm-ram-dedup[=BOOL]` | `ram_dedup` | `false`; best-effort host advice |
| `--vm-memory-pool SOCKET` | `memory_pool` | Unset; experimental Linux physical/sealed-compressed or Apple Silicon legacy pool |
| `--vm-node-socket SOCKET` | `node_socket` | Unset; same-host resource service |
| `--vm-snapshot-filesystem-pool DIR` | `snapshot_filesystem_pool` | Unset; Linux x86_64 no-network native checkpoint lower pool |

Boolean flags accept bare=true or `=true` / `=false`; omission preserves config.
True flags and explicit path options infer VM when `--executor` is omitted;
`=false` alone does not. Explicit executors are not silently replaced. Path
options override only their corresponding field. Custom CLI and embedded control
paths must remain under the canonical private Host authority root, with checked
`0700` ancestors. Existing sockets are never overwritten. The socket is removed
at termination and is never exported as guest discovery metadata.
`--vm-control-socket` selects the creation path; `--vm-socket` overrides discovery.
The command-local live addressing/action options are not `[vm]` fields.

The local cold pager has one combined reclaim/compression toggle; it conflicts
with dedup, file/FUSE backing, external pools, snapshot capture/restore, snapshot
filesystem pools and whole-VM offload. Dedup conflicts with both compression
modes and external pools. The snapshot filesystem pool must be host-owned,
outside VM-writable roots and snapshot stores, and on the Session's volume. Conflicts
apply after config/CLI merging. Existing storage/control tests and compressed
artifacts provide limited evidence, not end-to-end guest correctness or memory
savings; compressed exit still does not commit writes after the last resume.
See the [CLI commands and limits](../../docs/src/en/reference/cli.md#vm-instance-control)
and [configuration example](../../docs/src/en/reference/config.md#vm-control-memory).

## Cooperative model waits (opt-in Rust API)

With the `gateway` Cargo feature, an embedded native VM owner can install an
Execution-local wait coordinator. It is disabled by default and is separate from
the `workload-aware-memory-offloading` observation experiment. The first version
optimizes one outstanding Host-observed model call per Execution and requires a
one/two-vCPU guest-kernel idle handoff. Agent/client code needs no declaration.
Two vCPUs support pause/resume only, retain normal PSI/TX-watchdog behavior,
and need matching ABI-v3 firmware. Automatic offload remains single-vCPU.
Overlapping calls keep forwarding but disable automatic transitions for the
remainder of that Execution. There is no new CLI/TOML switch, daemon integration,
or scheduler-budget release. The Rust API type is `CooperativeModelWait`;
cooperation is between pVisor's VMM and guest kernel, not the Agent application.

```rust,ignore
use std::time::Duration;
use pvisor::{CooperativeModelWait, GatewayDriverConfig, ModelStreamBuffer, ModelWaitRounds, PVisor};

// `proxy` is the existing Gateway ProxyConfig; `vm` is a fresh single-vCPU VM.
let vm = vm.with_guest_idle_handoff()?;
let gateway = GatewayDriverConfig::new(proxy).cooperative_model_wait(CooperativeModelWait {
    require_guest_idle: true,
    downloads: false,        // opt into authorized proxy GET / CONNECT read waits
    filesystem_reads: false, // opt into Host-owned READ / read-only OPEN waits
    pause_after: Duration::from_millis(20),
    offload_after: Some(Duration::from_millis(50)),
    stream_buffer: Some(ModelStreamBuffer {
        max_bytes: 256 * 1024,
        max_wait: Duration::from_millis(250),
    }),
    rounds: Some(ModelWaitRounds {
        recheck_after: Duration::from_millis(100),
        offload_cooldown: Duration::from_secs(5),
    }),
});
let runtime = PVisor::builder()
    .gateway(gateway)
    .executors(vec![std::sync::Arc::new(vm)])
    .build();
```

These are example timers, not measured break-even thresholds. Both deadlines
start at each idle round; offload must not precede pause and timers must be
nonzero for pause and at most one day. `CooperativeModelWait::default()` uses a
100 ms pause grace, mandatory guest idle evidence, no offload, no stream buffering,
and repeated rounds with a 100 ms recheck interval and five-second offload cooldown. Setting
`require_guest_idle: false` is rejected; an Agent promise is not an alternative.
Enabled policy requires a VM and an enabled Gateway; a simultaneous custom
`model_wait` lifecycle is rejected before startup.

The Host enables observation per Execution. Gateway recognizes authorized model
requests and reports their lifecycle automatically. No client header or explicit
rollout wait/resume call is required; this mode ignores and strips the legacy
`x-pvisor-inference-idle` header. Model JSON/SSE is unchanged. Model waiting alone cannot
authorize pause: the patched guest kernel must hand off an idle vCPU and timer.
On overlap the old wait is woken and native cleanup finishes before responses
are delivered; new calls are not rejected for being concurrent. Automatic
optimization stays disabled for the remainder of the Execution, even after the
calls become serial again. Manual pause still holds all delivery barriers.

Requests must traverse pVisor's model-aware Gateway, already bound by Host to
the target Execution. Opaque TLS traffic or requests bypassing that Gateway do not
provide model lifecycle evidence. An external rollout's model request cannot be
mapped to an unrelated VM from timing or caller-supplied session headers. A
pVisor-owned per-VM route/binding is required; a general external-rollout binding
adapter is not implemented here. Training algorithms/losses and client inference
protocols need no change, but network routing and VM association remain prerequisites.

Entry only registers a timer: host upstream dispatch is not delayed by RAM
writeback. Fast replies cancel the timer. Longer waits pause vCPUs and optionally
use the existing `RunOffload { file: None }`; native executor setup permits
automatic offload only for shared file-backed RAM, excluding private/restored
RAM and cold/external pagers. Other configurations retain pause-only behavior;
native device checks remain authoritative. Offload completion includes host
backing publication, not just the runner's reclaim report.

For non-streaming responses, the Gateway barrier wakes at body completion or
failure. With `stream_buffer: None`, SSE keeps the first-nonempty-chunk boundary,
including heartbeat/reasoning deltas, EOF or failure. With `Some(ModelStreamBuffer)`,
the Host retains each raw batch until the first of: byte limit, fixed wait
limit, EOF, upstream error, or the coordinator's latched wake signal. Timer,
network/device activity, manual controls, overlap and cancellation still take
precedence over buffering. No header, model-client wrapper or guest application
change is needed. The maximum wait starts when successful streaming headers
arrive for the first batch, then when collection of each new batch begins after
its predecessor drains. It includes silence before the first byte and never
resets on a heartbeat.
It does not cover upstream connection/header latency or extend the guest lease.

`max_bytes` accepts 1 byte through 16 MiB; `max_wait` must be >0 and <=60 seconds.
These are Host limits, not measured optimal thresholds. The copy buffer contains
at most `max_bytes` payload bytes. HTTP/TLS transport memory, capture storage and
one already-received chunk's unread suffix are additional: an oversized chunk
ends buffering immediately without another upstream read. The suffix is retained
and replayed once after the copied prefix. This is not a total process RSS or
node-wide budget. Only the automatic wait receives this policy; passive overlap
fallbacks do not acquire additional prefix buffers.

Response headers/data wait for acknowledged resume. An already-started pause or
offload is allowed to finish (including Host backing publication) before resume;
therefore `max_wait` bounds collection, not end-to-end delivery latency. Each
batch crosses a resume barrier and uses the existing translation, capture and
backpressure path. While a batch is queued, a delivery hold prevents rearming.
An internal marker acknowledges consumption of all prior output queue items by
the HTTP body writer; it is not a TCP ACK or proof of guest application consumption.
After that marker, collection restarts and the coordinator may recheck guest idle.
The request guard stays alive through EOF and final batch drain. Stream drop,
shutdown or errors cancel it. With buffering disabled, the first chunk resumes
the VM and the delivery hold stays through EOF (no pauses between raw chunks). Buffered bytes precede a subsequent stream error;
errors before any bytes retain normal pre-body failure handling. No bytes or SSE
semantic events are discarded, but transport chunk boundaries may change.
Heartbeats, reasoning, visible output and tool-call deltas are all delayed alike;
there is no semantic filtering. Rebatching requires `rounds: Some(...)`.
EOF ends buffering; an SSE `[DONE]` marker alone does not bypass the size/time bound.
A real guest timer or external event may wake earlier than `max_wait`.
Wall-time deadlines and guest clock semantics remain unchanged. Reclaim reports
are best-effort residency observations, not proof of node capacity or density.

With repeated rounds, timer/device wake retires only the current round. If the
same request remains eligible and no delivery hold is active, the coordinator
registers the next listener and uses atomic resume-and-arm: VMM retires the old
claim, arms fresh acquisition and only then releases devices/vCPU. The fresh
kernel offer still gates pause; no old permission or timer deadline is reused.
This path does not wait `recheck_after`/`pause_after` before detecting the next
idle entry. Initial acquisition, failed acquisition and post-delivery rechecks
retain those delays; `offload_after`, the real-deadline minimum and offload
cooldown remain unchanged. Old listener retirement completes before the next
transition. Delivery racing that transition cancels the published new round and
waits for its cleanup; native transitions are never dropped halfway. The one-second
limit now bounds acquisition only. Accepted handoffs use the real guest timer
or explicit no-timer state; there is no fixed periodic resume. `recheck_after` must
be 10 ms..60 s. `offload_cooldown` must be >= that interval and <= one day. It is
measured from completion of an automatic offload execution (including rejection)
and persists across model requests in the Execution. During cooldown rounds may
pause, but skip offload; they reconsider it in a later round. These defaults are
policy choices, not measured performance thresholds. `rounds: None` retains
single-round behavior for comparison. Manual control, overlap and request
cancellation stop automatic rounds, rather than permitting an automatic retry.

Explicit controls through Execution and the Host VM endpoint
share the coordinator. Human pause/offload holds delivery until explicit resume;
resume invalidates the old wait timers. Checkpoint/save-and-stop conflicts with
an active wait or a manual pause. Invalid primitives are rejected before effects.
Control failures after admission conservatively cancel the Execution because a
generic error can follow a native effect or failed event publication. Request
drop/shutdown cleanup is latched and runs on the Session runtime, independently
of the Gateway runtime. Execution cancellation/termination never triggers resume;
this is live-process coordination, not restart or crash recovery.

Coordinator tests cover timer/ownership/cancellation races and real local HTTP
through Gateway with a simulated VM backend. They do not establish real-guest
RAM correctness, reclaim amount, density gains, or performance thresholds.

### Other Host wait sources (experimental)

`downloads: true` observes authorized proxy GET waits for upstream headers and
body chunks, plus established CONNECT downstream reads (including opaque TLS
bytes). Each ready/error/EOF crosses the same resume barrier. CONNECT has a
16 KiB read buffer; HTTP uses transport chunks and backpressure. This does not
transfer guest TLS, decompression, hashing, package installation or arbitrary
background computation to Host. Direct socket downloads bypassing the proxy
are not covered. No new HTTP header or Agent integration is required.

`filesystem_reads: true` observes VMM Host-owned READ/read-only OPEN operations,
including lazy image retrieval and read-only baseline fingerprinting. Host
finishes the backend fetch while the guest may be offloaded, then signals wake
before touching guest RAM. This covers a running VM's lazy reads, not initial
image preparation before a VM exists. Cached/short work normally ends before
pause grace. Mutations/copy-up retain their existing RAM ownership.

All three hints feed one Execution-local coordinator and the same kernel idle
handoff, epoch fences, native pause/offload/resume, cooldown, manual ownership
and termination paths. A hint alone never proves idleness. Filesystem observation
skips reservation while another wait owns the coordinator; overlapping explicit
network/model waits conservatively disable automatic transitions. Policies are
opt-in Rust API fields, default false for these new sources; there are no new
CLI/daemon controls or per-source timing thresholds in this revision.

## Resource ownership and local cold compression

`pvisor-daemon serve --sandbox --memory-pool` enables the daemon-owned experimental pool;
the daemon starts or reuses its detached `pvisor-daemon memory-pool --directory DIR`
component. Linux `--memory-pool-mode compressed` selects shared sealed compressed
objects instead of default physical-page sharing. Compressed clients retain
validated handles and local recovery after pool loss, while new publication
stops. Physical/legacy pool loss still fails dependent VMs. API restart does not
provide pool-process or host-reboot recovery. Reserve pool/host overhead outside
sandbox admission limits. See the [daemon boundary](../pvisor-daemon/README.md).

Physical pool publication computes the complete page identity once per incoming
page. Existing slots are compared byte-for-byte through the owner's read-only
mapping, under the pool mutex, instead of being read and hashed again. Only the
owner can write its size-sealed backing; referenced slots cannot be reused.
Client publication validation, live-RAM revalidation and checksum-verified
restore remain required. This removes redundant server work without treating
a matching digest as proof of equal contents.

Pool sessions also maintain bounded per-object local reference counts as PUT and
RELEASE complete. STATS reads these counts through weak object observers, without
rebuilding an index of every token. Local aliases are not counted as cross-session
sharing; weak observers do not keep payloads alive or change pidfd pinning.
The index is bounded by the existing per-connection reference limit and is removed
with the last local reference. Live cross-session counts remain approximate under
concurrent activity in other connections, as before.

The `pool_memory_case` engineering helper runs the same static guest byte oracle
as the Firecracker memory control through `pvisor-vm::api`. Its parent owns the
four-VM resource budget and sampling. It selects off/KSM/physical/sealed/local
mechanisms explicitly; it does not use a periodic filesystem heartbeat. The
optional `--libraries` attachment uses the existing caller-owned immutable DAX
contract, with `--buffered-libraries` selecting the same window and ordinary
guest reads. Library mode requires off and a Python rootfs/script; it does not
automatically promote mutable rootfs paths or enable DAX for normal VM launches.
The separate `--rootfs-library` mode loads `/libraries/libpayload.so` from the
ordinary overlay rootfs and accepts the usual memory modes. It needs the same
Python script/rootfs, conflicts with `--libraries` and does not attach a DAX
window. This exercises the physical pager's successful-file-READ hints through
the normal rootfs path, with full payload and private-write validation.

The Rust `pvisor::cache::CacheClient` exposes the cache protocol, and
`pvisor-daemon serve --cache` serves the cache. The optional `vm.node_socket`
connects to a caller-provided same-host resource service; the runtime retains its
client protocol and connection pins for restored RAM. No node server, owner
registry or bounded-warming service is bundled. The daemon has no node
acquire/release adapter. Embedded callers retain explicit resource ownership and
must release consumers before backing owners.

Linux x86_64 also has default-off experimental instance-local live cold
compression: `VmSettings.cold_ram_compression` / `[vm].cold_ram_compression` or
`pvisor spawn --vm-cold-ram-compression -- COMMAND`. The flag selects VM execution;
the runner automatically starts the runtime-owned userfaultfd pager over private
anonymous ordinary RAM using `LocalColdRamStore`, without a live backing file,
FUSE or a service. This is separate from `vm.ram_compression` (FUSE backing).
Kernel-fault syscall or `/dev/userfaultfd` authority is required; compiled support
is not permission, and missing authority fails startup without fallback or global
sysctl changes. Linux external `memory_pool` negotiates physical-page sharing or
sealed compression; only the latter uses the 64 KiB userfaultfd pager.

Native executor construction resolves the environment
`PVISOR_EXPERIMENTAL_MEMORY_POOL` alias once, with explicit `VmSettings.memory_pool`
taking precedence. Admission validates the resolved settings; the private runner
descriptor carries an explicit disabled/local/pool selection. Changing the
parent environment afterwards cannot change that executor's RAM strategy, and
the child does not inherit the alias. Private runner descriptors without
this selection are rejected, not inferred from environment variables. These
descriptors are same-executable launch inputs, not checkpoint compatibility
records. Host diagnostic environment settings remain independent of this policy.

The store rejects raw/poorly compressed blocks, caps encoded payload at half
configured RAM and bounds object count by the configured 64 KiB block count.
Two quiescence windows capture/recheck bounded batches before discard; validated
`UFFD_COPY` restores refaults. Guest execution continues between windows without
guest application participation; this is experimental eviction/refault probing,
not ordinary pause or a read-access heat detector. Admission rejects dedup,
file/FUSE backing, snapshot capture/restore and whole-VM offload combinations.
See [local compression](../../docs/src/en/design/memory-optimization/compression-local.md)
for user-specific device ACLs, restricted mappings/build features and ownership.
This delivers an experimental mechanism, not a production-density claim. Sealed
pool handoff and service-exit recovery have process-level tests; guest UFFD
recovery and production latency/density need separate validation.

The daemon's VM-only `NativeRuntime` embeds this crate in detached supervisor
subprocesses. Its CLI uses explicit flags.
The daemon API has no stage/apply or checkpoint/fork implementation. The daemon
is a separate executable linking `pvisor` and `pvisor-core`; synchronous internal
VM dispatch runs before Tokio. The daemon supplies `prepare-image`, defaults new
templates to the shared Rust guest engine and has native validation of pinned
OpenSandbox/E2B core flows; see its README for exact coverage. Full SDK conformance
and production density remain unvalidated.

## Independent container VM lifecycle

`docker::Create.managed_memory` is an explicit Linux x86-64 opt-in for a
cooperative pressure scheduler. It preserves ordinary OCI image resolution,
V2 caches, overlays, guest exec and the existing per-container owner. It adds a
private raw (uncompressed) RAM file and a same-UID host-only control socket for
that exact container ID/launch generation. `docker::managed` exposes Status,
Offload-with-existing-backing and Resume using the existing `VmControl`; it
neither invents a Session nor converts the image to a template. Omission leaves
the ordinary anonymous-RAM launch unchanged. Pools/shared kernel RAM conflict.
The private backing is an unlinked SSD file retained by live VM descriptors;
process exit releases it even without Rust destructors. Its `/proc/PID/fd/N`
report is a live diagnostic locator, never a reusable checkpoint. The owner
retires the generation control socket only after reaping its VMM.

This is cooperative: an external owner must reserve memory before launch, bind
the exact generation and cgroup, declare only process-clean safe waits, and keep
all tool/attachment/background traffic behind scheduler permits. No timer or
automatic enrollment is enabled by the flag alone. Native Resume acknowledgement
is not guest-service readiness: check the existing guest control channel before
dispatch. Control loss or native failure is uncertain, with no automatic retry;
retain capacity until independent VM/cgroup/mount teardown. Ordinary direct
`exec` must not bypass the cooperative owner during a managed wait.


On Apple Silicon, a daemon started with `--memory-pool-mode physical-pages`
provides native 16 KiB physical slots through the same pool socket. The runner
negotiates this protocol and starts the VM-owned physical pager instead of cold
compression. Publication rechecks complete live bytes under the CPU/device
barrier; reads retain sharing and writes COW. A kqueue watch keeps disconnected
slots pinned until peer exit. This is a separate fixed pool mode, with the same
pool-loss termination contract. It uses an unlinked file/cache, not memfd seals;
only the trusted owner may mutate free slots. Whole-VM offload and snapshots
remain incompatible. See the daemon README for limits and native four-VM gates.

`docker::Create.shared_kernel_base` selects a private Apple Silicon boot-kernel
cache through `pvisor_vm::api::VmConfiguration`. Equal initial kernel bytes map
one read-only inode with private COW writes; other RAM keeps its normal backing.
Creation canonicalizes and persists the directory, excluding guest rootfs and
mount overlaps. The selector works independently of `memory_pool`; when both are
used, immutable kernel RAM is excluded from both cold compression and dynamic
physical-page merging. Baseline mappings
retain their descriptor after daemon exit/path removal. This does not merge
application RAM, enable snapshots/offload, or provide automatic cache GC.

`docker::Create.memory_pool` optionally selects the existing same-user daemon
pool; creation canonicalizes its private Unix socket and persists the selector
for later starts. Pool authority must be outside guest rootfs/mount trees.
Startup authenticates the peer before installing the shared platform pager.
Apple Silicon uses a fresh unlinked file-backed RAM mapping and the existing
HVF compressed pool; Linux retains anonymous RAM and negotiates physical or
sealed-compressed storage. No environment mutation or new VM pager is introduced.
Omitting the selector retains legacy container defaults. An unavailable pool
fails startup. macOS depends on the live pool for restore and fails closed on
pool loss; it does not inherit Linux sealed-local recovery. See the daemon README
for standalone startup, manager restart, budgets and experimental limitations.

The experimental `docker` module owns the user-private image catalog, pinned
container environment, writable uppers and managed-volume attachments. Its
lifecycle record is the shared Session aggregate, not a parallel instance JSON.
The CLI owns Docker argument parsing, rendering
and terminal adapters. This profile does not convert ordinary Sessions or alter
`spawn`, native Session staging, capture or existing daemon APIs. Linux containers
can opt into generation-scoped staged binds through the extension below.

Container P0 management is owned by this runtime, not implemented as CLI access
to storage internals. `Store::inspect_container`/`inspect_image` expose
Docker-shaped observations without private control/pool paths; effective labels
inherit image defaults but never authorize ownership. `create_volume`, `volumes`,
`inspect_volume` and `remove_volume` retain the catalog lock across reference and
Compose directory-identity checks. Stopped references block explicit volume
deletion; successful removal also reconciles Compose ownership.

`Create.restart` selects the workload-exit policy supervised by the existing
detached owner. Its continuously held lease spans backoff and successor
generations; no new global daemon or host PID signalling is introduced.
Manual stop publishes generation-bound restart suppression under the same lock
as successor admission. Admission/transport failures and health state are not
restart events; owner/host death requires explicit start. Policies conflict with
auto-removal and staged binds. Effective stop signal/grace are recorded in Create,
so changed Compose source cannot silently change an old member's shutdown.
Explicit `restart` retains the pinned image, upper and volumes. `wait` observes
one exact generation; private per-generation completion receipts avoid losing a
fast exit to a later retry. These receipts currently have no automatic GC.

`copy_from`/`copy_to` stream regular files and directory trees through guest file
control while live, or through the stopped merged OverlayCore while holding
the catalog fence. Copies never start a workload, run a host shell or depend on
image tools. Existing backing ownership models are reopened, never converted.
Host traversal uses pinned parent descriptors and no-follow opens; stopped
mount-target traversal, staged containers, symlink/special-file endpoints,
archive streams and ownership/xattr/time preservation are explicitly unsupported.
Each file is privately disk-spooled before destination mutation; partial tree
effects can remain on error. See the CLI README for bounds and supported syntax.

`docker::compose::Project` owns the bounded, image-based Compose loader and
project lifecycle. The frontend only parses arguments and renders output.
Project mutations serialize with a private per-project lease; the normal
catalog and container generation locks remain authoritative. Membership and
resolved-configuration hashes are published with container records; ordinary
containers and legacy records have no membership. Project default networks
likewise record ownership. Names alone never authorize adoption or cleanup.
User-defined network allocation reserves both container and service DNS names
atomically. Local Compose build definitions feed the existing isolated builder;
build-only services use project/service tags.
The builder stages completed OCI sources on the build workspace's filesystem
before streaming into the selected pool, allowing an image store on another
filesystem without cross-device rootfs renames.
Changed runtime configuration or local image IDs trigger selective replacement. All replacement candidates are
admitted before stopping old members; pending ownership prevents direct starts
and lets retry complete interrupted promotion. Named volumes and inherited image
anonymous mounts survive recreation; container writable uppers do not. Partial
multi-service failure retains resources rather than attempting rollback.
Before moving a Compose member out of the active catalog, the runtime durably
records its project, service, exact container ID and directory identity. Both
forms of `down` finish that project's already-authorized retirements without
expanding active orphan selection or volume removal. Replacement retry finishes
the exact old retirement before promoting the pending candidate. Retirements
without project authority (including legacy records) still need `rm --retired ID`.
The private `compose-volumes.json` catalog records project/key ownership and
source device/inode identity under
the container catalog lock. Default down retains volumes; explicit down -v
only selects current file declarations with matching ownership, refuses foreign
references and never deletes undeclared historical or external volumes.
`--remove-orphans` does not enlarge named-volume deletion scope. Resolved Compose
configuration escapes literal dollars on export to avoid repeated interpolation
when loaded again. YAML mapping fragments resolve before interpolation and strict
field validation, retaining explicit-key and merge-sequence precedence.
Compose resolves command/entrypoint null, empty and argument-list overrides
against the pinned image at admission, then passes the complete argv through the
existing Create override path; ordinary `run` semantics are unchanged. Empty
effective executables fail before project network/volume creation.
Container
admission rechecks managed mount sources under the same lock, preventing a
volume resolved before concurrent deletion from publishing a stale reference.
Session owner health checks retain generation-fenced private observations and
execute tracked guest processes with timeout/cancellation cleanup. CLI readiness
waits consume those observations rather than spawning probe-only frontends.
Short dependencies and `service_started` only order process startup; a process
that has already exited does not block its dependent. Health and successful
completion conditions still gate downstream start on current observations.
`--wait` separately checks running/healthy/completed readiness. Health state alone
never restarts or stops a workload. Compose `start` reports an already-observed
nonzero exit as failure, without waiting for later workload exits.
Single-file binds use private single-inode hard-link projections, not parent
directory shares or file copies. They require link permission and the store's
filesystem; read-only VMM adapters deny guest mutation even after remount.
Their internal empty mountpoint directories can be reused across cold launches
of the same container; symlinks, files and nonempty directories fail bootstrap.
See the [Compose command profile](../pvisor-cli/README.md#compose-command-profile-experimental)
for supported fields, naming, environment resolution, orphan handling and limits.
`Store::pull_with_progress` and `create_with_progress` emit synchronous OCI
preparation observations for frontend rendering; existing `pull`/`create` callers
remain silent. Download counts use received compressed bytes, and layer readiness
follows verification and extraction rather than merely reaching an expected size.
Registry connections have a ten-second connect bound and a thirty-second
blocking request/body-read idle bound; a progressing large layer is not limited
to thirty seconds in total. Idempotent blob transfers retry once after a timeout,
broken connection or interrupted HTTP body. Each execution discards its temporary
bytes and restarts hashing from zero. Digest/size mismatches, authentication/status
errors and permanent local storage failures are not retried, except that 429/503
GET responses allow one retry honoring a valid `Retry-After` up to ten seconds
(one second when absent). HTTP dates are supported; malformed or longer delays
return the status without retrying early or waiting unboundedly. Partial data never
becomes a published blob; a retry resets that layer's received-byte observation.
`pull_for_platform_with_progress` selects `linux/amd64` or `linux/arm64`
(`linux/arm64/v8` is an alias), independently of the host. Image records retain
their explicit canonical platform; records missing it are rejected. A reference holds one platform, replaced
atomically on successful pull; existing instances keep their pinned image.
`Create.platform` optionally asserts the native platform. Creation and start
reject foreign images before publication or VM launch; no CPU emulator is supplied.

Docker pull/build, daemonless Session image preparation and the cache service share
one local Image Pack store under the user data directory, `pvisor/docker/images`.
`PVISOR_IMAGE_STORE` overrides this root for all three entry points. An explicit
Session/cache image-store option takes precedence. With only `PVISOR_DOCKER_HOME`
set, the common image root is that directory's `images`, preserving isolated
stores; embedded `Store::open(root)` always keeps images under `root/images`
and ignores environment defaults. See [local image storage](../../docs/src/en/reference/shared-image-cache.md#local-image-store)
for platform paths and layout.

The common root owns `image-pack-v1`, original OCI `configs`, temporary `staging`,
reference/platform `locks` and lifetime-owned `projections`. Imports use one
temporary OCI store and remove downloaded layers/extracted roots on normal
success/failure. Docker pull still resolves manifest/config, then reuses a
matching shared pool revision without downloading layers. Local pool tags remain
available offline until an explicit pull/refresh or another publication replaces
them. Build tags also publish Image Pack references usable by Sessions without a registry.
Short and fully qualified Docker Hub aliases use the OCI parser's canonical
registry/repository/tag identity for catalog lookup, replacement and removal.
Equivalent build tags publish once; distinct tags remain independent. Catalogs
with duplicate canonical identities fail rather than selecting an arbitrary
revision. Existing containers retain their pinned image. Each distinct tag commits
independently; there is no multi-tag filesystem transaction. Container `images.json` remains
its frontend catalog; `rmi` removes catalog references, not shared pool objects.

On Linux x86-64, losing the Docker CLI frontend during cold image preparation
terminates its worker and releases the pull lock. Once the image is ready, the
worker detaches before writing the instance record and rolls back admission if
the new instance ID cannot be sent to the frontend. A successful `run -d` can
exit while the worker publishes the image. The first launch pins the private
extracted OCI root under `cold-imports` in the Docker home. Once publication
finishes, the next explicit start or automatic restart uses the exact recorded
Image Pack revision with the same upper, not the current registry tag. Before
publication, a restart can still use the extracted root on the same boot. Running
VMs and snapshot restores are not switched in place. Pool maintenance retains
the recorded revision even if the catalog tag is removed. Readers and the
publisher hold shared locks; removal of a cold-bound instance, subsequent runs
and pool prune reclaim unreferenced imports. After a host reboot a surviving
instance requires its recorded durable revision. A publication error is recorded
in the import's `publication-error.json`; an explicit pull can retry publication
for future instances.

For ordinary Docker VMs without writable host mounts, OverlayFS declares the
leased, fully extracted OCI root and the private per-launch DNS resolver layer
physically immutable. This permits lower-only metadata caching and, on eligible
Rust guests, immutable-file page reuse and the positive directory read index.
The merged root and upper remain writable. Prefix FUSE views, temporary build
trees and ordinary Image Pack projections are not treated as physically immutable.
Keep the private Docker store out of out-of-band writers for the VM lifetime.

By default, each OCI start waits up to 30 seconds for its generation to become
ready. For a same-host rollout, set `PVISOR_OCI_START_DEADLINE_NS` to an
absolute host `CLOCK_MONOTONIC` timestamp in nanoseconds. Compute it once at
arrival and pass the same value to the parent and its branch command:

```sh
export PVISOR_OCI_START_DEADLINE_NS="$(python3 -c 'import time; print(time.clock_gettime_ns(time.CLOCK_MONOTONIC) + 3600 * 10**9)')"
pvisor run -d --branchable --name parent IMAGE COMMAND
pvisor container branch parent --names child1 child2 child3 child4
```

Image preparation consumes the same budget. Startup admission checks and each
child's readiness wait use the remaining time. In-flight image or filesystem I/O
and failure cleanup can outlast the deadline. An admitted parent can still become
ready after the caller times out. With `PVISOR_STARTUP_TIMING=1`, a wait that
continues past 30 seconds emits `oci.start.wait.30s`. The wait, guest Ping
response, ready publication and caller observation carry the same generation ID.

On Linux x86-64, set `PVISOR_OCI_EPHEMERAL=1` on `pvisor run` for a
one-shot cold OCI import. The worker admits an eligible verified root and
skips background Image Pack publication. Each instance and its forks pin the
import until removal. Recreate the instance from OCI after a host reboot.
Published images are still usable, and an explicit `pvisor pull` still
publishes an image. A cold miss requiring synchronous conversion or explicit
in-process registry credentials returns an error in this mode. Leave the
setting unset or use `0` for the usual background publication.

In a one-shot import, the importer unlinks each private layer download once
the final occurrence of that digest has a verified archive ready to unpack.
Repeated layers reuse the same download. An uncompressed private tar stays
open through extraction. The VM and its forks retain the extracted root.

On Linux cold runs, `PVISOR_OCI_PREFIX_REUSE=1` enables a verified read-only
prefix shared by matching OCI layer chains in the same local image store and
host boot. Each import applies the remaining layers to a private FUSE view.
The default split requires 512 MiB of compressed layers and at least one remaining
layer. Set `PVISOR_OCI_PREFIX_LAYERS` to choose a positive prefix depth and
`PVISOR_OCI_PREFIX_MAX_SUFFIX_LAYER_BYTES` to use ordinary extraction when
any known suffix layer size reaches the given limit. Hosts without accessible
FUSE and unsupported prefix hardlinks also use ordinary extraction.

Published `Image` records require `CachedImage`, binding the pool location and
immutable handle. There is no directory-root field or fallback. Private builds
use a distinct backing type in `Image<BuildSource>`/`Instance<BuildSource>`;
their working-tree descriptors cannot deserialize as published images. Embedded
consumers call `Store::open_image`, retain the returned
`ImageRoot` through all OverlayCore/VM access, and use its `rootfs()` as the lower.
That path is a temporary metadata/sparse-file projection: native host reads must
not bypass the filesystem backend. Ordinary VM reads fetch only needed content
blocks, with bounded decoded memory caches and no persistent raw block mirror.
The Rust guest can reuse pages for eligible immutable Image Pack files through
the [immutable-data OPEN protocol](../pvisor-vm/README.md#independent-immutable-lower-data-objects).
Cold faults still fetch decoded data over virtio-fs; the compressed pack is not
directly mapped into guest memory.
Copy-up may materialize a whole file in the projection before copying into upper;
normal projection teardown removes it. Old directory records, missing platform
fields and retired raw/paged V1 storage are rejected. Pinned prerelease radix V2
images remain readable; new writers use Image Pack V1. Re-pull or rebuild to
publish in the new format. Existing stores are not converted or deleted.

Remote bindings set `CachedImage.repository` to an immutable S3 or HTTP(S)
repository. The binding overrides the local pool; remote failures do not
trigger an OCI pull or local-pool fallback. Explicit pinned mirrors may serve
the same publication. Former IPFS bindings fail to open and must be rebuilt
or imported from a supported repository.

`ImageRegistry` describes ordered, credential-free roots and whether each is
authorized to resolve names. `Store::resolve_image_repository` chooses the first
valid authorized `refs/NAME.json`, pins its publication SHA, and verifies the
template against it. `CachedImage.mirrors` records up to seven ordered fallbacks
for that same hash-named publication; configuration changes cannot retarget
running images. `CacheClient::from_repositories` reconstructs the same read-only
policy outside the daemon. Source failover occurs before accepting verified
objects/frames, including corrupt-source recovery, with five seconds per source
and thirty seconds per mirrored read. Local/single-source contracts remain intact.

`Store::publish_registry_image` adds a conditional mutable name-index commit
after a complete immutable bundle. Uncertain acknowledgements are reconciled,
and conflicting writers cannot silently replace an unobserved winner.
`Store::publish_image_repository` publishes a local image plus a caller-owned
portable launch template to an S3 prefix or `file:///ABSOLUTE/PATH` mirror staging
directory. Dependencies precede the hash-named `image.json` visibility point.
Existing objects must match exactly, including after uncertain write responses;
publication never overwrites immutable bytes. `Store::read_image_repository`
fetches the bounded template without downloading image contents. Templates and
repositories must be trusted by the caller; pinned handles authenticate subsequent
metadata/content, not publisher identity. Failed uploads can leave unreachable
objects and there is no automatic remote GC.

`Store::push_image` selects one local catalog snapshot and publishes its portable
`Image` descriptor through that same exporter; it never pulls a missing source
or changes the catalog. `Store::pull_image_repository` authenticates that
descriptor, the original OCI config and the pinned root before atomically
installing a reference. Existing names require explicit refresh; failed imports
leave their previous record unchanged. Original configs travel as bounded,
digest-checked `configs/SHA256.json` assets, so inspect, health checks and later
builds retain the OCI defaults. `Image::inspect` reads only local metadata and
exposes remote source/handle/digest/platform under `Pvisor`. Prepared templates
retain their existing descriptor schema; `Store::import_image_config` also
accepts older prepared publications without that optional asset, for runtime
compatibility. Those older imports cannot supply full OCI metadata to inspect.

`PVISOR_CACHE_LOCATION` selects direct storage by URL: `file:///`, `s3://`,
`gs://`, or `https://` / `http://`. HTTP defaults to read-only; writable mode
is rejected. `image push --to` and `image pull --from` share URL validation, and
local bundles can be imported directly without a server. S3 uses host AWS
configuration; GCS uses OpenDAL with host Google credentials and conditional
writes on object generations.
No credentials belong in image records or guest environments. Exact bounded
Range reads, disabled redirects/transformations, TLS verification, finite
admission/deadlines and bounded retries protect lazy reads. Host `SSL_CERT_FILE`
can add a private CA. HTTP remains plaintext; use HTTPS for public distribution.
See the daemon README's S3/HTTP section for publication, mirror synchronization,
failure semantics, and the low-pressure loopback chaos/TLS test commands.

`Store::export_image_pool` exports one local pinned revision and its encoded
dependencies into a new directory. It omits other revisions, tags, credentials
and projections. Export checks V1 blobs against the reachable index, including
the seek table and all frame slots, and refuses to publish unreferenced content.
Treat the exported image, including its config/environment, as public. The
destination must not exist; failure can leave a partial export.

Writable filesystem/S3 cache preparation imports OCI sources under a scoped
`staging/.import-*` directory, removed on success and error after publication
finishes. They retain no raw OCI layers, extracted roots or prepared records.
Read-only preparation needs no local import directory. Registry TLS can add a
PEM CA bundle through the host-only `SSL_CERT_FILE`; invalid bundles fail closed.
For writable filesystem caches, `CacheClient::prepare_with_blobs` resolves the
manifest through OCI and reads the config and layers from a supplied, immutable
SHA-256 directory. Missing or corrupt seed blobs fail preparation.

Pool, filesystem and S3 writers use Image Pack V1. Independently compressed
directory indexes refer to an encoded blob and a compressed frame range. Small
files form frames in basename byte order; directories aggregate frames bottom-up.
Large files pack consecutive 1 MiB frames separately. Identical blob bytes
share an SHA-256 key regardless of publication history. Each blob ends in a
standard Zstd seek table; readers use authenticated offsets from the index.

The default pool target is 32 MiB of raw payload. Set the host writer's
`PVISOR_IMAGE_BLOB_TARGET_MIB=64` to initialize a separate pool at 64 MiB. The
target is fixed at the first write, and an explicit mismatch is rejected.
The encoded object itself is capped at 64 MiB including its footer.
Image Pack V1 storage is independent of socket envelope version 2.
The index object limit is 64 MiB, controls 1 MiB, with at most 1,000,000 entries
and 2,000,000 content spans; object limits can be reached first. Publication still
plans metadata in O(N) memory while staging encoded content on disk and bounding
upload concurrency. See [the storage design](../../docs/src/en/design/experimental/image-pack/index.md).

Fixed V2 direct-image attachments additionally register a stable *logical*
namespace lease; legacy sources do not. Experimental
`PVISOR_VM_FS_LOGICAL_DIRECTORY_CACHE=1` lets eligible no-journal VM image views
use the existing guest directory mirror without declaring their growing physical
projections Immutable. The default is off. Every lower must be physically
Immutable or have an exact-root trusted backend lease; live/native mutable
directories and staged apply journals never gain eligibility. Native metadata
caches, DAX and data-object qualification are unchanged by this switch alone. Capture/restore of an
enabled logical-mirror owner is explicitly unsupported.

Separate `PVISOR_VM_FS_LOGICAL_DATA_CACHE=1` additionally opts eligible Linux
no-journal V2 views into independent guest content-page caching. It uses the
leased logical object/length domain, not native placeholder inode identity.
Native open-description checks, verified content reads, upper separation and
capture refusal remain. Guest/host writeback and DAX are outside this experiment;
the flag defaults off and old peers retain ordinary reads.

`PVISOR_VM_FS_REUSE_LAZY_NODES=1` is a default-off direct-image experiment.
Only fixed V2 sources reuse a positive Node after this projection has completed
its full no-symlink ancestor walk and native publication. Reuse consults the
existing inode/path tables; no second metadata cache or negative cache is added.
Unprojected names, legacy sources and traversal failures retain the original
walk. Values other than `0`/`1` fail attachment before serving requests.

`PVISOR_VM_FS_STREAM_LAZY_READS=1` streams verified content-cache slices into the
VM reply sink instead of constructing an intermediate owned payload Vec. It is
default-off (`0`), rejects other values, retains normal block verification and
EOF rules, and does not retain guest buffers after the request. A failed request
may have copied a verified prefix but must publish an error, not a partial success.
Native FD reads and the host FUSE owned-buffer path are unchanged.

`PVISOR_VM_FS_DIRECT_LAZY_COPY=1` lets fixed V2 direct-image producers fill Core's
private upper temporary file from verified blocks, without first materializing
and syncing a complete native lower copy. It is default-off, rejects other values,
retains preimage/metadata/source validation and full-length checks, and never
publishes a partial destination on error. Ordinary and prepared copy-up paths
use the same capability. Snapshot export and explicit native lower materialization
retain their existing behavior; this does not implement block/extent COW.

Guest mmap uses the existing ordinary virtio-fs/page-cache path; this change does
not enable DAX or make the mutable physical projection Immutable. A cold small
read can decode an entire content chunk; warm-cache latency and mmap performance
need separate workload measurements. Pool compression/deduplication tests are
not Docker disk-use comparisons. Local pool imports explicitly reject arbitrary
xattrs other than the existing ownership/mode override rather than dropping
required attributes. On macOS, the exact host-only `com.apple.provenance`
attribute is ignored during import without removing or changing it on the source;
other attributes, including other `com.apple.*` names, remain rejected.
File ownership, modes, timestamps, symlinks and hardlinks
retain the cache contracts.

Import extraction and intermediate build stages are temporary and are removed
on ordinary success/failure. Abrupt process death can leave temporary directories.
Pool data/revisions remain after `rmi` because stopped containers may reference
them. `pvisor image prune` reclaims unreferenced revisions, HEAD records and
content objects, abandoned import staging and stale writable projections; it
protects catalog tags, container-pinned revisions, lease-held active projections and
the default 24-hour grace window. `--dry-run`, `--all`, `--until` and `--keep-storage` are explicit; a
keep target never deletes referenced data. `pvisor image df` reports format,
pool and projection usage, and `pvisor image verify` reads every reachable
content object and fails on a missing or corrupt root. Background GC is not
scheduled automatically, and the persistent encoded block cache retains its
separate lifetime. Failed publication does not replace existing catalog tags,
but can leave unreferenced pool objects for the next sweep.

Each launch self-executes a detached owner and a separate native VMM. Embedding
applications using `docker::Store::start` must dispatch
`docker::internal_if_requested` at process entry, before threads or normal CLI
parsing. Lifecycle mutations use the catalog lock, and both owner and VMM hold
independent lifetime leases. A private inherited pipe terminates the VMM when
its owner dies. Stop escalation goes through the current owner and generation;
lookup and force-stop publication share the removal lock, with no lock held
while waiting for termination. This prevents `--rm` teardown from racing a
force-stop record into a deleted instance. No command signals a host PID saved
in metadata. `Store::stop` treats `Duration::MAX` as an infinite graceful wait,
matching CLI `stop --timeout -1`; it never writes a force-stop record in this
mode. Finite unrepresentable monotonic deadlines fail before signal delivery.
VM setup errors and workload
exit codes remain visible in completion records and instance output.
Concurrent starts join the same starting generation and wait for its bounded
readiness or failure; they do not spawn a second owner or reject a healthy
in-progress launch. Waiting for generation readiness never retains the catalog lock.
New launches acquire the owner lease during catalog admission and transfer that
same open file description across self-exec. Detached owners validate the
descriptor and generation before touching VM resources. Liveness observations
cannot steal the acquisition window or make concurrent starts all fail with a
spurious existing-owner error. Failure to spawn releases the admitted lease.
Liveness probes use compatible shared locks; only an owner's exclusive lease
makes them report active, so simultaneous observers cannot report one another
as an owner or make a stopped-container removal spuriously busy.
Startup observes instance state before checking the generation's completion
receipt, so a rapid exit or automatic removal cannot turn a committed workload
result into a launch failure between those observations.
Unlocked catalog scans tolerate an unrelated record disappearing during
automatic removal; malformed records and other read failures remain errors.
Foreground output following likewise observes owner leases before completion,
preserving a concurrently committed exit code instead of reporting owner loss.
Foreground `--rm` waits for physical instance removal before returning the
committed exit code, allowing immediate name reuse. A committed result remains
latched after owner exit; removal that still has not finished after thirty
seconds reports a cleanup error and retains the record for inspection.
The completing owner removes its instance and anonymous volumes under the
catalog lock while retaining its own lease. It does not unlock and compete with
client liveness probes through the public stopped-container removal path.
Liveness probes open existing lease files without creating them, so observation
cannot recreate a lock while the owner is deleting its directory. Anonymous
volume retention considers other containers, excluding the instance being removed.

Published TCP relays cancel the guest tunnel on client reset or failed input
writes, releasing the bounded connection slot without waiting for the guest
application to time out. Orderly client write-half close still forwards EOF and
allows the complete guest response. Completion cancels blocked companion pumps
before joining them; cloned descriptors must not retain finished tunnels.
Publication bind failures identify the host address/port and guest port while
retaining the underlying I/O error. Address conflicts use the stable diagnostic
`address already in use`, independently of platform/toolchain error wording.
Published listener workers are cancelled and joined before completion and owner
lease release, so a successful stop cannot leave the old listener bound while
the owner finishes its remaining teardown.
Readiness polling wakes immediately for new connections while retaining a
bounded cancellation check. Listener failures terminate the generation with a
diagnostic instead of silently leaving a live VM with an unavailable endpoint.

The host translates Docker defaults into generic guest process/mount options,
including the Docker capability bounding set and `TERM=xterm` for TTYs unless
an image or explicit value/unset wins. The guest has one launcher and
PID-1 reaper shared by Sessions, the initial workload and exec. An optional host-CID
vsock adapter adds same-VM exec, stdin, signal delivery and TCP publication;
it owns no separate process lifecycle or host filesystem/lifecycle authority.
Ordinary Session configurations retain inherited identity/session/stdio defaults.

The Docker network resolver lower keeps its host directories private (`0700`)
while carrying the image's guest ownership and permissions for `/` and `/etc`.
An absent image `/etc` uses guest root ownership and `0755`; the injected resolver
file is guest-root-owned `0644`. This prevents DNS setup from blocking non-root
`run -u` and `exec -u`, without widening image directory permissions or host access.

`docker::build` constructs native OCI images without a build daemon. Each RUN
self-executes the existing container VM path under a private build store, with no
user mounts, and is killed/reaped before host-side COPY or export. An inherited
pipe terminates the VMM if the frontend dies. Context capture uses directory
file descriptors and no-follow opens; destination links resolve against the
guest root. Completed stages temporarily export the merged OverlayCore view as a flat OCI
layer and reimport it. Final publication commits the shared local content pool
before replacing catalog tags; temporary layouts/rootfs trees are then released. This reuses logical guest ownership/mode without installing host
setuid bits. Context capture and each COPY preserve regular-file hardlinks,
including links spanning directories or separately selected sources, without
linking the private snapshot back to host source inodes.
Rootless Linux exports private host-user-owned symlinks as guest root in OCI
output, without chowning host files. Non-root symlink ownership is rejected on
hosts that cannot represent it; this is not full guest symlink-owner support.
Failure never publishes a partial stage. Unsupported special files
and file capabilities fail explicitly. See the CLI README for the Dockerfile
subset, lack of instruction caching and platform validation limits.

### Generation-scoped staged binds (Linux only)

The pVisor extension `run -v HOST:GUEST:stage` stages an existing explicit host
directory independently of the container image rootfs. `docker::Mount.staged`
selects this path; ordinary `ro`/`rw` binds and named/anonymous volumes keep their
existing behavior. Managed volumes cannot opt into `stage`.

Each staged bind gets its own Session stage and completion-bound project scope,
recording the canonical source, instance identity, guest target, mount index and
launch generation. The container owner holds the stage leases while the VMM is
live, then seals the stages and publishes completion evidence. Apply writes only
to the recorded host source; relative selections are scoped to that directory.
Neither guest rootfs writes nor bind staging authorizes writeback to host `/`;
`--rootfs` is refused for staged-bind apply.

`Store::staged_mount_stage` resolves an instance name/ID and an optional exact
absolute guest target (`--mount` in the CLI). Omission requires exactly one
staged bind; direct binds and managed volumes are not review/apply/drop sources.
Resolution and shared Session operations recheck the generation binding, leases and
completion evidence; a live instance refuses review/apply/drop.

Admission rejects `--rm` with staging, any mixture of staged and direct-writable
mounts, and overlapping host sources or guest targets involving staged mounts.
Apparently disjoint writable paths do not establish source independence;
disjoint read-only mounts are permitted. Host `/` and aliases with its filesystem
identity cannot be staged sources. `stop` neither applies nor drops changes.
Restart requires every staged bind's changes resolved and starts a new generation.
Pending apply or unknown completion/recovery evidence blocks cleanup, including
force removal; retain records for explicit reconciliation rather than deleting
them. Partial apply keeps remaining candidates; drop does not undo applied files.

This is a scoped review/writeback mechanism with no automatic test execution,
atomic multi-file transaction or rollback of network/service effects. For
preview, partial apply/drop and multiple-mount workflows, see the
[staged-bind CLI contract](../../docs/src/en/reference/cli.md#container-staged-binds).

The supported CLI profile and its explicit differences from Docker are in the
[application README](../pvisor-cli/README.md#docker-command-profile-experimental).
A passing catalog or protocol test does not establish Linux/KVM acceptance,
Docker SDK conformance, database durability or performance.

## Source and application boundary

Runtime APIs are exported explicitly from `src/lib.rs`: `PVisor`, Session/Execution
handles, configuration and feature settings, `session_service`, durable Session/checkpoint
records, transport, and filesystem review primitives. The implementation module
`runtime` remains private. The runtime library has no Clap dependency and does
not depend on `pvisor-cli`; application enums are parsed by app-local Clap
adapters. Clap is retained only as a development dependency for standalone
runtime demonstration/measurement examples.

The supervisor retains `GatewayDriverConfig` as one configuration owner rather
than copying its fields into a second configuration model. Execution-local bound
wait adapters and listening endpoints are runtime state. Binding ephemeral ports
does not rewrite the configured policy or credentials; the diagnostic snapshot
uses a separate copy with the actual endpoints and existing credential redaction.
Snapshots remain observations, not inputs that can change an active policy.

RAM/native-runner and image-source environment names and environment-only readers
are defined in private `src/env.rs`. Domain validation remains with the owning
configuration/source types. Existing public cache constant import paths remain
compatible; this is not a global environment registry or a new cross-crate API.

Journal storage and trace production use `pvisor_journal::api::{JournalStore,
TraceProducer}` alongside the opaque `Journal` and `Trace` owners. The existing
`trace` module explicitly re-exports these contracts; trace identity is immutable
and supplied through `Trace::with_id` when it must match a Run. Durable filesystem
barriers call `Persistence` through `DurableFiles` directly, while runtime JSON
publication and Run persistence diagnostics retain their own helpers.

Application sources live under `../pvisor-cli/`: `src/cli/`, `src/companions.rs`,
and two entries in `src/bin/`: `pvisor`
and `pvisor-replay`. Daemon pool lifecycle belongs in
`../pvisor-daemon/src/memory_pool.rs`; the node client remains in `src/node.rs`.
Feature listing and cache argument
parsing also live in the application. Executable-dependent integration tests
live in its `tests/`; runtime-only tests remain here. Tests combining command
execution with runtime APIs link both crates from the application test suite.
The detailed command, platform, storage and memory limits above remain relevant
to embedded callers where they describe runtime behavior, and to the installed
application where they describe frontend behavior.

## Lazy image reader and transport

Lazy storage V2 uses compressed directory frames and `pvisor-v2:` immutable
handles. Reader and transport capabilities below are independent of the storage
version; OCI contents, guest commands, copy-up/export ownership and the
physical-lower stability declaration retain their contracts.

Image preparation resolves environment/configuration, transport validation,
default-server probing and local-pool fallback in one private source resolver.
Only an implicit default server's connection refusal or missing socket permits
fallback; authentication, protocol and explicitly configured source failures
remain errors. `PVISOR_CACHE_SERVER=off` selects local storage.
Setting a cache token or read-only override also makes discovery
explicit; a non-Unicode token is an error rather than an ignored credential.
TCP endpoints require a literal loopback address and `PVISOR_CACHE_TOKEN` of at
least 16 bytes; there is no built-in TLS, so remote access uses an SSH tunnel.
`pvisor image stats --endpoint tcp://127.0.0.1:PORT` returns that server's
process-local counters: requests, opens with cache hits/misses, prepares, reads,
metadata reads, bytes, errors and latency. They reset when the server restarts;
without `--endpoint`, `image stats` reports durable local store usage instead.
Attachment uses capabilities derived from the validated source, without
reinterpreting address prefixes. Capability parsing starts no transport workers:
the Linux runner creates the host-network bridge before constructing its final
Unix client, preserving single-threaded namespace setup.

- Capable TCP/Unix services advertise optional `metadata_pages` in Prepared.
  The client loads authenticated directory radix frames, including permissions,
  ownership and symlink metadata, rather than issuing Stat/List RPCs. COMMIT
  authenticates root.bin, which anchors the frame-reference tree. Only six
  immutable metadata basenames are accepted, with bounded ranges. Legacy JSON
  response receipts are neither trusted nor written in this mode. Invalid
  metadata fails without silently falling back to RPC; invalid local encoded
  cache frames may be refetched. Decoded nodes have a 16 MiB/4,096-entry LRU;
  evicted allocations held by active readers live until their last `Arc` is
  released. These caps bound cache retention, not all active-reader memory. Content
  frames have a separate 64 MiB/4,096-entry cache. Same-key misses coalesce with
  bounded concurrent admission. Persistent encoded disk caches have no total
  eviction quota. Initial immutable-object,
  header and root-page reads are synchronous: runner lower reconstruction happens
  before Linux user-namespace setup, which requires kernel-level single-threadedness;
  joining temporary reader threads is not a safe substitute.
- Services without the capability, older private bindings and non-socket
  transports retain the RPC path. On the second uncached child lookup in a
  directory, fetch up to two validated directory metadata pages. At most 64 directories are admitted per backend
  lifetime, and only eight pages remain resident. Retained nodes and exact
  persistent positive/negative metadata hits take precedence over prefetch.
  Complete inventories can establish absence; partial, evicted or failed
  inventories fall back to exact stat. Looked-up attributes and proven negative
  results are persisted under the immutable metadata identity for remounts.
  Prefetch never downloads file content or projects speculative guest names.
- Remote list continuations are opaque and separate from local directory/FUSE
  cookies. Resume after page eviction replays from a retained boundary or zero;
  local ordinals are never passed to the portable index as remote cursors.
- TCP/Unix readers negotiate framed protocol 2 with harmless Ping requests and
  reuse up to four connections per client. TCP uses NODELAY on both endpoints.
  Idle client streams expire after four seconds, before the server's five-second
  idle timeout. Authorization is checked on every envelope; bodies remain
  length-bounded and SHA-256 verified. Fully framed application errors preserve
  their error kinds and permit reuse; framing, transport or integrity errors
  discard the stream. Ordinary cache clients do not replay failed actual requests;
    the private bridge's pinned read clients have the bounded exception below.
- Only protocol 2 is accepted. One harmless Ping negotiates each new stream;
  refusal, EOF or invalid replies fail without reconnecting through an older
  protocol. Filesystem/S3 object transports do not use the socket pool; metadata
  prefetch still applies.
- The service admits at most 64 connections, separates their framing/idle waits
  from 16 file workers and two preparation workers, and bounds each pending
  request queue to 16. Saturation returns a busy error or closes an unadmitted
  connection; callers must handle these failures. Idle connections and long
  preparations do not occupy file workers.

The Linux private host-network bridge accepts only envelope 2
(sequential persistent exchanges). It admits at most 32 connection handlers,
separates frame/idle/write waits from four execution workers, and bounds queued
requests to 16. Queue saturation returns a framed busy error; unadmitted
connections close. Each exchange is confined to the pinned immutable handle
and metadata whitelist. On both bridge hops,
private clients retry an exact-handle Stat/List/Read or whitelisted Metadata at
most once on EOF, broken/reset/aborted/disconnected transport or connect refusal.
The failed lease is released, and retry uses a fresh V2 stream. Pool wait, connect, handshake and body I/O
share the original per-hop deadline. Timeout, busy/not-found/auth errors,
malformed frames/digest declarations and verified-body digest mismatches are
not retryable. Prepare/Open and ordinary clients retain no-replay semantics.
Old private bindings without retry context default to no replay.

The allowance is per hop, not a propagated end-to-end budget: failure on both
legs can produce up to four upstream read executions. A downstream timeout does
not cancel already queued/executing upstream work, whose outcome may be unknown.
Only immutable read operations qualify; no mutation is replayed. Detached bridge
threads live in the dedicated child process, never the pre-namespace VM runner.

The single-exchange bridge and `PVISOR_LAZY_BRIDGE_V2` switch are removed. Optional `PVISOR_LAZY_BRIDGE_METRICS_DIR` must name an existing same-user
private directory. Bridge-created shared counter files contain only aggregate
counts/timings, not credentials or image paths; read after process teardown.
Live snapshots are approximate, killed-process gauges may remain nonzero,
and files are not reboot-durable. The benchmark caller owns file cleanup.

For engineering comparison only, set
`PVISOR_LAZY_IMAGE_V2=0` before constructing the client and VM runner to disable
client index pages, metadata prefetch and connection reuse; the wire protocol
remains V2 in every mode. Set `PVISOR_LAZY_INDEX_PAGES=0` with V2 enabled to retain the previous
RPC/prefetch path and pooling. These are private
rollout/benchmark overrides, not a persisted image-format version or CLI feature.
Both A/B modes retain the shared pagination and correctness fixes. The inherited
host environment carries the setting through private runner reconstruction.
See the [archived same-artifact NumPy A/B](https://github.com/DeepLink-org/pvisor/blob/555e750105e8072e0b85030dfb36226c66dae206/benchmark/pvisor/lazy_image_v2.py); historical
Docker measurements are a different cohort. Contract tests cover real portable
pagination, negative-cache remounts, bounded prefetch, Unix/TCP framing, rejected V1
envelopes and concurrent service progress. Linux KVM performance measurements do
not establish macOS/HVF, live S3 or WAN coverage.

## Native host-root private backing (Linux)

Mountless stages targeting `/` with the single lower `/` select
`OverlayLayout::with_private_backing()` before constructing Core. The VM adapter
selects the same contract, including ordinary `spawn --rootfs host` with that
layout. This keeps a mode-0555 host root from making the private upper unusable
by a rootless server. Guest identity remains the host root's logical UID/GID/mode;
only private physical backing uses owner-accessible directory/file permissions.
The root marker and per-object virtual identity survive repeated initialization.
Other workspace/image and ordinary host FUSE layouts keep their defaults.

Review/apply must publish logical metadata, not backend permissions or control
xattrs; raw snapshot copies retain the separate backing representation. See
[overlay-core's contract](../pvisor-overlay-core/README.md#explicit-private-vm-backing-metadata-linux).
No host-root permissions or temporary-directory environment workaround is used.

## Physical lower stability (explicit experiment contract)

Embedded callers may set `OverlayHint::lower_mutability` to a per-physical-lower
`Vec<pvisor_overlay_core::LayerMutability>` in `lower_dirs` order. Empty defaults
to all mutable. Execution preparation validates nonempty length and exact canonical
identity/order against the final normalized stack; promises cannot silently
transfer to inserted targets or frozen copies. Host mounts receive the declarations
through `OverlayMountConfig`; native VM handoff serializes `lower_mutability`
alongside `lowers`, retains it in `OverlayDeviceSpec`, and projects it into
`pvisor_vm::api::OverlayConfig`. Runner metadata omitting the field defaults
to mutable. Restored/rebound copies are not automatically promoted. The enum
lives only in overlay-core; no duplicate runtime contract is introduced.
New low-level host/VM mount APIs default their lowers to Immutable. The runtime
expands unspecified transparent rootfs/live workspace declarations to explicit
Mutable at handoff, preserving external-edit visibility on startup and restoration.
Authenticated prepared bases retain their explicit Immutable declarations.
When VM networking prepends the execution-owned synthetic resolver lower, it prepends
an immutable declaration to an explicit mutability vector as well. Existing
declarations keep their original physical-layer association. With no declarations,
the previous lowers remain mutable and only the private resolver is immutable.
Resolver preparation tests exercise the production preparation function and VM
builder validation, including disabled networking and local write failure, without
booting a guest or requiring firmware.

**No automatic image/frozen promotion in this first version.** Host rootfs and
arbitrary prepared `--rootfs` directories are mutable. OCI extraction uses
content-addressed atomic publication (`image/oci.rs`) but retains writable host
permissions and does not enforce a lifetime lease against external changes.
VM lazy images have immutable remote logical metadata, but their physical
projection (`image/cache/direct.rs::Projection::project`) creates names/links and
updates metadata on demand; that projection is not a stable physical lower.
Host lazy read-only mounting alone is not a lifetime stability proof. Frozen
baseline selects observation semantics, not an immutability guarantee. All
these paths therefore conservatively retain mutable declarations; an owned,
externally stabilized experimental lower can use the explicit contract.

For a sealed root lower, embedded callers can explicitly transfer a
`SnapshotBase` from `SnapshotStore::import_base` into
`VmExecutor::with_rootfs_base`. The configured `VmSettings.rootfs` must name that
exact canonical generation; a different directory or restored executor is
rejected. The executor and its clones retain the base GC lease through native
teardown. Ordinary rootfs paths and `rootfs_immutable` do not opt in. The owned
store must remain private and unmodified by external writers. An execution-owned
synthetic resolver lower, when needed, is fully written before VM entry and
retains its owner through exit; its declaration preserves the lower stack's
identity and order. Writable uppers retain their normal behavior.

Ordinary VM CLI runs can select a durably prepared physical rootfs independently
of the live workspace. Prepare the base with `SnapshotStore::prepare_rootfs`
and use the returned base's `reference().id` for `BASE_ID`.

```bash
pvisor spawn --vm --rootfs-base-store /opt/pvisor-bases --rootfs-base BASE_ID -- /bin/sh
```

The source must be quiescent and independent of the store. Initial preparation
copies and fully verifies its content/native metadata; external hardlinks and
special objects fail. `SnapshotStore::prepare_rootfs` imports and durably pins
the generation; `retain_prepared_rootfs` idempotently pins an existing owner from
the same store. The private catalog atomically publishes a versioned record and
a hardlink to the base reference marker. No removal API is provided: these pins
survive preparer/process exit, GC and stopped Sessions until a future controlled
deletion mechanism. A saved JSON path/id alone does not retain an ordinary base.

`open_prepared_rootfs` checks the bounded record, pin identity and small seal,
then acquires a lease without a full tree audit. External store mutation is
unsupported; use `SnapshotBase::verify` for an explicit audit. CLI Session owners
open before resolving their layout; `VmExecutor::new` also consumes the typed
`VmSettings::prepared_rootfs` selector for SDK callers and retains the owner.
Its optional resolved `rootfs` must match exactly; `image` conflicts. A restored
executor rejects the selector override. This source does not support native
execution checkpoint capture/restore: capabilities report capture unavailable,
Session capture admission rejects it, and no native capture binding is installed.
Ordinary workspace logical checkpoints retain their separate behavior.
Native runners independently re-lease
the base before their sandbox and retain it until teardown.

Configuration uses `[vm.prepared_rootfs]` with `store` and `base = { id = "..." }`.
The two CLI options are required together and conflict with `--rootfs`; host,
container and JSON `--spec` reject them. Store/workspace/stage/extra guest sources
must be independent canonical trees. The store must not be guest-visible or
writable. Only its selected rootfs subtree becomes an Immutable lower; workspace
snapshot/version semantics remain separate. Legacy configurations default to no
selector; host `/`, arbitrary paths, OCI caches and lazy projections retain their
original declarations. Lower-data caching and writeback/DAX are not enabled by
rootfs selection.

On Linux x86_64, a fresh native launch with an authenticated prepared-rootfs
selector, its matching retained `SnapshotBase`, and no capture/restore binding
requests read-only local-FLUSH elision when
`PVISOR_VM_FS_READONLY_FLUSH_ELISION` is unset. This preference is applied only to
that native child, without changing the Host environment or generic VM worker
default. Explicit `0` disables it; explicit `1`, invalid values and non-UTF8
values pass unchanged to the existing strict worker parser. Other platforms,
ordinary rootfs/Immutable declarations, and SDK callers using only
`with_rootfs_base` retain the unset-off behavior and their existing checkpoint
capabilities. SDK callers consuming the authenticated `prepared_rootfs` selector
share its existing capture-unsupported contract and this scoped Linux default.
Actual negotiation still requires the guest capability, guest cache, WB0/DAX0
and compatible lock support; each successful OPEN still checks Core policy and
the actual read-only Immutable regular lower descriptor's native filesystem.
Upper, Mutable, writable and otherwise ineligible handles retain ordinary FLUSH.
Older guests fall back without the capability. Guest write/error barriers and
RELEASE remain unchanged; this default does not enable data caching or repair
unrelated page-mapping or writeback behavior. Launch-environment contract tests
do not establish additional platform or workload performance coverage.
Local CLI preparation rejects both source and destination paths that overlap
the canonical Host authority before any store initialization or copying, even
without an active Session owner. It never copies Host credentials into a base.

The runtime also exposes `SnapshotStore::prepare_workspace`,
`retain_prepared_workspace` and `open_prepared_workspace`, returning the existing
`SnapshotBase` owner. They import a quiescent workspace or retain an already
imported base in a separate `prepared-workspace` catalog. Its versioned,
purpose-bound record and hardlink pin survive preparer exit, GC and stopped
consumers. Rootfs-only catalog entries cannot authenticate as workspace entries,
or vice versa; a base may be explicitly retained in both catalogs. Existing
`prepared-rootfs` directory names and version-1 record bytes remain compatible.
Warm workspace opens authenticate the small record, pin and seal, without a full
tree audit; `SnapshotBase::verify` remains the explicit audit. Keep each acquired
lease until its consumers stop, and keep the private store externally unmodified.
Source and store must be independent canonical trees, and import retains all
existing content/native-metadata, special-object and external-hardlink checks.
These APIs provide storage ownership only: they do not add a CLI selector,
change workspace/stage/apply semantics, or enable VM cache experiments.

Embedded callers can transfer a prepared workspace owner into
`PVisorBuilder::with_workspace_base(base, live_target, Arc<VmExecutor>)`.
The actual native executor must own an authenticated prepared rootfs, and its
store must be independent of the workspace store. The builder selects and binds
that exact executor; replacing it with another executor or a transparent wrapper
is rejected at admission. Host `/`, arbitrary rootfs paths, restored executors,
compose layers, host-mounted merged views and existing workspace stages are
unsupported. Explicit durable storage and a fresh stage are required. Existing
canonical writable/control/Gateway paths must not overlap either private store.

The runtime retains the workspace and rootfs owners through the builder, admitted
Execution and native teardown. Under the original RunLease, it creates a new compact
Core/stage with the sealed generation as its single Immutable lower and frozen
baseline; `live_target` remains the separate writable apply destination. This is
fresh initialization, not `ExecutionOverlayHint` restoration. Ordinary SDK RunSpec
inputs receive the trusted workspace/rootfs split without private VM metadata.
The actual native handoff checks the lower, baseline, target and declaration
against that owner. The child retains its existing independent seal/lease/content
index authentication; it does not add a second catalog-purpose wire protocol.

Reads stay on the selected generation while external edits to the live target
remain external. Mutations retain normal copy-up/preimage behavior, and applying
selected changes rejects conflicting target edits. This is not whole-read-set
transaction isolation. A private `workspace-baseline.json` records the exact
workspace/rootfs selectors and live target. Stopped-Session apply reauthenticates both
catalogs and their relationship to the record under the existing lease, retaining
both owners through commit; a receipt path alone is no proof. Apply uses only the
recorded live target, and target-contract tampering is rejected against that
receipt. The runtime request has no target-override field. General compose
restrictions remain. Workspace logical checkpoints remain distinct from native
execution capture/restore, which the required prepared-rootfs executor rejects;
workspace checkpoint creation/read-only review remain available, while logical
checkpoint restore/fork is refused before creating child backing. A retained
workspace-catalog owner also identifies this limit if the original stage is no
longer present. Native capture/fork/resume independently reject the actual owned
stage receipt, even if a supplied restoration config omits the selector.
Relaunch must explicitly reconstruct supported ownership, not promote saved
paths; a managed prepared-workspace selector without a matching runtime owner is
refused before starting an Execution. This entry alone adds no CLI selection, automatic reimport, cache switch
or measured performance benefit.

`PVisorBuilder::on_executor_output(Fn(&ExecutorOutput) + Send + Sync + 'static)`
provides read-only executor observation without a wrapper. It runs synchronously
after an invoked executor returns and before any driver teardown or stage seal;
it does not run for admission failure or cancellation before invocation. The
callback must not block, panic or reenter runtime operations. CLI adapters can
retain their pre-teardown cancellation notifications while keeping the exact
native executor binding.

The `filesystem_owned_inputs` engineering example prepares independently copied,
verified rootfs/workspace generations once with `prepare --rootfs DIR
--workspace DIR --store NEW_DIR --manifest NEW_JSON`. Its `run` subcommand accepts
the offline VM argument subset used by `reference_baselines.py`. Set
`PVISOR_FS_OWNED_INPUTS_MANIFEST` to that manifest and
`PVISOR_FS_OWNED_INPUTS_CONDITION` to `baseline`, `rootfs`, `workspace` or `both`.
All conditions read the same sealed physical rootfs; its baseline declaration
remains mutable. Baseline/rootfs workspace controls retain the ordinary mutable
trial lower and live-baseline read observations. Workspace/both attach a sealed
copy of the same fixture with an independent trial workspace apply destination;
this treatment combines immutable caching and frozen-baseline observation
semantics. Each run owns a fresh upper, authenticates seals without a full
content rescan, and retains both leases until managed Session completion. Explicit
`PVISOR_VM_FS_WRITEBACK=0` is required; the normal VM overlay runner keeps DAX
disabled. The optional
`PVISOR_FS_OWNED_INPUTS_RECEIPT` selects a fresh JSON receipt path; otherwise it
uses `stage/owned-inputs-receipt.json`. The receipt records actual generation
identities, condition and manifest digest after teardown. This entry preserves
PVisor, managed Session completion, compact journals, Bundle generation and self-exec
VM isolation, but omits CLI frontend/owner orchestration. Its Ready timings are
comparable within this four-condition cohort, not to previous CLI Ready measurements.

For same-artifact/same-input A/B keep declarations unchanged and set
`PVISOR_DISABLE_IMMUTABLE_LOWER_CACHE=1` before constructing the serving host
process/VM runner for the no-cache control; unset for caching.
`PVISOR_FS_PROFILE=1` reports `overlay-core` hit/miss/eviction `units`; see
that crate's README for exact names and capacity. This is a metadata/path/parent
cache only: no directory inventory/content cache or kernel TTL change. Native
VM root devices now additionally retain guest data pages on read-only regular
OPENs from explicitly immutable physical lowers; workspace, upper and mutable
lowers keep their original OPEN behavior. This defaults to the `root-data`
profile; `PVISOR_VM_CACHE_EXPERIMENT=off` in the serving runner disables it.
This does not promote any of the mutable sources listed above or use
`VmSettings.rootfs_immutable`'s apply restriction as a stability proof. See
the [VM data-cache contract](../pvisor-vm/README.md#rootfs-data-cache-default).
The conditional default has no independent real-guest performance claim.
Upper/merged state must never be labeled immutable.

## Develop

```bash
mise run build -- release          # release build + macOS Hypervisor signing
mise run build    # debug build + macOS signing
mise run test -- pvisor            # runtime tests
mise run test -- pvisor-cli        # application/executable tests
mise run examples
```

The cache bridge subprocess regression re-executes the real private bridge for
all four legacy environment-switch combinations, rejects V1 and verifies V2
payloads and metrics after killing the child. Its libtest child uses terse output
so harness progress cannot prefix the exact readiness marker. Readiness is bounded
to five seconds; failure kills/reaps the owned child and joins the pipe reader.
Run it without KVM using:

```bash
mise run test -- pvisor -- --lib -E 'test(subprocess_always_uses_v2_and_killed_bridge_leaves_metrics)'
```

The prepared-rootfs and prepared-workspace independent-process lease regressions
share a test-only child owner in `tests/support/lease_child.rs`. It forces terse
libtest output so `LEASE_READY` and `WORKSPACE_LEASE_READY` remain exact lines.
Readiness and post-release exit each have a five-second bound; every assertion
path kills/reaps the owned child and joins its stdout reader. Readiness uses
one timed notification, fixed-size chunk matching and a capped 4 KiB raw stdout
tail, so noisy or unterminated output cannot grow a line/channel or extend the
wait. Draining continues after readiness. Kill/reap and join are not a bound
on arbitrary descendants or uninterruptible kernel I/O. The lease and
garbage-collection assertions, including normal and abrupt workspace-reader
exit, remain unchanged:

```bash
mise run test -- pvisor -- --test prepared_rootfs -E 'test(=prepared_rootfs_lease_is_independent_in_another_process)'
mise run test -- pvisor -- --test prepared_workspace -E 'test(=prepared_workspace_independent_process_lease_survives_lost_catalog_pin)'
```

On macOS, source builds that use HVF must be signed. `mise run build -- release` does this;
the equivalent entitlements file is `macos-hypervisor.entitlements`. The embedded
`pvisor-guest` supervisor is built as a static Linux musl ELF
with Rust's bundled linker. On Apple Silicon, install its stdlib once with
`rustup target add aarch64-unknown-linux-musl`. It launches workloads directly,
without a shell helper, and reports their exit codes through the VM runtime's root filesystem ioctl.

The Rust `pvisor-vm` runtime is linked into `pvisor`, with KVM on Linux and
HVF on macOS. Its implementation derives from libkrun components, but no separate
vendored libkrun `rlib`, `libkrun.so` or `libkrun.dylib` is required. The separate guest
kernel is compressed and embedded in both Linux static musl and macOS ARM64
product builds; published executables need no firmware shared library. Linux source builds require Zig, `cargo-zigbuild`, and
`rustup target add x86_64-unknown-linux-musl`. Use `mise run build` so target
selection and kernel preparation match release builds.

`VmExecutor::with_warm_root` transfers one Unix socket endpoint to a fresh
Linux x86-64 VM runner. The runner sends `[1]` when PID 1 reaches the workload
mount, then accepts one `WarmRootAssignment` over the existing host frame
codec. The selected image must be inside the slot's private projection store
and served by a pinned Unix broker. The runner does not open other image
repositories. The gate is not a service-readiness signal.

`VmExecutor::with_control_ready` maps guest vsock port 1026 to a pre-bound
private host socket when the command adapter is configured. The guest makes
one connection after starting the adapter; the connection is only a wakeup.

## Links

- [Operation and Event](../../docs/src/zh/design/operations-events.md): operation requests, actual rewrites,
  VM/Overlay placement, execution facts and boundary observations.
- [The PolicyVisor model](../../docs/src/zh/why/index.md)
- [Get started](../../docs/src/en/start/first-run.md)
- [Isolation architecture](../../docs/src/zh/design/isolation.md)
- [Gateway architecture](../../docs/src/zh/design/gateway.md)
- [OverlayNet architecture](../../docs/src/zh/design/overlaynet.md)
- [pVisor CLI](../../docs/src/en/reference/cli.md)
- [System architecture](../../docs/src/zh/design/architecture.md)
- [`pvisor-overlayfs`](../pvisor-overlayfs/README.md)
- [`pvisor-overlaynet`](../pvisor-overlaynet/README.md)
- [`pvisor-gateway`](../pvisor-gateway/README.md)
- [`pvisor-core`](../pvisor-core/README.md)

### Host idle policy and regression probes

For the opt-in single-vCPU Linux/KVM executor:

```rust,ignore
let vm = VmExecutor::new(settings)?.with_guest_idle_handoff_policy(
    true, // disable proactive compaction; retain on-demand compaction
    std::time::Duration::from_secs(1), // minimum remaining timer budget for offload
)?;
```

Keep the Gateway wait configuration described above. The default
`with_guest_idle_handoff()` preserves compaction defaults and uses the same
one-second offload minimum. The threshold must be >2 ms and <=24 hours.
Short timer budgets keep pause-only mode without consuming offload cooldown.
Admitted backing writeback is non-interruptible and can overrun a deadline.
[Guest maintenance contracts and source tests](../../fw/README.md#experimental-pvisor-idle-handoff)
and [VMM handoff/atomic resume](../pvisor-vm/README.md#guest-idle-handoff-and-conditional-offload-experimental)
describe the safety boundaries.

Build `vm_idle_handoff` with `--features gateway` for single-round regressions
(`rounds: None`): `timer|short|network|race|boundary|busy 10`. It uses the same
rootfs/firmware/fixture environment as the repeated-round probe below and a fresh
`CASE_ROOT`. Both probes use a local provider, not an online model.

### Long-reasoning engineering probe

The streaming fixture supplies a normal per-candidate `finish_reason` before
`[DONE]`. Success requires both guest content/order/checksum checks and exactly
one Gateway `llm.response.stream`, with no `llm.call.cancelled`. Receiving all expected
text alone must not hide an incomplete provider protocol. Fault fixtures retain
separate negative expectations rather than weakening Gateway validation.
`vm_reasoning_rounds` exercises one ordinary model HTTP request inside a real
one/two-vCPU Linux/KVM guest, against a deterministic local provider. It needs
`--features gateway`, the matching idle-handoff firmware and a rootfs with Python.
The guest keeps and checks a 192 MiB payload, checks ordered streaming deltas and
reports timer intervals. A separate TCP channel records delivery ACKs solely for
measurement; it is not an optimization declaration or a production Agent API.

```bash
cargo build --locked --release -p pvisor --features gateway --example vm_reasoning_rounds
CASE_ROOT=/path/to/new-case \
PVISOR_CASE_ROOTFS=/path/to/rootfs \
PVISOR_CASE_VM_LIBRARY_DIR=/path/to/firmware \
PVISOR_CASE_VM_PYTHON=/opt/miniconda3/bin/python \
IDLE_FIXTURE_HOST=10.0.0.2 \
PVISOR_PROBE_RAM_BACKING=/path/to/new-ram-file \
  target/release/examples/vm_reasoning_rounds stream offload 12
```

Scenarios are `long`, `timer` (250 ms), `network`, `stream`, `race` (stream,
network and timer together), `short` (1 ms), `download` (ordinary proxy GET),
`tunnel` (opaque HTTP/1 CONNECT transport) and `image` (Host lazy cache reads).
`busy` (two CPUs) keeps the peer CPU runnable until delivery and requires zero
pauses/offloads. `offload-race` (offload policy) sends real network traffic
10/0/40 ms after reclaim requests whose latest observed lease exceeds
the configured minimum (repeating up to six injections); retained diagnostics determine
whether each wake preceded admission, raced writeback, or followed commit.
Image requires `PVISOR_PROBE_LAZY_SOCKET`, a compatible cache server serving the
fixture manifest and `/payload.bin`; see the engineering result bundle for the
controlled delayed fixture. Policies are `baseline` (no
lifecycle), `pause` and `offload`. Duration is 3..180 seconds. Each case directory
must have no existing workspace; the explicit backing file must not exist. If
omitted, backing is `CASE_ROOT/live.ram`. Choose and record the actual backing
medium; tmpfs cannot establish disk-offload savings. Run through the host's
existing approved pVisor execution profile where user namespaces require it.

The probe writes `events.json`, `delivery.json`, `result.json` and `summary.json`.
`delivery.json` uses a Host monotonic clock for provider enqueue to guest ACK;
that interval includes HTTP, buffering, guest faults and the ACK return path.
It is not isolated resume latency. Compare with baseline and pause-only runs.
Record backing residency and process RSS/PSS separately; the native reclaim
report uses `mincore`, not node capacity. The probe does not establish SWE/model
quality, concurrency throughput, density, or hard-real-time timer guarantees.

The `sched` scenario checks fair-task and timer progress during a bounded
SCHED_FIFO spinner and restores the temporary RT-throttling setting. `psi`,
`psi-late` and `psi-stats` cover pressure/trigger wake and timestamped statistics.
They use ordinary guest workloads without an Agent optimization declaration.

Host-only probe settings:

- `PVISOR_PROBE_CPUS=1|2` (default 1). Two CPUs keep normal PSI/watchdog;
  the two pinned CPUs independently verify the resident payload after delivery.
- `PVISOR_PROBE_DISABLE_COMPACTION=0|1` (default 1).
- `PVISOR_PROBE_OFFLOAD_MINIMUM_MS` (default 1000).
- `PVISOR_PROBE_BUFFER_WAIT_MS=1..60000` (default 250).
- `PVISOR_PROBE_STREAM_INITIAL_DELAY_MS=0..60000` (default 0).

The probe records the guest sysctl/boot command line, deadline skips and actual
pause/offload operations; short timers may correctly produce zero offloads.
Optional `PVISOR_DIAG_OFFLOAD=1` records admission, cooldown and backing phases;
`PVISOR_DIAG_IDLE=1` records epoch/offer-linked handoff, wake and resume transitions.
Watch notifications may coalesce. Ordered diagnostic stderr can perturb timing;
compare equally instrumented runs and retain uninstrumented controls.

### Idle control failure diagnostics

The private Host/runner idle channel retains its 3-second receive watchdog,
1-second write timeout and fail-closed runner exit. Failure diagnostics identify
side, phase, PID, timestamp and errno; runner status-write failures also retain
sequence, epoch, claimed state and elapsed write time. Host cancellation occurs
before asynchronous diagnostic publication. A blocked runner stderr pipe can
delay its fatal diagnostic by at most 20 ms before exit. This does not change
idle handoff, real timer/event wakeups, offload thresholds or cooldowns.

### Dual-vCPU idle handoff validation

`PVISOR_PROBE_CPUS=2` selects the dual-CPU payload in `vm_idle_handoff`.
Use `busy`, `ipi`, `timer`, `network`, `race`, `ingress`, and `boundary` modes with a fresh
CASE_ROOT per run and ABI-v3 firmware. `busy` pins the worker opposite the model
caller and keeps it runnable until the response; it requires zero pauses.
`ipi` exchanges messages between pinned CPUs and records RES/CAL interrupt
counts and wake latency. `timer` arms different deadlines on both CPUs;
network/race checks use the existing real NIC fixture. `ingress` sends real NIC
traffic at 0/10/19/20/21/25/50 ms without waiting for pause, exercising
arrival before and during acquisition as well as after publication. The guest asserts PSI is
present and single-CPU PSI/watchdog deferral flags are absent. All modes retain
payload hashing, complete responses, balanced transitions and no-offload checks.
These are engineering correctness probes, not live SWE or latency guarantees.

Build stages mark their private upper root with the base root's logical metadata,
so COPY ownership is honored during RUN with `--network=none` too. The physical
upper directory remains private (0700).

Managed volume directories retain guest-selected modes across reopen, including
image copy-up permissions. They must remain owned directories (never symlinks);
the enclosing store and volumes catalog remain private 0700 directories.
On Linux, named and anonymous volumes use the VM's managed-filesystem attachment:
guest ownership and modes persist in private inode xattrs while physical backing
stays accessible to the invoking host account. This supports ordinary image
entrypoints which chown a volume before dropping privileges, without requiring
host root. Guest root cannot forge the internal metadata through xattr operations.
Ordinary bind mounts retain native host permissions. Managed symlink and special
file ownership beyond guest root is explicitly unsupported; volume initialization
propagates such errors. Host read-only attachments continue to reject mutations.
An empty managed volume must first be initialized through a writable mount;
its first use as read-only returns an explicit error before VM launch.

## Explicit same-host VM peer networks

Native VM Sessions and container VMs can join the same user-private network without
a central forwarding process. For Sessions, add this to each `spawn --config FILE`
TOML configuration, selecting a different address for every live instance:

```toml
[run]
executor = "vm"

[overlaynet]
mode = "auto"
policy = "public"

[overlaynet.peers]
network = "development"
address = "192.0.2.11"
```

A second member uses the same `network` with, for example, `192.0.2.12` and can
connect directly to a service listening on `192.0.2.11` or `0.0.0.0`. The Rust
API uses `NetworkDriverConfig::peer_network(Some(PeerNetworkSettings { network,
address, gateway, aliases }))`. `gateway` defaults to `192.0.2.1` in TOML;
`aliases` defaults empty. These explicit low-level groups are independent of the
Docker-style network catalog described below.

The low-level group name is 1–24 ASCII letters, digits, underscores or hyphens.
Explicit groups are scoped to the effective host UID; container network names
instead resolve through their store-scoped catalog to ID-based groups.
Directories live under canonical `/tmp/pvisor-host-<UID>/networks/<network>/`;
each address has a numeric member directory containing `net.sock`, `peer.json`
and a persistent address lease. This uses the existing host authority root,
which native executors exclude from guest projections. Discovery metadata is
not guest authority. The lease refuses duplicate live addresses; fresh packet
generations fence restarts, and an owner can reclaim stale files after a crash.
No periodic central registry service is required.

Membership explicitly grants bidirectional IPv4 TCP, UDP and ICMP to every
member of that network. It requires `auto` native networking, unrestricted
resolved network policy, no bandwidth budgets and the default controller.
Deny/allowlist/scoped policies, custom controllers, host/OCI executors and off/
proxy networking are refused rather than bypassed. Ordinary external egress
retains its existing TCP/DNS path. Peer ARP is targeted; IPv6, fragmentation,
general broadcast/multicast are unsupported. Explicit `aliases` publish network-local
DNS names; an empty list disables peer DNS on this member. Native addresses remain
explicit; the container catalog supplies automatic address allocation.
MTU is 1500. Slow/missing peers cause bounded packet drops, not a global wait.
The Run interception profile records `peer_ipv4`; peer packet counts are separate
from host-egress/proxy flow counters. No network performance claim follows from
packet contract tests. See the [transport contract](../pvisor-overlaynet/README.md#same-host-peer-packet-networks).


Container networks use `docker::Store::{create_network, networks, inspect_network,
network_instances, remove_network}` and persistent versioned `networks.json`
under that store. `Create.network_name` selects a definition and
`Create.ipv4_address` optionally requests a static IP. The CLI selects shared
`bridge` by default; omitted SDK selectors and build RUN retain their isolated
link for compatibility. None networking has no NIC. A user-defined network is
created explicitly, and its name/ID resolves to a private runtime group keyed by
the network ID. Config names may contain dots and up to 128 bytes; they never
become filesystem path components. Subnets are RFC1918 or 192.0.2.0/24, /24 only.
Catalog serialization reserves unique addresses across concurrent creations and
stops until container removal; network removal refuses any remaining attachments.
User-defined networks publish live container names in DNS with zero TTL; missing
bare member names return NXDOMAIN and never become host egress grants. Default
bridge permits IP connectivity without member-name DNS. Different stores have
separate default bridges and network catalogs. The virtual gateway, resolver,
DHCP and packet classification use the selected subnet/gateway. See the
[Docker-compatible CLI subset](../pvisor-cli/README.md#same-host-peer-networks).

### Explicit guest control publication

`VmExecutor::with_vsock_ports` explicitly publishing reserved control port 1025
also enables `GuestConfig.control` and a session-owned workload process group.
This selects the shared host-only guest process/file engine used by the native
daemon. Other published ports and ordinary Sessions do not enable it. Guest control
requests stay inside the VM; no host process or filesystem fallback is provided.

## 启动阶段诊断

`PVISOR_STARTUP_PROFILE=1` 启用独立 `pvisor-startup-profile` JSON 行，默认关闭。
私有共享 profiler 覆盖 Session 准备、网络启动、checkpoint 兼容性/内核与可执行文件哈希，
以及 runner 的 lazy lower 重建、baseline lease 和沙箱安装。日志使用现有 frontend 诊断路由，
不进入 workload stdout。成功明确登记；错误、取消或提前退出保留 `outcome=unknown`。
关闭时不读取阶段时钟、不生成记录；写入失败不替换原操作结果。
完成协议读取另记录 `completion.load`、`completion.read_file` 和
`completion.validate_bundle`，包括有界读取字节数与 Bundle 摘要/类型/语义验证。
这些 span 嵌套，不能相加；诊断写入及追踪会扰动耗时，不能代替关闭诊断的基准。
checkpoint、持久化计时和 frontend/owner 关联日志默认关闭；设置
`PVISOR_STARTUP_TIMING=1` 开启，`0` 保持关闭。该开关独立于 profile，
不改变执行策略、Run 记录或错误、警告与暂存边界提示。
`pvisor-persistence` 行通过 `run_id`、`object` 和 `phase` 关联持久化操作；
`completion_receipt` 包含首次完成回执的序列化、文件写入/同步、rename 和父目录同步。
失败记录保留实际尝试的阶段，不代表回滚；同步顺序和错误语义不变。
`pid` 标识进程，`tid` 在 Linux/macOS 上标识宿主线程，其他平台为 `0`；
记录不包含目标路径或序列化内容。关闭时回执发布不生成这些记录或额外的序列化计时。

普通 host 执行另外标记 `process.spawn_begin` / `process.spawn_ready`，供分析器截断启动窗口。
这些标记说明宿主已创建进程，不证明应用或 VM guest 就绪。不同进程、不同 profiler 的相对
时钟不共用 epoch，重叠 span 不能相加。采集和离线汇总见
[启动诊断](../../benchmark/startup/README.md#启动瓶颈诊断b-startup-diag)。

### Early runner descriptor capacity

Embedded native VM owners may call `VmExecutor::prepare_process()` before starting
Tokio or other worker threads. On Linux it transiently duplicates `/dev/null`
above all reserved runner child descriptors, then releases both handles. This
prepares capacity in the current process without changing resource limits or
existing descriptors. It is repeatable and optional; failure leaves ordinary
launch checks in force. Other platforms use a no-op. It does not prepare a child
after exec, so call in the actual owner. Later descriptor pressure can still
require table growth. High runner source FDs and their `dup2` collision protection
remain unchanged.

### Parallel checkpoint compatibility checks

The owner retains full executable/firmware SHA-256 validation on the launch path,
and overlaps the independent executable and firmware hashes with one scoped worker,
and joins it on success or failure before returning a complete compatibility record.
If worker creation is unavailable, it falls back to serial hashing. No worker or
unvalidated compatibility record escapes the call. The digest fields, selected
firmware path, boot identity and restore checks stay unchanged. This is
not a metadata-only cache or deferred validation. Existing snapshot compatibility
records and file-selection/error contracts remain unchanged.

## Optional ephemeral stage completion

`OverlayHint.durability = Some(StageDurability::Ephemeral)` opts a fresh stage
into completion without a durable upper/preimage tree drain. Runtime teardown
still stops all writers, validates observations and records the result, but
uses `stage::complete` and never publishes a durable seal for this policy.
The retained `Staged` record describes lifecycle state, not crash durability;
consumers requiring durable artifacts must continue to call `require_sealed`.
Auto-apply is rejected before stage preparation. Stopped and live logical
checkpoints reject this policy before copying; execution-checkpoint sealing and
Execution reuse also reject it. Read-only inspection and discard remain available.
Normal `Checkpoint`/`Strict` behavior and all offload safety barriers are unchanged.
This removes only automatic stage completion synchronization: preimage hashing,
explicit workload fsync, normal I/O, and metadata/audit persistence remain.

### Disposable stages without per-file recovery records

Set `OverlayHint.recording = Some(pvisor_core::StageRecording::Off)` together
with `durability = Some(StageDurability::Ephemeral)`. The frontend equivalent is
`[overlayfs] durability = "ephemeral"` and `recording = "off"`. Omission preserves
all existing recording, including ephemeral's original observation validation.

The runtime keeps a private stage-policy path in host and native VM configs while
Core omits the observation journal and its fingerprints/preimages. It rejects
invalid combinations before stage preparation, retains normal output and audit
records, and rejects apply/auto-apply, logical/native checkpoint and stage reuse.
Explicit file/directory fsync, isolation, result validation and live RAM offload
safety are unchanged. No runtime memory/offload policy is modified.

### Linux KVM ENOMEM workaround selection

On Linux x86_64, `PVISOR_KRUN_ENOMEM_WORKAROUND=1`/`0` forces the workaround
on/off. Otherwise stable releases >=6.14.0 and the 6.12 branch >=6.12.44 omit
the per-`KVM_RUN` 5 ms sleep. Upstream fix `916b7f42b3b3` is present in 6.14;
`b1fbf1b68bbf` backports it to 6.12.44. Older releases, 6.13, prereleases,
unreadable or malformed versions keep the protection. Vendor suffixes are not
upstream patch levels: e.g. `6.12.0-100-generic` remains conservative.

This policy assumes normal upstream fix inheritance; it cannot detect vendor
backports, reverts or custom changes from `uname` alone. Use `=1` to restore
protection or `=0` after separately qualifying a backport. The low-level
`KRUN_ENOMEM_WORKAROUND` is presence-based: setting it to `0` does not disable
it; the launcher removes it for the off path. KVM error handling, retries,
resource budgets and timeouts remain unchanged.

## Initial compressed RAM base

A newly zero-initialized compressed backing emits zero-fill entries for blocks
never written before its first commit, caching checksums by block length. Written
blocks retain the original path. Generic capture and compaction still read all
required content, including clean ancestors. The complete index, on-disk format,
mmap writeback drain, durability and resume barriers remain unchanged.

### Protected clean workspace seeds

Linux native Raw version-1 restore can retain one immutable workspace lower
instead of copying it for each branch. Eligibility requires an authenticated
empty upper, one lower, only redundant target/baseline aliases, no overlapping
backing in another device and no writable saved lower handles. Shared-pool entry/metadata limits are
preflighted before selecting this path; oversized trees also keep full copies. Other snapshots
retain the private-copy path. Upper, work and preimage journal remain independent;
read observations, mutation preimages, sealing and policy checks are unchanged.
The shared tree uses the existing verified filesystem pool and durable references.
Native restore still sets `protect_target=true`: review is supported, apply to
this baseline remains rejected. This does not introduce a writable target binding
or change ordinary Session apply/conflict/ledger semantics. The private engineering
control `PVISOR_SNAPSHOT_WORKSPACE_SHARING=0` forces the existing copy path; unset
or `1` allows qualified seeds, and other values fail restore. No offload or RAM
mapping contract changes. First publication cost remains and is measured separately
from reuse; no performance gain is established by eligibility tests alone.

### Raw RAM publication preparation

The host snapshot store computes the sealed Raw RAM whole-file SHA-256 and
64 KiB block index in one read pass. Capture-source checks, the independent
sealed inode, snapshot format and authenticated lazy COW restore stay unchanged.
After syncing and validating a newly created Raw inode, before publishing its
object, Linux requests `POSIX_FADV_DONTNEED` for preparation-only file cache.
The request is best-effort (failures are logged), does not discard guest private
COW pages, and is never repeated when opening an existing snapshot. Other
platforms retain their existing cache behavior. This is not an offload operation
or a promise that the kernel will evict all pages; measure residency separately.

### Source-only filesystem preparation cache

On Linux, successful native restores that copy a sealed readonly layer into a
shared pool can enqueue advisory eviction of the original layer's file cache.
The original object, its checks and the running shared lower remain unchanged.
A process-local coordinator coalesces each snapshot's requests until all native
preparations finish and the snapshot has been quiet for 30 seconds. It holds a
source-store reference and shared-layer owners until cleanup finishes. A new
prepare of that snapshot waits only if its cleanup is already executing; unrelated
snapshots remain independent. Other processes and explicit audit readers are not
coordinated, so their later reads may refault; no cross-process performance claim
is made. Advice is not a data deletion or permission change.

There is one worker per owner process, at most eight tracked snapshots, and at
most 131072 paths / 16 MiB path bytes per pending session; overflow skips advice.
Already-referenced pool layers, same-inode files and multiply-linked source files
are skipped. Files are opened beneath pinned directory FDs with no symlinks;
unsupported kernels/path errors stop optional cleanup rather than weakening
resolution. Only source files receive POSIX_FADV_DONTNEED; errors are logged and
cannot fail an otherwise successful restore. No scans of guest writable layers,
RAM mappings or global cache are involved. Process exit may abandon queued advice.

### Raw RAM preparation cache after native restore

On Linux, local indexed Raw snapshot restores notify the supervisor only after
native resume succeeds. Notifications for one live shared RAM owner coalesce;
a timer waits at least 30 seconds without another notification (checked every
30 seconds), then requests POSIX_FADV_DONTNEED once on the exact retained source
file descriptor. This is native readiness, not application readiness or a batch
barrier. Later branches do not rearm that owner. Pending work holds weak ownership
and is cancelled when the owner disappears. Compressed RAM and node-service RAM
are excluded. Advice errors do not fail the running VM and are not retried.

This only advises the underlying Raw file cache: it does not invalidate the FUSE
RAM inode or private VM mappings, change publication or block integrity checks,
or discard COW modifications. Advice is not proof of eviction; later faults may
read and verify source blocks again. Other processes are not coordinated and may
pay additional reads. There is no per-block or continuous eviction policy.

Linux restore preparation also gives newly copied and published immutable
filesystem pool trees a process-local, single-use cache-advice capability.
Successful restore preparation submits it to the existing bounded preparation
window. Once all preparations of that snapshot on this supervisor finish and
remain quiet for thirty seconds, the worker advises regular single-link files
under pinned tree descriptors. Later preparations preserve the queued capability;
reopening an existing pool or retaining a published layer never creates one.
The owner and GC lease remain live during advice. Descriptor-relative no-symlink
resolution, metadata limits and conservative multi-link exclusions remain in force.
Advice errors are best-effort and do not retry or fail a running VM.

This does not delete files, skip content validation, alter apply protection or
change branch uppers. It is preparation completion rather than a global VM-ready
barrier. Other supervisors are not coordinated, so readers of a newly published
tree can incur extra I/O; no promise is made that every advised page was cold.
Only the first successful publication is eligible, not previously warm pools.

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

### Existing immutable OCI pool objects

Filesystem object publication detects an existing regular object before writing
a temporary duplicate. It preserves create-if-absent conflicts, syncs the existing
file and its parent directory, and leaves publisher content verification in place.
Missing objects retain atomic no-clobber publication; concurrent losers still
validate the winning bytes. Corrupt objects are rejected, never silently repaired.
This reduces duplicate writes, not the number of durability barriers.

### Bounded image publication experiments

The private diagnostic control `PVISOR_IMAGE_PUBLISH_WORKERS=1..8` limits
immutable content upload workers per image publication. Unset retains eight.
Invalid values fail publication; the setting is not a process-wide or host-wide
I/O limit. Concurrent images each have their own worker bound. All workers are
joined before metadata/COMMIT/HEAD publication, and content verification,
no-clobber writes and durability barriers remain unchanged. This control does
not change extraction or the number of concurrent image imports.

### Experimental batched local content directory barriers

`PVISOR_IMAGE_BATCH_DIRECTORY_SYNC=1` coalesces directory barriers for local
Pool content uploads only. Every new or reused object still receives a file
sync and publisher digest verification. Each publication owns its directory
set, joins all upload workers, and syncs unique directories child-first, including
ancestors up to the pool parent, before writing metadata/COMMIT/HEAD. A failed
barrier aborts publication; no destructor commits. Unreachable objects may remain
and retries verify them. Ordinary filesystem/S3 publication and metadata writes
retain their original barriers. Default is unchanged. This does not claim power
loss safety from process-interruption tests alone; host crash validation remains
a separate requirement before enabling the optimization by default.

Import benchmarks measure OCI preparation through publication, not VM boot or
replay completion. Report these phases separately; import timing improvements
do not establish equivalent improvements in end-to-end startup latency.

### Shared-pool disconnect fairness

Physical-pool candidate retirement uses serialized cleanup passes with at most
256 candidates under the shared pool lock per batch. Live page and statistics
requests can run between batches; the five-second RPC deadline is unchanged.
Actual shared references remain pinned until peer-exit proof, as before.

### Physical-pool publication backpressure candidate

Duplicate-page publication is optional: when the shared owner lock is busy,
return a complete rejection before changing slots or references. The caller
keeps the original page and the existing session remains valid. Required
restore/release operations and the five-second absolute RPC deadline are
unchanged. Transport failure still terminates a dependent runner.

Slow publication/owner-lock diagnostics and RPC error opcode/byte counters
identify contention without logging page contents. This is a targeted candidate
for pressure qualification, not evidence that the 80-VM deadline failure is
resolved. A protocol test holds the owner lock and checks that rejection leaves
an existing shared reference restorable and releasable.

Execution preparation binds VM Gateway proxies to Core's VM resolved-address
constraints, even when LLM Gateway dispatch is disabled. Injected HTTP/HTTPS/ALL
proxy routes therefore cannot widen direct VM egress to link-local metadata or
IPv6 destinations. Host execution keeps the host proxy's address policy.

### Fork a running OCI Session on one host

On Linux x86-64 with KVM, start a detached source using a cached OCI image, then
fork while the guest control channel is idle. Each child resumes the source's
processes and open files with private writable memory and filesystem state.

```sh
pvisor run -d --name source --branchable --network none --entrypoint /bin/sh "$IMAGE" -c 'sleep 600'
pvisor container branch source --names child-a child-b child-c child-d
pvisor stop source
pvisor rm source
pvisor exec child-a /bin/sh -c 'echo ready'
```

The branch command waits for the guest control channel in every named child.
The source and children share an immutable image projection. The children also
share the sealed captured RAM backing until they write individual pages. Each
child holds its own references and can continue after source removal. Stop and
remove child Sessions normally. Fork children are one-shot. Use a source with
networking disabled, no additional mounts, and no restart policy or health check.

Use `pvisor container branch source --offload --names a b c d` to enable
manual RAM offload for those children. Once a child's guest commands finish,
`pvisor container offload a` parks it and writes private pages to its own sparse
file in the Session directory. Use `pvisor container resume a` before issuing
the next guest command. Each child retains the sealed shared base across cycles
and after the parent exits. Use a disk-backed Session directory to reclaim
host memory. The private delta lasts for the running Session.
