# Guest kernel comparison on KVM

Benchmark: B-GUEST-KERNEL ([registry](../REGISTRY.md#b-guest-kernel)), user-facing.
Unlike the [regression gate](guest.md), this compares three backends in random order within
each block. It does not compare commits or reuse CI measurements.
The [Rust runner](../criterion/src/vm_guest/publication.rs) uses fixed blocks
instead of Criterion's adaptive sampler.

Prepare the VM API runner with a release Rust kernel bundle, Linux firmware, and the pinned
Firecracker v1.13.1 and Linux 6.1.141 artifacts as described in the
[guest gate build instructions](guest.md#本地复现). Keep their source/build receipts. Use an
idle Linux x86_64/KVM host, four logical CPUs on different physical cores, and a disk-backed
`.data` directory. Keep the host page cache and the backend defaults; do not run a concurrent
build or experiment. `CPU_LIST` is a comma-separated list of the four CPUs.

```bash
set -euo pipefail
mkdir -p benchmark/vm/.data
batch="$(mktemp -d "$PWD/benchmark/vm/.data/guest-kernels.XXXXXX")"
export PVISOR_BENCH_GUEST="$batch/probe"
export PVISOR_BENCH_STARTUP_GUEST="$batch/startup-probe"
cc -O2 -static -Wall -Wextra -Werror benchmark/vm/probe.c -o "$PVISOR_BENCH_GUEST"
cc -O2 -static -Wall -Wextra -Werror benchmark/vm/startup_probe.c -o "$PVISOR_BENCH_STARTUP_GUEST"
export PVISOR_BENCH_LINUX_FW=/prepared/libkrunfw.so.5
export PVISOR_BENCH_FIRECRACKER=/prepared/firecracker
export PVISOR_BENCH_FC_KERNEL=/prepared/vmlinux
mise exec -- cargo build --release --locked --manifest-path benchmark/criterion/Cargo.toml --bin pvisor-benchmarks
git rev-parse HEAD > "$batch/source-revision"
lscpu > "$batch/lscpu"
cat /proc/pressure/{cpu,memory,io} > "$batch/pressure-before"
taskset -c "$CPU_LIST" target/release/pvisor-benchmarks vm/guest-kernels \
  --binary target/release/examples/vm_api_case --output "$batch/result"
cat /proc/pressure/{cpu,memory,io} > "$batch/pressure-after"
```

Each operation starts with one checked warmup block. The next 30 blocks each launch
one fresh VM per backend, with every six blocks containing all six orders once.
A failed trial stops the run and retains its evidence; do not substitute a
different configuration or silently drop outliers. `result/summary.json` is
written only after all operations complete. It contains the P50 for each backend
and medians and exact sign intervals for differences computed within each block;
the endpoints are the 10th and 21st sorted differences (95.72% nominal coverage).
The command performs no distribution review or automatic publication. Inspect
raw distributions before publishing pooled medians, and retain the full local
evidence with the build receipts.

## Published cohort

The 2026-11-29 comparison uses pVisor `f94b3bfbd579a9d9f734863b3b77d1fcba44cc87`,
Fedora 45 with Linux `7.3.3-300.fc45.x86_64`, Ryzen 7 9700X CPUs 2–5, Btrfs,
and GCC 16.2.1 static probes. It completed 1,674 launches including warmups, with
no failures or exclusions. Cores were affinity-bound, not exclusively reserved.
The Linux firmware and Rust kernel were built from the listed pVisor revision.
Full receipts, distribution review and logs are under the local
`benchmark/vm/.data/guest-kernels-20261129.8M5c8Y/`.

| Artifact | SHA-256 |
| --- | --- |
| pVisor VM API runner with embedded Rust kernel | `a30b7671c98300ced1d5d47e5a9a54df2993e5d2dc372eb7033b80051dcfa9c8` |
| Linux 6.12.109 firmware | `c8325c2fd22925532f0f9d0966ddf113f857074092e9e9945ce3899920f6b2d2` |
| Rust native kernel image | `181bd0ac4f4331b4b173fd029b30e51b4c292050a7adbbe21170564fc4981d4e` |
| Firecracker 1.13.1 | `7d3924e0c8761edafbf85cb2a94c268ffad249644a40fd02d4e15cde4c206f6e` |
| Firecracker Linux 6.1.141 | `b36a4a1b10f33b9cfdcde3d1a787d9c090556a3edb211cd06d1f3f9a6c7e8724` |
| Benchmark runner | `62709f30925a6e768fe24d085f20c2579ef6ad190120ec967e665ac4dab48f17` |
| Runtime probe | `0eb7b17b0ade96b705ccafbf3d3fd3cf5304b03178a459ce1955f11722c5460d` |
| Startup probe | `2c977429de531a9f7e514d6df7ed8c5d7a6e3ed95f906d4cd54aa788186fc8ff` |
| Raw-evidence manifest | `7ccc5e840b25a19c7804b13bbcb5375fea5555ac97c5fd931e6c286e608c2e45` |
| Computed summary | `512a3fbe95351867464dd94c6335b3220358eaef3398553a3313bd12588e69f2` |
