# pVisor application frontends

Implementation guards scan every Rust source recursively and exempt only the
crate-root `api.rs` and `lib.rs`. Negative fixtures verify that nested files
with those names and newly added adapters cannot add public inherent methods.

Guest launch/control/exit contracts come from `pvisor_guest::api`. Host code
uses `GuestValidation` for admission; executable command construction stays in
the guest supervisor.

Network data-plane callers use `pvisor_overlaynet::api` and its declared traits;
policy records remain owned by `pvisor_core::network`.

`pvisor-cli` owns two executables: `pvisor` and
`pvisor-replay`, with their argument parsing, terminal adapters, rendering and
companion lookup.

The replay frontend imports only `pvisor_replay::api` and its declared traits;
one `ReplayRequest` trait owns JSON loading and execution. Error classification
uses `ReplayErrorKind`; message and locations are read from the error record.

## Inspect VM availability

`pvisor vm-check --json` is a separate current-process VM preflight. It opens
KVM, validates API version 12 and creates an empty VM on Linux; Apple Silicon
tries an empty HVF VM and destroys it. It reports device/entitlement failures
without changing permissions. Firmware discovery is separate; bundled firmware
has not been loaded by this probe. `boot_verified` is always false. Rootfs,
guest tools, staging, output, apply and terminal capability require their own
workflow validation. The JSON command succeeds when it can report unavailable
capability; callers must inspect `can_create_vm` and `firmware`.

On Linux, the built-in `pvisor sched-ext status` reports the kernel scheduler policy
without starting a Session. `pvisor sched-ext install` installs the experimental
vCPU scheduler from the CLI's embedded loader, BPF object and systemd unit without
enabling or starting it. No source checkout, compiler, download or build directory is
used. The bundled loaders target x86-64 and little-endian AArch64 Linux nodes
with glibc and `libbpf.so.1`. `pvisor sched-ext uninstall`
removes the stopped, disabled installation. Live changes require root. Both mutations
accept `--destdir DIR` for offline staging without contacting systemd.
See the [activation and rollback instructions](../../examples/pvisor/10-cpu-scheduling/README.md#安装到-systemd-测试节点)
and [payload sources and regeneration procedure](sched-ext/README.md).

Installing the service does not enroll VMs. On an isolated Linux/KVM node
with `pvisor_fair` active, use `pvisor run --sched-ext IMAGE COMMAND` for an
image container, or `pvisor spawn --executor vm --feature pvisor-fair -- COMMAND`
for a native VM Session. This opts in only vCPU threads; requested enrollment
fails startup if the policy cannot be verified. Omit the option to use normal
scheduling without probing `sched_ext`. Do not use with CPU quotas or exceed
32 simultaneously enrolled VMMs. The Docker option is not supported for `@root`.
The native feature conflicts with runtime CPU QoS. Trusted execution owners
can enable [tool dispatch limiting](../pvisor-daemon/README.md#optional-tool-dispatch-limit)
with or without vCPU enrollment; ordinary `exec` does not acquire permits implicitly.

## Open a shell in a running Host Session

```sh
pvisor exec --session -it /absolute/path/to/stage /bin/sh
pvisor exec --session /absolute/path/to/stage sh -c 'pwd'
pvisor status /absolute/path/to/stage --lifecycle --json
```

`--session` distinguishes Session selectors from the existing container exec
interface. This requires a newly started Linux filesystem-isolated Host
Session with a live owner. Paused/stopped Sessions are rejected, not resumed.
The process inherits the existing sandbox and cannot override cwd, environment
or user. Interactive use needs `-it` and a terminal; terminal sizes and exit
codes propagate. Closing the frontend cleans only that exec's descendants.
Ending the main workload closes all attached shells. VM, non-Linux and
Landlock-only Session exec are unsupported.

Lifecycle JSON omits expensive filesystem/ledger inventories. Missing counts
are unknown; offline completion still validates the Bundle. These flags require
the updated native binary, not just an updated JavaScript plugin.

## Boundary

Embed [`pvisor`](../pvisor/README.md) for `PVisor`, Session/Execution execution and
`session_service::SessionService`. This application library exposes only `api`:
the stateless `Application` and its `CommandLine` process-entry trait. Call
`Application::run` or `Application::replay` once before creating threads or an
async runtime. These entries consume process arguments/environment, own terminal
and signal setup, and may replace or exit the process. They are not reentrant
embedding APIs. Windows replay returns an explicit unsupported error. Public
declarations are platform- and feature-independent; parsers, parameter records,
companion discovery and terminal adapters remain private. Frontends call explicit
runtime APIs and retain request-local cancellation, admission fences and terminal
ownership. Managed startup consumes the runtime's admitted Session plan;
executor wrappers forward the selected executor's continuation settings and
request-dependent capability plan, including terminal-reporting wrappers. Session
state is read through immutable accessors, and native checkpoint deletion delegates
to the runtime service with the same request-local admission hooks. VM launch options are assembled through
`VmExecutionInputs`; RunSpec's existing wire encoding remains compatible, while
runtime admission validates the typed inputs before starting any drivers. Each running Session owns its recorded private control socket; stopped Session operations
run directly in the caller. Stopped `status` and `review` retain exclusive Session
locking and owner validation without rewriting the diagnostic lock owner or syncing
it on acquisition/release. Required completion reconciliation remains durable.
Embedded execution publishes the same discovery record.
Execution-state fork may branch a running source from an immutable checkpoint.
The runtime's execution-operation lease fences source identity, checkpoint
references and request replay; the source retains its live Execution lease.
The CLI's policy preflight reads under that execution-operation lease without
claiming mutation ownership of the source Execution. Workspace fork and stopped
resume retain the source-directory exclusion required for their mutations.
Repeated suspend of an already suspended Session resolves its confirmed durable head
through the runtime, without requiring a live owner. Missing control endpoints
on running Sessions remain errors, not permission to treat them as suspended.
On a live Session, ordinary `resume` unpauses the VM. Supplying `--request-id` or
`--eager-ram` selects durable restore semantics instead: only a matching admitted
restore request can replay successfully; a fresh request cannot replace a live
Execution or silently become an unpause.
Deleting an unreferenced execution checkpoint uses the runtime Session lease and
snapshot-store reader fences even while the Session runs; suspended heads and child
references remain protected. Workspace checkpoint deletion still requires a
stopped source and its Execution lease.

The separate `pvisor-daemon` owns shared services, including the cache server and memory pool.
Use `pvisor push` to publish images and the Rust cache client to query files.
`pvisor-daemon serve --cache` serves the shared pool. `pvisor daemon start/status/stop` dispatch to the same-installation
daemon companion. Replay is also a root companion. Use `pvisor -- COMMAND`
for explicit workload execution.

Companion lookup resolves the running executable's real installation directory,
so Homebrew-style entry symlinks work on macOS as well as Linux. Companions in
that directory must remain executable regular files owned by the current user or
root, with no group/world write permission; the installation directory has the
same ownership and write-permission requirements. Lookup does not search `PATH`.

Client preset admission and projection belong to the private Agent adapter.
`--gateway-profile`, `[gateway].profile` and `zcode_builtin_config` retain their
syntax. The adapter validates client-specific restrictions, projects the launch
metadata and selects ordinary model routes; generic Run assembly does not read
provider catalogs or implement provider schemas.

Recording callers import `Journal` and `JournalStore` from `pvisor_journal::api`;
durable stage preparation uses its `Persistence` and `DurableFiles` contracts.

## Command help and live VM controls

Root help starts with **Commands** (container `run`, `build`, `pull`, `push`, `images`, `rmi`,
`exec`, `ps`, `start`, `stop`, `rm`, `logs`), **Agent Commands** (Session `spawn`, `stage`,
`status`, `kill`, `review`, `apply`, `drop`, `inspect`, `checkpoint`, `suspend`,
`resume`, `fork`) and **Tools** (installed `daemon`/`replay` companions, `feature`,
`help`). It includes the run-review-apply examples; use `pvisor help COMMAND`
for command options.

```bash
pvisor spawn --safe -- claude
pvisor review last
pvisor apply last --path src
```

`spawn --result-file FILE` atomically publishes the finalized Core `RunResult`
as plain JSON, including failed workloads and nonzero exit codes. Relative paths
use the launch directory; missing parent directories are created, and the result
file is owner-only (`0600`). Publication follows Execution completion and preserves
the workload's exit code on success. A write failure returns a CLI error while
retaining the completed Run Bundle and completion receipt; it does not rerun the
workload or undo its side effects. Failures before a RunResult exists do not
produce a result file.

The result destination must resolve outside this Session's storage directory,
including an explicit `--stage` directory. Session storage is opaque: exports
cannot target its Bundle, completion receipt, upper, preimages or an arbitrary
subdirectory. This is rejected before starting the workload or publishing Session
artifacts; preflight may leave an empty storage directory that can be reused.
Choose an external directory instead. External files named `run-bundle.json` or
`completion.json`, and siblings such as `stage2` beside `stage`, remain valid.
Existing path ancestors are resolved for admission, not reserved against later
concurrent path rebinding.

Prepared JSON `--spec` continues to require `--result-file` and retains its
existing `DelegatedRunOutput` envelope containing `result` and `agentctl`. It
uses the same outside-Session-storage destination rule.

`apply SOURCE` defaults to the recorded project. SOURCE is required: a Session ID,
stage directory, workspace selector (including `last`), or staged-bind instance
name/ID (with `--mount` when needed; see the container profile below).
Upper directories and internal stage paths are refused as apply sources; shared status/inspect
selectors are unchanged. With no selection, it opens a picker only when both
stdin and stdout are terminals; explicit `--path`, `--include` or `--all`
executes without prompting unless
`--interactive` is requested. `--all --exclude GLOB` is allowed; `--all` cannot
combine with `--path` or `--include`. Exclusions alone require `--interactive`.
See the [apply reference](../../docs/src/en/reference/cli.md#apply) for the complete
argument, JSON and exit-code contracts.

`inspect` owns its read-only view until command cleanup finishes, including when
the command cannot be launched. Early errors attempt to release the view while
preserving the original command error and the Session's proposal and completion
records. Local cleanup removes only the empty invocation directory; failed
unmount or removal can retain it. Remote cleanup requests unmount from the live
owner but does not guarantee removal of the owner's enclosing directory.

Apply rejects `--target`, `-o` and `--output-dir`. Use `--store DIR` for Session lookup;
the writeback target cannot be redirected. The runtime entry point is
`SessionService::apply_command` with `ApplyCommandRequest` and a schema-1
result.

TOML `[run] profile = "safe"` selects the same preset as `--safe`. Explicit
`--filesystem host` conflicts with the safe profile and fails before workload
execution. Ordinary runs report `safe_profile_requested = false`. Managed replay
uses `spawn --config`, preserves the safe request and returns the outer exit status.
After an interrupted new Execution, `status` reconciles a committed completion or
reports `unknown` while preserving its stage; missing completion is never success.
`status --review` and `review` display `UNKNOWN` for an uncommitted completion,
with the retained stage and an existing `status` reconciliation entry point.
Their `--json` form returns `state: "unknown"`, `COMPLETION_UNCOMMITTED`, reason,
identities and recovery selector instead of a fabricated Bundle or safety summary.
This read-only diagnostic exits successfully; it does not authorize apply/drop.
`status <selector> --json` reconciles available receipts under the existing locks;
a missing receipt keeps the outcome unknown. Corrupt evidence remains an error.

Status JSON and text share the runtime's projected `state`; liveness does not
imply running. Live pause is `paused`, cancellation teardown is `cancelling`, and
confirmed native suspension is `hibernated`. The selected Execution and applied
history position come from one atomic `Execution::snapshot()` observation.

Status JSON uses `schema_version: 2`: `run` is a display summary, with an explicit
`stage` and a possibly shortened `command` (`command_truncated`). Historical
`checkpoints` and `apply_history` arrays are replaced by
`workspace_checkpoint_count` and `apply_batch_count`; `execution` contains counts
rather than capture/resume/fork receipt maps. Observations contain aggregate
counters, their live/durable source and at most five bounded denied samples.
Full Run records and per-path tables are not returned. Live owners also provide
`execution_progress` (applied position, queued/in-flight counts and uncertainty).
Use checkpoint list/review and the retained owning records for details. Live
protocol 2 reports an incompatible old owner instead of guessing its schema;
drain old Sessions through their owning executable before replacing an installation.

`review --diff` and apply preview read regular files through component-wise
no-follow descriptors, including ancestors of the recorded roots. Symlinks,
special/unreadable files and files exceeding the per-file budget are skipped
explicitly. Binary detection checks the entire bounded input, including UTF-8
validity. The external diff renderer receives private copies of those checked
bytes, never the original paths. Review reads the currently available lower
files; it does not reconstruct a historical baseline or certify that apply will
succeed. Concurrent content writes can still change those lower files; use apply
preview for conflict checks. JSON retains the existing changeset contract.

Rendered diff bodies share one byte budget across files. Review and apply preview
report clipping even inside the final file; an exact fit is unmarked unless
another candidate is omitted. Notices and selection summaries are outside that
body budget. Clipping retains a valid UTF-8 prefix without adding replacement
characters; a partial character is omitted, so up to three budget bytes may
remain unused.

The seven live VM flags are command-local, under **Live VM** in command help:

| Command | Accepted live VM flags |
| --- | --- |
| `status` | `--vm-socket`, `--vm-session-id`, `--vm-execution-id` |
| `suspend` | The three identity flags plus `--vm-pause`, `--vm-offload`, `--vm-ram-file` |
| `resume` | The three identity flags plus `--vm-load` |

Place these flags after the supported command. Normal status/suspend/resume
resolve the owner from the Session record. `--vm-socket` is a debug override under
`/tmp/pvisor-host-<UID>` and requires the two explicit identity flags; positional
selectors must then match `--vm-session-id`. Pause and offload are mutually exclusive;
`--vm-ram-file` requires offload. Resume with a live owner continues the same
Execution; stopped resume restores a sealed checkpoint.

The frontend self-executes one owner over an inherited private socketpair. The
owner remains in the original session, owns descendant cleanup, and installs
signal handlers before unblocking signals. Interactive Sessions use the original
controlling terminal and may receive Ctrl-C directly; foreground ownership is
restored at exit. Cancellation retains the two-second running-executor grace.
Once the executor returns a terminal outcome, the owner allows the existing bounded
45-second finalization grace for filesystem capture and completion receipts, even
before public terminal status is published. Missing receipts remain unknown.
Other commands never start a worker. Live commands execute
inside the starting owner binary through `pvisor-instance-control-3`; compatible
caller binaries need not have matching digests. Stopped operations take the Session
root's `session.lock`. Apply/drop refuse an owner still holding stage. See the runtime
README for socket validation, lost-response ambiguity and platform limitations.
Live VM requests are foreground-only and carry an exact Session/Execution target plus
either recorded discovery or an explicit debug socket. They are not serialized
into the Session owner bootstrap protocol and cannot launch, restore or lock a Session.
Ordinary resume of a live owner uses the same live-control execution path;
stopped resume retains its checkpoint restoration path.
The explicit `--vm-socket` debug override still uses the older SDK exchange;
its response wait currently ignores CLI cancellation. Runtime Overlay and native
capture sockets also remain in use. See [internal channels and cleanup order](../../docs/src/en/design/architecture.md#owner-internal-control).

Help, version and feature queries emit no startup logs. Execution startup markers
are disabled by default; set `PVISOR_STARTUP_TIMING=1` to enable checkpoints,
persistence timings and frontend/owner correlation records. This changes diagnostics
only; workload output, boundary/staging notices, warnings, errors and Run Bundle/review
guidance remain visible. Enabled markers are emitted after command parsing and do
not measure complete process entry.
Stage arguments in printed next-step commands use POSIX shell quoting, so paths
containing spaces, apostrophes or expansion characters remain one literal argument.
Execution lets clap build the selected parsing path; grouped root help still
builds the full tree. The generated `help` command never defaults to `spawn`.
`PVISOR_STARTUP_PROFILE=1` additionally records `cli.entry_to_parsed`, measured
from this frontend's `main` entry and emitted only after informational commands
have returned. This includes internal dispatch checks and parsing, but excludes
the OS loader before `main`. Checkpoints `cli.owner_image_begin/ready`,
`cli.owner_spawn_begin/returned`, and `cli.owner_request_sent` distinguish image
verification, process creation and request dispatch. Owner bootstrap remains a
bound aggregate, including its own verification before environment restoration.
The [startup diagnostic collector](../../benchmark/startup/startup_profile.py)
keeps process-relative spans separate from host checkpoint gaps and workload Ready.

The frontend verifies and pins its own executable before launching its owner;
there is no user-wide digest admission or generation socket. Before replacing an
installation, drain Sessions and stop `--pvisor-internal-host` using its owning executable.
Records without live control expose disk state only.

## Staged system experiments (Linux preview)

On Linux x86_64 with KVM, put `@root` in the image position to run host-installed
tools without pulling an image. This creates a foreground Session in a VM with
host `/` as a live, read-only lower. Unlike `spawn --rootfs host`, it retains
**whole-rootfs changes** after exit, not just workspace edits. Concurrent host
changes remain visible.

```bash
pvisor run -it -v ../experiment:/:stage @root /bin/sh
# In the shell: echo changed > example.txt; exit
pvisor review ../experiment --diff
pvisor apply ../experiment --path example.txt --dry-run --diff
pvisor apply ../experiment --path example.txt
pvisor drop ../experiment
```

With `@root`, `-v PATH:/:stage` selects an unused host directory for the retained
changes, not a directory to mount. Omit it to use
`PVISOR_RUN_HOME/SESSION_ID` or `$HOME/.pvisor/runs/SESSION_ID`; the command
prints the path to review. At most one storage path is accepted. Other mounts
are unsupported. This differs from an image run's `-v HOST:GUEST:stage`, where
`HOST` is the bind source and writeback target.

Supported launch options include `-i/--interactive`, `-t/--tty`, repeated
`-e/--env` and `--env-file`, `-w/--workdir`, `--name`, `--cpus` (1–8),
`-m/--memory`, and `--network bridge|none`. Tokens after `@root` belong to the
workload. `--name` is the Session label; select results by the printed stage
path, Session ID, or `last` in the launching workspace.

Defaults are 2 vCPUs, 512 MiB RAM, the current working directory and no guest
network. Explicit `--network bridge` enables controlled IPv4 TCP/DNS egress using
the Session data plane, not membership in the Docker container bridge. A command's stdin
is closed unless `-i` is supplied; no COMMAND selects a shell with stdin attached
and uses a PTY when launched from a terminal. `-t` requires a host terminal and
allocates a guest PTY, combining stdout/stderr; without `-i`, stdin remains
`/dev/null` even with `-t`. Without `-t`, explicit commands use separate non-TTY
streams. The Session does not appear in container `ps` and does not accept
container lifecycle options such as `-d`, `--rm` or `--restart=always`.
Personal Agent defaults are not loaded. Existing workspace/network policy defaults
still apply. `PVISOR_STAGE=1` identifies the environment to scripts.

Exit, including a nonzero workload exit, retains reviewable
changes. `drop` discards only pending changes, not already applied paths or external
side effects. HOME and other readable host files, including credentials, remain
visible: this is write staging, not a confidentiality boundary. Cache management
credentials and implicit loader paths retain the VM's existing environment scrub;
explicit `-e` values have Docker precedence. Unset entries remain absent, including
HOME, PATH and TMPDIR.

The legacy `pvisor stage` command stays compatible: it uses `--stage PATH` for
storage and still defaults to `--network bridge`.

Accepted `spawn`, `stage` and `run @root` launches register discovery in the
selected default Run home even when storage points elsewhere. `last` selects
the enclosing stage when invoked inside it. Elsewhere it selects the latest
Session in the nearest registered workspace. Both apply while running and
after failure or timeout. The same workspace scope applies when the current
directory is also the Run home. A symlink at a former project path does not
transfer Session discovery to its new target. If the current directory cannot
be resolved, implicit selection fails instead of falling back to another Session.
Outside the stage, older records without a canonical workspace path need an
explicit ID or stage path.
Registration does not replace a conflicting index. If it fails after launch,
the CLI cancels/drains the accepted workload and reports the explicit stage
for inspection; partial effects may remain. Use the printed stage path if its
default-home index is stale or unavailable.

### Applying project changes

For `run @root` and new `stage` Sessions, ordinary `apply` selects only changes
beneath the recorded launch-time project, even though the stage retains the whole rootfs. Paths and
globs are project-relative; outside-project changes remain staged. Non-root
project apply is supported within this restricted contract:

```bash
pvisor apply ./experiment
pvisor apply ./experiment --path src --dry-run --diff
pvisor apply ./experiment --all --exclude 'build/**'
pvisor apply ./experiment --path src --dry-run --json
```

The picker starts with nothing checked when no positive selection was supplied.
Use ↑/↓ to move, Space to toggle, `a` for all eligible paths, `n` for none,
`d` for a diff, Enter for preview, and `q` to cancel. Preview offers `a` to apply,
`b` to go back, `d` for a diff, and `q` to quit. Explicit selection with
`--interactive` preselects matching paths. Execution checks the preview's
expected-plan token; a changed plan requires a fresh preview and confirmation.

The runtime supplies candidate exclusions in one inventory response; the picker
does not probe each path with a separate plan or interpret blocker text.
Conflicting selections can still be adjusted, while pending apply, discarded
stage and failed admission refuse entry to the picker.

`--dry-run` does not write the target, journals, ledger or recovery state and
does not consume staged changes. Preview locks open only existing lock files
and leases: missing `session.lock` or required lease files fail closed, without
creating them. New `stage` startup precreates these observation locks. Old
stages missing them remain blocked; preview does not install a compatibility
adapter or repair storage. Apply still requires a stopped Session and valid
completion evidence.

New rootstage Sessions capture `ProjectApplyScope` version 1: a canonical project
root other than `/`, with its device/inode identity. The scope is bound into the
RunRecord and Run Bundle by the completion receipt and revalidated before
writeback. A changed directory identity or missing/mismatched binding blocks
apply. Older rootstages without that launch contract cannot gain project
authority from the current directory; recreate the stage for project apply.
Ordinary workspace stages apply only to their owning overlay's recorded target.
Fresh writable stages also bind that target to its original directory identity:
preview and apply refuse a replacement directory or a symlink to a different
target. Restore the original directory to retry. Older ordinary stages without
the identity retain path-based apply; recreate them if the target has moved.
Neither that target nor a rootstage's bound project root can be overridden;
there is no fallback that infers or expands writeback authority.

The restricted rootstage project path supports regular file additions, edits
and deletions, plus required new directories. It rejects symlinks, special
files, opaque changes, directory deletion/replacement, existing-directory
metadata changes and project-root changes. Non-root callers also need
owner-readable logical file modes: a logical `0200` write-only file is rejected
before writes because crash recovery could not safely reread it. New directories
must be caller-owned and owner-readable/searchable. Private backing permissions
do not relax these logical-mode checks.

No matching changes is a successful no-op: execution prints
`No matching staged changes`. A pending apply instead returns `blocked` without
implicit recovery. Keep the stage, apply ledger and recovery evidence for
inspection and explicit reconciliation; retrying is not an automatic recovery
procedure, and no new recovery CLI is provided. An execution error can leave
partial target writes. Apply does not run tests automatically or provide a
multi-file transaction; validate the result separately and stop concurrent
writers. Exit codes are `0` success/no changes, `2` argument errors, `3` blocked,
`1` execution/service errors and `130` cancellation.

### Applying system changes

Advanced `apply --rootfs` explicitly selects the recorded system `/` target instead of
the project. It requires a positive selection (`--path`, `--include` or `--all`)
or terminal interaction. Paths are relative to `/`:

```bash
# Initial privileged workflow: create and review as root, in root-controlled storage.
sudo -H pvisor run -it -v /root/pvisor-stages/config-edit:/:stage @root /bin/sh
sudo -H pvisor review /root/pvisor-stages/config-edit --diff
sudo -H pvisor apply /root/pvisor-stages/config-edit --rootfs --path etc/example.conf
sudo -H pvisor drop /root/pvisor-stages/config-edit
```

This preview **does not elevate or import an ordinary user's stage**. Same-UID
Session locks are preserved; rootfs apply requires effective UID 0 and a root-created
stage whose canonical directory and ancestors are root-owned and not group/world
writable. `/tmp` storage is therefore not eligible. `--rootfs` applies only to
the recorded `/` target; ordinary apply cannot redirect a workspace stage to `/`.

Rootfs apply supports ordinary file changes and required new ancestor directories.
Directory deletion/replacement, opaque replacements and root metadata changes
are rejected before preparing a new apply. Select supported file paths or drop
unsupported changes. Private backing preserves logical guest ownership/modes;
its physical owner-access permissions and private control xattrs are not published
to the host. Importing source objects with POSIX ACLs is currently unsupported and
fails closed rather than changing ACL semantics. Other special-file and
unprivileged ownership limitations remain those of the VM/OverlayCore adapter.

**This is not an atomic system upgrade or rollback mechanism.** Package files,
configuration and package databases can be interdependent; arbitrary path selection
may leave them inconsistent. Native VM success does not validate host services,
devices, the bootloader, initramfs or the next boot. Review and back up the system
before any privileged apply; stop concurrent target writers. Network API calls,
database writes and sent messages cannot be undone by drop. Linux x86_64/KVM is
the initial supported target; macOS host-root staging is rejected explicitly.

Validation: `mise run test -- pvisor-cli -- -E 'binary(stage_cli)'` checks ordinary
CLI contracts. With KVM and matching GNU firmware available, set
`PVISOR_TEST_LIBRARY_DIR=/absolute/firmware/directory` and run
`mise run test -- pvisor-cli -- -E 'binary(stage_cli)' --run-ignored only` for the
native host-root workflow. It writes only isolated temporary fixtures and never
applies to the real host root.

## Docker command profile (experimental)

The full profile in this section applies to Linux and Apple Silicon macOS.
Windows currently provides the separate native WHP subset
documented under [Windows container commands](#windows-container-commands).
On Linux x86-64, `pvisor run --managed-memory IMAGE ...` opts the ordinary
container VM into host-only native offload/resume controls with private raw RAM
backing. This does not start a pressure scheduler, import templates, change OCI
cache lookup, or trigger offload merely because a VM is idle. A cooperative
replay owner reserves/binds it through `pvisor-daemon pressure-serve`, reports
safe waits and obtains a request permit before using the existing guest exec
channel. Do not mix direct interactive/exec/background access with those waits.
The flag conflicts with `--memory-pool`, `-M` and `--shared-kernel-base`; omission
preserves ordinary main startup. This backing is uncompressed, not the historical
compressed replay runtime. See the runtime's independent-container contract.


`pvisor run IMAGE` creates a container, optionally with Linux staged binds as
described below. [`pvisor run @root`](#staged-system-experiments-linux-preview)
uses the separate host-root Session lifecycle; `spawn` is unchanged.
Unknown command names fail closed. Native tasks use explicit `spawn` or
`pvisor [SESSION_OPTIONS] -- COMMAND`; options-only file-backed `--config` /
`--spec` invocations remain supported. Leading options are parsed using spawn's
declarations, but never reinterpret positional commands such as
`pvisor --config ./docker images` as host workloads.
This makes a literal `alias docker=pvisor` safe from accidental host-command fallback.
Each container is a `Session<ContainerProfile>` with its own Linux VM and supervisor,
started as the current host user. No
central Docker daemon, privileged helper or shared Linux VM is required.
Guest root is independent of host root; the image's `User` is respected.
Docker defaults are translated on the host into generic guest launch options.
Sessions, container workloads and exec share one guest launcher and PID-1 reaper;
the optional control transport does not implement a separate supervisor.

```bash
pvisor pull alpine:3.20
pvisor run --rm alpine:3.20 echo hello
pvisor run -d --name redis -p 127.0.0.1:6379:6379 redis:7
pvisor exec -it redis redis-cli
pvisor logs -f redis
pvisor stop redis
pvisor start redis
pvisor rm -f redis
pvisor images
pvisor rmi redis:7
```

Opt in to the shared daemon memory pool on Apple Silicon macOS or Linux:

```bash
# Optional: start explicitly; auto also starts it when absent.
pvisor daemon start --memory-pool
pvisor run -d -M --name redis redis:7
pvisor spawn -M --rootfs image=alpine:3.20 -- /bin/echo hello
pvisor daemon status
pvisor daemon stop # Stops only the manager; retains the pool and live VMs.

# Explicit instances/sockets remain supported:
pvisor-daemon serve --memory-pool --state /tmp/pvisor-pool
# In another terminal, using the socket printed by the daemon:
pvisor run -d --memory-pool /tmp/pvisor-pool/memory-pool/pool.sock --name redis redis:7
```

`-M` is shorthand for `run --memory-pool auto` or `spawn --vm-memory-pool auto`.
It takes no argument, so `pvisor run -M alpine` keeps `alpine` as the image.
It conflicts with an explicit pool option. The long forms remain supported.
`auto` discovers a same-user daemon independent of the current directory, or
starts a detached manager with a memory pool. It requires the installed
`pvisor-daemon` beside `pvisor`; PATH cannot supply a replacement. Omission of the
pool option starts no daemon. An explicit socket is never auto-started/replaced.
The default private instance directory is canonical `/tmp/pvisor-daemon-UID`;
export `PVISOR_DAEMON_HOME=/absolute/private/directory` in all client shells to
select a custom instance (`pvisor daemon ... --state DIR` overrides it for that
command). Start/status JSON advertises the protocol, manager identity and pool
configuration. Capabilities are fixed at manager startup; absent capabilities,
incompatible protocols/modes, failed readiness and lost pool owners are errors,
with no silent fallback. Logs are in the instance's `manager.log`.
`--vm-memory-pool auto` also works through frontend TOML `[vm] memory_pool = "auto"`;
the runtime receives a resolved socket. Embedding callers still pass explicit paths.
Session owners ask the launching frontend to resolve `auto` over their private
bootstrap channel. Shared services therefore survive Session completion and
request descendant cleanup; ordinary workload descendants remain owned and cleaned.

The private same-user socket is canonicalized and saved with the container;
`start` reuses it and fails if unavailable. Guest mounts/rootfs must not expose
the pool directory or an ancestor. Apple Silicon uses a private, unlinked RAM
backing file. The default daemon mode compresses cold blocks and restores private
RAM on access. Opt-in `--memory-pool-mode physical-pages` on the daemon instead
merges equal resident 16 KiB pages: reads stay shared and writes use COW. No macFUSE RAM mount is required. **On macOS,
pool loss terminates dependent VMs.** Stopping the service manager leaves its
detached pool alive; drain containers before stopping that pool. Linux negotiates
the existing physical or sealed-compressed protocol. Omitting `--memory-pool`
preserves ordinary container RAM behavior. The feature is experimental; encoded
pool size does not establish net host-memory savings. See the [daemon contract](../pvisor-daemon/README.md#optional-daemon-owned-memory-pool).

On Apple Silicon, `--shared-kernel-base DIR` additionally enables a common,
read-only boot-kernel baseline with private COW writes. The daemon creates a
private `<state>/memory-pool/shared-kernel` directory and includes its canonical
path in standalone readiness JSON. For example:

```bash
pvisor run -d --shared-kernel-base /tmp/pvisor-pool/memory-pool/shared-kernel alpine sleep 3600
```

Containers using the same directory and firmware reuse one backing inode.
This flag shares initial kernel RAM. Add a `physical-pages` daemon pool to
merge equal runtime heap/cache pages as well; host 16 KiB page alignment limits
which guest pages can merge.
The flag works independently of `--memory-pool`, or alongside it: both pager modes
exclude the shared kernel. A baseline-only container retains its mappings after
daemon exit or cache-path removal. Snapshot profiles and whole-VM offload are
unsupported for this mode. Keep the directory private and outside guest mounts;
never modify/truncate its files. Cache files have no automatic GC and are outside
the compressed-pool byte budget. The feature is opt-in and does not establish a
net memory-saving percentage. `stop`/`start` retains the directory selector.

Pulls report metadata resolution, per-layer downloaded bytes and transfer rate,
checksum verification, extraction and cache hits. Progress goes to stderr: a
terminal redraws the active layer's bar; redirected output uses plain, throttled
status lines. Extraction has a phase indicator rather than an estimated percent.
The same display is used when `run` automatically pulls a missing image.

`pull --platform linux/amd64` or `linux/arm64` selects the image architecture;
`linux/arm64/v8` is accepted as an alias. Omission selects the native platform.
Pulling a foreign image is supported, but `run` and `start` reject foreign images
before launching a VM: CPU emulation is not implemented. `run --platform` asserts
the native platform, including for cached images. Each local reference holds one
platform; pulling the same tag for another platform replaces that reference,
while existing containers keep their pinned images.

The registered commands are `run`, `build`, `pull`, `push`, `images`, `rmi`, `exec`,
`ps`, `start`, `stop`, `restart`, `wait`, `cp`, `rm`, `logs`, `network`, `volume`,
`builder` and `compose`. Docker's grouped
spellings are also accepted: `container run/exec/ls/start/stop/restart/wait/cp/rm/logs/inspect` and
`image build/pull/push/ls/rm/inspect`; `ls` accepts `list` (`container ls` also accepts `ps`)
and `rm` accepts `remove`. These dispatch to the same implementations and retain
the same options and exit codes. Unsupported grouped commands fail during parsing,
without falling back to Session execution.

`run --help` (or `help run`) displays help. `run -h` is not a help alias:
Docker reserves it for hostname, which is currently unsupported. Root `inspect`
now reports Session/container/image metadata; `--type container|image` restricts lookup.
Use `--files`, `--checkpoint`, or a trailing `-- COMMAND` for a native task's
read-only filesystem view. Plain inspect never opens an implicit shell.
Root `kill [-s SIGNAL]` signals the current execution; native task cancellation
supports KILL/TERM and explicitly rejects other process signals.
Root `export [-o FILE] CONTAINER` produces a stopped merged-rootfs tar, excluding
attached volume contents. Live/staged exports and unsupported special files fail
explicitly; existing output files are not replaced. `export --path/--all --output`
selects the separate native project-results manifest capability.

Compatibility is limited to the options
listed in `pvisor COMMAND --help`; unsupported commands/options fail
rather than being silently ignored. This is not complete Docker CLI or
Docker Engine API compatibility. Compose has the bounded profile below; there is no Docker socket,
Docker credential-helper integration or cross-architecture emulation.

`stop -t/--timeout` and `restart -t/--timeout` accept nonnegative seconds; omission
uses the container's recorded grace (default 10). `-1` waits
indefinitely after delivering the requested stop signal, without force-stop
escalation. Values below `-1` are rejected before contacting a container.

| Command | Implemented options |
| --- | --- |
| `run` | `--platform`, `--name`, `--rm`, `-d`, `-i`, `-t`, `-e`, `--env-file`, `-w`, `-u`, `--entrypoint`, `-v`, `-p`, `--cpus`, `-m/--memory`, `-M`, `--memory-pool`, `--shared-kernel-base`, `--network`/`--net bridge/none/NAME`, `--ip`, `-l/--label`, `--restart`, `--stop-signal`, `--stop-timeout` |
| `build` | Local context, `-f`, repeated `-t`/`--build-arg`, `--target`, `--platform`, `--pull`, `--no-cache`, `-q`, `--iidfile`, `-o type=oci,dest=PATH`, `--network default/none`, `--cpus`, `-m`, `--timeout`, `--progress auto/plain` |
| `pull` | `--platform` and `--username` with `--password-stdin` or `--password` for OCI, falling back to static Docker config `auths`; `--from` for a fixed S3/HTTP(S) publication, `--refresh`, `--images-dir` |
| `push`, `image push` | Local image, explicit `--to s3://BUCKET/PREFIX` or `file:///ABSOLUTE/PATH`, optional `--images-dir` |
| `images` | Optional repository, `-q`, `--no-trunc`, `-f/--filter`, `--format`, `--images-dir` |
| `rmi` | Multiple references/IDs, `-f` |
| `image prune` | `--all`, `--until DURATION`, `--keep-storage SIZE`, `--dry-run`, `--json`, `-f/--force`; protects catalog/container revisions, staging and projection cleanup |
| `image df` | `--json`; format, revisions, objects, pool/projection bytes and roots |
| `image verify` | `--json`; reads and verifies every reachable content object |
| `image stats` | `--endpoint ENDPOINT`, `--json`; server counters or local usage |
| `exec` | `-i`, `-t`, `-e`, `--env-file`, `-w`, `-u`, command and arguments |
| `ps` | `-a`, `-q`, `--no-trunc`, `-f/--filter`, `--format` |
| `start` | Multiple container names/IDs, or `-a/--attach` with exactly one inactive container |
| `stop` | Multiple names/IDs, `-t/--timeout`, `-s/--signal` |
| `rm` | Multiple names/IDs, `-f`, `-v` |
| `logs` | One container, `-f` |
| `network` | `create --driver bridge --subnet --gateway`, `ls -q --no-trunc`, `inspect`, `rm -f` |
| `volume` | `create [-d local] [NAME]`, `ls [-q] [--format]`, `inspect [-f/--format] NAME...`, `rm NAME...` |
| `container inspect`, `image inspect` | Multiple selectors, `-f/--format`; default JSON array; image queries also accept `--images-dir` |
| `restart`, `wait` | Multiple container selectors; restart has `-t/--timeout` |
| `cp` | `HOST_PATH CONTAINER:PATH` or the reverse; files/directories in live or stopped containers, bounded below |

Publish a local build or pulled image without another conversion command:

```sh
pvisor build -t app:local .
pvisor push app:local --to s3://bucket/releases
# Equivalent: pvisor image push app:local --to s3://bucket/releases
pvisor image pull app:local --from https://mirror.example/releases/PUBLICATION_SHA256
pvisor image inspect app:local
```

Push requires an explicit destination; ordinary OCI registry push is not
implemented. It snapshots an existing local revision, retains its platform and
never pulls a missing source. Ambient cache settings cannot select the target.
The JSON receipt contains `source`, `image_handle`, `digest` and `platform`.
The URL scheme selects the backend: push accepts `file:///`, `s3://` and
`gs://`; import also accepts HTTP(S). A `file:///` receipt can be imported
directly, without a server. Import reads the descriptor, original OCI config
and pinned root metadata, leaving file contents at the source. It preserves
labels, health checks and build defaults;
existing names require `--refresh`, and a failed refresh leaves the prior
catalog record intact. Inspect retains its Docker array and adds
`Pvisor.Source/ImageHandle/Digest/Platform` for remote bindings.

`--images-dir DIR` explicitly selects the daemon's prepared-template catalog.
Push, pull, ls and inspect access that catalog from the `pvisor` process.
Pull without `--from` resolves the catalog's configured image registries; ordinary
pulls use OCI. Queries never resolve missing names. For file-level diagnostics
use the Rust cache client. See the [lazy-image specification](../../tests/spec/lazy-image/spec.md)
and [daemon migration](../pvisor-daemon/README.md#s3-and-httphttps-lazy-image-repositories).

The first profile supports Apple Silicon macOS/HVF and Linux x86_64/KVM;
Linux runtime acceptance must be validated separately. macOS binaries require
the existing Hypervisor entitlement and firmware. Each `--cpus` unit is a
whole vCPU, not a fractional Docker CPU quota. `--memory` sizes total guest
RAM. Public IPv4 TCP/DNS egress uses existing OverlayNet policy; general UDP,
IPv6 and host networking are not implemented. Cross-container networking is
available on the default shared `bridge` and user-defined networks below.
Default bridge has no container-name DNS; user-defined networks do. `-p` publishes TCP through the owning VM's guest control
transport; omitted host addresses bind `0.0.0.0`, matching Docker syntax.
An exposed image port does not publish itself.

Directory bind mounts require an existing source. Named and anonymous volumes
are managed separately from instance uppers; empty managed volumes are
initialized from the image destination. Special-file initialization is
unsupported. An empty managed volume must first be initialized through a
writable mount before it can be mounted read-only. Read-only shares reject
mutation requests in the host adapter as well as in the guest mount. `stop`/`start` retains the instance upper and volumes; `rm` drops
the upper, `rm -v` also drops anonymous volumes, and named volumes survive.
A retry of `rm -v` skips anonymous volumes already removed.
If container cleanup reports a retry command, use `rm --retired FULL_ID`
to finish deletion. This also resumes pending cleanup of retained image
projections and cold imports. The command addresses retired data by exact
ID and refuses active instance directories. An already-absent full ID succeeds.
`volume rm` refuses references from running **or stopped** containers, validates
Compose-owned directory identity and reconciles its ownership record after deletion.
It never removes host binds; there is no force bypass, volume prune or nonlocal driver.
`volume inspect` reports name/driver, not a host Mountpoint for bypassing guest metadata.
There is not yet an image-blob garbage collector;
`rmi` removes local references while retaining shared pool objects and legacy OCI data.

### Container lifecycle, metadata and copies

On Unix, a shell can use `alias docker=pvisor` for this supported command subset.
Root metadata/signal/rootfs-export commands and grouped spellings select the same
Session resources. Unsupported commands fail closed. An alias does not redirect
SDK sockets or executable lookup in subprocesses, and no Docker Engine API is supplied.

Persistent container and task records use Session schema 4 `session.json`.

```bash
pvisor run -d --name worker --label purpose=test --restart on-failure:3 \
  --stop-signal SIGTERM --stop-timeout 5 alpine:3.20 sleep 600
pvisor container inspect -f '{{.State.Status}}' worker
pvisor ps -a --filter label=purpose=test --format '{{.Names}}\t{{.State}}'
pvisor image inspect alpine:3.20
pvisor restart worker
pvisor cp worker:/etc/os-release ./os-release
pvisor stop worker
pvisor wait worker
pvisor rm worker
pvisor volume create data
pvisor volume inspect data
pvisor volume rm data
```

Restart policies are `no` (default), `always`, `unless-stopped`, and
`on-failure[:MAX_RETRIES]` (zero/omitted limit means unlimited). The existing
detached owner retains its lease through all automatic generations. Backoff starts
at 100 ms and doubles up to 60 s; ten seconds of running resets its consecutive
retry budget/backoff. Manual stop suppresses automatic restart, including during
backoff; explicit start/restart begins a new generation and resets RestartCount.
Health failure alone never triggers restart. Admission/owner/transport failures
are not workload exits to retry. Owner death and host reboot require explicit
start: no system boot service or daemon recovery is installed. Thus `always` and
`unless-stopped` have the same behavior during one owner lifetime, not Docker
daemon-restart recovery semantics. Restart policies conflict with `--rm` and
staged binds. `--stop-timeout` is bounded to one day; explicit stop/restart
timeouts override it.

`wait` prints the selected generation's exit code and exits zero when observation
succeeds, even when that workload failed. It does not wait for all automatic retries.
For several selectors, `wait` selects all generations before waiting and
prints their results in argument order. A full container ID takes precedence
over an identical container name.
Foreground `run` returns the initial generation's exit status and output.
`start -a CONTAINER` starts a stopped container, forwards signals and streams
only that generation's stdout and stderr. It returns the workload's exit status,
does not attach stdin, and rejects a running or already-starting container.
`logs` continues to show accumulated output across generations. Use `-d` for
services whose owner should continue retries independently of the frontend.
Created/unstarted containers return zero because they are not running; this
does not certify that a command ran. Per-generation private completion
receipts survive fast successors and auto-removal; missing completion after owner
death is an error. These receipts have no automatic garbage collector.

Inspect JSON includes effective labels/environment, argv defaults, state/health,
mount destinations, published TCP ports and network addresses. It can contain
secrets. It omits host PID/cgroup quota claims and private VM/control/pool backing.
Labels inherit image defaults; explicit repeated keys use their last value.
Compose-generated labels remain metadata, not ownership authority.

Container filters: `id` prefix, literal `name` substring, `status`, `label=KEY`
or `label=KEY=VALUE`, `exited=CODE`, `health`, and `ancestor` (local aliases resolve
to an immutable image ID; no parent-image graph). Image filters: `label`,
glob `reference`, and `dangling=true|false` (this catalog retains tagged entries,
so true selects none). Different filter keys are ANDed; values of one key are ORed,
except all label predicates must match. Unsupported filters fail before storage.

Formatting supports `json`, `{{.Field}}`/nested paths, `{{json .Field}}`,
`{{index .Config.Labels "key"}}`, literal text/`\t`/`\n`, and the `table ` prefix.
List JSON is one object per row. Common container row fields are ID, Image, Command,
State, Status, Names, Ports, Labels, Mounts, Networks and CreatedAt; image rows
provide ID, Repository, Tag, Digest and CreatedAt. `-q` takes precedence over format.
Without `--format`, terminal output is aligned; `ps` also shows creation age and
running time, when known. Redirected default output retains the original TSV
columns, without relative times.
This is not the complete Go-template function language; unsupported expressions
fail, and unknown fields fail when rendered.

`cp` streams through native guest file operations when running and reopens the
merged OverlayCore under a lifecycle fence when stopped; it never starts a workload
or requires guest `tar`. Paths without a leading guest slash are root-relative.
Explicit host parents may include `../`; recursively received names still use
pinned descriptors and no-follow traversal. A file destination ending in `/`
must already be a directory; normalization cannot turn it into a new file.
Destination parents must exist. A directory copied into an existing directory
keeps its basename; source `/.` copies contents. Basic modes are retained, new
guest files are root-owned and host files use the invoking UID. Copies are neither
snapshots nor transactions; errors may follow partial output. Each file is spooled
privately on disk before destination writes. Trees are bounded to 100000 entries,
depth 128, and 1024 entries per live guest directory. Symlink/special-file endpoints,
host hard-linked destinations, archive stdin/stdout, `-a`/`-L`, ownership/xattr/time
preservation and staged containers are unsupported. Stopped copies cannot cross
mount targets or guest symlink ancestors; use live file operations for supported
mounts. Read-only live shares still enforce write rejection.

### Compose command profile (experimental)

`pvisor compose` reads an image-based Compose file and creates one container-profile
Session per service, with one VM per execution.
It is a native frontend, not a wrapper around Docker Compose, and requires no
Docker binary, socket or daemon. Use `pvisor compose`, not `docker compose`.
The opt-in [Compose chaos checks](../../tests/COMPOSE_CHAOS.md) exercise seeded
restart/recreate/failure sequences, frontend SIGKILL recovery, project isolation
and cleanup against real VMs; they are not a full Compose-spec conformance suite.

Save this as `compose.yaml`:

```yaml
name: demo
services:
  web:
    image: python:3.12-alpine
    command: ["python", "-m", "http.server", "8000"]
    ports: ["127.0.0.1:8000:8000"]
    depends_on: [cache]
  cache:
    image: redis:7
```

```bash
pvisor compose config -q
pvisor compose pull
pvisor compose up -d
pvisor compose ps
pvisor compose logs -f web
pvisor compose exec -T web python -c 'print("hello")'
pvisor compose stop
pvisor compose start
pvisor compose down
```

The service name (`cache` above) and container name are DNS aliases on the
project's private `<project>_default` network. Services must listen on their
guest network interface rather than only loopback to accept peer traffic.
`depends_on` short lists select dependencies for `up` and order process startup.
Like `service_started`, they do not require the dependency to remain running
after it starts; a fast-exiting task does not block downstream startup.
Long mappings additionally support `condition: service_started`,
`service_healthy`, and `service_completed_successfully`. Health dependencies
require an effective check; successful completion jobs are not rerun by unchanged
`up` (explicit `start` can rerun them). Failed health/completion conditions and
startup errors block downstream startup; already-started services are not rolled back.

Place `-f FILE` and `-p/--project-name NAME` **before the subcommand**. One file
is supported. Omission searches the current directory and parents, preferring
`compose.yaml`, `compose.yml`, `docker-compose.yaml`, then `docker-compose.yml`
in each directory. Project naming uses `-p`, `COMPOSE_PROJECT_NAME`, top-level
`name`, then the normalized file-directory basename. Names in the same Docker
store identify the same project, even from different directories. Project names
are at most 48 lowercase ASCII letters/digits/`-_`, starting with a letter/digit.
Service and container names must be single DNS-style labels of at most 63 bytes
(underscores accepted); service names must be lowercase.

Supported service fields:

- At least one of `image` or local `build`; optional native `platform`, `container_name`, `working_dir`,
  `user`, whole-number `cpus` and `mem_limit` (same VM budgets as `run`).
- `stop_signal` selects the Linux guest signal used by `stop`, `down` and
  replacement, overriding the image default. Names such as `SIGINT`/`INT` and
  quoted numbers are validated before storage. Empty/null values inherit the
  image default, as when omitted. The admitted override survives
  restart and `--no-recreate`; an explicit `pvisor stop --signal` wins.
- `command` as an argument list or shell-word string. Strings are split but not
  executed by a shell; request `["sh", "-c", "..."]` explicitly for shell syntax.
  Omitted/null commands inherit image CMD unless a non-null entrypoint is set.
  Empty strings/lists explicitly clear CMD. `entrypoint` accepts an argument list
  or shell-word string, including executable flags; omitted/null inherits image
  ENTRYPOINT, while an empty string/list clears it. Any non-null entrypoint also
  discards image CMD. Explicit command arguments are appended to the selected
  entrypoint, preserving empty arguments. An empty effective executable fails
  admission before project network/volume creation; `config` cannot validate
  image-dependent executables without preparing the image.
- `environment` as a map or `NAME=VALUE` list; bare names/null forward project
  environment values or explicitly unset the image variable when absent.
  Empty strings remain empty. `environment` overrides service `env_file`
  entries; `env_file` accepts one path or a list.
  Operations on existing containers use their saved environment and can
  run after a service `env_file` is removed. `up` resolves the service
  environment from the deployment definition.

- Use `pvisor compose -p PROJECT down --project-only` to remove a recorded
  project after its deployment file is gone. This mode uses the explicit
  project name and preserves volumes. It removes the project's owned
  default network subject to the normal attachment check.
- Short TCP `ports` and existing directory/ordinary-file binds
  `./source:/guest/path[:ro|rw]` or `/absolute/source:/guest/path[:ro|rw]`.
  Bind paths and service env files are relative to the Compose file directory.
  Writable binds change host files directly, not through stage/review/apply.
  File binds pin only the selected inode in a private single-entry share and
  mount that file at the guest target, never its host parent/siblings. They need
  hard-link permission and the same filesystem as the private container store;
  cross-filesystem sources and special files fail explicitly, without copying
  data as a fallback. In-place host writes remain visible on reopen; replacing
  the host pathname retains the old inode until a new launch. Read-only file
  shares enforce write denial in the host adapter as well as the guest mount.
  `stop`/`start` retains the container's writable upper and remounts its file
  shares; empty internal mountpoint directories are reused, but symlinks,
  ordinary files and nonempty directories at those mountpoints abort startup.
- Named mounts such as `data:/var/lib/app[:ro|rw]`, declared in top-level
  `volumes`. A definition may be empty/null, set `name`, declare `external: true`,
  or explicitly select `driver: local`. Other drivers/options are rejected.
  Default owned names are `<project>_<key>`; external names default to the key
  and must already exist in the pVisor store. Ordinary same-named directories
  are not adopted: explicitly mark an existing volume external to use it.
- Short/conditional `depends_on`, `stdin_open`, `tty`, and `healthcheck`.
- `restart`, `stop_signal`, `stop_grace_period`, and `labels` (map or KEY=VALUE
  list). Restart/stop semantics match the container profile above.
  `stop_grace_period` uses the existing bounded compound duration parser, rounds
  up to milliseconds and defaults to 10 s. Stop, down and replacement use the
  **recorded** old container's grace/signal unless `-t` explicitly overrides grace.
  `com.docker.compose.*` labels are reserved; project/service/container-number
  labels are generated without granting ownership by label.

Health checks support `test` as `["CMD", ...]`, `["CMD-SHELL", "..."]`, a shell
string, or `["NONE"]`; `disable: true` disables an image default. Omitted fields
inherit the image's OCI Healthcheck, including its CMD-SHELL shell selection.
Timing fields are `interval`, `timeout`, `start_period`, `start_interval` and
`retries`. Durations accept compound/fractional ns/us/ms/s/m/h values, round up
to milliseconds and are bounded to one day; intervals/timeouts/retries must be
positive. Defaults are 30 s interval/timeout, three retries, no grace and 5 s
start interval. Checks started during grace do not count as failures, even if
they complete later; a success ends grace.
Effective checks belong to the Session configuration, not Compose membership.
Ordinary `run` also inherits image Healthcheck; `--no-healthcheck` explicitly
disables it. Dockerfile `HEALTHCHECK CMD` (shell/JSON) and `NONE`, with
interval/timeout/start-period/start-interval/retries options, publish these defaults.
The Session owner keeps checking after the frontend exits. Health never
restarts/stops a workload by itself. Timed-out tracked guest process groups are
killed; transport cleanup can add a bounded wait.
If cancellation cannot be acknowledged, the owner terminates the VM rather than
leaving an unowned probe; ordinary unsuccessful checks do not stop the service.
Private, generation-bound health records retain at most 4096 bytes of check
output and can contain secrets.
`compose ps` shows current health; stopped/no-check services are not healthy.
Readiness can follow automatic retries while the same Session owner epoch and
configuration remain selected. A manually replaced owner/configuration still
fails the wait; old execution health cannot satisfy a successor's readiness.

Local builds accept `build: ./context` or a mapping with `context` (default `.`),
`dockerfile` (relative to the context), `args` (map/list), `target`, and
`network: default|none`. Contexts resolve relative to the Compose file.
Image-only services are skipped by `compose build`. Build-only services receive
the tag `<project>-<service>:latest`; `image` overrides that tag when provided.

```bash
pvisor compose build
pvisor compose build --no-cache --pull app
pvisor compose up -d --build app
pvisor compose up -d --no-build
```

`up` builds missing local images when a build section exists; `--build` always
invokes the builder, and `--no-build` never builds. This bounded profile is
local-first even when both `image` and `build` are present, rather than trying
the remote service tag before building. Image-only missing references are
pulled normally; `compose pull` skips services without an explicit image.
Changing source files alone does not refresh a cached service image: use
`compose build` or `up --build`. RUNs retain the existing VM-isolated builder,
cache, context admission and Dockerfile limits. Each build RUN uses 2 vCPUs,
512 MiB and a 300-second timeout, independently of service VM budgets.
Build arguments are persisted in local cache records and must not contain secrets.

Shell variables override the file directory's `.env` for interpolation.
Supported expressions are `$NAME`, `${NAME}`, `${NAME:-default}`,
`${NAME-default}`, `${NAME:?required}`, `${NAME?required}`, and `$$` for a
literal dollar sign. Missing plain variables become empty. Nested/alternative
expressions are rejected. Env files use one `NAME=VALUE` per line, optional
`export`, single-quoted literals, JSON-style double-quoted escapes, or unquoted
values with optional ` # comment`; multiline values and quoted trailing comments
are unsupported. Dollars not beginning a variable, such as `$5`, `$!` or a
trailing `$`, remain literal. Resolved `config` output escapes literal dollars
as `$$` in all string values, including commands, environment, build arguments
and paths, so exporting and reloading does not expand them again. Output can
contain secrets; `config -q`
validates without printing values, and `config --services` lists service keys.
Configuration validation never opens the Docker store or launches a Session.

`up` requires `-d` or `--wait` (which implies detached mode). `--wait` waits for
selected services to be running/healthy, or required completion jobs to exit 0.
`--wait-timeout SECONDS` bounds readiness/dependency waits after preparation
(default 60 s); VM startup and transport operations retain their own bounds.
`--no-deps` skips dependency selection and conditions. It reuses unchanged containers and replaces only
selected services whose resolved runtime configuration or local image ID changed.
`--force-recreate` replaces every selected member; `--no-recreate` keeps existing
members even after changes. These flags conflict. `up -t/--timeout` controls
replacement stop grace (default 10 seconds). `--no-deps` omits dependencies.
`up SERVICE...` otherwise includes dependencies; `pull`, `start`, `stop`,
`logs`, and `ps` select only the named services, or all services when omitted.
`start` reports an already-observed nonzero exit as failure, including failed
guest initialization. A successfully completed task may return `exited` with
code 0. It does not wait for subsequent workload exits; use `up --wait` for
readiness rather than treating `start` as a liveness monitor.
`ps -a` includes stopped containers and `-q` prints full IDs. `logs -f` follows
selected services concurrently, prefixing output by service; streams are not
timestamp-merged. `exec` defaults to interactive TTY; use `-T` for scripts and
`--interactive=false` to close stdin. Guest exec exit status is preserved.
`stop` and `down` accept `-t/--timeout SECONDS`; omission uses recorded service grace.

Project mutations use a private per-project lock and persisted ownership, not
container-name prefixes. `down` removes only project members and the owned
default network, never same-named ordinary resources or host bind sources.
Removed service definitions remain orphans until `down --remove-orphans`.
Images and managed volumes are retained by ordinary `down`. Explicit `down -v`
also deletes owned named volumes declared in the current file and container
anonymous volumes. Undeclared historical volumes, external volumes and host bind
sources are never deleted; `--remove-orphans` does not expand named-volume scope.
Current declarations must match recorded project/key ownership; existing
unowned or foreign-owned directories are refused rather than deleted. Any
remaining container reference, including a stopped
ordinary container, blocks named-volume deletion. Ownership publication failure
can leave an unowned directory; retry never automatically adopts or deletes it.
Owned-volume records bind the source device/inode; replacing a volume directory
or substituting a symlink refuses reuse/deletion instead of trusting its name.

Replacement builds/pulls and candidate admission finish before old services are
stopped. Replacements retain named volumes and inherited image anonymous mounts,
but discard old container writable uppers. Candidates persist as unstarted
pending records; direct `start` refuses them. Retry discards pending candidates
while the old record exists, or completes promotion if old removal already
committed. Failed multi-service operations are not rolled back: inspect
`ps -a`/`logs` (ordinary `pvisor ps -a` also shows pending records), retry
`up -d`, or clean up with `down`. Startup failure after replacement does not
restore the old writable upper. An attached foreign/orphan container blocks
network deletion.

Unknown fields/options fail instead of being ignored, except `x-*` extension
fields and obsolete top-level `version`. YAML anchors, aliases and `<<` mapping
merges are resolved before interpolation and field validation. Explicit keys win;
in merge sequences earlier mappings win over later ones. Merges are shallow
(use a separate anchor for a nested mapping such as `environment`). This is not
multiple-file Compose merging, `extends`, or support for custom YAML tags.
Explicit anonymous mount syntax,
remote/inline build contexts, build secrets/SSH/cache mounts, nonlocal volume
drivers/options, custom/external/multiple networks, long-form ports/mounts,
dependency `restart`/`required` options, profiles, scaling, multiple-file merging,
secrets/config objects, staged binds and attached `up` are not implemented.
VM/platform and networking limits are the same as `run`.

Validation: `mise run test -- pvisor-cli -- -E 'binary(compose_cli)'`
checks frontend contracts without a VM. Runtime project ownership/configuration
tests run with `mise run test -- pvisor -- -E 'test(docker::compose)'`.

The real Redis + migration + Python HTTP acceptance boots independent VMs and
checks conditional startup, service DNS, published HTTP, read-only/rw file binds,
live host-file updates, persistent health failure/recovery, timed-out probe
cleanup, generation fencing, data retention and failed-migration admission:

```bash
PVISOR_DOCKER_TEST_IMAGE=alpine:3.20 \
PVISOR_TEST_LIBRARY_DIR=/absolute/firmware/directory \
mise run test -- pvisor-cli -- \
  -E 'binary(docker_cli) & test(compose_native_health_dependencies_and_file_binds)' \
  --run-ignored only --success-output final
```

It pulls `python:3.12-alpine` and `redis:7-alpine` by default; use
`PVISOR_COMPOSE_TEST_PYTHON` / `PVISOR_COMPOSE_TEST_REDIS` to select pinned native
references. The success report includes actual manifest digests.
`PVISOR_COMPOSE_ACCEPTANCE_REPORT` optionally writes that JSON to an existing
parent directory. Platform/firmware failures fail this gate, never silently skip.

The additional `compose_native_command_overrides_and_yaml_fragments` test builds
an image with multi-argument ENTRYPOINT and CMD, boots seven services from YAML
fragments, and checks actual guest argv output for inheritance, empty overrides,
replacement, literal dollars and empty arguments. Run all native Compose gates
with the same environment and `-E 'binary(docker_cli) & test(compose_native_)'`.
`compose_native_file_bind_restart_and_started_dependencies` also checks short
and long `service_started` dependencies with fast-completing jobs, repeated
same-container file-bind restarts, retained writable uppers, read-only/rw
enforcement after restart, and nonzero `start` status for a conflicting internal
mountpoint.

Additional native edge cases live in
`../../tests/spec/docker-compose/regression/compose_edge_cases.rs`:

| Case | Assertions |
| --- | --- |
| [`compose_native_gnu_atomic_replacement_preserves_virtual_permissions`](../../tests/spec/docker-compose/regression/compose_edge_cases.rs#L106) | Linux real GNU sed/cp preserve guest UID/GID/mode across atomic replacement on rootfs and managed volume; `PVISOR_COMPOSE_TEST_GNU` selects a GNU-tool image (default Debian bookworm-slim) |
| [`compose_native_rootfs_symlink_ownership_survives_restart_without_changing_target`](../../tests/spec/docker-compose/regression/compose_edge_cases.rs#L138) | Linux rootfs lower/upper symlink `lchown`, unchanged managed-volume target ownership, and retained link identity/data across same-container restart |
| `compose_native_nonroot_unix_socket_and_boot_hostname_survive_restart` | Rootfs AF_UNIX bind/health as UID 65534, socket identity/umask and cross-user denial, unique non-loopback boot hostname, generated-hosts refresh across restart |
| `compose_native_nonroot_atomic_file_replacement_and_missing_source_recovery` | UID 65534 health/exec identity, cwd/env, ro/rw authority, old inode after atomic host replacement, new inode on restart, deleted-source failure and retry without replacing the container |
| `compose_native_failed_completion_job_recovers_without_rerunning_success` | Exit 17 blocks the dependent, fixing input retries the same job container, successful jobs are reused across repeated up and dependent restart |
| `compose_native_unhealthy_dependency_recovers_and_no_recreate_keeps_effective_health` | Health failure blocks startup without killing the dependency, owner observes recovery, no-recreate keeps actual health/env rather than applying desired-only changes |
| `compose_native_concurrent_up_and_failed_replacement_preserve_old_members` | Concurrent frontend convergence, candidate admission before old-member teardown, failed admission retains old generations/uppers, retry cleans pending candidates and selectively replaces members |

They use isolated temporary container stores and the same native fixture/firmware
environment as the gates above. Run just these cases with
`mise run test -- pvisor-cli -- -E 'binary(docker_cli) & test(compose_edge_cases::)' --run-ignored only --success-output final --no-fail-fast`.
They are assertions of the intended contracts, not expected-failure exceptions;
a failure should retain its diagnostic and be investigated rather than skipped.

Real WordPress/MariaDB, Gitea/PostgreSQL and Nginx/Grafana HTTP/API and
down/up persistence checks are available separately in
[`examples/pvisor/08-compose-apps`](../../examples/pvisor/08-compose-apps/README.md).
Their default socket paths are tested without the historical tmpfs workaround;
original upstream Compose compatibility and adapted deployment outcomes remain
separate in the recorded results.

### Staged container binds (Linux only)

`run -v HOST:GUEST:stage` is a pVisor extension to the limited Docker-style
profile. It requires an existing explicit host directory (`./project` or an
absolute path), with a copy-on-write view mounted at the absolute guest target.
It does not stage the image rootfs. Existing `:ro`, `:rw`, named-volume and
anonymous-volume behavior remains unchanged; `stage` cannot be used on managed
volumes or combined with `ro`/`rw`. `spawn` is unchanged.

For an existing `./project`, run to completion, preview, keep one subtree and
then discard the rest:

```bash
pvisor run --name edit -v ./project:/workspace:stage alpine:3.20 \
  sh -c 'mkdir -p /workspace/src; echo kept > /workspace/src/staged.txt; echo discarded > /workspace/scratch.txt'
pvisor review edit --diff
pvisor apply edit --path src --dry-run --diff
pvisor apply edit --path src
pvisor drop edit
pvisor rm edit
```

`review`, `apply` and `drop` accept the instance name or ID. `--mount` is an
exact absolute guest-target selector, not a host path or prefix. Omit it only
when the instance has exactly one staged bind. With existing, disjoint
`./project` and `./notes` directories:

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

Without `--mount`, paths and `last` retain Session semantics. Bare IDs fall back to
container selection only after runtime discovery confirms that no Session matches.
Corrupt records/indexes, duplicate Session IDs and discovery errors refuse fallback;
explicit `--mount` selects the container namespace without that Session lookup.

Apply paths/globs are relative to the selected host source: `--path src` means
`HOST/src`, not `/workspace/src`. Authority is bound to that source and launch
generation; container rootfs writes are never applied to host `/`, and
`apply --rootfs` is refused for staged binds. Ordinary binds and volumes cannot
be selected with `--mount` for review/apply/drop.

Admission is conservative: any staged bind forbids direct-writable mounts,
even with apparently disjoint paths; disjoint read-only mounts are allowed.
Overlapping guest targets or canonical host sources involving a staged bind are
rejected. A staged host source of `/`, including an alias with the same filesystem
identity, is rejected. `--rm` conflicts with staged binds.

Live instances refuse review/apply/drop. `stop` retains stages without accepting
or discarding them. Before `start` can create a new generation, resolve all
remaining changes on every staged bind by apply/drop. Removal is explicit;
pending apply ledgers or unknown completion/recovery evidence block cleanup,
including force removal. Preserve evidence and reconcile failures first.
Partial apply leaves the unselected changes staged; drop never undoes accepted
host writes. There is no automatic test run, atomic multi-file writeback or
external-side-effect rollback. The full command contract is in the
[CLI reference](../../docs/src/en/reference/cli.md#container-staged-binds).

### Container terminals and storage

TTY allocation defaults `TERM` to `xterm` when no image/container or explicit
value is present; explicit values, empty values and unsets retain precedence.
Exec terminal defaults do not change the container environment.
TTY allocation supports initial terminal dimensions; live resizing and detach
key sequences are not implemented. stdout/stderr retain separate log streams
without a merged timestamp ordering or `--since`/`--tail` filtering. Current
human-readable list output is a pVisor rendering; scripts should use the
implemented quiet or explicit format options. Read the supported profile rather than assuming
that every flag of a registered Docker command is available.

P0 compatibility contracts run with
`mise run test -- pvisor pvisor-cli -- -E 'test(docker::) | binary(compose_cli) | binary(docker_cli) | binary(docker_p0_cli)'`.
The four `docker_native_p0_*` cases in `docker_cli` additionally require the native
fixture/firmware above and `--run-ignored only --test-threads 1`. They check bounded
automatic retries, manual-stop suppression/restart persistence, live/stopped
binary copies/read-only enforcement, and Compose graceful signal delivery.

Storage defaults to the current user's local data directory under
`pvisor/docker`. `PVISOR_DOCKER_HOME` selects an isolated store, including for
tests. It must be private to the current user and cannot be a bind-mount source
or ancestor. Images share the [local image store](../../docs/src/en/reference/shared-image-cache.md#local-image-store)
with spawn and the cache server; `PVISOR_IMAGE_STORE` selects it. Without that
override, an explicit Docker home keeps images in its own `images` directory.
New pulls and builds use that image store's `image-pack-v1`: compressed directory
indexes and shared seekable-Zstd blobs. Small-file frames aggregate bottom-up;
large files group independent 1 MiB frames in blobs. VM reads go through the direct lazy
backend; ordinary reads do not accumulate a second raw disk cache. Full OCI
archives and extracted rootfs trees are temporary import/build inputs, except
explicit `--output` exports and live cold imports. On Linux x86-64 a cold
`run` can start from the verified extracted image while a separate process
publishes it. The container and its live forks keep that lower in the Docker
home until their removal. An explicit `pull` waits for durable publication. Original configurations remain under the image store's `configs`.
Directory-based records are supported and are not automatically removed.
Pool revisions remain pinned in container records across tag replacement/removal.
Short and fully qualified Docker Hub references address the same catalog tag.
Replacing or removing it through any alias affects that one identity; existing
containers and distinct tags retain their pinned revisions.
Writable filesystem/S3 cache preparation uses `PVISOR_IMAGE_STORE` as the parent of scoped
`staging/.import-*` directories, removed after success or error. No raw OCI
directory is retained. `SSL_CERT_FILE` can supply a host registry CA bundle.
Socket clients and the VM bridge require protocol V2; unsupported peers fail
without automatic downgrade, even when connection reuse is disabled.

Storage writes Image Pack V1 and still reads pinned prerelease V2 handles. To
replace unsupported raw/paged handles, re-pull the image and recreate pinned
containers. Source data is never automatically deleted.
Arbitrary xattrs are rejected because the current pool format cannot preserve
them. Cold random reads may decode up to a 1 MiB chunk; mmap uses ordinary guest
page caching, with no new DAX path or measured performance claim. See the
[runtime storage contract](../pvisor/README.md#independent-container-vm-lifecycle).
Per-generation control sockets live below an owned `0700`
`/tmp/pvisor-docker-UID` directory, keeping macOS Unix socket paths short.

## Prepared VM rootfs

Use the Rust SDK's `SnapshotStore::prepare_rootfs` to copy and verify a
quiescent source and commit its persistent pin. Keep the store independent of
the source, outside guest-visible or writable paths and private Host authority.
Use the returned base's `reference().id` for `ID`.

`pvisor spawn --vm --rootfs-base-store STORE --rootfs-base ID -- COMMAND` opens that
catalog entry in the ordinary Session owner, before default host rootfs or
OCI preparation. Both options are required together and conflict with `--rootfs`,
configured image sources, host/container execution and JSON `--spec`. TOML can
use `[vm.prepared_rootfs]` with `store` and `base = { id = "..." }`; omission
keeps prepared-rootfs selection disabled. Sessions persist the canonical selector and exact root path;
future owners must authenticate both rather than trust the path alone.

Warm opens verify the small record/seal and marker, then retain a GC lease in the
executor and native child; they do not reimport or fully hash the tree. Durable
catalog pins also preserve stopped Sessions after the preparer exits. Rootfs ownership
does not snapshot the workspace, promote OCI/lazy paths, or enable the default-off
lower-data/local-FLUSH experiments. Native execution checkpoint capture and
restore are unsupported for this source: the capability and Session admission report
that limit before capture, and no capture binding is installed. Workspace logical
checkpoints retain their independent behavior. See the runtime README for the
ownership and platform limits.

Successful owner process-tree cleanup is idempotent. On Linux the Session owner
is a subreaper before the workload starts. Its watchdog discovers descendants at
cleanup rather than scanning `/proc` while the workload runs. It uses pidfds,
observes stopped forkers before rescanning, and reaps adopted descendants.
The frontend reaps its own owner child. After
Execution terminal publication, the owner allows the existing bounded RAM/macFUSE
cleanup window before escalating. macOS keeps
birth-identity checks, polling and its existing limitations for missed reparented
orphans. These paths require platform-specific integration coverage.

## Prepared VM workspace

An explicit prepared workspace reads one fixed, owned generation while retaining
the live caller workspace as the apply destination. Prepare a quiescent source
before the Run using the Rust SDK's `SnapshotStore::prepare_workspace`. Use the
returned base's `reference().id` for `WORKSPACE_ID`.

```bash
pvisor spawn --vm --rootfs-base-store /opt/rootfs-bases --rootfs-base ROOTFS_ID \
  --workspace-base-store /opt/workspace-bases --workspace-base WORKSPACE_ID -- /bin/sh
```

A rootfs catalog record cannot substitute
for a workspace record. Preparation copies a quiescent source once; warm Runs
authenticate the catalog and seal without reimporting the source or auditing the
whole tree. The private store and generation must remain externally unmodified.

Run options require the workspace pair together. TOML uses
`[overlayfs.prepared_workspace]` with `store` and `base = { id = "..." }`.
`PreparedBase` is the common selector DTO; the existing `PreparedRootfs` Rust name
and `vm.prepared_rootfs` JSON/TOML representation remain compatible. A conflicting
CLI/config workspace selector fails. Sessions persist its canonical store/id for
independent later owners; serialized fields do not carry leases or ownership.

The first supported path requires a native VM, an authenticated prepared rootfs,
independent rootfs/workspace stores, one lower and fresh stage backing. It rejects
JSON `--spec`, host/container execution, staged compose layers, additional shares,
custom guest workspace positions, workspace checkpoint fork, and native execution
restore. The default live
workspace path is preserved inside the guest. Stores must be disjoint from that
live target, stage, root share, mutable VM backing, recording output and any
guest-visible sources, including canonical symlink aliases. Existing stage or
Run metadata is not permission to reopen or overwrite a previous Session.

The Session owner reopens the workspace-purpose catalog and passes its
typed lease with the exact prepared-rootfs `Arc<VmExecutor>` to the runtime. Fresh
upper/compact-journal creation occurs under the Run lease. The native child
independently authenticates the physical seal and holds its own lease; it does
not recheck catalog purpose. Completion/cancellation notifications retain their
pre-teardown timing through a read-only runtime executor-output observer.

Reads use the selected generation even when live files change. Staged mutations
retain that generation as their baseline; manual apply targets the live workspace
and keeps normal content-conflict detection. Immutable lower does not mean the
live apply target is protected. No new VM cache, writeback or DAX setting is
enabled by this selector. Default Runs retain their existing live-workspace
semantics. These interface changes do not establish a performance result.

## Source layout

- `src/cli/`: Session commands, typed owner bootstrap, per-Session discovery,
  safe Agent presets, terminal adapters and output rendering.
- `src/cli/features.rs`: runtime feature listing frontend; registry/settings
  remain in `pvisor::features`.
- `src/companions.rs`: trusted same-installation companion discovery/dispatch.
- `src/api.rs`: uniform process-entry contracts; implementations live in
  `src/application.rs`.
- `src/replay.rs`: replay argument parsing and managed-run frontend;
  the independent replay engine remains in `pvisor-replay`.
- `src/bin/`: executable entry points.
- `tests/`: executable/frontend integration tests, including tests that combine
  runtime APIs with command execution. Runtime-only tests remain in `pvisor`.

Normal startup, prepared JSON specs and restored Sessions share one private
configuration-to-builder adapter for storage, network, Gateway and the resolved
control socket. Each entry still owns executor/stage preparation, recording
admission and resource lifetimes. Prepared specs remain host-only; restored
execution retains its existing network restrictions. Sharing field assembly
does not grant additional restore or checkpoint capabilities.

Safe Agent presets construct typed `RunArgs` overrides; they do not generate argv
or re-enter Clap. Presets and explicit CLI options use the same merge rules, with
explicit options applied last. Intermediate preset layers are not independently
validated as complete configurations. The documented standalone `--clear-pass-env`
option and existing shell/OpenAI grants remain compatible.

The runtime README retains detailed execution, control, storage, service and
platform limits. Its command examples refer to these installed frontends.

## Build and validation

`gateway` forwards to `pvisor/gateway`; default builds keep Gateway optional.
Use `mise run test -- pvisor-cli` for application tests and `mise run test -- pvisor` for
runtime tests. Native VM and ignored environment-dependent gates retain their
existing prerequisites; compile checks are not real-guest validation.
`api_boundary` guards the single public module, declaration-only API and private
implementation methods. `api_contract` checks the process contracts through the
installed binary entries. Private parser/state tests stay inside the library;
Docker and Compose executable regressions retain their feature-owned targets.
Production builds deny Clippy's `unwrap_used` and `expect_used`; test assertions
may still use them. Run `mise run test-doc -- pvisor-cli` for API doctests and
`RUSTDOCFLAGS='-D warnings' mise exec -- cargo doc --locked --no-deps -p pvisor-cli`
for strict public documentation checks.

`command_extensions` checks executable help and dispatch. Select it with
`mise run test -- pvisor-cli -- --test command_extensions`.

`mise run test-isolation` checks prerequisites, then delegates building,
discovery and execution to one native nextest run. Its `rootless` profile selects
`rootless_local`, `run_config_cli` and `prepared_rootfs_cli`. Missing Linux
namespaces or writable FUSE access fail before the build. These tests also fail
when run directly without those capabilities.

Run `mise run test-macos-fuse` on a Mac with working macFUSE. It checks
prerequisites and selects the ignored mount-dependent tests through the
`macos-fuse` nextest profile. The Seatbelt-only test runs by default.
Hosted macOS CI does not supply real macFUSE coverage. See the
[test architecture](../../tests/README.md#capability-gates-and-coverage)
for capability gates and coverage boundaries.

Interactive apply acceptance treats PTY output as a byte stream: picker checks
wait for complete candidate rows, and preview/restoration checks wait for complete
lines. The same nine interaction modes also run with one-byte reads, retaining
exclusion, conflict, writeback and exact saved-terminal-state assertions.

The pool-startup cancellation integration test reserves nextest's test-thread
slots while it runs. Concurrent cold execution of copied Mach-O binaries can
stall before `main` on macOS and consume its five-second resolver readiness
budget.

The `rootless_local` nested-stage/backing-visibility regression also reserves all
nextest slots, across test binaries. Its checkout-local fixture temporarily
creates real FUSE mounts in the host mount namespace. When CI checks out beneath
HOME, a concurrent safe Session staging that HOME would inherit those mounts and
correctly reject unsupported nested mounts. Its fixture variants run sequentially
within the test.
Use nextest (including `mise run test`) for this scheduling guarantee; direct
libtest execution must be serialized with `--test-threads=1`, with no concurrent
test binaries or independent test runners sharing the host mount namespace.

Native OCI Sessions use `spawn --executor container`. `runc` launches the
workload directly; the host Session owns the staged workspace, cooperative
network proxy and completion. `--container-pvisor-binary` is accepted for
compatibility but ignored. This does not change Docker-style `run`, which
continues to launch a VM. CLI regressions cover direct argv and captured
streams, nonzero workload exits, and host deadline cleanup of the runtime.
The native regression uses real `runc`, rootless namespaces, FUSE and a static
C compiler; it checks PID 1, the local OverlayNet proxy and stage/review/apply
without obtaining an image or reaching an external service:

```bash
mise run test -- pvisor-cli -- \
  -E 'test(=runc_direct_workload_uses_host_overlay_and_proxy)' --run-ignored only
```

The ignored `minimal_guest_without_dev_repeatedly_reaches_ready_with_captured_stdio`
Session test needs KVM, a static C compiler and (for GNU builds)
`PVISOR_TEST_LIBRARY_DIR` pointing to local firmware. It boots an image containing
only a static Ready executable ten times each with one and two vCPUs, checks
unique Ready output and zero exit, and keeps every execution's logs on failure.
It covers PID 1's pre-Rust standard-stream repair when the image has no `/dev`.
Native Session tests pin an immutable CLI copy for each test thread. Its temporary
directory is removed when that thread exits normally; a process-static temporary
directory would never be destructed and would leak one executable per test
process. A regression checks removal after joining the owning thread. Abrupt
process death can still leave temporary evidence and is not claimed cleaned.

The ignored `native_stage_preserves_device_and_inode_across_ancestor_copy_up`
stage CLI test requires Linux x86_64/KVM and `/usr/bin/python3`. It stages a
write beneath the checkout's mount and checks pathname/open-FD device and inode
identity across mutable-backing metadata expiry, as well as unchanged host files.
Use `PVISOR_TEST_LIBRARY_DIR` for a GNU executable's local firmware;
`PVISOR_TEST_STAGE_BINARY` optionally selects an independently built CLI, copied
privately by the native stage fixture, for baseline/candidate comparisons:

```bash
PVISOR_TEST_LIBRARY_DIR=/absolute/firmware/directory mise run test -- pvisor-cli -- \
  -E 'test(native_stage_preserves_device_and_inode_across_ancestor_copy_up)' --run-ignored only
```

The Docker native acceptance test uses an isolated store and a native Linux
rootfs containing `sh`, `cat` and `sleep`. On macOS it signs a private binary
copy with the existing Hypervisor entitlement. Run it with local socket and
virtualization access:

```bash
PVISOR_DOCKER_TEST_ROOTFS=/absolute/path/to/rootfs mise run test -- pvisor-cli -- \
  -E 'binary(docker_cli)' --run-ignored only
```

It checks startup failure, exit codes, stdout/stderr, stdin EOF, PTY allocation,
detached lifetime, stop/start persistence, foreground signal forwarding, orphan
reaping and concurrent exec exit routing. A separate ordinary Session VM case checks
the default launch configuration's orphan reaping and exit status.

Set `PVISOR_DOCKER_TEST_IMAGE` to a pinned native Alpine reference to run the
container/build acceptance cases on freshly pulled compressed-pool images;
the fixture asserts a pool binding instead of installing a directory-backed
image. `PVISOR_DOCKER_TEST_ROOTFS` remains required by the separate ordinary Session
case. `PVISOR_DOCKER_TEST_BINARY` can select the static product executable with
embedded firmware, independently of Cargo's dynamic test artifact. It is copied
privately before use; macOS copies retain the existing signing procedure.


## VM-isolated image builds (experimental)

```bash
pvisor build -t app:local --network=none .
pvisor run --rm app:local
pvisor build -f Dockerfile -t app:local --build-arg VERSION=1 \
  --output type=oci,dest=app.oci.tar .
pvisor build --no-cache -t app:local .
pvisor builder prune
pvisor builder prune --all --force --filter until=24h --keep-storage 2GB
```

`build` reuses the image catalog, OverlayCore and the container VM launch path.
Every `RUN` executes in a fresh native VM as the host's ordinary user, with only
its private rootfs overlay writable. The build context is captured without
following symlinks; it is copied by `COPY`, never mounted into a RUN VM. No host
shell, Docker socket, host bind mount or privileged build mode is exposed.
The frontend owns each VMM through a private pipe; timeout/error reaps it, and
frontend death closes the pipe and terminates it. A stage's filesystem persists
between RUNs; guest processes do not. `--network=none` omits the NIC. The default
network retains the existing public IPv4 TCP/DNS restrictions.

The Dockerfile subset includes `FROM`/`AS`, completed-stage `COPY --from`,
`RUN` (shell/JSON), local `COPY` (JSON, globs, numeric `--chown`, octal `--chmod`),
`ARG`, `ENV`, `WORKDIR`, `USER`, `CMD`, `ENTRYPOINT`, `SHELL`, `LABEL`, `EXPOSE`,
`VOLUME` metadata, `STOPSIGNAL` and `HEALTHCHECK`. `.dockerignore`, negation and Dockerfile-specific
ignore files are supported. ARG values are not persisted as image environment;
explicit `--build-arg NAME` forwards only that host variable. Build arguments
are not secret storage. Simple `$NAME`/`${NAME}` expansion is supported.

Each finished stage becomes one flattened OCI layer with guest ownership/mode,
symlinks, hardlinks and merged deletions preserved. Successful `RUN` instructions
write persistent filesystem/configuration checkpoints. An unchanged build prints
`Using cache` for each reused RUN and does not launch its VM. Keys include the
native base manifest digest, instruction prefix, in-scope ARG values, selected
COPY paths/content/modes/symlinks/hardlinks, resource/network/time settings, and
the content digest of preceding RUN results. Unrelated context files and file
mtime changes alone do not invalidate a selected COPY; copying `.` naturally
includes the Dockerfile unless ignored. COPY and metadata instructions still
execute locally; their effects participate in subsequent RUN keys.
`--pull` resolves bases before checking RUN cache. `--no-cache` bypasses reads
but still refreshes successful checkpoints. Failed RUNs never enter the cache;
successful prefixes remain reusable. Cache blobs are verified before restoring.
Network resources are not polled on a cache hit: use `--no-cache` when external
dependencies must be refreshed. Build arguments are persisted in local cache
records and must not contain secrets.

Checkpoints live in `PVISOR_DOCKER_HOME/build-cache-v1`, independently of published
image data. Identical concurrent RUNs share a per-key lock and result. A shared
lease protects checkpoints through final publication. Sealed layers are reused
when only image metadata changes, avoiding a second full filesystem export.
Cache storage still uses flattened layers rather than incremental layers; cold
builds pay checkpoint export/import and warm builds pay blob verification/import.
No remote cache, cache mounts or automatic storage quota is implemented.

`pvisor builder prune` follows Docker's builder command layout. It prompts unless
`-f`/`--force` is supplied; noninteractive calls require that flag. By default it
removes dangling checkpoints (configuration IDs absent from the image catalog);
`-a`/`--all` also removes checkpoints matching published images, never the images
themselves. It waits for active builds to finish, so live checkpoints are not
deleted. `--filter until=24h` selects records unused for at least that duration;
integer `ms`, `s`, `m`, and `h` durations are supported, not timestamps or compound
durations. Repeated filters require all age conditions to hold. `--keep-storage`
evicts least recently used eligible records until total logical cache bytes are
at most the target (integer bytes or decimal KB/MB/GB); protected or age-filtered
records can leave usage above it. The report counts logical file bytes, not
guaranteed filesystem free space. Repeated prune is safe. This command does not
prune containers, volumes, image pool content, abandoned build workspaces, or
the shared image cache service.

Tags are published after the shared content and immutable index are committed. A failed
step leaves existing tags unchanged. OCI output must name a new file and contains
only the standard layout/config/manifest/layer blobs, not the private rootfs.
Builds and instances share `PVISOR_DOCKER_HOME`; temporary builds do not appear in
`ps` and are removed on ordinary failure/success. Abrupt frontend death can leave
an unpublished temporary build directory.

This is a bounded Docker build profile, not full BuildKit compatibility. Remote
or stdin contexts, `ADD`, `ONBUILD`, heredocs, RUN mounts, secrets/SSH/cache mounts,
external-image `COPY --from`, named COPY owners, extended variable substitutions,
foreign architectures, device nodes and file capabilities are rejected. Source
paths traversing a symlink are rejected; copied symlinks remain symlinks. There
are no registry push, Docker archive output, remote cache or multi-platform
builds. Native acceptance must be recorded separately for Apple Silicon/HVF and
Linux/KVM. Rootless Linux preserves default guest-root symlink owners
in OCI output without host chown; non-root symlink owners are rejected when the
host cannot represent them. Guest-visible symlink-owner virtualization is not
claimed by this build profile.

## Same-host peer networks

The container network CLI follows Docker's network names and IPv4 options:

```bash
pvisor network create --subnet 172.20.0.0/24 dev
pvisor run -d --name web --network dev --ip 172.20.0.11 \
  python:3.12-alpine python -m http.server 8000
pvisor run --rm --network dev alpine:3.20 wget -qO- http://web:8000/
pvisor network ls
pvisor network inspect dev
pvisor stop web
pvisor rm web
pvisor network rm dev
```

`run --network` (alias `--net`) selects `bridge` by default, `none` for no NIC,
or an existing network name/unique ID prefix. The former `--peer-network` and
`--peer-address` options are rejected. The default bridge is a shared
`172.17.0.0/24` network; it supports IP-address communication without container
name DNS. User-defined networks provide live container-name DNS. A service bound
only to guest loopback is not reachable from another container. Port publication
is needed only for host access, not for member-to-member traffic.

`network create` accepts `-d/--driver bridge`, `--subnet` and `--gateway`.
Only canonical IPv4 /24 subnets in RFC1918 or `192.0.2.0/24` are supported.
Omitting the subnet allocates a free /24 from `172.18.0.0`–`172.31.255.0`.
Gateway defaults to the first host. Existing networks in this store cannot overlap.
`run --ip` requires a user-defined network and a non-gateway host address in its
subnet. Without it, an address is allocated under the catalog lock. Addresses
remain reserved across stop/start and are released by container removal.
Network names follow container-name syntax (1–128 ASCII letters/digits and
`_`, `.`, `-`, starting with a letter/digit). Container DNS labels are at most
63 bytes and must be unique on a network ignoring case. Network definitions and reservations are scoped to
`PVISOR_DOCKER_HOME`, persisted in that store and survive CLI restarts.

`network ls` supports `-q/--quiet`, `--no-trunc` and alias `list`.
`network inspect NAME...` emits Docker-style JSON including IPAM and attached
container addresses. This is a supported CLI subset, not Docker Engine API
compatibility. `network rm NAME...` (alias `remove`) refuses built-ins and any
container attachments, including stopped containers. Its `-f/--force` only
ignores missing networks and never disconnects containers.

Each logical bridge uses direct Unix sockets with independent peer send budgets;
no host bridge or packet broker is created. The catalog lock is used only for
network configuration and address reservation. IPv4 TCP, UDP, ICMP and targeted
ARP are supported between members. External traffic retains ordinary TCP/DNS
egress. MTU is 1500. IPv6, non-/24 subnets, host/container modes, multiple network
attachments, `network connect/disconnect`, DNS aliases, general broadcast/multicast
and IPv4 fragments are unsupported and rejected/dropped explicitly.

Native Session `spawn --config` and embedded callers retain explicit
`[overlaynet.peers]`/`PeerNetworkSettings` for low-level user-private groups,
independently of the container store catalog. See the
[runtime contract](../pvisor/README.md#explicit-same-host-vm-peer-networks).

The Session owner calls `VmExecutor::prepare_process()` after self-exec and environment
restoration, before creating Tokio threads. Linux can then grow its high-FD table
while it is unshared. The temporary descriptors are closed immediately; no existing
FD, reserved runner destination or resource limit changes. Preparation failure is
nonfatal so a low descriptor limit does not disable host Sessions. A failed later VM
FD duplication retains its normal error. Other platforms keep their existing path.

## Optional ephemeral Session stages

For disposable sessions that do not need apply or checkpoint/restart recovery:

```bash
pvisor spawn --stage /path/to/fresh-stage --stage-durability ephemeral -- COMMAND
```

The equivalent configuration is `[overlayfs] durability = "ephemeral"`.
The default remains `checkpoint`; `strict` remains available. Ephemeral completion
retains ordinary output and validates observations, but omits the automatic
upper/preimage tree sync. It publishes a volatile marker instead of a durable
seal. Apply (including auto-apply), logical/execution checkpoints, and reuse
for another Execution are unsupported. Read-only inspection does not certify
post-crash output. Use a new stage for each session.

Guest fsync, normal writes, preimage hashing, audit/Session metadata persistence and
RAM offload writeback are unchanged. This is a stage completion option, not a
global persistence-off switch. Any comparison must disclose the reduced stage
guarantee and use the same binary/input for the two durability settings; no
performance or cross-runtime fairness claim follows from enabling it.

To also omit execution-time observations used for apply/recovery:

```bash
pvisor spawn --stage /path/to/fresh-stage --stage-durability ephemeral \
  --stage-recording off -- COMMAND
```

`--stage-recording on|off` defaults to `on`; `off` requires `ephemeral`, including
when settings come from TOML. The equivalent config is `[overlayfs]` with
`durability = "ephemeral"` and `recording = "off"`. This skips per-file journals
and their fingerprints, not ordinary writes, explicit fsync, image integrity
checks, execution results or audit logs. Outputs remain inspectable, but cannot
be applied, checkpointed or reused. Existing ephemeral behavior is unchanged
without this additional option. No performance benefit has yet been measured
for recording-off mode.

Network catalog commands report closed-output errors through the normal CLI
error path instead of panicking. A create/remove may already have committed
before its output fails; inspect the catalog before retrying a mutation.

## VM-backed product workflows

Use Docker-compatible `pvisor run` for containers and `pvisor spawn --executor vm`
for Agent Sessions on supported platforms. Virtualization is an execution backend,
not a separate public execution command. These workflows retain their existing
ownership, resource, output and lifecycle contracts.

`PVISOR_GUEST_KERNEL=rust-native` selects the experimental embedded Rust native payload
within the same VM configuration path; it does not select another CLI workflow.
The current kernel lacks named task stdio and therefore rejects ordinary captured
container/Session execution. It never substitutes Linux or bypasses those
contracts; see [`pvisor-kernel`](../../pvisor-kernel/README.md).

Direct rootfs execution is confined to the `pvisor-vm` example `vm_api_case` and
the hardware test driver. Neither is installed as a product command. Windows
builds use `cargo build --locked -p pvisor-cli --bin pvisor`; parser tests use
`mise run test -- pvisor-cli -- --lib --bin pvisor`. Unix runtime dependencies
are excluded; Windows container commands use the native profile below.

Full Unix installations also include `pvisor-replay` for replay and
`pvisor-daemon` for automatic pools and shared services.
Companion dispatch checks trusted adjacent executables. These components,
Session workflows and Windows packaging remain unported. `whp_smoke.exe`
is a test probe; embedded `pvisor-guest` runs inside Linux guests.

### Windows container commands

The native WHP profile supports `pull`, `images`, `rmi`, `run`, `ps`, `exec`,
`logs`, `start`, `stop` and `rm`. It does not use Docker, WSL or a user-managed
Linux VM. Enable Windows Hypervisor Platform and hardware virtualization, then
place matching `libkrunfw.dll` and `pvisor-rootfs.bin.gz` beside `pvisor.exe`.

```powershell
pvisor run -d --name box --cpus 2 -m 512m -w /work alpine sleep 300
pvisor exec -e MESSAGE=hello -w /work box sh -c 'echo "$MESSAGE" > /work/result'
pvisor stop box
pvisor start box
pvisor exec box cat /work/result
pvisor rm -f box
pvisor rmi alpine
```

Run accepts `--name`, `-d`, `--rm`, `-i`, `-t`, `-e`, `--env-file`, `-w`, `-u`,
`--entrypoint`, whole `--cpus` (1–64), and Docker byte/k/m/g memory sizes
(128–65536 MiB). Exec accepts `-i`, `-t`, `-e`, `--env-file`, `-w` and `-u`;
independent execs can run concurrently. Environment files precede explicit
overrides and use the same literal parsing as Unix. A bare absent host variable
removes the inherited image/launch value.

Docker grouped spellings dispatch to the same operations: `container
run/exec/ls/start/stop/rm/logs` and `image pull/ls/rm`. `ls` also accepts `list`
(`container ls` also accepts `ps`), and `rm` also accepts `remove`.
`--net` aliases `--network`; `bridge` is the default and `none` omits the NIC. `run --help`
prints help; `run -h` is reserved/unsupported as on Unix, not a help shortcut.

`ps -a/-q/--no-trunc` uses the same columns, command quoting, status strings and
12-character default IDs as Unix, including quiet mode. Windows retains its
additional `--json` projection. `logs -f` follows the selected owner generation,
drains its final stdout/stderr through auto-removal, and ends when that owner
exits or is replaced. Boot diagnostics and exec output remain separate.

Stop accepts `-s/--signal` (Linux names or numbers) and `-t/--timeout`: default
10 seconds, `-1` waits indefinitely without force-stop, other negative values
fail during parsing. Without `-s`, the pinned image `StopSignal` applies,
defaulting to TERM. Finite waits must fit the monotonic clock; there is no
one-day limit. Batched start/stop/rm/rmi continue after individual errors and
return 1 if any target fails, matching Unix.

Start preserves private Linux filesystem writes and logs without pulling or
reapplying the image. A new owner generation fences old attachments. Unknown
or unconfirmed preparation cannot restart. `rmi -f` untags in-use images without
deleting container data; blob garbage collection is not yet provided.

Use `pvisor image prune-staging` to reclaim temporary downloads and extracted
files left by interrupted local image imports. The command checks each import
lease and leaves active imports, published images and legacy staging directories
in place.

Unix unit-test builds also compile and test the actual Windows argument parser.
This checks command/option spelling and literal values, not native pipe I/O or
WHP execution; those still require the Windows acceptance driver.

The bridge reuses OverlayNet for DNS/IPv4 TCP egress and same-store peer traffic.
It allocates retained addresses in `172.17.0.0/24`; `.1` is the virtual router.
`run -i` and `exec -i` support binary piped stdin and explicit EOF. `-it` uses
a real guest PTY with the initial console dimensions, UTF-8 and Ctrl+C bytes
handled by the guest terminal. Console modes/code pages are restored on return;
guest completion cancels an idle host stdin reader without another keystroke.
Live terminal resizing is not supplied by this frontend.

`-v`, `-p`, custom/host networks, build, Engine/Compose APIs, Sessions and their staged
filesystem workflows are not implemented. These fail explicitly rather than
silently falling back to host execution. See the
[native profile contract](../pvisor-containers/README.md) for ownership and bounds.

See the [platform matrix](../../docs/src/en/reference/platforms.md),
[binary inventory and implementation comparison](../../docs/src/en/reference/platforms.md#binaries)
and [shared real-VM API test driver](../../tests/vm_api_contract.py).

On Linux x86-64, `pvisor container branch SOURCE --offload --names a b`
enables explicit memory management for the two children. At an idle command
boundary, use `pvisor container offload a` and wait for its acknowledgement;
use `pvisor container resume a` before sending the next guest command.
