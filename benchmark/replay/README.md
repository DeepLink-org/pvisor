# Replay benchmark tools

The B-REPLAY [`replay.md`](replay.md) entry measures native trajectory preparation
by the prebuilt `pvisor-replay` CLI. Its Rust/Criterion implementation is separate
from the fixed command workload below: native replay rebuilds Agent context and
can continue inference; command replay never calls a model or reconstructs that
context. The benchmark always passes `--prepare-only`, so neither tools nor
inference run.

## Native preparation (B-REPLAY)

`benchmark/criterion/src/replay/mod.rs` supplies
`pub fn register(&mut criterion::Criterion)` for the shared standalone benchmark
binary. Dependencies are `criterion = "=0.7.0"`, `anyhow`, `serde_json`,
`sha2 = "0.10"` and `libc`; contract tests additionally use `tempfile`.
The seven task-0 fixtures, reset hooks and native-prefix/result/workspace checks
are implemented in Rust. No Python is invoked. `workload.py` is not part of this
benchmark and is not changed by the migration.

The shared entry sets `PVISOR_BENCH_FAMILY=replay`,
`PVISOR_BENCH_ENTRY=replay/replay.md`, `PVISOR_BENCH_BINARY` to a prebuilt native
replay CLI, and `PVISOR_BENCH_OUTPUT` to a **fresh**, nonexisting evidence directory.
For direct use of the standalone crate after building the product binary:

```sh
cargo build --locked -p pvisor-cli --bin pvisor-replay
PVISOR_BENCH_FAMILY=replay \
PVISOR_BENCH_ENTRY=replay/replay.md \
PVISOR_BENCH_BINARY="$PWD/target/debug/pvisor-replay" \
PVISOR_BENCH_OUTPUT="$PWD/benchmark/replay/.data/criterion-new" \
  cargo run --release --manifest-path benchmark/criterion/Cargo.toml -- --bench
```

Use release product binaries for actual cost measurements; the debug build
above is sufficient for fidelity smoke checks. Criterion calibration, warmup
and measurement can invoke the CLI many times, so this is not a cheap smoke.
The module uses 60 Flat statistical samples, not the former zero-warmup,
60-command protocol. It retains every operation, including the independent
preflight, calibration, failures and slow values, with raw outputs and audits.
Only direct command invocation is timed; Rust setup, checks and archival are
excluded. A new Criterion cohort must not be merged with old Python or
hyperfine results or published through their historical bindings.

Use the shared registry and Criterion launcher for this experiment.

Contract tests run through the standalone crate's `cargo nextest` runner:

```sh
cargo nextest run --manifest-path benchmark/criterion/Cargo.toml -E 'test(replay::tests::)'
# Bounded native smoke: exactly one prepare-only invocation per adapter.
PVISOR_REPLAY_TEST_BINARY="$PWD/target/debug/pvisor-replay" \
  cargo nextest run --manifest-path benchmark/criterion/Cargo.toml \
  --run-ignored only -E 'test(replay::tests::native_cli_all_seven)'
```

Set `PVISOR_REPLAY_TEST_OUTPUT` to a fresh directory to retain smoke evidence;
otherwise the smoke uses a temporary directory. Contract tests require no
product binary, sandbox, model, agent SDK or full experiment.

## Model-free command workloads (B-SWE-RESIDENT-ENG)

`workload.py` extracts the previously validated experiment's sequential command,
source-outcome and host-side wait semantics into one reusable runner. Both
transports use that runner, initialization, official classification and clock.
It accepts normalized E3-style rounds, not arbitrary native Agent trajectories.
Do not use it as a replacement for the native replay adapters.

No sandbox starts on import or on the default validation invocation:

```sh
python3 benchmark/replay/workload.py --plan plan.json --backend backend.json \
  --output benchmark/replay/.data/new-task
# Explicitly execute ONE task after provisioning and admission:
python3 benchmark/replay/workload.py --plan plan.json --backend backend.json \
  --output benchmark/replay/.data/new-task --execute
```

Outputs must be fresh. Commands are trusted workload code, executed as root in
the sandbox. The caller supplies the prepared image/template, matching initial
commit/dependencies, environment, outer CPU/RAM budget, admission and supervision.
Image/template preparation is outside the clock. Never put credentials in plans.
The runner does not download images, start services, change resource policies,
install global networking, or schedule a batch. No implicit 30-second command
timeout is applied. Use an enclosing finite supervisor; SDK RPC deadlines are
transport limits, not guest tool deadlines. A killed controller may not finish
cleanup; the enclosing supervisor must audit owned resources.

A minimal plan (replace the toy evaluator with the task's official test script
and parser; parser stdout must be a JSON mapping from exact test name to status):

```json
{
  "schema": "command-replay/v1",
  "python": "/usr/bin/python3",
  "initial_check": "test \"$(git rev-parse HEAD)\" = EXPECTED_COMMIT && test -z \"$(git status --porcelain)\"",
  "rounds": [
    {"round": 1, "wait_s": 1.5, "source_outcome": "completed",
     "command": "printf hello", "source_returncode": 0}
  ],
  "official": {
    "command": "./run-official-tests.sh",
    "read_results_command": "python3 parse-official-tests.py",
    "required_tests": ["test_example"]
  }
}
```

`wait_s` is elapsed host waiting after the preceding local tool, not the original
absolute wall-clock timestamp. Null means no known wait. `not_executed` skips the
command but preserves its wait; `timeout` reexecutes without a 30-second deadline
and keeps the source annotation. Nonzero exits and source exit mismatches are
observations, not silently reclassified as infrastructure failure. Outputs are
hashed per step; this is not a guarantee of semantic equivalence. The official
command must include any patch extraction/application and test preparation
required by the evaluator. No task-specific reset or patch substitution is
inferred by this runner.

Both backends fill `/etc/hosts` **only when empty**, then verify localhost lookup
and socket binding with the configured guest Python. An existing broken hosts
file fails preflight; it is not overwritten. This aligns initialization, rather
than optimizing AgentENV. `initial_check` must separately verify the environment.

### Backends

pVisor uses the current container CLI (`run`, `exec`, `rm -f`):

```json
{"kind":"pvisor","binary":"/absolute/path/to/pvisor","image":"prepared-image:tag",
 "vcpus":2,"memory":"8g","cwd":"/app"}
```

To select pVisor's native userspace UKSM-style physical page sharing, add
`"memory_pool":"/absolute/path/to/pool.sock"` to the pVisor backend configuration.
The adapter forwards it to the existing `run --memory-pool` option; it does not
change the sharing algorithm or enable host kernel KSM/UKSM. Omit the field to
retain the existing unshared behavior. The AgentENV backend rejects this field.

Provision a native physical-page pool externally before execution (not a
compressed pool); the socket alone does not select or verify the server mode. Only an absolute socket path is
accepted (`auto` is deliberately rejected to avoid implicit service startup).
The CLI checks connection availability at execution time; validation-only does
not contact the pool. The caller owns pool sizing, connection capacity, its CPU
and memory accounting within the parent budget, and its eventual shutdown after
all clients exit. Task cleanup removes only the task container, never the pool.
The runner does not configure offload, backing compression, or guest-idle handoff.

This is a current-main transport, **not the retired `sweeval_resident` offload
harness**. It does not enable or reproduce historical 50 ms management/backing
compression. Historical validation numbers must not be attributed to this CLI
transport. No product Rust replay, offload or compression code is changed here.

AgentENV is optional; only its transport imports the SDK. Install `e2b==2.5.0`
in a separate environment. The adapter retains the validated single-endpoint
AgentENV routing headers; the SDK's private creation interface is pinned here.

```json
{"kind":"agentenv","endpoint":"http://127.0.0.1:18250","template":"prepared-template",
 "api_key_env":"AGENTENV_API_KEY","vm_timeout_s":18000,"cwd":"/app"}
```

The existing AgentENV service and template determine VM CPU/RAM; this file does
not configure them. Verify those settings and the service/ublk/VM cgroup budget
before admission. API keys come from the named environment variable and are not
written to results. AgentENV is used natively: no pause, resume, snapshot, active
offload or compression calls are added. No AgentENV server source is changed.

### Results and timing

`total_s` starts immediately before creation and ends after deletion returns
(or fails), for **both** transports. Disjoint phases: `create_s`, `initialize_s`,
`replay_s`, `official_s`, `cleanup_s`; `model_wait_s` and `tool_s` are components
of replay. Tool time includes transport/recovery overhead, not just guest CPU.
Queue time is external and is not fabricated as zero. Small persistence costs
are included; phase sums need not equal total exactly.

`execution_completed` requires replay and API cleanup without execution errors;
it is separate from `official.passed`. Internal/collection errors, missing
required tests, parser errors and setup statuses classify as evaluator
infrastructure errors. Complete parsed assertion failures classify as
`tests_failed`, even when the evaluator wrapper exits zero. A shell return code
alone never proves official success. CLI exit 2 means execution/evaluator failure;
ordinary official test failures remain recorded data with CLI exit 0.

`api_deleted` is only transport acknowledgment. **Neither backend claims physical
exit verification**: retain host PID identity, cgroup and mount/workspace audits
from the deployment harness before counting a strict completion or admitting
another task after uncertain cleanup. Partial creation errors remain failures
requiring scoped inspection, never guessed cleanup success. No memory-savings
claim is produced: template caches and shared read-only root pages require a
separate, aligned accounting boundary.

### Validation

```sh
mise run test-py -- discover -s benchmark/tests -p test_workload.py
```

Tests use fake transports and clocks, with no VM, AgentENV service, model call or
benchmark run. Historical single-task localhost validation motivated these
contracts; it is not end-to-end validation of this refactoring or of current main.

### Concurrent controller sampling and wait diagnostics

`resource_sampler.py` and `wait_timing.py` are opt-in B-SWE-RESIDENT-ENG
helpers extracted from the 80-trajectory deployment controller. They do not
change the synchronous single-task runner or the product VM runtime. Both
pVisor and AgentENV controllers can use the same interfaces.

```python
from resource_sampler import ResourceSampler, collect_to_log

async with ResourceSampler(workers=4) as sampler:
    # Each observer awaits a read, then sleeps 0.5s; never queue catch-up reads.
    await sampler.read(
        collect_to_log,
        collect_vm,
        owned_record,
        group_name,
        log_path,
        submitted_monotonic_ns,
        due_monotonic_ns,
    )
    sampler.check()
```

The deployment must verify PID/starttime and cgroup ownership, create fresh
output files, supervise observers, and propagate observer failure. Collection,
JSON serialization and persistence belong in the worker, not the asyncio loop.
Cancel and await each observer **before** stopping its VM; `read()` drains even
on repeated cancellation, and `check()` preserves failures that would otherwise
be hidden by cancellation. Kernel reads cannot be killed by Python: retain a
finite external service guard and independent physical shutdown audit.

`collect_to_log` records queue/read/schedule latency. Its read duration excludes
serialization and persistence; do not interpret it as total worker time.
`measured_wait(backend, seconds, op, call, emit)` timestamps pause worker dispatch,
the full planned sleep, wake lateness and resume dispatch. `call` is the
controller's async, bounded blocking-call adapter. `emit` must be thread-safe
(it is also invoked from workers), include monotonic/wall timestamps, and avoid
blocking the controller. Failed pause does not claim sleep/resume success; the
owner retains responsibility for cleanup on any exception/cancellation.
`monitor_loop` records timer lateness and persists through the sampler.

The historical UKSM controller additionally skipped an offload-only process
scan, keeping STOP/ack/CONT and final audits. That backend is not present in the
current single-task runner; this PR does not enable offload or remove checks
from a current backend. Historical implementation changes are preserved in
`sampling-controller-diagnostic.diff` for review, not as an applicable patch.
The helpers require explicit adoption by a concurrent deployment.

Engineering evidence: `sampling-evidence.json`. These single-run results cover
the combined deployment changes, not an isolated speedup of these extracted
helpers. The AgentENV reference used the old collector. Preparation is excluded;
parent-cgroup usage includes charged services/cache, not proof of external cache
attribution. Original commands, sleeps, admission and deadlines were retained.

```sh
mise run test-py -- discover -s benchmark/tests -p test_resource_sampler.py
mise run test-py -- discover -s benchmark/tests -p test_wait_timing.py
```

## Opening a fixed-cohort density replay window

Use `density_gate.py` at the all-ready barrier for both AgentEnv and pVisor
in a B-SWE-RESIDENT-ENG density comparison. The default policy reclaims
startup file cache once. Set `--cache-policy natural` on both commands and
both backends to measure with the startup cache retained.

The cohort manifest contains `{"cohort":[{"task":"a"},{"task":"b"}]}`.
The deployment controller appends one `{"kind":"prepared","task":"a","t":...}`
event per VM after guest initialization, flushes the journal, and parks the
workers. Use host monotonic seconds throughout. While all workers are parked,
call the shared window entry once and check its exit status:

```sh
gate=benchmark/replay/density_gate.py
common=(--cohort "$cohort" --events "$events" --output "$run_dir/cache-gate")
window_start=$(python3 "$gate" start "${common[@]}" --cgroup "$run_cgroup" --volume "$run_mount") || exit 1
# Wake the parked workers using window_start as their common clock origin.
```

The controller supplies the dedicated cgroup v2 directory containing the VMs
and their helpers, a finite memory limit, zero swap, and the dedicated mounted
experiment filesystem. The supervisor needs permission to write `memory.reclaim`.
Only this entry writes `window_start`. Use a fresh evidence directory for each
arm. After replay, verify the gate before reporting the window:

```sh
python3 "$gate" verify "${common[@]}"
```

The default syncs the experiment filesystem, then writes a clean-file byte
estimate to the run's `memory.reclaim` with `swappiness=0`. Linux can reclaim
part of the request and return `EAGAIN`. The evidence records the outcome,
requested bytes, timing, and before/after counters. A hard error leaves the
window closed. Keep reporting file and total memory throughout replay so pages
brought back by the workload count toward density.

## E3 single-trajectory validation on OpenSandbox

For an opt-in B-SWE-RESIDENT-ENG engineering check, use a non-pooled Kubernetes OpenSandbox deployment with a Kata Firecracker
handler, the Python OpenSandbox synchronous SDK (tested with opensandbox 1.2.1), and a kubectl context that
can read RuntimeClasses and sandbox Pods. The registry must serve the original
prepared OCI manifests used for the AgentENV templates, or the node must have them cached by digest. Save the following
deployment settings as a JSON file, replacing the example values.

```json
{"kind":"opensandbox","endpoint":"https://sandbox.example.org",
 "api_key_env":"OPEN_SANDBOX_API_KEY","kube_context":"benchmark",
 "namespace":"opensandbox","runtime_class":"kata-fc","fc_handler":"kata-fc",
 "registry":"registry.example.org/e3","vm_timeout_s":14400}
```

```sh
python3 benchmark/replay/e3_one.py --archive "$E3_ARCHIVE" --images "$E3_OCI_CATALOG" \
  --trajectory ansible-11c1777d56-s12 --backend deployment.json \
  --execute --output .data/opensandbox-one
```

The archive contains the historical manifest, plans, task bindings and guest
timeout helper. The catalog is the images.json produced by the AgentENV OCI
export. Omit --execute for input verification. This entry runs one selected
trajectory with its original sleeps and records command output, final diff,
Pod identity and API cleanup. The physical VM exit and batch admission audits
belong to the deployment harness.

Set `use_server_proxy` to `true` when the SDK client reaches execd through
the OpenSandbox server. Use a trusted archive: the wrapper and recorded
commands execute inside the guest. The workload requests 2 CPUs and 8 GiB.
Record the actual VM size separately when comparing backends.
