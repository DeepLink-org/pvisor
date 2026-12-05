# pVisor daemon

Guest launch/control/exit contracts come from `pvisor_guest::api`. Host code
uses `GuestValidation` for admission; executable command construction stays in
the guest supervisor.

A **node-local service manager** for sandbox lifecycle, optional image caching
and a shared memory pool. The `pvisor-daemon` executable owns component startup
and shutdown, sandbox admission, persistent intentions, native lifecycle,
expiration and API access for the single-node OpenSandbox and E2B profiles.
Peer discovery, work stealing, owner routing, workflow scheduling, migration
and cross-node recovery are not provided.

## Opt-in pressure scheduling for ordinary OCI executions

`pressure-serve` adds a cooperative scheduling endpoint in the daemon. It does
**not** call `prepare-image`, launch a different runtime, change the OCI catalog,
or choose another RAM backing. Existing OCI creation remains with the caller;
the scheduler calls the existing authenticated HostVm offload (`file: null`)
and resume operations on that same live Execution. Unsupported offload remains
an explicit failure with retained ownership; it never falls back to templates,
uncompressed backing or another executor.

This is a separately selected **replay/owner integration API**, not automatic
management of arbitrary `pvisor run` processes, and not an extension of the
OpenSandbox/E2B prepared-template backend below. Ordinary OCI startup opts in explicitly with `--managed-memory`; see the
container binding section below. All tools, health checks and file requests for an
enrolled VM must pass through the trusted owner's scheduling boundary. Direct
`exec`, automatic guest-idle control and another control authority must not race
this owner. The owner must already provision an offload-capable VM using main's
existing configuration; registration does not retrofit backing into a live VM.

Example frozen configuration (byte counts, one existing delegated cgroup v2
subtree; hard limits and process placement are still the launcher's job):

```json
{
  "memory_bytes": 68719476736,
  "high_bytes": 61847529062,
  "low_bytes": 54975581388,
  "max_writebacks": 16,
  "cgroup_root": "/sys/fs/cgroup/my-replay.slice"
}
```

```sh
pvisor-daemon pressure-serve --state /run/user/1000/pv-pressure --config pressure.json
# JSON requests use api::PressureEnvelope; response announces the instance.
pvisor-daemon pressure-request --socket /run/user/1000/pv-pressure/pressure.sock \
  --request request.json
```

The Linux-only service reads cgroup v2, never changes CPU/memory/swap limits,
and never kills a VM. The same-user socket is private, mutations pin the fresh
daemon instance, and the state directory is exclusively locked. An operator must
assign one scheduling authority to each managed subtree. VM cgroups must be
nonoverlapping canonical descendants, with hard memory limits no larger than
their reservation and swap disabled. Limits, directory identity and parent/child
accounting are rechecked; a missing/inconsistent sample suspends grants.

### Optional tool dispatch limit

Set `"max_tool_dispatches": 2` in the frozen pressure config to allow at most
two outstanding post-wait tool permits across this owner. Omission keeps the
original memory-only behavior. This is not a vCPU count or a hard CPU limit;
startup, initial Active work and commands bypassing the owner are not gated.
It works without `sched_ext` and does not require a writable CPU controller.

After a safe Wait, send the usual envelope with a fresh token, optionally
classifying the tool at the trusted caller:

```json
{"instance":"<live-instance>","request":{"operation":"acquire","id":"<vm-uuid>","token":"<fresh-uuid>","class":"interactive"}}
```

Omitted class means `background`. Native restore still follows the memory
queue; a successful restore is not permission to run a tool. `dispatch_queued`
means resident but waiting for a dispatch slot. It retains its execution memory
allowance like a Ready entry and is not an offload victim. Only `ready` with the matching
token and a healthy snapshot authorizes execution. Eligible requests are FIFO
within each class; interactive gets the first contested slot, then classes
alternate while both have eligible work. No running tool is preempted.
A retry may not change the class of a live permit. A disconnect does not free
the slot: send the matching Wait after all descendants are finished, or Release
after proven teardown. The queue is bounded by the registry and one token per VM.

This layer does not select the host scheduler. On a suitable test node the
owner may independently launch its ordinary OCI VM with
`pvisor run --managed-memory --sched-ext ...`; omit `--sched-ext` to keep the
same dispatch gate and Linux's normal vCPU scheduling.

### Owner request sequence

1. `status` to pin `instance`; `reserve` a new UUID with a full memory allowance
   including VMM/helpers. Poll until `admitted` with `error: null`, **then** use
   the normal OCI startup path. Reservation queue time does not consume tool time.
2. `bind` the normal HostVm socket, exact Session/Execution identity and private
   cgroup. `binding` retains the reservation while the identity probe runs outside
   the node lock. A failed probe retains the binding for independent cleanup.
3. At a genuine model-wait boundary, after all tool/background work has stopped,
   send `wait` (initial token null). Memory below the high watermark and no
   blocked admission/recovery means **no offload**, however long the model wait.
4. When a tool request arrives, keep it in the replay owner and send `acquire`
   with a fresh UUID token. Poll for `ready` for that token in the same healthy
   instance. Do not start the tool's execution timeout while queued or restoring.
   `ready` confirms native resume, not application-service health: probe the
   existing service before dispatch where that API requires it. A failed probe
   must trigger owner cleanup, not a false successful tool result.
5. Once the tool and all descendants have completed/been cleaned, `wait` with
   its exact permit token returns to model wait. A lost response is reconciled
   through status; never replay a tool simply because its permit reply was lost.
6. After the original owner has reaped the VM/helpers and audited mounts, call
   `release`. Bound resources additionally require the original cgroup identity,
   recursive `populated 0`, empty `cgroup.procs` and empty `cgroup.threads`.
   An unbound creation reservation may be released only after its trusted owner
   has fenced/cancelled startup. The scheduler never infers exit from a timeout.

Request schemas and ownership rules are in `api`. Queue timeouts and
tool cleanup remain explicit owner decisions; this service neither retries a
tool nor discards an expired queued request. On a disconnect the request stays
owned, writeback continues, and no slot is released by dropping the client.

The policy counts measured parent charge exactly once, including shared-pool,
page-cache and offloaded-VM charges. A VM reclaim estimate is **not** an
additional physical-memory credit. With the default `resident_memory_accounting:
"reserved"` (also used when omitted) and omitted or null
`waiting_memory_margin_bytes`, resident VMs retain their full reservation.

### Measured resident accounting

Set `resident_memory_accounting` to `"measured"` in the frozen pressure config
to admit against actual node usage plus temporary startup/restore allowances.
Leave `waiting_memory_margin_bytes` omitted or null; combining a wait margin
with this mode is rejected. The mode is fixed at scheduler startup:

- Admitted/Binding retain the full startup top-up. Only successful native
  identity/readiness binding releases it; a low sample during boot is not enough.
- Active/Ready/Waiting/Queued/Offloading/Offloaded/RestoreQueued count through
  the measured parent charge, without a separate full resident reservation.
  Resident Acquire needs no second full VM allowance and sends no native Resume.
  It may pass a still-Offloading FIFO head when the measured budget, all existing
  commitments and that head's full recovery top-up fit. Resident requests keep
  their relative order; native restores remain FIFO. Restoring and uncertain
  controls still fence subsequent queued requests.
- Restoring reserves its full allowance until native acknowledgement; Failed
  controls retain that allowance and stop grants until proven owner cleanup.
- New creation waits behind pending requests and writebacks, respects the
  high/low pressure latch, and preserves capacity for one offloaded VM to wake.
  Simultaneous startups cannot spend the same headroom twice.

With measured accounting, `allow_uncapped_vm: true` also accepts VM leaves with
`memory.max=max` under a scheduler root with a finite `memory.max` at least
as large as the budget. The reservation covers admission and restore. Runtime
usage can grow beyond it and counts toward the measured node budget. The launcher
sets the root limit and disables leaf swap. The option defaults to false.

For example, sixteen bound VMs configured for 5 GiB each can all obtain resident
tool permits when their combined measured node usage is 5 GiB under a 40 GiB
budget. They do not retain sixteen 5 GiB reservations. The scheduler uses the observed parent charge directly.
High measured usage or an actual admission/restore shortage triggers bounded
offload of safe waiters, never Active/Ready guests. An offload estimate is not
proof of reclaimed capacity: admission still requires a fresh measurement.
When pressure is not latched and successful completion of in-flight startup
bindings alone would remove a commitment deficit, wait for those bindings
instead of offloading bound peers. Startup reservations still count for every
grant; only successful Bind releases them. Real pressure or a deficit that
remains after startup still permits reclaim. A stuck startup must be handled by
the owner's existing timeout and audited teardown, not by dropping its reservation.

Before offloading a measured-mode waiter solely to fund new creation, check
that the new VM's full allowance and the largest full recovery allowance
(including the prospective victim and already offloading/offloaded VMs) can
coexist within the budget. For example, unloading a 5.25 GiB VM cannot fund
another 5.25 GiB startup under an 8 GiB budget while preserving recovery space.
Such peers remain resident and can continue existing work; admission waits for
fresh capacity or the owner's timeout. Smaller feasible victims can still be
selected. Real high-watermark reclaim and FIFO restore-driven reclaim remain
independent of this admission check. It is a necessary feasibility bound only:
residual/cache charges can still prevent progress, and every grant retains the
full allowance and requires fresh measured accounting. Reserved mode is unchanged.

This is explicit memory overcommit. It does **not** guarantee simultaneous
full-guest allocation or prevent every OOM: current tools and background growth
cannot be reclaimed until the owner establishes safe Wait. Keep an external hard
limit, fresh cgroup measurements, workload-growth headroom and independent exit
audits. Recovery priority/headroom prevents new admissions from spending the
last recovery allowance at the current sample; it cannot guarantee progress
under unbounded growth. The same mode is supported with `max_writebacks: 0` for controls.

### Bounded recovery reclaim (experimental)

Set `recovery_reclaim: true` with measured resident accounting to attempt
cgroup-local reclaim when the FIFO native-restore head cannot fit its full
allowance and no safe waiter, startup or native control remains in flight.
The default is false.
It does not change reservations, queue order, hard limits or the high watermark.

Each existing recovery permit may issue at most three `memory.reclaim` requests,
at least one second apart, within a ten-second retry window. Each request is
its current deficit plus 16 MiB, capped at 256 MiB. Only one write may be in flight
per scheduler. The retry window does **not** cancel a kernel write or bound its
wall time: a slow write retains its slot until completion. Reclaim runs outside
the node mutex and async executor so status and owner teardown remain available.
Actual reclaimed bytes may be larger or smaller than the request; this is a
request budget, not a physical-memory cap or a promise of progress.

The service pins and validates its original cgroup directory and writes
`memory.reclaim` with `swappiness=0`; it never uses global `drop_caches`, changes
limits or retries without that swap restriction. Kernels lacking the interface
or parameter and insufficient delegation produce a bounded diagnostic error.
Even a successful write grants nothing: the next ordinary accounting sample
must satisfy the full reservation. EAGAIN can indicate partial reclamation,
so errors also receive normal fresh accounting, never estimated savings credit.
See the [kernel contract](https://docs.kernel.org/6.14/admin-guide/cgroup-v2.html#memory-interface-files).

Status includes `recovery_blocked` (FIFO head, token, measured deficit and
reclaim eligibility) and `recovery_reclaim` (latest permit, attempt count,
requested bytes, in-flight state and last error). A blocked diagnostic is only
valid when snapshot `error` is null. Attempt intent is persisted before the
write, and an undrained restart still fails closed. Once the retry budget is
exhausted, the owner must time out and safely terminate the failed batch;
unreclaimable memory does not authorize a restore or dropping reservations.
Owner cleanup must not wait a second full recovery timeout after such failure.

Regression tests cover a stalled FIFO head with a fitting follower, fresh-sample
recovery, retained in-flight restore allowance, disabled/invalid configuration,
retry spacing/exhaustion, slow-write single-flight, and ordinary-file refusal.
These tests do not establish real high-density VM performance.

### Reserved resident accounting

To opt into state-dependent reservations, set `waiting_memory_margin_bytes` to a
positive byte allowance no larger than the node budget in the frozen startup
configuration. For example, `268435456` reserves up to 256 MiB above each waiting
VM's measured charge; this is an illustrative margin, not a validated production
setting. No running scheduler can change modes. The accounting becomes:

- Admitted/Binding/Active/Ready/Restoring/Failed: actual charge plus a top-up to
  the full startup/execution allowance. Uncertain effects retain ownership.
- Waiting/Queued/Offloading: actual charge plus the configured margin, capped at
  the full allowance. Offloading keeps this margin until acknowledgement.
- Offloaded/RestoreQueued: actual charge remains in the parent measurement.

`wait` is an explicit trusted-owner assertion that tool/background work is
finished and fenced; lower memory usage or elapsed model-wait time alone never
releases execution capacity. It is not a guest freeze and the daemon does not
independently inspect guest processes. Idle kernel/helper/cache growth can still
occur, so margins, fresh measurements and an external parent hard limit remain
necessary. Do not use this mode for ungated guest requests or background jobs.

Every `acquire`, including a **resident** wake-up, must reacquire the full
execution allowance before Ready. Requests remain FIFO and take priority over
creation. Native resume additionally requires its acknowledgement. Multiple
resident grants in one plan each consume capacity, protecting against concurrent
COW/allocation bursts within each VM's full allowance. This increases potential
waiting-VM density, not the number of fully reserved simultaneous tool executions.
The same optional accounting works with offload disabled (`max_writebacks: 0`).

Before new admission, retain the largest extra allowance needed to wake one
quiescent VM (resident or offloaded); do not charge that headroom again on Acquire.
This prevents admission from spending the last wake-up capacity at the current
sample. It cannot guarantee progress under unbounded external/idle memory growth.
Resident requests lacking capacity stay queued without necessarily being
unloaded. If pressure or a blocked request/admission actually requires reclaim,
safe Waiting/Queued followers may be selected; never Active/Ready VMs or the
blocked resident FIFO head itself. Reclaiming that head cannot fund its own full
execution allowance.

Victim selection tracks physical and commitment deficits separately: current
charge estimates physical relief, and charge plus the **state-specific** top-up
estimates commitment relief. New and in-flight writes use the same estimates.
Selection stops when both deficits are covered or no slot remains; estimates
never grant memory before acknowledgement and fresh accounting. At most 16
writebacks may run; 16 is a ceiling, not a target. High/low watermarks provide
hysteresis.

Control failures stop further grants/reclamation, retain reservations, and retain
uncertain writeback slots until proven cleanup. State/transition intent is saved
before grants and native effects. Storage uncertainty fails closed. This initial
endpoint deliberately refuses restart with an undrained ledger: it does not adopt
live VMs or reconstruct lost permits. Keep `pressure.json`, audit and clean the
original resources; never delete the ledger and start another scheduler over
them. Stop the manager only after draining. Neither API restart recovery nor
automatic registration by the ordinary CLI is implemented here.

Regression coverage includes pressure/no-pressure decisions, writeback ceiling,
pending relief, restore reservation/FIFO and resident-follower reclamation,
uncertain controls, stale request tokens, measurement and storage failures,
durable admission, cgroup release checks, and same-user IPC/Execution identity.
State-dependent tests also cover low-charge admission without offload, simultaneous
resident wake-ups, FIFO handoff after Wait, wake headroom, COW growth reservations,
and acknowledgement/measurement/failure fences.
Measured-mode regressions additionally cover release at successful Bind rather
than Wait, sixteen resident grants under a 40 GiB budget, concurrent startup
reservations, actual-pressure reclamation, recovery acknowledgement/FIFO,
parent-cache accounting, wake headroom and missing-sample/control failures.
They also cover startup-only reclaim deferral, resident bypass of an Offloading
head with retained recovery space, unchanged native restore order and strict
Reserved-mode FIFO. This does not promise freedom from allocation-growth
pressure or starvation under arbitrary workloads.
These are policy and transport fixtures, not KVM density/performance evidence.
An ordinary-OCI real-VM acceptance test is required before replaying a batch.

## Same-user discovery and on-demand startup

The installed `pvisor` dispatches `pvisor daemon` to the trusted
`pvisor-daemon` executable beside it. Both forms expose the same commands:

```sh
pvisor daemon start --memory-pool
pvisor daemon status
pvisor run -M --rm alpine:3.20 echo hello
pvisor spawn -M --rootfs image=alpine:3.20 -- /bin/echo hello
pvisor daemon stop
```

`-M` takes no argument and abbreviates `--memory-pool auto` for containers or
`--vm-memory-pool auto` for Sessions; the long forms and explicit sockets still work.
`start` detaches the manager and returns JSON only after readiness. Concurrent
starts converge under a bounded startup lock. `auto` first discovers the
same-user daemon and requires its memory-pool capability; if the manager is
absent, it starts one with that capability. Without a pool selector, workloads
keep their existing independent execution. Explicit socket selectors never
start a daemon or fall back to a private pool. Resolved sockets, rather than the
`auto` keyword, are saved in Session/container records; container `start` requires
that original pool to remain available.
Every `start`, including reuse of a running manager, joins the startup lock
before inspecting the control socket. A concurrent starter therefore cannot
observe the manager's bind-to-0600 initialization window. Unsafe endpoints,
foreign peers and malformed replies still fail closed after that fence.

The default instance directory is canonical `/tmp/pvisor-daemon-<effective-UID>`,
independent of the working directory. It must be owned by that user with mode
0700; its control socket is 0600 and both peers authenticate the effective UID.
`PVISOR_DAEMON_HOME` selects another absolute private instance directory for all
commands, including `auto`. `start`, `status` and `stop` also accept `--state`
with higher precedence. Its parent must already exist; keep paths short for
Unix sockets and use canonical ancestors (on macOS, `/private/tmp`). Export the
same `PVISOR_DAEMON_HOME` in client shells to discover an explicit custom instance.
`status` is read-only and fails when unavailable; it never starts a process.
Status/start JSON reports `protocol`, a fresh manager `instance_id`, and an
optional `memory_pool` capability with canonical `socket` and fixed `config`.
Authentication, protocol, malformed-response and readiness failures are errors,
never an excuse to create a second instance. Manager logs are in `manager.log`.

`start` without `--memory-pool` runs only discovery/control. Capabilities cannot
be added to a running manager: requesting an absent capability fails with an
instruction to stop/restart the manager. `--memory-pool-mode` requires
`--memory-pool`; an explicit conflicting mode fails. Omitting the mode reuses
the existing persisted pool configuration, including across manager restarts,
and uses the platform default only for a new pool.

`stop` acknowledges and waits for **manager** shutdown; it preserves live VMs,
the detached pool and its state even when clients still depend on it. It does
not terminate or drain the pool. There is no idle exit or forced pool-stop command.
After manager death, its lock permits recovery of only its control socket;
the existing pool is probed and reused. A stale or unavailable **pool** socket
still fails closed and is never removed/replaced. Stopping/restarting a manager
cannot repair lost RAM ownership. State in `/tmp` is not reboot recovery.

This discovery profile currently provides the memory pool. The explicit
`serve --cache` / `serve --sandbox` deployment commands below retain their
separate endpoints and state; they do not register a user-discoverable instance.

## Composite service

`pvisor-daemon serve` owns the selected service components. Cache is opt-in:

```sh
# Portable cache service only; no sandbox API key, KVM or cgroup required.
pvisor-daemon serve --cache --cache-listen unix:///tmp/pvisor-cache.sock
# Shared memory pool only (Apple Silicon macOS or Linux); no sandbox API key.
pvisor-daemon serve --memory-pool --state /tmp/pvisor-pool
# Sandbox and cache together (OPEN_SANDBOX_API_KEY must be set).
pvisor-daemon serve --sandbox --images-dir /srv/pvi --cgroup-root /sys/fs/cgroup/pvd --cache
```

`--cache-image-store` selects the local image directory shared with Docker
and VM Sessions (default: user data `pvisor/docker/images`). Published Docker image
records require a pinned image binding and explicit platform; directory-backed image records
are rejected and must be recreated in the current format. `--memory-pool` can run independently
or alongside cache/sandbox serving. `--state` belongs to sandbox or memory-pool
serving. Select sandbox serving explicitly
with `--sandbox`; sandbox-specific options require that selection. With no component
selected, startup fails. Cache-specific options require `--cache`. Cache and sandbox
retain separate endpoints, storage and authentication; the sandbox API key does not
authorize cache requests.

## Automatic image maintenance

Sandbox serving owns the prepared image store under `<images-dir>/store`. It runs
reclamation immediately after startup and every six hours; no timer, cron, or CLI
call is required. Every `<images-dir>/<name>.json` manifest handle is a GC root, so
published templates are never deleted as unreferenced data. Unreferenced revisions,
content objects, abandoned imports, and stale projections are reclaimed. A malformed
manifest pauses that sweep without deleting anything.

`--images-max-bytes` is a soft target for this store. Reclamation stops at the target
when possible; referenced data is never deleted to satisfy it, and the metrics
snapshot reports `over_quota` when the target cannot be met. Without the option the
store is unbounded but still reclaims unreferenced data.

The authenticated host endpoint `GET /v1/image-metrics` returns the current snapshot:

```sh
curl --fail-with-body -H "OPEN-SANDBOX-API-KEY: ${OPEN_SANDBOX_API_KEY}" \
  http://127.0.0.1:8080/v1/image-metrics
```

It reports `pool` (format, revisions, objects, bytes, projection usage), `gc` (run
counts, failures, duration, reclaimed bytes, removed objects/revisions, quota
state), and, when `--cache` is enabled, `cache` counters from the cache worker.
The endpoint is authenticated by the same lifecycle key; metrics never include
credentials. Cache-only serving has no sandbox HTTP listener; use
`pvisor image stats --endpoint ...` for its counters.

The daemon prepares sandbox resources first, then waits up to ten seconds for the
cache worker's post-bind readiness acknowledgement before serving sandbox requests.
A cache startup failure aborts startup; an unexpected component exit fails the
daemon. An unexpected sandbox maintenance exit also stops API admission and
exits nonzero. SIGINT/SIGTERM stops API admission, allows up to ten seconds for HTTP
requests to drain, then terminates/reaps the owned cache worker. Cache requests
in flight may fail; clients must reconcile uncertain preparation results. The
worker is an internal implementation component, not a public service command.
Its environment is an explicit allowlist: process/storage paths, locale, cache
token, registry configuration, proxy settings and TLS trust configuration.
Sandbox lifecycle keys and unrelated environment secrets are not inherited.
An owner pipe stops it even if the daemon crashes. A stale Unix socket can remain;
the existing lock and socket checks allow safe restart without deleting cache data.
Detached native VM supervisors and the optional shared pool retain their existing
restart contracts; stopping the service manager does not delete live sandboxes.

## Ordered image registries

Configure each local image directory once, then resolve by image name:

```sh
# Priority is insertion order. A CDN should normally only serve bytes.
pvisor-daemon registry add domestic https://mirror.example/pvisor --download-only
pvisor-daemon registry add origin s3://my-bucket/pvisor
pvisor-daemon registry list

# Publisher: select the destination explicitly.
pvisor image push python --images-dir .pvisor/images --to s3://my-bucket/pvisor

# Receiver: resolve explicitly; refresh an existing name only explicitly.
pvisor image pull python --images-dir .pvisor/images
pvisor image pull python --images-dir .pvisor/images --refresh

pvisor-daemon registry move origin 1    # one-based priority
pvisor-daemon registry remove domestic
```

These commands use `.pvisor/images` by default; `--images-dir` selects another
local image directory. `.distribution/config/registries.json` is bounded and versioned, not a credential
store. Updates are locked and atomically replaced; listing does not create
directories or contact any registry.
Configuration and per-image locks have separate metadata namespaces: valid image
names such as `registries`, `catalog` and `node` cannot overwrite settings or
collide with service-wide locks.

```json
{
  "version": 1,
  "registries": [
    {"name": "domestic", "location": "https://mirror.example/pvisor", "resolve": false},
    {"name": "origin", "location": "s3://my-bucket/pvisor", "resolve": true}
  ]
}
```

At most eight distinct S3/HTTP(S) roots are allowed. Names, locations, duplicates,
unknown fields and configuration versions are validated before saving or network
access. Omitted `resolve` defaults to true: the registry is explicitly trusted to
choose executable image versions. Use `--download-only` (`resolve: false`) for a
CDN which should not have that authority. S3 entries reuse host AWS endpoint,
region and credentials; per-registry credential profiles are not implemented.
Never place keys in this JSON or URL queries/userinfo.
For public clients, use the official **HTTPS** origin as the resolving entry
instead of S3; the publisher can still use its own S3 entry. Both URLs serve
the same `refs/` and hash directories. Public readers therefore need no AWS
credentials and must never receive the publisher's keys.

### Resolve separately from download

1. Existing local names are reused without network access unless `--pull` is
   explicit. VM creation still uses prepared local manifests; it does not resolve
   mutable registry names on the guest-read path.
2. On local miss or pull, query `refs/NAME.json` in order, skipping download-only
   entries. Missing/unavailable/invalid mappings try the next authorized resolver.
   The first valid mapping wins, not the newest mapping across all sources.
   Prefer authoritative origins for resolution when mirror name indexes can lag.
3. Fix the publication SHA-256. Fetch its authenticated template and preflight
   root metadata using all configured roots **in download order**, each with
   that exact SHA appended. If all fail, fail the operation; never re-resolve
   another source's name to silently change versions.
4. Persist primary and fallback roots with the image. Normal lazy index, control
   and file-content reads verify hashes/lengths before accepting a mirror.
   Offline sources, missing objects, bad Range responses, truncation and corrupt
   bytes can fail over to the next pinned source. Unverified bytes never enter
   the verified cache.

A failed pull preserves the old local manifest. Configuration/reordering applies
to future resolutions/pulls, not existing VM bindings. Existing supervisors keep
their pinned version and source list. A direct `--from URL` still means one
explicit source and refuses to overwrite an existing name.

Each mirrored source execution has a five-second network budget including retries,
with thirty seconds total per mirrored object read or name-resolution stage.
Sources are lazy-initialized and retained; requests are sequential, not raced.
Existing admission/byte limits apply. Single-source bindings retain their
original deadlines. There is no fastest-source selection or circuit breaker.

### Registry layout and publication

```text
refs/NAME.json                     {"version":1,"publication":"<64 lowercase hex>"}
<publication-sha256>/image.json    authenticated portable template
<publication-sha256>/format.json
<publication-sha256>/meta/...
<publication-sha256>/data/...
```

The publisher uploads the complete immutable bundle, then conditionally commits
the name reference using its observed version token. Lost acknowledgements are
read back; concurrent different updates fail rather than overwrite an unobserved
winner. Reference failure leaves the previous name and local template unchanged,
although the new unreferenced bundle may remain. Direct S3/file-prefix
publication also writes the index; older bundles without `refs/` remain usable
via direct `--from`.

Synchronize bundles before templates, and name references last. Cache immutable
hash directories long-term, but keep `refs/` caching short or revalidated. The
reference chooses a version and relies on configured resolver trust/TLS; content
hashes are not publisher signatures. No automatic remote GC or signature
infrastructure is added.
Download-only mirrors do not need to synchronize `refs/`; only the trusted
origin's name index is queried in that configuration.

## S3 and HTTP/HTTPS lazy image repositories

Use `pvisor image push/pull` with an explicit prepared-template catalog for an
S3-compatible bucket/prefix or a static mirror. Root `pvisor push` is equivalent
to `pvisor image push`. The CLI accesses the catalog through the daemon crate's
Rust API (`PreparedCatalog` and `PreparedCatalogService`). Catalog commands
run in the caller without the daemon executable or a running service:

```sh
# Publisher: host AWS credentials and region come from its environment.
pvisor image push python --images-dir .pvisor/images --to s3://my-bucket/pvisor
# The JSON result's "source" is an immutable, hash-named repository root.

# Receiver: use that source directly, with read-only host AWS credentials.
pvisor image pull python --images-dir .pvisor/images --from s3://my-bucket/pvisor/PUBLICATION_SHA256
# Or use a mirror/CDN serving the same directory anonymously:
pvisor image pull python --images-dir .pvisor/images --from https://mirror.example/pvisor/PUBLICATION_SHA256
```

`pvisor image ls/inspect --images-dir DIR` only query local records. Explicit
pull imports or resolves a prepared template; replacing a local name requires
`--refresh`. Native/E2B profiles, resource settings, command and environment
survive import, while host paths are rebound. `prepare-image` and `registry`
remain daemon commands.

`pvisor-daemon image`, `pvisor daemon image` and `serve --ipfs` have been
removed. Rebuild or re-import former IPFS images from S3 or HTTP(S).
See [the migration table](../../tests/spec/lazy-image/spec.md#pvisor-daemon-image-retirement).

Use `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN`,
and `AWS_DEFAULT_REGION` through your deployment's secret mechanism. For an
S3-compatible service, set `AWS_ENDPOINT` (or the provider's supported
`AWS_ENDPOINT_URL_S3`) and region; `AWS_VIRTUAL_HOSTED_STYLE_REQUEST` selects
addressing style. `AWS_ALLOW_HTTP=true` is only for explicitly trusted HTTP
endpoints such as a local test service. Never put credentials in repository URLs
or image JSON. Push leaves bucket policies and ACLs unchanged.
Configure CDN origin access or public read access separately; do not give public
clients the publisher's AWS credentials.
The S3 service must support atomic conditional object creation; unsupported or
inconsistent writes fail explicitly rather than falling back to overwrites.

For an open-source mirror without S3, export a static publication locally:

```sh
pvisor image push python --images-dir .pvisor/images --to file:///srv/pvisor-mirror
# Synchronize the returned hash-named directory to the mirror, then import
# its HTTPS root with --from. This is an Image Pack bundle, not an OCI registry URL.
```

The same push accepts `gs://BUCKET/PREFIX` with host Google credentials. An
offline `file:///` publication can be passed directly to `image pull --from`
without a server. The imported reference needs the source directory to remain
available and immutable.

Every publication is self-contained: image control/index/data objects and a portable
`image.json`, plus the original OCI configuration under `configs/SHA256.json`.
Import verifies its digest before retaining it for local metadata queries.
Older publications without this asset remain usable by daemon runtime, but
cannot provide full OCI inspect metadata. The publisher verifies immutable existing objects before reuse,
uploads sequentially, then writes `image.json` **last** as the visibility point.
The directory is named by the template SHA-256, so publishing the same snapshot
is idempotent and cannot overwrite another snapshot. Conditional-write conflicts
and lost acknowledgements are reconciled by reading back exact bytes. Partial
failures can leave unreachable objects. Push leaves the local template intact.
There is no automatic remote GC or revocation of distributed bytes.

Import fetches a bounded template, rebinds local host paths, verifies the pinned
revision/digest and root metadata, and atomically installs a new name. It does
not fetch image data; replacing an existing name requires `--refresh`. Hash-named sources
also authenticate the template against the directory name. Runtime reads keep
the selected publication and immutable handle fixed; no mutable-tag or local-pool fallback is
performed. Failed imports leave no visible image manifest. Missing/corrupt remote
dependencies remain I/O failures, never nonexistent guest files. File contents
are verified before use; failed/corrupt transfers cannot poison verified caches.

Mirror operators must copy dependencies before exposing `image.json`. Copying
the marker first may make an incomplete replica visible; root preflight does
not prove every cold file is available. Keep immutable objects byte-identical,
disable content transformations, support exact single HTTP Range requests
(`206` plus correct `Content-Range`), and avoid redirect-only endpoints. HTTP
repositories are anonymous and read-only; URL credentials, queries, fragments
and traversal are rejected. Redirects/proxies/automatic decompression are
disabled. HTTPS validates certificates; host `SSL_CERT_FILE` can add a private
CA without disabling verification. HTTP is plaintext and should only be used
on trusted networks. Ordinary OCI mirrors need V2 preparation before they can
serve these bundles.

HTTP readers admit at most 32 operations per client, with a 5-second connect
bound and one shared 30-second deadline across at most two GET executions.
Connection/body failures and transient 429/500/502/503/504 may retry once.
Only `Retry-After` values of 0 or 1 seconds are retried automatically; longer or
unsupported values fail rather than retry early. Malformed Range responses,
authorization failures, redirects and integrity failures are not retried as
successful data. S3 shares a 32-operation process-wide I/O loop, waits at most
5 seconds for admission, and bounds an operation to 35 seconds with at most one
SDK retry. Both readers stream into explicit byte limits instead of buffering
an unbounded response. Host network bridges preserve remote access across VM
network isolation; credentials are not serialized into guest image state.

### Reliability and bounded chaos validation

The loopback-only `image_repository` integration suite uses synthetic S3
credentials, 128 KiB fixtures, sequential fault cases and no more than two
clients. It exercises signed S3 publication/reads, anonymous HTTP mirrors,
static-directory export, no full pull on import, failed uploads, lost write
acknowledgements, 404/403, incorrect/ignored Range, truncated/reset bodies,
redirects, corruption, bounded retry and recovery using the same cache.
Registry cases additionally check ordered resolution/download, download-only
authority, all-mirror failure/recovery, no cross-version fallback, atomic pull,
conditional reference commit/reconciliation, concurrent configuration updates
and image/configuration/lock namespace isolation.
The core HTTP suite separately checks admission saturation and a short injected
stall deadline. These are fault tests, not a throughput/stress benchmark.

```sh
CARGO_BUILD_JOBS=2 mise run test -- pvisor-daemon -- --test image_repository --test-threads 1
CARGO_BUILD_JOBS=2 mise run test -- pvisor -- --lib image::cache --test-threads 2
# Explicit TLS runner: requires python3 and openssl; creates ephemeral test certs.
CARGO_BUILD_JOBS=2 mise run test -- pvisor-daemon -- --test image_repository \
  --run-ignored ignored-only https_repository --test-threads 1
```

The TLS runner rejects an untrusted certificate, then verifies HTTPS import and
Range reads with an explicitly trusted test certificate. The isolated reader
helper is intentionally ignored as a standalone nextest case and is invoked by
the integration suite with a private fixture environment. These tests do not
establish real cloud/CDN availability, actual vendor SigV4 interoperability,
WAN performance or real VM startup; validate those in the target deployment.

## Single-node ownership and deployment safety

Both supported SDK profiles operate only on the receiving daemon's local
sandboxes. Peer discovery, Home queues, owner routing and `/v1/cluster/*`
extensions are unsupported.

When replacing a deployment with queued or remotely assigned work, stop new
submissions and reconcile that work through the executable that owns it.
Confirm cleanup on each executor; preserve its Home ledger, registry and ownership state together.
There is no automatic queue migration, remote cancellation or owner-ID routing
fallback. Do not resubmit unresolved work or erase state to recover capacity.

The registry still reads and validates existing executor claims. Reserved claims
remain hidden and charged, uncertain launches are not replayed, and confirmed
cleanup retains Released tombstones and their storage charge. The single-node
daemon does not grant or resume queued work. Claims lacking required storage
charges still fail closed; no inferred migration or fence garbage collection is
provided. Immutable successful create results can retain public metadata, argv
and image fields, so keep these records private.

## Protocol baseline

Compatibility is pinned to **OpenSandbox 1.1.0**, tag `release-1.1.0`, commit
`b1a29cf93a823a95913f7943010febb3f29de05c`. See
[`opensandbox.lock.json`](opensandbox.lock.json). This is a **partial API profile**.
The pinned, unmodified Python SDK runs against real native VMs for the core
lifecycle, command and file profile described below; full API conformance is not claimed.
Upgrades require explicit review of schemas, SDK behavior and conventional tests;
never follow upstream `main` or an image's `latest` tag automatically.

| Interface | Support |
| --- | --- |
| `POST /v1/sandboxes` | Image-based creation, argv, env, metadata, CPU/memory limits, optional TTL; 202 JSON |
| `GET /v1/sandboxes` | Repeated state filters, SDK-encoded metadata, page/pageSize |
| `GET /v1/sandboxes/{id}` | Reconcile local native state; 200 JSON |
| `DELETE /v1/sandboxes/{id}` | Confirm native deletion before releasing reservation; 204 |
| `POST /v1/sandboxes/{id}/pause` and `/resume` | Acknowledged live vCPU pause/resume on the same Execution; 202 empty body |
| `POST /v1/sandboxes/{id}/renew-expiration` | Future RFC3339 deadline, must extend existing TTL |
| `GET /v1/sandboxes/{id}/endpoints/{port}` | Actual execd (44772) and egress (18080) publication |
| Command, file, health and metrics data plane | Native guest engine with host wire adapters by default; explicit upstream templates retain byte-transparent proxying |
| Snapshots, templates/pools, metadata mutation, lifecycle hooks | Unsupported; rejected, not simulated |
| Network policy, credential proxy, secure access, volumes, image auth | Unsupported creation options are rejected |
| Arbitrary application ports, signed endpoints, WebSocket, CONNECT | Unsupported |
| pVisor stage/apply, checkpoint/fork, offload | Not wired into this daemon backend |

Lifecycle authentication is `OPEN-SANDBOX-API-KEY`. Successful and failed API
responses receive `X-Request-ID`. HTTP/1 error responses close the connection
explicitly, so early rejected request bodies cannot race with a reused connection. Errors use `{code, message}`. Supported create
resources are exactly `cpu` and `memory`; unsupported quantities/controls fail
before admission. Timeout omission/null means manual cleanup; a configured TTL
is at least 60 seconds. The default maximum is one day, with a configuration
ceiling of one year.

Both endpoint modes return a daemon-routed authority without a URL scheme:

- `use_server_proxy=true`: callers authenticate with the lifecycle API key.
- Default mode: endpoint `headers` contains a random, sandbox-scoped
  `X-PVISOR-SANDBOX-TOKEN`. SDKs must preserve endpoint-provided headers.

This does not expose a supervisor's loopback mapping as a public endpoint. A
sandbox token does not authorize lifecycle operations or another sandbox.
Control credentials are removed before forwarding to the guest. Guest execd
access tokens, if supplied by the caller, are not replaced by the lifecycle key.
Otherwise the proxy supplies a private per-sandbox execd token. The managed
runtime retains it in reserved `PVISOR_EXECD_ACCESS_TOKEN`, which the daemon
overwrites before admission and persists across restart. It is separate from
lifecycle, endpoint and supervisor tokens. For managed images the runtime removes
the raw token from guest launch inputs and uses official `/internal/init` to bind
its SHA-256 hash, sandbox ID and generation. Readiness verifies that binding and
both authenticated context-inventory access and unauthenticated rejection. Public proxies
reject runtime initialization, including percent-encoded paths.
Managed loopback mappings also require the private execd token before forwarding
any HTTP request. Their guest-side transport is a private Unix/vsock socket, so
connecting directly to a loopback port cannot bypass API authentication or reset
the runtime binding. Request/response bodies, multipart and SSE still stream.
Signed endpoint expiration is unsupported and explicitly rejected.

## Native guest execution (default for new templates)

`prepare-image` without `--execd`/`--envd` prepares a **native guest engine**
template. Add `--e2b` for the pinned E2B JSON/Connect profile:

```sh
pvisor-daemon prepare-image --name ubuntu --image ubuntu:24.04 --images-dir /srv/pvi
pvisor-daemon prepare-image --name e2b-base --image ubuntu:24.04 --e2b --images-dir /srv/pvi
```

Prefer digest-pinned bases. Neither command injects execd, envd or a second guest
supervisor. Both keep the shared compressed pool, per-VM private writes and
confirmed cleanup. Existing manifests keep their selected backend; preparation
publishes `native_guest: true` atomically and does not convert running sandboxes.
No automatic fallback to upstream services or host execution occurs.

The detached supervisor translates OpenSandbox HTTP/SSE or E2B JSON/Connect into
bounded, host-CID-only guest control frames on vsock 1025. `pvisor-guest`'s existing
launcher, process-group registry and single PID-1 reaper own every process. The
main entrypoint runs directly; its exit terminates the sandbox. Guest readiness
checks the actual sandbox/generation binding before publication; credentials
remain in the host supervisor and never enter guest workload environment. API
restart retains the same supervisor, VM, process inventory and output journals.
Supervisor loss is not recoverable process replay or a checkpoint.
Native RPC connections wait for temporary Unix accept-queue saturation within
the existing five-second connection deadline. Only an unconnected EAGAIN is
retried; requests are sent once after connection and commands are never replayed.
During creation the native guest wakes the supervisor over a private vsock
connection once its command listener is live. The supervisor still checks
authenticated service responses bound to the current sandbox and generation
before reporting `Running`. Compatibility backends keep their own readiness
protocols.
HTTP/process admission and socket backlog limits remain unchanged.

The native core supports foreground/background commands, separate stdout/stderr,
stdin/EOF, nonzero exits, env/cwd/user overrides, process listing/reconnect,
TERM/KILL, E2B PTYs and resizing. OpenSandbox background logs use byte cursors.
Completion closes the stream after the final exit event without a fixed sleep.
Files are streamed through guest-local operations: read/write, stat, immediate
listing, mkdir, move, remove and chmod. Metrics sample actual guest CPU ticks and
memory. File stat/list include both SDK-required RFC3339 timestamps. Following
OpenSandbox's Linux profile, `created_at` reports guest inode change time (ctime),
not filesystem birth time; `modified_at` reports guest mtime. Files use root identity; non-root file requests, ownership changes,
xattrs, gzip uploads, recursive listing, watchers, notebook/session kernels and
OpenSandbox WebSocket PTYs are explicitly unsupported. The E2B adapter accepts
JSON/Connect (the pinned Python SDK's format), not binary protobuf. Unsupported
operations return 501; supported operations still return guest filesystem errors.
OpenSandbox downloads support a single HTTP byte range, including open-ended
and suffix forms, with 206/Content-Range or 416 for invalid/unsatisfiable ranges.
Bytes are selected from bounded guest frames; skipping a large prefix still
reads it through the guest transport. Line-based `offset`/`limit` reads are
explicitly unsupported (501), rather than silently returning the whole file.

Bounds per sandbox: 64 HTTP response streams, 16 active managed execs, 64 retained sessions, 4 MiB output or
16,384 output events per session, 64 MiB per upload, 128 upload files and 1,024 entries
per directory listing. Exceeding output limits kills that process and reports a
terminal error; completed sessions are evicted oldest-first. Frame size remains 1 MiB.
Slow/disconnected clients do not create unbounded buffers. Foreground OpenSandbox
stream cancellation kills its process; E2B processes and explicit background
commands remain connectable within those retention limits. These limits and the
partial protocol profile apply to native templates; legacy upstream services
retain their own behavior. Real SDK tests below select templates by name and can
validate either backend. Startup improvements require a same-budget A/B; changing
the engine alone is not evidence of a speedup or full SDK conformance.

## Upstream OpenSandbox templates (explicit compatibility backend)

Prepare a template once, then create native VMs directly through the official
SDK. Preparation uses the same compressed content pool as the `pvisor run`/`build` container commands:
equal file chunks share storage, while each VM has private writes. Create opens
a pinned pool revision and retains its lazy projection owner until VM teardown;
it performs no registry pull or complete rootfs extraction. Preparation may use
temporary unpacked build storage, which is outside the create path.
Per-VM projection scratch lives under the owned run directory, so confirmed
cgroup cleanup also reclaims it after a supervisor crash. Pool objects remain shared.

Build the runtime-performance daemon with `mise run build -- performance daemon` (the
binary is staged as `target/performance/pvisor-daemon`). Build the trusted
**1.1.0** execd once from the pinned upstream commit:

```sh
git clone --branch release-1.1.0 --depth 1 https://github.com/opensandbox-group/OpenSandbox /tmp/opensandbox
git -C /tmp/opensandbox rev-parse HEAD  # b1a29cf93a823a95913f7943010febb3f29de05c
(cd /tmp/opensandbox/components/execd && CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -trimpath -ldflags='-s -w' -o /tmp/execd .)
pvisor-daemon prepare-image --name ubuntu --image ubuntu:24.04 \
  --execd /tmp/execd --images-dir /srv/pvi
```

Prefer a digest-pinned base in deployments. `prepare-image` checks Linux x86-64
ELF/static linkage, embeds the daemon-built static vsock supervisor, builds into
the shared pool, and atomically publishes `<name>.json` after success. The operator
is responsible for the trusted execd version/source; ELF checks do not authenticate
its provenance. Build/pre-publication failures preserve the previous manifest;
pulled/published cache objects can remain. An error during rename/directory sync
can leave publication uncertain: inspect the manifest before retrying. Builds require
the `x86_64-unknown-linux-musl` Rust stdlib for the embedded guest adapter.
Use a base with `/bin/sh`, `tail` and the tools required by your workloads. No
Python interpreter or notebook kernel is injected into an Ubuntu base.

Start the daemon with the delegated cgroup and API key in the Run section, then:

```python
from opensandbox.config import ConnectionConfig
from opensandbox.sandbox import Sandbox

config = ConnectionConfig(domain="127.0.0.1:8080", protocol="http",
                          api_key="YOUR_API_KEY", use_server_proxy=True)
sandbox = await Sandbox.create("ubuntu", connection_config=config)
try:
    result = await sandbox.commands.run("printf 'hello from a VM'")
    print(result.logs.stdout[0].text)
finally:
    await sandbox.kill()
    await sandbox.close()
```

Install SDK `opensandbox==1.1.0`. Both server-proxy and endpoint-header modes
work. The managed adapter supervises the real execd with `--init` and bridges
guest CID 3 port 44772 without interpreting command/SSE/file traffic. Execd
starts gated on the supervisor's runtime-init handshake; create waits for real `/ping` and bound, initialized `/ready`,
as well as acknowledged native controls. Readiness is confirmed over a single
authenticated Inspect exchange; no check is bypassed and no warm VM is handed
to another user.

The managed profile uses a **native capability adapter** on port 18080, not
upstream egress. Its `/healthz` checks actual guest execd readiness; all policy
requests return 501. Native OverlayNet provides the existing outbound profile.
The current firmware lacks upstream egress's required netfilter support, so
network policy, credential proxy and secure-access requests remain rejected.
The official SDK can create and use sandboxes without those features. Snapshot,
template/pool and arbitrary-port APIs remain unsupported. This is a local
replacement for the tested core profile, not every OpenSandbox deployment.

The creation design removes registry/unpack work and reduces polling delay.
The [paired native/Docker experiment](https://github.com/DeepLink-org/pvisor/blob/555e750105e8072e0b85030dfb36226c66dae206/benchmark/opensandbox/REPORT.md)
found faster first creation after API restart and slower steady creation. These
results use the `performance` build and prepared images, not registry cold pulls.
VM isolation and Docker container isolation are different contracts; their full
process-tree memory accounting is also different.
Private `startup.json` records bounded cumulative supervisor phase times in
microseconds for diagnosis; it contains no credentials and is never liveness proof.

## E2B SDK interface

The same daemon also accepts the official **E2B Python SDK 2.59.0**, both sync
and async, using the native guest adapter by default for new `--e2b` templates, or real
**envd 0.10.2** for explicitly prepared `--envd` templates. Source commits and
protocol blobs are pinned in [`e2b.lock.json`](e2b.lock.json). This is a partial
protocol profile, tested locally with unmodified SDKs, not full E2B service conformance.
OpenSandbox and E2B templates can coexist in one daemon and share the compressed
image pool, admission limits, persistent registry and confirmed native cleanup.
Native templates share the guest engine; their protocol/resource profile remains
explicit. An OpenSandbox image is not an E2B template.

| E2B interface | Local behavior |
| --- | --- |
| `POST /sandboxes`, `POST /v2/sandboxes` | Local template key, envs, metadata, positive timeout; 201 after native readiness |
| `GET /sandboxes`, `GET /v2/sandboxes` | Running/paused records, SDK metadata/state/template/time filters, sort and `x-next-token` pagination |
| `GET /sandboxes/{id}` | Reconcile real native state; return template resources and sandbox-scoped envd token |
| `POST /sandboxes/{id}/timeout` | Replace deadline relative to now, including shortening; expired records cannot be revived |
| `POST /sandboxes/{id}/connect`, `/v2/sandboxes/{id}/connect`, `/sandboxes/{id}/resume` | Resume the same live VM if paused, then replace TTL under the same lifecycle lock |
| `POST /sandboxes/{id}/pause` | Acknowledged live vCPU pause; repeated pause returns 409 as expected by the SDK |
| `DELETE /sandboxes/{id}` | Confirm native teardown, then release admission; 204 |
| `/e2b/*` | Native JSON/Connect adapter or explicit real envd proxy: commands, stdout/stderr, stdin, signals, process inventory and files |
| Template builds, snapshots/fork, filesystem-only pause, auto-pause/resume, IAM, MCP, volumes, network policy and internet denial | Rejected with 501; no substitute behavior |
| Historical metrics, arbitrary application ports and WebSocket | Unsupported |

E2B lifecycle requests use `X-API-Key` and numeric `{code, message, error_code}`
errors. They use the same configured secret as OpenSandbox's lifecycle API.
`serve` resolves `OPEN_SANDBOX_API_KEY`, then `E2B_API_KEY`. The former
`--api-key` option is rejected: migrate service launchers to environment credentials
before upgrading. Credentials are never parsed from argv.
Use environment credentials rather than command-line secrets. E2B data requests
require exactly one `E2b-Sandbox-Id`, `E2b-Sandbox-Port: 49983` and
sandbox-scoped `X-Access-Token`; that token grants no lifecycle or other-sandbox
access. The proxy preserves Basic authorization for envd's guest user selection,
removes lifecycle credentials, and blocks init/upgrade/freeze/unfreeze control
paths, including encoded paths and the OpenSandbox proxy route.
The raw loopback mapping also authenticates before every request. Only the private
supervisor initializes envd, checks its actual version, environment binding and
unauthenticated rejection. The raw bootstrap token is absent from workload envs.

Prepare a trusted envd from the pinned official source and publish a local template:

```sh
git clone https://github.com/e2b-dev/runtime /tmp/e2b-runtime
git -C /tmp/e2b-runtime checkout --detach 3996d14cf2ee9f938508b70d1f0f71a4fc6a5235
(cd /tmp/e2b-runtime/packages/envd && CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -trimpath -ldflags='-s -w' -o /tmp/envd .)
pvisor-daemon prepare-image --name e2b-base --image ubuntu:24.04 \
  --envd /tmp/envd --envd-version 0.10.2 --cpu-millis 1000 --memory-mib 512 \
  --images-dir /srv/pvi
```

The pinned envd requires Go 1.26.10. Prefer a digest-pinned base and keep the
trusted binary/source provenance; static ELF validation does not authenticate it.
Preparation uses the shared compressed pool and atomic manifest publication.
`native_e2b: true` selects the embedded guest supervisor and private init handshake;
`e2b` retains the template's resource/version profile. Create opens the pinned lazy
projection, with private scratch reclaimed on confirmed deletion. It performs no
image pull or full extraction. The guest starts real envd with `--isnotfc` and
`--no-cgroups`: host delegated cgroups still cap the entire native process tree;
per-process guest cgroup management is not provided. Default guest user/workdir are
`root` and `/root`; other users must already exist in the operator's base image.
The base must contain `/bin/bash` and the tools/languages needed by workloads.
No Jupyter/code-interpreter kernel is injected.

Start sandbox serving as in the Run section. For a local daemon on port 8080:

```sh
pip install 'e2b==2.59.0'
export E2B_API_KEY='YOUR_DAEMON_API_KEY'
export E2B_API_URL='http://127.0.0.1:8080'
export E2B_SANDBOX_URL='http://127.0.0.1:8080/e2b'
```

```python
from e2b import Sandbox

sandbox = Sandbox.create("e2b-base", timeout=300)
try:
    print(sandbox.commands.run("printf 'hello from pVisor'").stdout)
    sandbox.files.write("/tmp/hello.txt", "shared image, private writes")
    print(sandbox.files.read("/tmp/hello.txt"))
finally:
    sandbox.kill()
```

Explicit `api_url`, `sandbox_url` and `api_key` arguments work as well.
`E2B_SANDBOX_URL` must include `/e2b`; it lets the SDK route several sandboxes by
headers without wildcard DNS or debug mode. Keep this SDK version pinned because
those URL overrides are deprecated upstream. Only envd port 49983 is published;
`get_host()`/signed file URLs and arbitrary web applications are outside this profile.

Pause retains the live VM and its resource reservation, with no durable snapshot.
**TTL keeps counting while paused**, and expiry deletes paused VMs too. Connect
cannot revive an expired sandbox. A paused VM survives daemon restart, not host
reboot; configure timeouts accordingly. This differs from E2B's snapshot-backed
pause storage. The shared pool removes extraction from create; no E2B-cloud
startup, density or security comparison is claimed.

With an isolated daemon and at least 2 CPU/1 GiB admission capacity, run the opt-in
real SDK acceptance test:

```sh
uv run --no-project --with e2b==2.59.0 python \
  crates/pvisor-daemon/tests/e2b_sdk.py --api-url http://127.0.0.1:8080
```

It covers sync/async creation, two concurrent VMs, streaming, nonzero exits,
large environment variables, stdin, background process signals, UTF-8 and >3 MiB
binary files, private writes, pagination/metadata, TTL shortening, live pause/connect,
scoped authentication, private route rejection and deletion. Additional real KVM
verification restarts the daemon and reconnects to the same VM, retained file and
running background process, then runs the existing OpenSandbox SDK test against
the same service. Conventional target tests include E2B wire/auth/state/restart
contracts and protected loopback initialization. These checks do not establish
full SDK conformance or hostile multi-user isolation.

## Runtime boundary: native VM and prepared images

Invoke `pvisor-daemon` directly. The native `pvisor` application does not depend
on this crate. The VM-only `NativeRuntime` in `runtime.rs` embeds `pvisor::PVisor` and `VmExecutor`
in a detached `native-supervisor` subprocess that holds the RunHandle and survives
daemon restart. Execution starts through pVisor's `SessionService`; live
status/pause/resume/termination dispatch through the shared in-process
`Execution`. The supervisor disables pVisor's default HostVm endpoint with
`instance_control(false)`, retaining only its authenticated `control.sock` rather
than two management endpoints for one VM. It still owns readiness, boot/generation
identity, cgroup reconciliation, deletion fencing and confirmed teardown. Shared
termination only requests cancellation; it cannot release a reservation or replace
cgroup absence proof. Cargo links `pvisor` and
`pvisor-core`; synchronous `main` calls `pvisor::run_krun_internal_if_requested()`
before argument parsing or Tokio, then dispatches the hidden
`native-supervisor --sandbox-dir ABSOLUTE_PATH` command. `serve` constructs
`NativeRuntime` with the required `--cgroup-root` and an image repository
(`.pvisor/images` by default, or the `--images-dir` override).

After each supervisor exec and before creating Tokio, the native-supervisor
branch calls `VmExecutor::prepare_process` to reserve Linux descriptor-table
capacity before image/VM workers share it. This optional preparation closes its
temporary descriptors, preserves existing descriptors and limits, and leaves
launch/error handling unchanged if it fails. Preparing only the API parent would
not survive supervisor exec. Cache, pool and VM-runner reentry keep their own
startup paths.

The only runtime backend is **native VM execution**, with no host, OCI command or
registry-pull fallback. It requires Linux x86_64, usable `/dev/kvm`, trusted
absolute runtime paths and a writable delegated cgroup v2 hierarchy with enabled
CPU/memory/PID controllers and `cgroup.kill`. Preflight checks real controller
writes and the KVM API. Each sandbox cgroup caps the entire supervisor/VMM/helper
process tree: 10–8000 millicores of aggregate CPU rate, hard memory, zero swap,
`pids.max=512` and group OOM. vCPU count is rounded up from the CPU quota (up to
8), not equivalent to quota; guest RAM is rounded down to MiB and the enclosing
memory cap also includes host-side overhead. Full controls/readiness are rechecked
at create, Inspect and resume, not on each data-request endpoint lookup. Admission
sums hard limits conservatively,
including paused/failed/uncertain records; this is not a measured whole-node
physical-memory budget.

The launch callback joins the identity-bound cgroup **before exec**, using a pre-opened `cgroup.procs` FD under the owner lock and checking started/deletion/tombstone markers. Supervisor startup verifies membership instead of moving an already-running Tokio process; supervisor/Tokio allocations and subsequent VM/helper children are charged inside the sandbox budget. Direct hidden-command invocation outside that cgroup fails closed.

On create, the supervisor wakes the daemon over a private Unix socket when it
can accept control requests. The daemon sends one authenticated startup Inspect.
The supervisor retries live readiness probes within the startup deadline and
only returns `Running` after checking services and cgroup limits. A disconnected
Inspect client stops the wait, not the supervisor.

### Opt-in VM warm pool

Add `--warm-pool 4cx256M` to `serve --sandbox` to keep one idle four-vCPU VM
with a 4,000 millicore CPU quota and a 256 MiB hard memory limit. `M` means MiB.
Repeat `--warm-pool` for distinct classes (at most eight). No image is selected
at boot. Unassigned VMs have their own limits before exec; idle capacity is
additional to active sandbox capacity, and the sum of configured idle profiles
must fit within the daemon's configured admission limits.

Linux x86-64/KVM native guest images using the daemon's default Linux firmware
can consume a parked VM when both requested limits match exactly. The caller
still selects the prepared image, environment and command in its create request.
Upstream service images, custom firmware and pool misses use the ordinary cold
path. There is no separate option for the
[deferred root](../pvisor-vm/README.md#deferred-overlayfs-root).

The pool advertises a slot only after PID 1 reaches its root mount and the
supervisor confirms live pause and resume. The assigned
VM opens a projection in its private state using a read-only broker bound to the
selected image; the runner cannot open the whole image repository. A slot is
never returned after assignment. Idle slots expire and refill, and clean shutdown
reclaims the unassigned cgroups; API restart keeps assigned supervisors and reclaims
leftover idle cgroups. A warm launch does not return `Running` before authenticated
guest readiness. In `startup.json`, `pid1_waiting_for_root_us` marks arrival at
the mount, `warm_root_assigned_us` marks assignment and `guest_ready_notified_us`
marks the notification before service checks. None is a service-ready timestamp.

Images are trusted local `images_dir/<key>.json` manifests, not registry
references. Every manifest requires `pooled_image`, the owning Docker API's
pinned V2 image contract. `rootfs` names its private Docker store directory;
standalone unpacked roots and missing pool bindings are rejected. Recreate old
templates with `prepare-image`; no compatibility reader or migration is provided.
The template also declares bootstrap `entrypoint`, optional `cmd`/`env`, and an
optional absolute `library_dir` for firmware. Requested argv, or `cmd` when
empty, is appended to the bootstrap; request env overrides template env without
host environment inheritance or shell interpolation. Each VM owns its lazy
projection and private writes.

Explicit upstream-service profiles supervise real OpenSandbox **1.1.0 execd**
or real envd. Their managed bootstrap initializes/authenticates services,
forwards signals, reaps children and exposes the appropriate guest vsock bridges.
Create, Running inspection and resume check real service readiness through those
bridges. Readiness is not manufactured; a sleeping process alone does not satisfy
this contract.

Endpoint lookup authenticates the live supervisor, requires the current Execution
Running state, checks deletion fences and resolves a live publication. It does
not repeat service health probes or full cgroup-limit reconciliation per data
request; connection failures belong to the API adapter. Native `observation.json`
caches are neither written nor used as liveness proof.

`prepare-image` supplies the managed bootstrap described above. Its manifest adds
`pooled_image` (the owning Docker API's pinned image contract) and
`native_opensandbox: true`; `rootfs` names its private Docker store. The backend is lazy and is not advertised as immutable DAX
storage. Directory-root manifests are not supported. Python SDK initialization resolves both endpoints even without a
network policy. There is no full SDK-conformance or density evidence.

Native OverlayNet supplies outbound VM networking; requested OpenSandbox network
policies remain unsupported and rejected. Do not infer deny-all egress from a VM
label or health checks. Trust the host account, daemon/firmware and prepared image;
private state and same-UID IPC do not defend against hostile host-UID/root code.
Loopback publications may be reachable by other local users: use real service
authentication and host controls. Workload secrets stay out of supervisor argv
and host environment, but persist in private records accessible to trusted owners.
No security audit or hostile multi-user assurance is claimed.

## State, concurrency and failure behavior

- One daemon exclusively locks a private state directory. Owner identity and
  sandbox records are atomically persisted before native creation/control.
- Runtime operations use core `AgentCtlHostRequest`/`AgentCtlHostResponse` version-2
  envelopes over newline-delimited JSON (maximum 1 MiB payload, no length prefix).
  Framing and same-effective-UID peer authentication reuse pVisor's public
  `host_transport` implementation, including bounded encoding and sync/async frame
  interoperability; envelope and owner/token/generation validation remain explicit
  supervisor responsibilities. Responses must correlate the request ID and echo
  the authenticated owner/target.
  Private IPC authenticates same-UID peer credentials, namespace owner, sandbox Session
  ID, explicit Execution ID, generation and secret token. Missing generation or
  Execution cannot resolve to the current instance. The token remains private and
  separate from host API, lifecycle and guest credentials; cooperative guest
  AgentCtl never grants supervisor authority. Durable identity binds the boot
  ID and cgroup device/inode. Sandbox IDs are never reused or relaunched; lost
  IPC is uncertainty, not Missing or proof of cleanup.
- Runtime pause/resume return the confirmed live `RuntimeState` from the
  authenticated native acknowledgement, not command acceptance. The daemon keeps
  its pre-control inspection and durable Pausing/Resuming intention, validates the
  returned state and commits it without another inspection. Native state, cgroup
  limit, deletion-fence and resume service-readiness checks remain in the supervisor.
  Failed/lost acknowledgements retain the intention and reservation for reconciliation;
  they do not prove the control was unapplied. A control retry that inspects the
  desired live state commits that observation before succeeding, without requiring
  a GET. Pending deletion, expiration and uncertain storage still fence control.
- Delete persists monotonic intent and uses the supervisor's exclusive lock to
  fence late launch. Cleanup uses identity-bound `cgroup.kill`, never a persisted
  PID or PID-based kill, and confirms an empty cgroup plus released owner lock
  before allowing reservation release. Replaced/missing same-boot cgroups do not
  authorize fabricated absence without durable tombstone proof.
- Cleanup does not depend on the original rootfs/firmware or launch validation.
  After absence proof and exclusive ownership, it publishes `tombstone.json`,
  removes the empty owned cgroup and reclaims private run/RAM/temp storage,
  sockets and secret-bearing records. The tombstone, owner lock and lifecycle
  markers remain as an ID-reuse fence; interrupted reclamation retries from this
  proof, and errors retain reservations.
- HTTP disconnects do not cancel accepted lifecycle operations. Authenticated
  OpenSandbox and E2B control requests share 32 body-buffering slots per server
  router, a 1 MiB per-body limit and a 30-second body-read deadline. Requests
  whose body stream has already ended do not take a slot. Capacity exhaustion
  returns 429 (`CONTROL_BODY_CAPACITY_EXCEEDED`); a slow body returns 408
  (`CONTROL_BODY_TIMEOUT`). Slots are released after buffering, failure or
  cancellation; the deadline does not wrap accepted lifecycle handlers. These
  bounds do not replace ingress connection/rate limits or API-process budgets.
- Different sandboxes have independent lifecycle locks. There is no global runtime
  mutex spanning slow creation or readiness checks.
- The registry is bounded by configured capacity and an aggregate 16 MiB logical
  v1-equivalent budget, excluding repeated owner envelopes. A budget rejection
  before disk mutation returns 429 (`REGISTRY_CAPACITY_EXCEEDED`) without
  disabling other sandbox operations. Actual uncertain commits still fail-stop.
  Mutations persist only the target record, not a whole-registry checkpoint;
  performance has not been benchmarked.
- Deletion intent survives restart. A native state observation cannot overwrite
  a pending delete. Unknown deletion retains its record and reservation.
- Expiration is rechecked under the same lock as renewal, preventing stale scans
  from deleting a sandbox whose TTL was extended. Cleanup errors remain pending.
- Execd requests and responses stream (including multipart and SSE). Redirects,
  environment HTTP proxies and automatic decompression are disabled. Repeated
  response headers/query are preserved; hop-by-hop and control secret headers
  are removed. WebSocket/CONNECT are rejected.
- Proxies take shared admission on the sandbox lifecycle gate; lifecycle operations
  take exclusive access. Concurrent proxies do not serialize, and a queued lifecycle
  writer prevents new proxies from entering. The 120-second admission deadline
  includes waiting for this gate, endpoint resolution, upload and upstream headers.
  Once acquired, the gate retains the port-reuse fence through upstream headers.
  Timeout releases both the gate (if acquired) and the node proxy slot. Reqwest does not expose a separate connection establishment boundary,
  so lifecycle operations can still wait up to the remaining admission timeout for
  already-admitted proxies; shared admission does not preempt them. Established
  response streams hold no admission and have no total timeout. Idle upstream connection pooling is disabled to avoid
  reusing connections across recycled loopback ports. Host-side external runtime
  manipulation is outside this coordination boundary.
- OpenSandbox and E2B proxies share a node-local limit of 128 admitted requests
  and response streams, including upload, header wait and the entire response
  body. Excess requests return 429/PROXY_CAPACITY_EXCEEDED before endpoint work.
  EOF, forwarding failure or response-body drop releases the slot. Streaming
  does not retain the lifecycle gate, so deletion and other control requests
  remain usable at proxy capacity. This is an HTTP stream count, not a hard
  node RSS/FD/disk limit or a per-tenant fairness guarantee; the pool and host
  service processes still require separately provisioned resources.
- Maintenance scans once per second with at most eight concurrent tasks. It
  retries pending deletion, expires TTLs, and reconciles `Pending`, `Pausing`
  and `Resuming` against live state without reissuing create, pause or resume.
  Observations skip busy lifecycle gates; cleanup queues for exclusive access.
  Both recheck state and expiration under the gate. A rotating cursor prevents
  repeatedly failing records from starving later candidates. Native timeouts
  and cleanup fallbacks still apply.
- TTL cleanup is best effort, not a hard execution deadline: native commands,
  uploads/header waits and same-sandbox controls can delay it. New proxy requests
  are rejected after expiration. Native templates enforce the bounded output limits above; upstream templates retain their service-specific quotas.
- Normal daemon shutdown leaves owned native sandboxes and records for restart.
  Maintenance resumes after restart. It does not guarantee cleanup while the
  daemon is down; configure native host supervision for that requirement.

### Incremental registry and migration

The v2 `sandboxes.json` is a version/owner header with an empty `sandboxes` map,
not an empty inventory. Private `records/` (0700) contains `meta.json` with version
2 and the same owner, plus one owner-wrapped `sb-<uuid>.json` file (0600) per
sandbox. Opening validates header/metadata/record ownership, IDs, resources and
credentials; activated v2 records cannot fall back to a v1 snapshot on corruption.
A missing header with an existing records tree is rejected.

Bounded store regressions truncate a record or ownership metadata at three fixed
boundaries, verify failed reopen preserves those bytes and neighboring records,
then restore the exact original bytes and verify identity, contents and exclusive
locking on the same fixture.

Each mutation clones/serializes only its target record. Replacement writes and
fsyncs a private `.record-*` temporary, atomically renames it over the target and
fsyncs `records/`; deletion unlinks the target and fsyncs the directory. Ordinary
mutations do not rewrite the root header or metadata. A separate commit lock
serializes admission decisions and mutations; the registry reader lock is
released during blocking-pool disk I/O, exposing the last committed inventory.
The in-memory target updates only after commit success. An uncertain rename/unlink
or subsequent fsync error retains the existing fail-stop storage latch: do not
continue from stale memory; preserve state, repair storage, restart and reconcile.
The maintenance loop exits on the latched failure and `pvisor-daemon serve`
reports a nonzero exit. Use external process supervision with restart backoff;
restarts cannot repair unavailable storage or corrupted records.
The aggregate budget counts one header/owner, sandbox keys and record contents as
a v1-equivalent logical snapshot, not physical directory bytes, so a valid v1
snapshot at the limit remains migratable.

V1 `sandboxes.json` remains authoritative until activation. `Daemon::open` first
holds the exclusive store lock and asks the runtime factory to accept the owner;
only then does Store initialize/migrate. It writes/fsyncs metadata and records in
private `.records-*` staging, syncs the directory, renames it to `records/` and
syncs the state directory, then atomically replaces/fsyncs the root v2 header.
That header activates the committed records tree; native preflight follows.
Interrupted, unactivated copies are disposable, not recovery prerequisites:
staging and `.records-retired-*` directories are reclaimed only after validating
private ownership, reserved names and regular-file types without following
symlinks or requiring incomplete payloads to deserialize. An uncertain activation
fails the open; the next open uses the surviving header.

The supervisor accepts newline-delimited version-1 Host envelopes, not private
length-prefixed `Request`/`Reply` frames. There is no legacy framing fallback.
Before upgrading a deployment that uses length-prefixed frames, delete its sandboxes
through that deployment's daemon and confirm cleanup; do not erase identity/registry
records to bypass uncertainty. Wire compatibility is separate from durable identity
and runtime state compatibility; their persisted representations remain unchanged.

Keep the same state directory and compatible runtime configuration across restarts.
Never delete state to fix an error: it carries native ownership and unresolved
reservations. Missing sandboxes remain visible as Failed until explicitly deleted.
Failed native creation releases its reservation only after verifying absence and
that no cleanup remains. A template rejected before any native state is created
for an unused ID needs no cleanup. Uncertain creation retains its ID in the
error message so callers can inspect/delete it.

An occupied version-1 `sandboxes.json` without the native `owner.json` marker is rejected under the existing exclusive store lock: it may still own live Podman containers. Use fresh native state while preserving and cleaning up the old deployment, or delete every sandbox through the old Podman daemon and confirm cleanup before switching backends with the emptied registry. Never erase registry entries, reservations or ownership state, or fabricate a native marker to bypass this guard. The native daemon neither adopts those containers as Missing nor silently releases their reservations.

Any v2 header without the native `owner.json` marker is also rejected, even with
its empty map. Preserve the original header, native marker and records together;
do not erase reservations or fabricate ownership to bypass the guard.

The list API reports the last durable observation; GET reconciles native state.
After store initialization and runtime preflight, startup schedules a background
reconciliation pass with at most eight concurrent sessions instead of waiting for
all sandbox inspections before serving HTTP. Until reconciliation completes,
list may report pre-restart observations; reservations remain held, and control
and endpoint operations still use live runtime checks rather than trusting a
stored Running state. A slow supervisor does not block unrelated HTTP service.
The startup pass is not continuous monitoring, and its runtime waits retain the
native timeout/fallback semantics. Startup reconciles Pending creations too. A preparation without a durable started
marker is fenced against late launch, then reclaimed only after the native owner
lock and cgroup absence proof. Runtime-confirmed Missing Pending creations are
deleted through the normal confirmed-delete path to release their reservation.
The Stopping intention is committed first, so interruption during reconciliation
retains capacity and the next startup resumes deletion.
Live Running/Paused creations are adopted as observations; unavailable control or
uncertain cleanup retains its record and capacity. Completed/failed previously
launched sandboxes keep their existing explicit-deletion contract.
If inspection is temporarily unavailable, maintenance retries interrupted
transitions even without a TTL or a new client request. It does not monitor
steady-state native processes or restart lost sandboxes.

## Run

After preparing a template, supply a real delegated cgroup
hierarchy, not an ordinary filesystem directory:

```sh
pvisor-daemon serve --sandbox \
  --images-dir /srv/pvi \
  --cgroup-root /sys/fs/cgroup/pvd \
  --listen 127.0.0.1:8080 \
  --state /run/user/1000/pvd \
  --max-sandboxes 32 \
  --cpu-millis 4000 \
  --memory-bytes 8589934592
```

Keep state paths short and absolute: per-sandbox `control.sock` must be shorter
than 104 bytes, and vsock Unix socket paths also have length limits. Preserve the
state across daemon restart; `/run/user/1000/pvd` does not promise persistence
across logout/reboot, and a VM cannot survive host reboot.

Set `OPEN_SANDBOX_API_KEY` to a strong random secret (at least 32 bytes); avoid
passing it in argv. Use TLS in a trusted reverse proxy before exposing the service
outside loopback. Supply `--public-endpoint` for externally routed or wildcard
listeners. A loopback `--listen 127.0.0.1:0` development binding publishes its
actual allocated authority automatically; the listening address is logged.
Non-loopback listeners (including specific IPv4/IPv6 addresses) are rejected by
default. `--allow-insecure-listen` explicitly opts into plaintext remote binding;
it does not install TLS or authenticate a reverse proxy. Prefer TLS termination
with the daemon backend on loopback. IPv4-mapped loopback addresses retain local
behavior. The sandbox option does not change portable cache endpoint rules.

`pvisor-daemon protocol` prints the pinned baseline. Connect SDK version 1.1.0
with the chosen domain and protocol, and use a prepared image satisfying the
contract above. Invoke the separately built `pvisor-daemon` executable directly.
The Rust `pvisor::cache::CacheClient` exposes the cache protocol. The daemon owns cache serving
through `pvisor-daemon serve --cache --cache-listen ENDPOINT --cache-image-store DIRECTORY`.
Cache serving supports Linux and macOS and does not require KVM or cgroups.
It preserves `PVISOR_CACHE_LOCATION` / `PVISOR_CACHE_SERVER`, `PVISOR_IMAGE_STORE`
and `PVISOR_CACHE_TOKEN`; `--cache-listen` and `--cache-image-store` override their defaults.
TCP requires a token. The image directory must be owned by the current user and
private (0700); new roots are created with those permissions, while existing
shared directories are rejected without changing their permissions.
Filesystem/S3 clients need no cache daemon. Node runtime
protocols belong to `pvisor`; the daemon has no automatic acquire/release
adapter.

## Optional daemon-owned memory pool

Run `pvisor-daemon serve --memory-pool --state /tmp/pvisor-pool` independently,
or add `--memory-pool` to `serve --sandbox`. It is off by default. Standalone
serving creates private state, prints the canonical socket in a JSON readiness
record and monitors the detached pool. SIGINT/SIGTERM stops the manager while
preserving the pool for live VMs; manager restart reuses that same service.
Unexpected pool loss fails the manager. Stale sockets/configuration conflicts
fail closed; neither a restart nor another manager replaces live RAM ownership.
Stop dependent VMs before terminating the pool component. The pool's startup
lock serializes independent managers as well as sandbox startup.

Apple Silicon macOS defaults to `--memory-pool-mode compressed`, using the
existing HVF cold-page backend and the same daemon lifecycle, budgets and
same-UID authorization. Cold 64 KiB blocks are compressed and equal contents
share one pool object; access restores private VM RAM. This is compressed-state
deduplication, not Linux physical-page sharing. macOS does not use memfd,
userfaultfd, a FUSE RAM mount or guest zram. Explicit `physical` selection fails
on macOS; old macOS component records labelled `physical` retain their legacy
compressed backend when reopened directly with the same configuration.
**The macOS pool must stay alive: its heap can hold the only copy of cold RAM,
and service loss terminates dependent VMs.** Linux sealed-local recovery does
not apply. Only trusted, same-user workloads should share this experimental
pool. No net physical-memory saving or density guarantee is implied by object
counts or encoded payload size.

Use a fresh state directory and `--memory-pool-mode physical-pages` for native
physical sharing on Apple Silicon (also accepted on Linux):

```sh
pvisor-daemon serve --memory-pool --memory-pool-mode physical-pages --state /tmp/pvisor-physical
pvisor run -d -m 512m --memory-pool /tmp/pvisor-physical/memory-pool/pool.sock alpine sleep 3600
```

This mode reuses the daemon's bounded content index, full-byte duplicate checks,
slot references and same-user transport. macOS stores native 16 KiB pages in a
private, unlinked file, gives clients only a read-only descriptor, and registers
a kqueue process-exit watch before granting references. Disconnect alone never
releases live mappings. Slots remain immutable while pinned; collection punches
unreferenced slots before reuse. Unlike Linux memfd size seals, fixed size is an
owner contract on macOS. The owner and same-user workloads must be trusted.
The temporary filesystem must support file mapping and hole punching; backing
uses file cache and disk, not locked RAM. A maximum of 32,768 objects bounds the
default Apple Silicon pool to 512 MiB, with 32,768 references per VM. Indexes,
scan buffers and per-page state add memory beyond payload limits.

The HVF worker merges equal resident pages while the guest runs; reads stay
shared and CPU/device writes COW. It rechecks every byte after publication under
the CPU/device barrier, and releases replaced references outside that barrier.
COW pages are detached from the source shadow before old slots can be reused.
Unique pages stay private. The current 4 KiB guest pages do not always align into
identical 16 KiB host pages across VMs, including for identical random heaps.
This mode does not compress, reconnect, or support snapshots/offload. Pool loss
terminates dependent VMs; state records do not recover RAM after owner loss.
Legacy macOS `physical` records keep their compressed meaning; use the explicit
new `physical-pages` mode, never change an active state's configuration.

Standalone readiness also advertises `shared_kernel_base` on Apple Silicon.
The private `<state>/memory-pool/shared-kernel` directory stores atomically
published, verified, read-only kernel baselines for
`pvisor run --shared-kernel-base DIR`. Equal initial firmware bytes map one inode
privately, so unchanged kernel pages can remain physically shared and writes
use COW. This is a cold-boot kernel baseline, not a warmed guest template or
dynamic application-page merging. Mappings retain their file ownership after
daemon exit or path removal. Only containers that also select `--memory-pool`
depend on the live compressed pool. Kernel cache files/page-cache overhead are
outside compressed payload limits, with no automatic kernel-cache GC. Do not
modify/truncate cache files or expose the directory to guests.

Connect ordinary Sessions using `pvisor spawn --vm-memory-pool SOCKET -- COMMAND`,
or containers using `pvisor run --memory-pool SOCKET IMAGE COMMAND`. With the
example state above, SOCKET is `/tmp/pvisor-pool/memory-pool/pool.sock` (the JSON
record includes its canonical macOS `/private/tmp` spelling). No OpenSandbox
bootstrap, API key, KVM or cgroup is required for this macOS path.

On Linux, physical sharing remains the default. The VM scans resident 4 KiB pages and publishes
immutable content-addressed pages into a bounded daemon memfd. Only candidates observed in different VM sessions enter the pool; candidates
hold hashes without retaining page payloads. Equal bytes reuse one slot. After CPU/device quiescence and a live-byte recheck, the VM maps that
slot privately: reads retain the shared physical page, while writes use kernel
COW. This path does not require userfaultfd and does not compress unique pages.
Local cold-RAM compression remains a separate userfaultfd mode.

The physical pager uses UKSM-inspired region scheduling: productive regions
receive larger scan quotas, COW/unstable regions lose priority, and every region
retains exploration work. Residency queries cover only selected regions. See
[the scanner contract](../../docs/src/en/design/memory-optimization/deduplication.md#adaptive-scan).

Select `--memory-pool --memory-pool-mode compressed` for the Linux sealed
compressed pool instead. Equal decoded 64 KiB blocks share an object across VM
sessions; unique eligible blocks use fill/zstd compression. Each object is a
read-only memfd sealed against writes and size changes. The client validates
the descriptor, complete decoded bytes and identity before the pager rechecks
and discards RAM. CPU/device accesses restore private RAM locally through the
existing kernel-fault userfaultfd pager. Missing userfaultfd authority fails VM
startup without fallback or host-policy changes. Physical sharing and compressed
eviction are separate modes, fixed in persisted configuration.

The daemon starts or reuses the detached
`pvisor-daemon memory-pool --directory DIR` component with configuration-bound
private state under `<state>/memory-pool/`. This component expects the daemon's
persisted pool configuration. The component survives API restart with the
same configuration.
Connections authenticate the host UID; Linux clients receive a read-only file descriptor.
References pin slots until explicit release after unmapping; on disconnect,
pidfd-confirmed peer exit is required before releasing mapped references.
Default limits are 512 MiB of page storage, 32,768 objects, 32 connections and
32,768 references per connection. At 4 KiB per object, the object ceiling bounds
the default pool to 128 MiB of distinct pages and each VM to 128 MiB of references.
Indexes, VM mappings, threads and allocator memory add overhead. Temporary
descriptor or thread exhaustion can delay or reject new pool connections without
closing existing sessions or replacing the backing file. Budget rejection keeps
the original page resident. An older compressed pool is not reused by the
physical-sharing client; drain old VMs and use fresh pool state when upgrading.

Compressed-mode byte accounting includes frame headers and 4 KiB file-page
rounding. Admission requires at least 1/8 savings after rounding plus a
conservative 256-byte metadata allowance. The same object/connection/reference
limits apply. Each object and delivered reference consumes a file descriptor;
OS descriptor limits may also reject publication while preserving original RAM.
Restore and local release issue no IPC. Bounded release batches flush during
publication/stats, including idle pager maintenance. Disconnected pins remain
budgeted at the publisher until pidfd confirms peer exit. After service loss,
new publication stops permanently while retained handles still decode locally.
Stats then count local pinned bytes/objects with cross-session sharing unknown
(reported as zero), and emit `pvisor-sealed-pool publication_disabled=true
accounting_scope=local-pins`. Recovery can still queue behind an in-progress
publication's store lock; recovery scheduling and latency acceptance are unvalidated.

Reserve host memory for the pool separately from sandbox admission: its process
is outside individual sandbox cgroups and their hard limits. Scanning skips
nonresident RAM and leaves untouched capacity sparse. Shared reads do not restore
private RAM; COW writes and scanning consume memory and CPU; scanning releases obsolete
pool references after writes. Budget for the actual
working set and startup/write peaks.
The physical pool must stay alive while dependent VMs run; its loss fails those
VMs. Compressed clients retain already delivered backing after service loss,
but neither mode reconnects or silently replaces a stale socket. State-directory
retention supports API restart, not pool-process or host-reboot recovery.
The VM/pool benchmark includes
the pool component in one group; it does not establish full API/SDK conformance
or production density.

## Package and evidence scope

The Cargo package/directory/library are `pvisor-daemon` / `pvisor_daemon`.
The library exposes only `pvisor_daemon::api`. HTTP is the sandbox lifecycle
entry point; registry state, HTTP DTOs, authentication and proxy helpers stay
private. There are no root or implementation-module compatibility exports.

| Public contract | Responsibility |
| --- | --- |
| `DaemonService` / `Daemon` | Locked open with an owner-bound runtime factory, authenticated router, bounded maintenance |
| `Runtime` | Explicit preflight, create/inspect/control/delete, live endpoints and E2B template lookup; no default implementations |
| `NativeRuntimeService` / `NativeRuntime` | Trusted native construction, optional pool selection before sharing, hidden supervisor reentry |
| `PreparedCatalogService` / `PreparedCatalog` | In-process template operations and ordered registry configuration |
| `RuntimeValidation` | Side-effect-free `RuntimeSpec` / `E2bTemplate` input validation |
| `MemoryPoolService` / `PoolConfig` | Configuration-bound detached startup and foreground component reentry |

Public data records live in `api.rs`; opaque owners retain private state.
`CreateError.requires_reconciliation` is false only after verified cleanup;
unknown errors retain capacity. Runtime `Missing` requires confirmed absence,
not failed IPC. Native methods return explicit errors outside Linux x86-64;
pool/cache services retain Linux/macOS support with platform dispatch private.

`Daemon::open` holds the registry lock before invoking the factory and running
migration/preflight. Failed open releases the lock but may retain durable owner
or migration records. The router keeps its daemon owner alive. Start maintenance
once, abort and await its task at shutdown; dropping its handle alone does not
stop it. Dropping the router does not delete native VMs or the detached pool.



Cross-node scheduling and recovery belong to external orchestrators.

Cluster/controller measurements are not evidence for this node-local daemon's
performance, admission behavior or resource density.

## Validation

`tests/cache.rs` runs the actual cache service without a VM. Its child daemons
set `RUST_LIB_BACKTRACE=0` so cold error-backtrace symbolization does not consume
lifecycle deadlines; panic backtraces still follow the test environment. Killing
the cache worker must produce a nonzero daemon exit within five seconds and the
expected worker-failure error. The test retains stderr for timeout diagnostics.

`tests/user_service.rs` exercises real manager processes and authenticated Unix
IPC without KVM or guest firmware: concurrent start convergence, read-only status,
cross-directory discovery, explicit state precedence, immutable capabilities/modes,
protocol/identity rejection, response deadlines and unsafe-path refusal. Linux
also boots a new pool through the implicit resolver, kills the manager through
an identity-pinned pidfd, and verifies restart reuses the unchanged live pool.
These are service lifecycle contracts, not native guest or macOS acceptance.

Standalone pool tests cover same-user compressed object sharing, budgets,
manager shutdown/reopen, unavailable owners and stale-socket refusal. On Apple
Silicon, the opt-in native container case also checks cold-page publication in
both VMs, cross-session objects, post-idle exec, private writes, stop/start,
pool-loss termination and refusal to restart without the configured pool. It
also uses one shared kernel inode across cold starts, verifies that boot/exec
leave the baseline unchanged and checks a baseline-only container survives pool
loss and cache-file unlink. The lower-level native HVF COW gate is in the VM README:

```sh
# Build/sign the CLI first; ROOTFS needs native sh, cat and sleep.
PVISOR_MEMORY_POOL_TEST_PVISOR=/absolute/path/to/signed/pvisor \
PVISOR_DOCKER_TEST_ROOTFS=/absolute/path/to/rootfs \
mise run test -- pvisor-daemon -- --test memory_pool \
  -E 'test(macos_container_vms_publish_and_restore_through_daemon_pool)' --run-ignored only
```

This is a correctness gate, not a net-memory or performance measurement.

The opt-in four-VM physical acceptance uses a static native probe (Rust musl
stdlib installed, no C cross-compiler required):

```sh
rustc --edition 2021 --target aarch64-unknown-linux-musl -C linker=rust-lld -O \
  crates/pvisor-daemon/tests/fixtures/shared_memory_guest.rs -o /tmp/pvisor-shared-guest
mkdir -m 700 /tmp/pvisor-four-evidence
PVISOR_MEMORY_POOL_TEST_PVISOR=/absolute/path/to/signed/pvisor \
PVISOR_DOCKER_TEST_ROOTFS=/absolute/path/to/native/rootfs \
PVISOR_SHARED_TEST_GUEST=/tmp/pvisor-shared-guest \
PVISOR_SHARED_KERNEL_TEST_OUTPUT=/tmp/pvisor-four-evidence \
mise run test -- pvisor-daemon -- --test memory_pool \
  -E 'test(macos_four_512m_vms_dynamically_share_and_cow_application_pages)' --run-ignored only --no-capture
```

Run again with `PVISOR_SHARED_TEST_CONTROL=1` and a new empty private evidence
directory for the same workload with sharing disabled. Each arm starts four
independent 512 MiB/one-vCPU Linux VMs. The 25-second RAM inventories query native
resident object/offset identities under each VM's own CPU/device barrier;
`vmmap` summaries, raw worker logs and complete payload results are retained.
The source oracle checks every byte before and after reads, quarter/full writes,
and peer exit. Read-only probes do not rewrite the payload. Cleanup removes only
the test's own containers and component. Failed evidence is retained too.

Native four-instance results and limits are recorded in [the acceptance report](tests/MACOS_SHARED_MEMORY.md).

This is one static group per arm, not randomized repeated performance sampling.
Resident object/offset counts describe mapped guest RAM backing, not PFNs or
whole-host memory; per-process footprint is only a proxy and pool/metadata/cache
cost is additional. Startup and write peaks, scan CPU and density are not measured.
The separate `macos_four_512m_containers_share_resident_kernel_pages` gate checks
common cold-boot baselines without the dynamic pool.

`tests/api_contract.rs` exercises the public API only: validation boundaries,
serialization/defaults, configuration rejection before side effects, factory and
preflight failures, exclusive owner/router/task lifetimes, HTTP authorization,
admission and confirmed-cleanup behavior. Existing process/pool/image integration
suites also import only `api`. AST boundary guards reject extra public paths,
owner state exposure, public inherent methods, API bodies/default methods and
conditional declarations; caller guards include platform-specific source.

Conventional tests include fake-runtime lifecycle/admission/restart/TTL regressions,
HTTP auth/schema/filter/endpoint tests and pure native identity/IPC/manifest,
quota, readiness and cleanup regressions. Regressions also cover registry-budget
rejection without global fail-stop, fair cleanup across more than eight failing
records, background startup with a slow supervisor, control-body deadlines and
shared capacity, and proxy-gate timeout/permit release. Fake runtime tests are not evidence of native isolation, resource density or full SDK
compatibility.

The fake-runtime cancellation regression gates creation after durable Pending
admission and before runtime completion. It checks both caller/original-owner
drop orders with CPU, memory and slot capacity independently saturated: cancellation
retains the reservation, confirmed deletion permits exactly one replacement, and a
stale delete cannot release that replacement. No service or VM is started.

The accepted-control cancellation regression gates pause/resume after the durable
intention and fake native change, before a lost or inconsistent acknowledgement.
It checks retained capacity and intention, retry through unavailable inspection,
observation-only recovery, and a newer opposite control queued before the old
acknowledgement completes. GET and reopened records must retain the newer state.
It uses bounded in-memory gates, not native services or VM isolation.

The renewal cancellation regression blocks disk commit after TTL validation,
disconnects the caller, and checks that stale expiry cleanup preserves the committed
extension. A directly modeled expired deadline then fences renewal; failed and
unconfirmed cleanup retries retain Stopping and capacity until confirmed deletion.
It uses the existing disk barrier and fake runtime, with no wall-clock waits.

The maintenance recovery regressions model interrupted creation without a TTL
and temporary supervisor unavailability on restart. Only confirmed cleanup
releases capacity; an already-running sandbox retains its identity. Lost
pause/resume acknowledgements converge by observation without replaying the
operation. Commit failpoints before and after publication also verify that
maintenance exits without changing the surviving disk state.

Run targeted checks with:

```sh
mise run test -- pvisor-daemon
```

Pool tests launch the actual component, check sharing/budgets and local recovery
after killing the service, and retain disconnected pins until client exit.
They do not exercise guest userfaultfd discard/refault or prove physical savings.

The separate `compressed_pool_case` correctness driver starts at most two
256 MiB/one-vCPU native VMs and a 32 MiB pool. It waits for known shared and
per-guest payload blocks to have external pool references, terminates the pool,
then checks full guest digests, private writes and virtio-fs file round trips.
It uses the same pool component but bypasses the OpenSandbox API/image bootstrap.
It needs KVM, kernel-fault userfaultfd authority and local guest firmware:

```sh
cargo build --locked -p pvisor-daemon --example compressed_pool_case
PVISOR_CASE_VM_LIBRARY_DIR=/absolute/firmware \
  PVISOR_EXPERIMENTAL_MEMORY_METRICS=1 \
  target/debug/examples/compressed_pool_case /tmp/pv-cmp-check
```

The output path must be fresh and short; `result.json` records success/failure.
`PVISOR_CASE_ROOTFS` and `PVISOR_CASE_VM_PYTHON` can select an alternate Linux
rootfs/Python. On 2026-10-18, the probe passed on Linux x86_64/KVM after
userfaultfd access was granted: both guests completed, with positive discard
counters and increasing restoration counters after service loss. It writes
through virtio-fs before full payload digest reads, then verifies private writes
and a second file round trip. The result includes per-guest recovery counters.
This establishes scoped correctness, not physical savings or latency acceptance.

Append `--physical` to run the same two-VM driver against the raw-page pool.
This mode keeps the service alive, verifies known payload sharing and independent
writes/file I/O, then requires each guest's diagnostics to show adaptive scan,
successful merge and COW observations. The Linux x86_64/KVM probe passed with
the adaptive region scheduler on 2026-10-18. It does not compare scan throughput,
CPU cost or memory savings against linear scanning or UKSM.

The opt-in native SDK test launches two real sandboxes concurrently, exercises
both endpoint modes, streaming output/nonzero exit, env/cwd, transport-secret
filtering, UTF-8/binary files, private writes, metrics, renewal, pause/resume,
reconnect and cross-sandbox authentication. It also requires explicit policy 501
and deletes its own sandboxes. With an isolated daemon and a managed `ubuntu`
template (at least 2 CPU/1 GiB admission capacity), run:

```sh
uv run --no-project --with opensandbox==1.1.0 python \
  crates/pvisor-daemon/tests/opensandbox_sdk.py --domain 127.0.0.1:8080
```

Keep `OPEN_SANDBOX_API_KEY` in the environment. These tests establish only the
listed native core profile; isolated-session/bwrap, notebook languages, arbitrary
applications, network-policy enforcement, hostile-user isolation and production
density require their own validation.

### API process fault injection (Linux x86-64)

[`tests/recovery_chaos.rs`](tests/recovery_chaos.rs) starts the built daemon with
a fresh private registry and drives authenticated HTTP over loopback:

| Fault | Required recovery |
| --- | --- |
| Revoke write permission on the live records directory | Create returns `503/STORAGE_UNAVAILABLE`; the daemon exits nonzero without changing registry bytes. With write permission restored, repeated creates with a missing template do not consume the only slot. |
| Fill all 32 control-body slots, then `SIGKILL` the API | An extra create gets `429/CONTROL_BODY_CAPACITY_EXCEEDED` while an authenticated read still succeeds. After restart, create reaches the runtime again and no incomplete request left a sandbox or reservation. |
| Truncate the header while the daemon is stopped | Startup fails without publishing HTTP or replacing any registry bytes. Restoring the original header makes the same registry usable again. |

Run as an unprivileged user with `/dev/kvm` access. A recent systemd user
manager with `DelegateSubgroup` can provide a fresh cgroup without `sudo`:

```sh
systemd-run --user --quiet --wait --pipe --collect --working-directory="$PWD" \
  -p 'Delegate=cpu memory pids' -p DelegateSubgroup=runner sh -eu -c '
    group=$(dirname "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)")
    printf "+cpu +memory +pids\n" > "$group/cgroup.subtree_control"
    export PVISOR_DAEMON_CHAOS_CGROUP="$group"
    exec "$1" run test -- pvisor-daemon -- --test recovery_chaos --run-ignored only
  ' sh "$(command -v mise)"
```

With an already delegated test cgroup, set `PVISOR_DAEMON_CHAOS_CGROUP` and run
the `mise` command directly. KVM is needed for native preflight; the test
does not boot a guest, so it needs no firmware, image, or SDK. These faults
do not test survival of a running VM or durability after host power loss.

## Implementation ownership

| Module | Responsibility |
| --- | --- |
| `daemon/models.rs` | Fixed wire models, resource quantities, unsupported feature rejection |
| `daemon/store.rs` | Private per-record registry, atomic publication/unlink, logical budget and v1 activation |
| `daemon/mod.rs` | Admission/commit serialization, lifecycle, restart reconciliation, TTL and endpoint access |
| `daemon/http.rs` | OpenSandbox HTTP adapter, filters, shared streaming data-plane proxy |
| `daemon/e2b.rs` | Pinned E2B lifecycle schemas, shared request validation/translation, SDK routes, TTL/connect and envd authentication |
| `daemon/claims.rs` | Retained executor claim validation, replay fences and confirmed-cleanup tombstones |
| `api.rs` | Public data and method declarations; explicit opaque owner exports |
| `runtime.rs` | VM-only NativeRuntime, detached supervisor, IPC/cgroup identity and vsock bridges |
| `memory_pool.rs` | Daemon-owned bounded cold-page pool, private socket and restart reuse |
| `main.rs` | Daemon CLI/configuration, listener and maintenance lifecycle |
| `prepared_image.rs` | Operator-side static execd/envd checks, pool template preparation and atomic manifest publication |
| `sandbox_init.rs` | Embedded guest-only supervisor/bridge for explicitly selected upstream services |
| `native.rs`, `native/` | Host OpenSandbox/E2B adapters, bounded process journals and guest RPC; never host execution |

The native API-restart SDK regression accepts an unused state directory and a
real delegated cgroup. It verifies unchanged Run/Execution identity, absence of
injected Go services, binary files and a live stdin process across API restart:

```sh
uv run --no-project --with e2b==2.59.0 python \
  crates/pvisor-daemon/tests/native_sdk_restart.py \
  --daemon "$PWD/target/performance/pvisor-daemon" \
  --images-dir /srv/pvi --template e2b-base \
  --cgroup-root /sys/fs/cgroup/pvd --state /tmp/pvisor-sdk-restart
```

Add `--warm-pool 1cx512M` to exercise one warm slot in the same restart test.
Use a native template with those exact limits and default (bundled or
executable-adjacent) firmware. The test checks that the first create consumed
an actual parked slot.

### Atomic user-service endpoint publication

The same-user manager binds a private temporary socket in its owned state
directory, sets mode 0600, then atomically renames it to `control.sock`.
Starters observe absence until publication; the published inode is already
private. Startup locking still serializes starters, and unsafe existing
endpoints remain fatal. Unpublished sockets are removed on setup failure.
### Ordinary Docker-style OCI opt-in

The pressure binding target accepts either the existing Session/Execution identity
or `{ "container_id": "<64 hex>", "generation": "<32 hex>" }` for an ordinary
`pvisor run --managed-memory IMAGE ...` launch. The latter uses its dedicated
host-only socket at `/tmp/pvisor-host-<UID>/docker-<generation>.sock` (canonical
`/tmp` on macOS); it never forges a Session identity. Socket inode, same UID and
launch generation are checked, with the same uncertain-effect reservation rules.
Linux container opt-in provisions raw file backing, not compressed backing or a
template. Reserve before starting the ordinary CLI, bind after normal startup,
and gate every tool through Wait/Acquire. After Ready, the replay owner still
checks guest-channel readiness before starting the tool deadline. No permission
is granted by a missing endpoint or an incompatible RAM-pool configuration.


### Pressure-managed live OCI fork (Linux x86-64)

Reserve capacity for every child and prepare distinct empty delegated cgroup v2
leaves under the configured pressure root. Supply the leaves in child-name order:

```sh
pvisor container branch source --names s0 s1 \
  --pressure-cgroup "$leaf0" --pressure-cgroup "$leaf1" \
  --memory-pool "$physical_pool_socket"
```

Each owner enters its leaf before exec so the VMM and its private allocations
inherit placement. Bind each returned child's container ID and generation, then
use Wait/Acquire around guest work. The daemon alone controls offload for those
children. Account for the source and physical pool within the node budget.

The optional physical pool must belong to the intended sharing domain. The
scanner checks present private CoW pages at sample and commit under the VM
barrier. Clean restored pages retain their existing backing. Pages already
assigned to the child's writable offload delta remain there. A shared pool
page that is written again becomes private and is saved on offload. Scanning
does not enable DAX on the OCI overlay root.

### Replay-owner checks and contained failures

Process inspection is an owner operation, not a scheduler control timeout.
Use one monotonic deadline across listing guest `/proc`, reading process
identities and bounded retries for processes that disappear during inspection.
The replay integration exercised a 30-second total window and recorded elapsed
time above the former 3- and 9-second thresholds. Do not reset the window for
each PID or treat an incomplete scan as proof that the guest is quiescent.
This budget does not change the tool execution timeout or daemon control limits.

A guest request timeout does not prove the request had no effect. Do not blindly
retry a mutating tool request or return the VM to safe wait. An owner may contain
a guest-local fault while keeping peer trajectories running only after proving
that the affected VM cannot execute more work. In the Active/Ready states, fence
further requests, terminate that VM, independently verify process/thread exit,
retire its identity-pinned control socket and audit mounts. Retain the empty
bound cgroup until `release` acknowledges the returned reservation; only then
remove its unit/cgroup. Removing the cgroup first makes node accounting uncertain.
An in-flight control transition, failed cleanup, lost scheduler or inconsistent
accounting still requires a node-wide safety stop, with reservations retained.
The daemon does not perform this owner-side isolation automatically.

Report batch termination separately from success: failed, cancelled and unexecuted
steps are not completed steps. A safely contained infrastructure failure is not
a model-generated terminal reward. Tool-timeout continuation still requires
confirmed descendant cleanup and a responsive environment.
