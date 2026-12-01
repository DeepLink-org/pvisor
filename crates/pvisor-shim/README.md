# pvisor-shim

VM shape arithmetic covers the full parsed CPU quota/period and RAM annotation
ranges without signed casts or overflowing additions. Planning tests retain
explicit maximum-value regressions and compare generated resource combinations
with an independent wider-integer oracle; these are not guest-boot acceptance.


Guest launch/control/exit contracts come from `pvisor_guest::api`. Host code
uses `GuestValidation` for admission; executable command construction stays in
the guest supervisor.

Network data-plane callers use `pvisor_overlaynet::api` and its declared traits;
policy records remain owned by `pvisor_core::network`.

`containerd-shim-pvisor-v2`: a [containerd Runtime v2] shim for pVisor,
registered under the runtime type `io.containerd.pvisor.v2` (the binary name
follows containerd's discovery rule: dots become dashes, last two
components, `containerd-shim` prefix).

The container-tier path (the default) provides full task IO. The shim
implements the lifecycle every caller needs (`create`/`start`/`kill`/
`wait`/`delete`/`state`/`pids`/`connect`/`shutdown`), exec into running
tasks (`Exec` -> `Start(exec_id)` with `TaskExecAdded`/`TaskExecStarted`
events), shim-owned FIFO/PTY IO with `CloseIO` (stdin keepalive, so
`docker run -i` sees EOF) and `ResizePty`, task events, and a cgroup v2
subset (pids/memory/cpu). The host pod-level Sandbox API is described below.
Stats, pause/resume and checkpointing are not implemented — the generated
ttrpc trait defaults report them as unsupported, which containerd tolerates.

## Public Rust entry

The library exposes only `pvisor_shim::api`: `Shim`, `ShimRuntime::run` and
`RUNTIME_TYPE`. Call `Shim::run()` once at executable entry, before creating
threads or a Tokio runtime. It dispatches private child reentry first, then
starts the containerd services; a completed child mode returns without starting
another service. Internal modes can replace or terminate the process.

The Rust declarations are identical across hosts and the `vm` feature.
Unsupported hosts return `io::ErrorKind::Unsupported` before creating runtime
state. Linux `-info` returns the containerd protobuf RuntimeInfo without a daemon
connection. Other startup errors can follow partial setup; retain the shim's
state and reconcile through its owning instance. Bootstrap errors return to the
binary, which reports them and exits with status 1.

containerd's Task/Sandbox protocols own task contracts. OCI plans, capability and
cgroup lowering, mount operations, FIFOs, pidfds and task registries are private
implementation details. Root compatibility exports and direct spawn helpers are
removed. Private policy/lifecycle regressions remain inside the crate; external
contract tests exercise `api` and the actual executable. AST guards cover all
platform/feature source, reject extra exports, public inherent methods, API
bodies/defaults and conditional API declarations, and check caller paths.

## Registering the runtime

### containerd (Kubernetes path)

`/etc/containerd/config.toml`:

```toml
version = 2

[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.pvisor]
  runtime_type = "io.containerd.pvisor.v2"
  sandboxer = "shim"
```

with `containerd-shim-pvisor-v2` on the `PATH` of the containerd process.
`sandboxer = "shim"` activates the pod-level Sandbox API: one shim instance
per pod, the shim replaces the pause container with a namespace holder, and
the pod's containers share its uts/ipc/network namespaces (the CNI pod
netns is joined directly, so pod IP semantics hold). Kubernetes Pods select
the runtime through a RuntimeClass:

```yaml
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata:
  name: pvisor
handler: pvisor
```

### Docker (23.0+)

Either register a short name in `/etc/docker/daemon.json`:

```json
{
  "runtimes": {
    "pvisor": { "runtimeType": "io.containerd.pvisor.v2" }
  }
}
```

or, with the shim on `PATH`, use the fully qualified name directly without
any registration: `docker run --runtime=io.containerd.pvisor.v2 ...`.

## How it works

```
containerd ──ttrpc── PvisorTask (Task service)
                         │ Create: plan from config.json + request mounts
                         │ re-exec self as init parent (A)
                         ├─ A: setns/unshare → mount rootfs+binds → fork G
                         │     → cgroup limits → relay readiness
                         └─ G: mount proc → open FIFOs/console PTY →
                               pivot_root → wait for Start → set ids/caps →
                               execve(args)
```

- `plan.rs` turns the OCI spec plus the `Create` request into one
  serializable `ContainerPlan` (cross-platform, unit-tested). Unsupported
  OCI constraints are rejected before task IO or child creation, rather than
  downgraded to warnings. Process checks also apply to Exec requests.
- `child.rs` is the self-exec pipeline (the house `INTERNAL_SANDBOX_ARG`
  pattern): `Create` produces a created-but-not-running init process that
  blocks on a start pipe; `Start` releases it. Exits are reaped by the
  framework's SIGCHLD monitor and mapped back onto tasks. Readiness transfers a
  kernel pidfd from the still-owning internal parent (or the runner itself)
  before publishing the numeric PID. The shim retains it after Start and uses
  it for signals; stopped tasks are idempotent and never signal a recycled PID.
  Host init/exec (including synthetic init) must establish their own session before
  readiness; session failure rejects creation, and a session leader cannot join
  another task's process group. Host process-group signals require Linux 6.9 pidfd group support and fail
  explicitly on older kernels. VM task termination signals the owned runner;
  guest execs are signalled through the guest control protocol.
- `service.rs` implements the ttrpc Task service and publishes
  `TaskCreate/TaskStart/TaskExit/TaskDelete` events through the containerd
  event publisher.

Task readiness transfers an owned pidfd over a private socket before reporting
success. Start retains that handle until Delete; init/exec and sandbox signals
use it instead of reconstructing ownership from a saved PID. Stopped-task kill
is idempotent. Host task processes establish their own session before readiness,
so a process-group request cannot drift into another task's group. Group signals
require Linux 6.9 pidfd group support; older kernels return an explicit unsupported
error without falling back to numeric process-group signals. VM execs are
signalled through the guest control protocol against the registered guest
PID and registration generation, never a host PID or a raw guest PID.

## Executor tiers

The `io.pvisor.executor` annotation names the isolation tier a task gets.
The vocabulary names what the caller receives, not which code path runs:

| Annotation value | Tier | Implementation |
| --- | --- | --- |
| *(absent, default)* / `container` | **container**: the task runs on the host kernel inside the OCI namespaces and cgroups (container-grade isolation) | self-exec pipeline (no runc) |
| `vm` | **microVM**: one libkrun microVM per task on its own guest kernel | VM runner (feature `vm`) |

Any other value is rejected at task creation (fail-closed): a misspelled
tier never silently downgrades the task.

The shim accepts OCI tasks with an image rootfs, a private mount namespace
and a cgroup. Its minimum tier is `container`. Standalone pVisor's three
executors map as follows:
`host` (host process) has no shim equivalent and its annotation value is
rejected here, `container` and `vm` map to the tiers above.

## VM executor (feature `vm`)

Bundles annotated with `"io.pvisor.executor": "vm"` (see
[Executor tiers](#executor-tiers)) run in a libkrun
microVM instead of host namespaces: one VM per task, rootfs shared
read-write over virtio-fs (`/dev/root`), stdio over the virtio-console, VM
shape from `io.pvisor.vm.cpus` / `io.pvisor.vm.memory-mib` or, when an
annotation is absent, derived from the workload's own OCI limits (memory
limit minus a 256 MiB hypervisor reserve, floored at 256 MiB; cpu quota
rounded up; default 2 vCPU / 512 MiB). Invalid annotation values fail the
task instead of silently resizing the guest. The task rootfs is attached
with one-second entry/attribute validity because the shim owns it for the VM
lifetime; shared volumes keep the default zero validity so cross-container
updates remain immediately visible. The same exclusive root also negotiates
synchronous killpriv: the guest omits its per-write security.capability query,
the backing write removes file capabilities, and suid/sgid handling stays in
the guest. Kill signals the VM runner (destroying the VM); the guest exit
code propagates through the task exit status. The shim configures a vsock
proxy for the guest control protocol (see below); this is not a network isolation claim.

Build with the feature through the shared native build pipeline:

```bash
mise run build -- debug shim-vm
```

Host requirement: `/dev/kvm`. The static musl binary embeds its libkrunfw kernel.
Cross-builds need `PVISOR_KRUNFW_KERNEL_BUNDLE` pointing to extracted
`kernel.bin` and `kernel.json`; native Linux builds prepare firmware automatically.
Standard containerd/CRI Linux fields (namespaces, resources, cgroupsPath,
masked/readonly paths, sysctls, seccomp, SELinux mount labels, system mounts
like proc/sysfs/tmpfs) and host-LSM process fields (`apparmorProfile`,
`selinuxLabel`, `oomScoreAdj`) are accepted as no-ops for VM tasks — the
guest kernel cannot honor host constraints — while `root.readonly=true` and
hostname configuration are rejected (the runner does not install them).
Bind mounts: file binds (kubelet's `/etc/hosts`, `/etc/hostname`,
`/etc/resolv.conf`, `/dev/termination-log`) are accepted as no-ops and the
guest keeps its rootfs's own files for those paths, while directory binds
(hostPath/NFS mount points, emptyDirs, projected volumes) are re-expressed
as virtio-fs shares — read-only volumes as host-enforced read-only
passthrough (the same contract as the CLI container path; the host may keep
updating a projected ConfigMap and the guest sees the updates), read-write
volumes as plain passthrough. Only the operator-managed payloads share is
physically immutable and DAX-mapped. Snapshotter
request mounts used to materialize the rootfs are distinct from OCI spec
mounts and remain accepted. VM CPU/RAM annotations select VM shape; they
are not enforcement of OCI cgroup limits: an absent annotation sizes the
guest from the workload's own limit (minus the hypervisor reserve), and an
annotation that pins the guest below the container limits beyond that
reserve records a planning warning — the guest cannot use the difference. The `io.pvisor.vm.log` annotation
(optional log filter, or `1` for `debug`) makes the VM runner write VMM and
early console diagnostics to `<bundle>/pvisor-vm.log` instead of stderr.

VM egress networking (feature `vm`): the single `io.pvisor.vm.network`
annotation selects the task's network posture — `off`/unset (default: no
network device at all), `public`, or `allowlist=<entries>` where entries
are comma-separated `host[:port]` (exact hostname, `*.suffix`, IP literal
or CIDR). An absent annotation falls back to the node config's
`vm.default_network` (same value syntax) before staying `off`; the
annotation always wins. The data plane treats every allowed target uniformly; the only
entry-level distinction is the optional `private:` prefix on a HOSTNAME
entry, which opts that name into private-space DNS resolutions — by
default a hostname whose resolution lands in private space is rejected as
an anti-DNS-rebinding measure (an untrusted workload could otherwise point
an allowlisted public name at internal addresses). Explicit IP-literal and
CIDR entries never need the prefix: the address itself is the
authorization, private or not. A typo or malformed entry fails the task,
never silently disables policy. Egress rides pvisor-overlaynet's virtio-net
smoltcp backend: the device is the guest's only network path, DNS is served
synthetically from the in-VM router (`/etc/resolv.conf` points at
192.0.2.1), every TCP flow terminates on the host and is re-originated only
when policy authorizes it, and per-task counters are logged at task delete
(`vm network snapshot ...`).

VM RAM dedup (feature `vm`): `io.pvisor.vm.ram-dedup: "true"` (default off,
only the literal `true` opts in) registers the task's guest RAM as KSM
mergeable via pvisor-vm's `advise_ram_dedup`. The advice is registration
only — it never merges anything by itself, never touches global sysfs, and
merging additionally requires the host KSM scanner
(`/sys/kernel/mm/ksm/run`), which the shim never configures; the operator
enables and tunes that. Enabling authorizes cross-workload page sharing and
its side-channel/trust-domain implications: use it for homogeneous fleets
inside one trust domain, not for mutually untrusted tenants. Advice
failures are logged (to the runner diagnostics, i.e.
`io.pvisor.vm.log`) and never fatal to the task.

VM task lifecycle: the runner is spawned detached at `Create` (it hosts the
VMM for the whole task), waits on a start pipe for `Start`, and exits with
the guest workload's exit code. Before `Start` the runner holds no end of
the start pipe, so a shim exit delivers EOF and the runner terminates
instead of leaking. After `Start` — the write end is consumed — the runner
arms `PR_SET_PDEATHSIG(SIGTERM)` instead: a shim exit (or crash) delivers
SIGTERM, whose handler unlinks the task's control and bridge sockets (the
same cleanup as the runner-exit belt and braces) and exits. Without it a
crashed shim would orphan the booted VM together with its bridge proxies,
the pod network namespace they pin and the `/run` sockets. A fork/prctl
race is closed by re-checking the spawning pid passed in the runner's
environment: a parent that died before the prctl rejects the start.
The sandbox holder arms the same `PR_SET_PDEATHSIG(SIGTERM)` (default
disposition — it owns no task sockets), so a crashed shim also takes down
the namespace holder instead of leaking the pod's namespaces for days.

`PR_SET_PDEATHSIG` binds to the *thread* that forked the child, not to the
process. Every internal child (VM runner, sandbox holder, init/exec
parents) is therefore forked on the dedicated never-exiting
`pvisor-internal-spawner` thread. Pool-thread idle exit must not terminate
healthy internal children. `src/internal_spawn_lifetime_tests.rs` checks both
pooled-thread termination and dedicated-thread survival.

Non-terminal task IO rides the named virtio-console ports
(`krun-stdin/stdout/stderr`); the guest supervisor waits for them, so
`CloseIO` EOF and piped stdin reach the workload with runc-compatible
semantics.

## Exec-in-VM through the guest control protocol (feature `vm`)

Exec into a VM task rides the same `pvisor-guest` control protocol the CLI
and `pvisor-daemon` use — there is no shim-specific guest agent any more.
The guest supervisor starts its host-only vsock listener (port 1025) from
`/.pvisor-guest.json` whenever `control` is enabled (`io.pvisor.vm.exec=off`
disables exec: neither the listener nor the host proxy exists). libkrun
proxies host connections from `/run/pvisor-control-<task-id-hash>.sock`
into the guest (the socket cannot live in the bundle because Unix socket
paths are capped at 108 bytes and containerd bundle paths exceed that;
without `/run`, e.g. rootless, it falls back to the temp directory):

- one control connection per exec plus short-lived connections for
  signals and PTY resizes; frames are length-bounded JSON
  (`pvisor_guest::api`)
- the guest process starts at `Exec` time (containerd's `Start` reports
  the pid; there is no two-phase gate across the VM boundary)
- killing an exec delivers the requested signal to the registered guest
  process group, fenced by a registration generation against PID reuse
- exec rlimits and the complete exec environment travel in the `Start`
  launch overrides and are applied in the guest before the process runs
  (same `prlimit64` contract as init); a failed guest output pump is
  reported before the exit code so lost output never reads as success
- a dropped connection kills the exec unless stdin was explicitly closed
  first — which is exactly `CloseIO`: the shim sends stdin EOF, so
  detached execs keep running after the IO connection goes away
- exit codes follow container conventions: `128 + signal` for a signalled
  process, 126/127 for spawn failures, 137 when the VM itself died
- tty exec is supported: the PTY lives in the guest, host FIFOs relay the
  merged stream, and `ResizePty` forwards over the control protocol


## Payload injection

`io.pvisor.inject` selects named payloads from a node-side catalogue to run
alongside the workload — e.g. a data-plane daemon (OpenSandbox `execd`)
without touching the image. The catalogue lives at
`/etc/pvisor-shim/injection.json` (`PVISOR_SHIM_INJECTION_CONFIG`
overrides) and is pure operator data, distributed like any node asset:

```json
{"payloads": {
  "opensandbox-execd": {
    "source": "/opt/pvisor/payloads/execd",
    "target": "/opt/opensandbox/execd",
    "argv": ["/opt/opensandbox/execd"],
    "env": {"EXECD_PORT": "44772"}
  }
}}
```

`source` is an absolute host file, `target` the absolute path it occupies
inside the container, `argv` defaults to `[target]`, and `env` overlays the
workload environment. A bundle annotation selects payloads by name (comma
separated): `"io.pvisor.inject": "opensandbox-execd"`. The shim knows
nothing about payload internals — no ports, protocols or versions — so
adding, updating or removing a payload is a catalogue change, never a shim
change. No annotation: no injection, no code-path difference.

Semantics by design:

- **Native PID 1.** The user command stays PID 1 with native signal and
  exit-code semantics; injected processes are advisory siblings spawned
  through the same namespace/pivot dance as the init child. They run with
  the workload identity (uid/gid, capabilities, rlimits) and the workload
  environment overlaid by their own.
- **Fail-closed admission.** An unknown payload name, duplicate name or
  target, a target already occupied in the image (file, directory or
  symlink), a target claimed by a spec/request mount, or a missing or
  non-regular source rejects the task at Create — an explicitly requested
  payload is never silently skipped.
- **Advisory lifecycle.** A sibling's death is logged and never fatal: the
  task exit status is always the init child's, Start never waits for
  injected processes, and nothing restarts them. Siblings live in the
  task's PID namespace and cgroup, so namespace teardown and
  `cgroup.kill` reap them with the workload.
- **Tier parity.** The container tier bind-mounts each payload read-only
  (`ro,nosuid,nodev` — deliberately not `noexec`) and forks one sibling per
  payload. The VM tier stages the binary into the rootfs (same
  materialization as any staged payload) and the guest supervisor starts it
  from the launch config (`pvisor-guest` `GuestConfig.sidecars`). Payloads
  marked `"share": true` (with the catalogue's `share_dir`) never copy in
  the VM tier: the directory is attached as one read-only DAX virtio-fs
  share (`ro,dax=inode` in the guest) and staged targets become symlinks
  into it — one host copy serves every sandbox on the node, and guest
  reads map it directly instead of duplicating page cache.
- **Logging.** Sibling stderr appends to
  `/var/log/pvisor-shim/<task-id>/inject-<name>.log`
  (`PVISOR_SHIM_INJECTION_LOG_DIR` overrides; a file that cannot open
  degrades to `/dev/null` with a shim warning). Files are per task and
  unbounded — collection and rotation belong to the node agent that
  distributes the catalogue. In the VM tier the log is
  `/.pvisor-inject-<name>.log` inside the guest root, host-visible through
  the virtio-fs tree. The workload's task IO (FIFOs/console) is never
  shared with an injected process, so `kubectl logs` stays byte-clean
  workload output.
- **Port bridges and exposure.** A payload `"bridge": <port>` (VM tier
  only) relays the guest service `127.0.0.1:<port>` to a listener on the
  same port inside the pod's network namespace — the chain is pod-netns
  proxy → vsock tunnel → guest relay. The bridge adds no authentication
  or encryption of its own: everyone who can reach `podIP:<port>` reaches
  the guest service, exactly the exposure a container-tier sibling has.
  Protect the port with the bridged service's own authentication and
  Kubernetes NetworkPolicy; the bridge only moves bytes. Stage-only
  payloads (`"run": false`) exist because VM guests cannot see volumes:
  an entrypoint wrapper the task command already names is staged, not
  spawned.

Injection applies to the init task only; exec processes and pod sandbox
holders never inject.

## Automatic port exposure (container-tier parity)

The node config's `vm.auto_expose` (see below) lets VM-tier tasks match the
container-tier experience: a service that starts listening inside the guest
becomes reachable at `podIP:port` without any per-pod declaration. The VM
runner polls the guest control channel's `Listeners` observation (every
500 ms) and keeps one exposure proxy per reported TCP port — the proxy
joins the pod network namespace, listens on `0.0.0.0:<port>` and relays
each connection through the control channel's `Connect` request, which
dials the guest's `127.0.0.1:<port>`. The guest's PID 1 supervisor answers
from its `/proc/net/tcp` view; user images and entrypoints stay unaware.

Semantics:

- **Reported ports only**: wildcard (`0.0.0.0`/`::`) and loopback
  (`127.0.0.1`) binds — the addresses a `Connect` relay can dial. A service
  bound only to a specific interface stays unreachable; bind `0.0.0.0`.
- **TCP only**, like everything riding the control channel. UDP and ICMP
  are not covered by this mechanism.
- **Injection bridges win**: ports bridged by payload catalogue entries
  (e.g. execd's 44772) keep their boot-time vsock proxies; the poller never
  duplicates them.
- **Budget**: at most `vm.expose_budget` proxies per task (default 64);
  further listeners are skipped (logged at debug). A proxy whose bind failed
  stays retired until its port leaves the report, so failures do not
  respawn every tick. When the guest stops reporting a port its proxy is
  stopped — the port then behaves like a closed container port.
- **Advisory**: exposure needs a pod network namespace (CRI pods) and the
  control channel (`io.pvisor.vm.exec` not `off`); without either the
  poller stays idle and the task runs normally. A plain `ctr` task without
  a netns never exposes anything — it never listens on the host network.
- **No added authentication or encryption**, exactly like the payload
  bridges: everyone who can reach `podIP:<port>` reaches the guest service,
  which is the exposure a container-tier workload has. Reachability policy
  belongs to Kubernetes NetworkPolicy and, for outbound flows, to the
  egress posture above.

## Node config

`/etc/pvisor-shim/config.json` (env override `PVISOR_SHIM_CONFIG`) holds
node-level defaults, re-read at every Create like the injection catalogue —
edits apply to the next task without a restart:

```json
{"vm": {
  "default_network": "public",
  "auto_expose": true,
  "expose_budget": 64
}}
```

- `vm.default_network`: egress posture for VM tasks without an
  `io.pvisor.vm.network` annotation (same value syntax: `off`, `public`,
  `allowlist=<entries>` with per-entry `private:` prefixes). Unset keeps
  `off`. A cluster-only posture can use
  `"allowlist=private:10.0.0.0/8,private:172.16.0.0/12,private:192.168.0.0/16"`
  or the pod CIDR actually in use.
- `vm.auto_expose` + `vm.expose_budget`: enable automatic port exposure and
  its per-task proxy budget (nonzero).
- An absent file is the all-defaults config (nothing enabled). A present
  but unreadable, malformed or zero-budget file **fails Create** with
  `INVALID_ARGUMENT` — a typo never silently widens or narrows a node's
  posture. Unknown fields are rejected for the same reason.

## Upstream OpenSandbox contract exceptions

Two OpenSandbox-generated pod containers are special-cased by upstream
contract markers in the OCI spec. Both are deliberate couplings: a missed
or renamed marker degrades to the normal path (never breaks a task), and
both are recorded here so an upstream rename surfaces as a behavior
regression, not a mystery.

- **Egress sidecar** (env `OPENSANDBOX_EGRESS_RULES`): always runs on the
  container tier even under a pod-wide `executor=vm` annotation — as a
  microVM it would police an empty namespace of its own and the pod would
  never become ready. Its Create publishes the pod's policy at a
  sandbox-scoped gate file; a VM workload that sees the egress-auth pod
  annotation boots its overlaynet attachment from that policy instead of
  the `io.pvisor.vm.network` annotation (deny-by-default rules become an
  allowlist; allow-by-default keeps the network public with deny rules,
  where allow entries are redundant — deny rules win and the default
  already admits everything else — and are dropped at compilation instead
  of failing the policy). Rule targets use the sidecar contract's
  `host[:port]` form — a port scopes the compiled rule to that port, the
  same split the `io.pvisor.vm.network` allowlist entries applies; an
  explicit zero port is rejected instead of granting every port. An empty
  deny-default allowlist is a valid deny-all policy, including during
  live updates. The gate belongs to the sandbox and is unlinked on
  sandbox shutdown, not on individual workload exit/delete, so workload
  restarts retain their policy; when the shim crashes instead, the holder's
  parent-death handler performs that unlink so killed policy sandboxes
  leave no gate residue in `/run`. The 3-second gate window only spans the
  sidecar's Create, which kubelet issues milliseconds after the workload's
  Start. The boot-time read tolerates torn writes (the sidecar publishes
  non-atomically): unparseable content is treated as not-yet-arrived and
  retried for the whole window, and a gate that is still absent or
  uncompilable at the deadline boots deny-all — an empty allowlist on a
  real NIC — instead of no network, so the task is never stranded offline.
  The gate stays a live channel for the task's lifetime: a runner
  thread applies its first read too, covering updates during initial VM setup,
  then hot-swaps the compiled overlaynet policy on every change (a rule set that fails to compile keeps the previous policy and is
  logged). The sidecar's own runtime API can only update nftables inside
  the pod netns, which VM traffic never traverses — republishing the gate
  file is the dynamic-policy contract for VM workloads. The sidecar rule
  syntax has no private-address opt-in, so the pod-level
  `io.pvisor.vm.network.allow-private: "true"` annotation carries it for
  gate tasks (annotation-driven tasks use per-entry `private:` prefixes
  instead): with it, an explicitly allowed target may resolve into private
  space (office-network relays, intranet registries); without it hostname
  rules keep rejecting private resolutions, the anti-DNS-rebinding default.
- **execd-installer init container** (CRI annotations: container name
  `execd-installer` plus an `/execd` image): under `io.pvisor.executor=vm`
  pods it becomes a **synthetic success** — the task reports readiness,
  waits for Start and exits 0 without executing anything. Its Create
  delivers the execd/bootstrap payloads into the pod volume's host source
  (the VM's volume share then serves them into the guest; anything a real
  installer would already have placed is left untouched), so the
  throwaway microVM it would otherwise boot — sequentially, on every
  sandbox creation — buys nothing. Container-tier pods run it normally:
  there the emptyDir copy is the execd delivery mechanism.

The executor annotation is validated before either exception is resolved.
Admission uses the resulting host, VM or synthetic disposition: egress
sidecars and container-tier installers obey the same host constraint checks
as ordinary host tasks. Their markers do not waive seccomp, AppArmor or
SELinux restrictions. Specs requesting those unsupported host restrictions
now fail Create; only VM tasks and VM-only synthetic installers retain the
documented guest contract for host fields.

## Pod-scoped /etc files under the sandbox API

With `sandboxer = "shim"`, containerd's CRI generates container specs with
`/etc/hosts` but without `/etc/resolv.conf` and `/etc/hostname` (runtimes on
the legacy podsandbox controller still receive all three). The shim fills the
gap from the authoritative source: `create_sandbox` unpacks the
`runtime.v1.PodSandboxConfig` the CRI server packs into the sandbox
controller's `options` and materializes the pod's `resolv.conf` (search,
cluster nameservers, options — same order CRI uses) and `hostname` into the
sandbox bundle. Container Creates bind-mount both files read-only (via
`plan::synthesize_pod_file_mounts`, which also accepts kubelet-pod-directory
siblings and CRI's sandbox store as candidate sources), so a container-tier
pod resolves through the cluster DNS exactly as it would under runc. Without
any discoverable source (plain `ctr` bundles), the image's own files remain,
matching the previous behavior. VM tasks ignore these mounts like every OCI
mount; the guest keeps its synthetic resolver.

## Pod-level sandboxes

The container-tier path implements pod-level sandboxes: Create/Start/Wait/Stop/Shutdown/
Platform/Ping/Status on the Sandbox service, a holder process that owns the
pod namespaces (pause replacement, including shareProcessNamespace pods),
and containers that join the shared namespaces unless their spec overrides
them. Pod-level **VM** sandboxes are unsupported and return a clear error;
per-container VMs use `io.pvisor.executor=vm`.

containerd's startup restore probes a `sandboxer = "shim"` runtime's Task
service with the *sandbox id* before it trusts the shim again; the Task
service therefore also answers `State` and `Connect` for that id by
reporting the holder process (running or stopped, mirroring how runc's
pod-sandbox mode reports its pause task). Full containerd-restart survival
requires container-level reattach support and is not fully supported.

## Limitations (deliberate)

- Exec joins the init process's namespaces via `setns`; it needs `CAP_SYS_ADMIN`
  (rootful containerd). Rootless exec is not supported yet.
- Pod-level sandboxes share host namespaces as described above; per-pod VMs
  are unsupported.
- Seccomp profiles, nonempty OCI hooks, device
  nodes, SELinux mount labels, rootfs propagation,
  time namespaces/offsets and other unimplemented typed Linux fields are
  rejected. Empty optional collections request no restriction and are accepted.
- Nonempty AppArmor/SELinux process labels, user names, scheduler, I/O
  priority and CPU affinity settings are rejected for both init and exec
  processes. `oomScoreAdj` is enforced (written before the uid switch);
  kubelet sets it on every pod container.
- Host cgroup handling implements `pids.limit`, `memory.limit`,
  `cpu.quota`/`cpu.period`, `cpu.shares` (as v2 weight), `memory.swap`
  (runc's v2 mapping: the excess over the memory limit becomes
  `memory.swap.max`) and the kubelet cgroup-v2 `unified` keys
  `memory.swap.max`/`memory.oom.group` — every other `unified` control is
  rejected, and so are swap reservations, cpuset, block IO, huge pages,
  network and RDMA. A usable cgroup path and write permissions are
  required; setup errors fail task creation. Creating a leaf cgroup
  enables the needed controllers on its parent's `cgroup.subtree_control`
  (what runc's systemd driver otherwise does). Systemd-style
  `slice:prefix:id` paths translate to the slice's parent chain plus one
  `<prefix>-<id>.scope` entry — the layout kubelet's systemd cgroup driver
  produces — **not** delegated through systemd.
- OCI `memory.swap` is a combined memory+swap total: with a positive memory
  limit, an equal total writes `memory.swap.max=0`; a larger total writes
  the difference. A smaller total or a positive total without a nonzero
  memory limit is rejected before task creation. Zero/absent swap is unset,
  except that an unlimited memory limit (`-1`) also sets swap to `max`;
  swap `-1` is unlimited. With memory limit `-1`, a positive swap value is
  used directly. Values below `-1` are rejected. An explicit supported
  unified value overrides a valid OCI conversion; VM host-resource metadata
  remains ignored and does not create a host cgroup.
- Nonempty host `linux.resources.devices` rules are applied in order as
  permission-bit updates: allow adds and deny removes `r`, `w` or `m` for
  matching devices. The final mask must cover every bit of an operation
  (including combined `rw` requests). The shim's standard device grants
  follow the OCI rules, as in runc's spec conversion; those runtime grants
  cannot be revoked by an earlier OCI deny. Other devices start denied.
  Device numbers must be absent, `-1` (wildcard), or fit `u32`; type `a`
  requires wildcard numbers and complete `rwm` access. Invalid rules and
  policies exceeding 4096 eBPF instructions fail admission. This cgroup-v2
  lowering does not emulate every cgroup-v1 device-controller quirk. The
  loader requires kernel support for the generated eBPF instructions
  (including JMP32); load/attach failures fail task creation.
- Stats, pause/resume, and checkpointing are unimplemented.
- VM exec: no tty, and the process starts at `Exec` time (see above).
- Kubelet's cgroup mount arrives typed `cgroup` even on cgroup-v2-only
  kernels; it is mounted as the unified hierarchy (runc's mapping).
  Mountpoint preparation does not follow image-provided symlinks, so a
  volume destination under an image symlink directory (Debian-style
  `/var/run` → `/run` with the serviceaccount token) fails task creation
  until runc-securejoin-style resolution is implemented; pods can set
  `automountServiceAccountToken: false` to avoid that path.

## Security admission and remaining risks

The host execution tail applies numeric uid/gid/supplementary groups, umask,
rlimits, capability sets and `noNewPrivileges`, and fails on identity/limit
installation errors. Bounding capabilities are dropped before switching uid;
a failed required drop is fatal, not a warning. This does not establish complete
OCI conformance: non-root capability retention across uid changes is not
implemented, and privileged containerd/VM end-to-end enforcement has not been
validated by the unit suite. Host namespace joins and supported mount/root
read-only operations use syscalls; these are not evidence that every mount
option or nested mount restriction is correctly enforced.

VM init and exec accept OCI process identity fields (uid/gid, supplementary
groups, umask), capability sets and `noNewPrivileges`: they describe host
processes, which the VM boundary subsumes (the same treatment kata and
firecracker apply). They are not installed inside the guest. Init and exec
rlimits travel to the guest supervisor and are applied with
`prlimit64` before the workload runs. Neither the VM boundary nor VM shape
substitutes for a requested OCI process security policy.

Control-protocol frames limit each payload to **1 MiB** (the guest enforces
the same bound on its side), and reject larger lengths before payload
allocation or reading. Only EOF before a header is a clean close; truncated
headers/payloads are errors. This prevents the guest-selected near-4-GiB
allocation, but does not bound aggregate connections/threads, total output,
JSON object overhead, or time spent waiting for a peer. The guest control
listener accepts host-CID peers only, but has no protocol authentication
and can launch root processes inside the guest. Those risks are not fixed
by a frame cap.

Admission inspects fields retained by `oci-spec`'s typed deserializer, not raw
JSON schema validation. Unknown fields discarded by that library are not covered
by this rejection policy. Mount options, namespace/ID-map combinations and
inherited descriptors have not been comprehensively audited; in particular,
failure to enumerate inherited descriptors remains a warning. Common Docker/CRI
specs request unsupported security defaults and fail explicitly; remove a policy
only if that weaker boundary is intentionally acceptable, or use a runtime that
actually enforces it.

## Developing

Pure logic (`plan`, `state`, `caps`, `cgroup`, device-policy compilation,
mount option parsing) is
cross-platform and unit-tested on any host:

```bash
mise run test -- shim          # or: cargo nextest run -p pvisor-shim
```

The Linux parent-thread regression needs no containerd, cgroup, FUSE or VM:

```bash
mise run test -- pvisor-shim -- --lib -E 'test(internal_spawn_lifetime_tests)' --no-tests fail
```

Do not run the ignored subprocess probe by itself or use `--run-ignored all`
for this target. On non-Linux hosts it has no cases; that is not Linux
parent-death acceptance. Ordinary crate tests still use the native libtest
harness, Cargo target selection and nextest reporting.

The Linux syscall paths can be compile-checked from a development host:

```bash
mise run check -- -p pvisor-shim --target x86_64-unknown-linux-musl
mise run lint-rust -- -p pvisor-shim --target x86_64-unknown-linux-musl
```

Build selection uses the same `mise run build -- PROFILE COMPONENT` entry as the CLI
and daemon. Profiles are `debug`, `release`, and `performance`; `shim` builds
the host-only binary without preparing firmware, while `shim-vm` enables `vm`
and shares firmware resolution, guest compilation, Zig linking and artifact
publication with the other native components. Both publish
`target/PROFILE/containerd-shim-pvisor-v2` (or under `CARGO_TARGET_DIR`); building
another variant replaces that binary. The default `all` selection includes the
VM-enabled shim on Linux, alongside all other supported workspace executables.
The explicit `product` selection retains the CLI/daemon wheel set; the wheel's
contents are independent of the full development build.
Cross-building the host-only shim needs the Linux musl Rust target, Zig and
cargo-zigbuild; executing it requires Linux. VM cross-builds additionally need
the firmware override described above.

On Linux, `mise run test -- shim -- --features vm` also tests the VM-enabled code.
CI builds and tests both shim variants using the shared native-component matrix,
and runs host-independent shim tests in the macOS shard. These are conventional
tests, not containerd or real-KVM acceptance.
Device-policy tests interpret the actual generated instructions against a
separate concrete permission table. They do not load the program into a Linux
verifier or establish real device access enforcement.

## Linux acceptance smoke test

On a Linux host with containerd ≥ 1.7, build the host-only shim:

```bash
mise run build -- release shim
sudo install -m755 target/release/containerd-shim-pvisor-v2 /usr/local/bin/
sudo systemctl restart containerd
sudo ctr run --runtime io.containerd.pvisor.v2 -t --rm \
  docker.io/library/busybox:latest pvisor-smoke echo hello from pvisor
```

For VM support, replace the build command with
`mise run build -- release shim-vm` and install
`target/release/containerd-shim-pvisor-v2`. This entry point prepares the
embedded kernel and builds the Rust guest automatically.

Expected: the container prints `hello from pvisor`, the task exits with
status 0, and `journalctl -u containerd` shows the four task events.
With Docker ≥ 23: `docker run --rm --runtime=io.containerd.pvisor.v2
busybox echo hello` (registration optional, see above); interactive and
exec flows to try: `docker run -it --rm
--runtime=io.containerd.pvisor.v2 busybox sh`, `docker exec <id> ls /`,
and `echo hi | docker run -i --rm --runtime=io.containerd.pvisor.v2 busybox cat`.

[containerd Runtime v2]: https://github.com/containerd/containerd/blob/main/docs/runtime-v2.md

OCI `maskedPaths` bind `/dev/null` over files and mount an empty read-only tmpfs
over directories (`nosuid,nodev,noexec`, mode `000`). Only an absent bind target
is skipped; ENOTDIR requires the directory mount, and permission or fallback
mount failures abort initialization. Metadata-probe errors are not treated as
absence. Portable fault tests cover the syscall outcome branches.

The real Linux mount regression requires CAP_SYS_ADMIN and runs in a private
mount namespace. It is explicitly ignored by the ordinary suite; run it with:

```sh
mise run test -- pvisor-shim -- --lib --run-ignored only -E 'test(masked_paths_hide_files_and_directories_in_private_mount_namespace)'
```

It verifies hidden file/directory contents, read-only directory behavior, missing
paths and unchanged underlying contents after unmount. Cross-compilation or
portable fault tests do not constitute this kernel acceptance.
