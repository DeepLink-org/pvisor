# Rust guest shared-path follow-up

Benchmark: [B-FS-ENG](../REGISTRY.md#b-fs-eng), [B-VM-GUEST-ENG](../REGISTRY.md#b-vm-guest-eng),
and separately [B-FS-DIAG](../REGISTRY.md#b-fs-diag). This experiment does not change
normal shared mount semantics or the guest regression gate.
The [Rust runner](../criterion/src/shared_paths.rs) uses fixed blocks rather
than Criterion's adaptive sampler.

- **Search:** run the same unmodified `rg` three times per new 4-vCPU VM. All
  arms use the same immutable tools root and distinct copies of the same
  source tree. Compare zero-TTL passthrough (`live`), caller-exclusive
  passthrough with a one-second metadata TTL (`exclusive`), and an immutable
  lower with a private staged upper (`stage`). There is no concurrent host
  writer in any arm and no stage apply. Compare all three outputs to an
  independent host oracle.
- **Tree phases:** a new 4-vCPU VM creates, stats and removes 32×32 empty files
  on a writable virtio-fs root. Time those steps separately, then `fsync` the
  work directory after deletion. This sync measures the cleared namespace,
  not durability of the intermediate files.
  For a separate path-walk diagnostic, use `fs-metadata-phases-4vcpu` versus
  `fs-metadata-dirfd-phases-4vcpu` with the same runner and backing. The dirfd
  arm opens each parent once during creation, uses `openat`, `fstatat` and
  `unlinkat`, and closes the descriptor before `rmdir`. For separate request
  counts, set `PVISOR_FS_PROFILE=1` and compare prefix modes
  `fs-metadata-prefix{0,1,2,3}-4vcpu` and
  `fs-metadata-dirfd-prefix{0,1,2,3}-4vcpu` in fresh VMs.
- **Publication:** a separate one-vCPU comparison uses the [packed-tree
  contract](packed-tree.md): eight 512 KiB files published via ordinary shared
  writes, tmpfs plus bulk export, or tmpfs plus one packed transfer and host
  import. End-to-end includes setup, VM lifecycle, transfer and final sync.
  The host oracle checks every output file against its deterministic bytes.
- **Profiles:** Rust currently does not forward the phase-counter ioctl.
  Run independent prefix VMs with profiling enabled and subtract adjacent
  prefixes' final counters. In the measured search cohort the first protocol
  instance was the workspace: zero file `OPEN`s at prefix zero, exactly 376
  additional file `OPEN`s and 82 `OPENDIR`s per search. The other instance
  serves the tools root. The tree has one protocol instance. Shutdown requests
  and asynchronous notifications can differ between prefixes; this is not
  exact in-VM attribution. Profile timings do not enter the timing cohort.

## Reproduce

Use Linux x86_64/KVM, CPUs 2–5 on different physical cores, Btrfs backing,
256 MiB per guest, and no concurrent build or benchmark. Prepare a release
native kernel bundle as in [guest.md](guest.md#本地复现) and set `NATIVE` to
its absolute path. The example below expects Fedora's dynamically linked `rg`;
use `ldd` to verify which libraries to copy for other builds.

```bash
set -euo pipefail
mkdir -p benchmark/vm/.data
D=$(mktemp -d "$PWD/benchmark/vm/.data/shared-paths.XXXXXX")
mkdir -p "$D/tools"/{usr/bin,lib64,dev} "$D/tree"
git archive f94b3bfb crates/pvisor-vm/src | tar -x --strip-components=3 -C "$D/tree"
cp /usr/bin/rg "$D/tools/usr/bin"
cp -L /lib64/{ld-linux-x86-64.so.2,libpcre2-8.so.0,libgcc_s.so.1,libc.so.6} "$D/tools/lib64/"
(cd "$D" && LC_ALL=C rg --no-config --no-ignore --threads 1 --color never \
  --sort path -l 'inode|Inode' tree > oracle)
cc -O2 -static -Wall -Wextra -Werror benchmark/vm/search_probe.c -o "$D/search"
cc -O2 -static -Wall -Wextra -Werror benchmark/vm/probe.c -o "$D/phases"
cc -O2 -static -Wall -Wextra -Werror benchmark/vm/staged_tree.c -o "$D/tree-probe"
rustc --edition=2024 -O -Dwarnings benchmark/vm/packed_tree_once.rs -o "$D/once"
PVISOR_BUILD_NATIVE_KERNEL_BUNDLE="$NATIVE" mise exec -- cargo build --release --locked \
  -p pvisor-vm --example guest_metadata_case --example vm_api_case
mise exec -- cargo build --release --locked --manifest-path benchmark/criterion/Cargo.toml \
  --bin pvisor-benchmarks
export PVISOR_BENCH_WORKSPACE_VM="$PWD/target/release/examples/guest_metadata_case"
export PVISOR_BENCH_TOOLS_ROOT="$D/tools" PVISOR_BENCH_SEARCH_TREE="$D/tree"
export PVISOR_BENCH_SEARCH_ORACLE="$D/oracle" PVISOR_BENCH_SEARCH_PROBE="$D/search"
export PVISOR_BENCH_GUEST="$D/phases" PVISOR_BENCH_TREE_ONCE="$D/once"
export PVISOR_BENCH_TREE_PROBE="$D/tree-probe"
taskset -c 2-5 target/release/pvisor-benchmarks vm/shared-paths \
  --binary target/release/examples/vm_api_case --output "$D/result"
```

`complete.json` denotes a complete batch. `search` and `publish` have one
warmup and 18 randomized complete blocks each; `phases` has one warmup and 18
fresh VMs. Do not include `warmup` or the separately named profile directories
in the timing statistics. The harness retains failure logs and stops on the
first error.

## Results: `f94b3bfb` Rust guest on Fedora 45/KVM

Ryzen 7 9700X, host kernel `7.3.3-300.fc45.x86_64`, CPU affinity `2-5`.
All 126 measured VMs, seven warmup VMs and 27 profile VMs passed after the
diagnostic marker preflight was replaced with the prefix protocol. No timed
sample was excluded. The local bundle is `benchmark/vm/.data/shared-paths.fJgi8k/`;
`result/manifest.json` SHA-256 is
`63f88c2f1b2d4f357e79fdf979f02b68157d66256f4f3872a8457573feb2c0ce`.

### Search a repository without changing it

`rg` 15.2.0 checks 376 source files and emits 39 expected paths on each pass.
Guest clock in ms, P50 of 18 VMs per arm. Combined rows sum each VM's samples
before aggregation. Intervals are conservative paired 95% sign intervals
(5th to 14th sorted differences, 96.9% nominal coverage).

| Search boundary | Zero-TTL passthrough | Exclusive, 1 s TTL | Immutable + stage |
| --- | ---: | ---: | ---: |
| First search | 316.45 | 141.48 | 152.57 |
| Searches two and three | 461.58 | 118.60 | 107.15 |
| All three | 763.03 | 265.56 | 253.98 |

For all three searches, paired exclusive minus live was **−496.42 ms**
[−539.37, −449.90] and staged minus live **−507.16 ms** [−551.67, −457.55].
Both alternatives were faster in all 18 blocks. Stage minus exclusive was
**−15.99 ms** [−28.32, +14.74]: this workload does not resolve which is faster.

| Workspace requests | Live, first / each repeat | Exclusive, first / each repeat | Stage, first / each repeat |
| --- | ---: | ---: | ---: |
| `LOOKUP` | 2,525 / 2,525 | 458 / 0 | 458 / 0 |
| `GETATTR` | 4,163 / 4,163 | 82 / 82 | 82 / 82 |
| `READ` | 614 / 614 | 614 / 614 | 614 / 0 |
| `OPEN` | 376 / 376 | 376 / 376 | 376 / 376 |

Exclusive passthrough avoids repeated metadata inquiries but still reads
file data on every reopen. Stage additionally retains immutable data; it
does not eliminate `OPEN`. Choose the retention and ownership contract
first. These results do not justify a nonzero TTL on live shared mounts.

### Create, inspect and remove 1,024 empty files

Guest clock in ms, P50 of 18 VMs. Request increments below reproduced in all
three sets of independent prefix VMs. `OTHER` is not attributed to an opcode.

| Phase | ms | `LOOKUP` | `GETATTR` | Other selected request counts |
| --- | ---: | ---: | ---: | --- |
| Create 32 directories and 1,024 files | 290.14 | 3,136 | 3,136 | `MKDIR` 32, `OPEN` 1,024, `RELEASE` 1,024, `OTHER` 1,024 |
| Stat all 1,024 files | 109.68 | 2,048 | 2,048 | — |
| Unlink files and remove directories | 190.05 | 2,081 | 3,137 | `UNLINK` 1,024, `RMDIR` 32, `FORGET` 1,056 |
| Sync work directory after deletion | 3.94 | 0 | 0 | `FSYNCDIR` 1 |

Creation and deletion offer more room than optimizing the final sync in this
fixture. The `stat` phase alone has two `LOOKUP`s and two `GETATTR`s per file
on average. A focused next comparison is repeated full-path operations
versus retaining each parent directory fd and using relative operations.
Use the outcome to decide whether it is worth tracing parent lookups and
same-operation revalidation inside the kernel; the aggregate counts alone
cannot identify which parent or child generated each request.

### Publish a new 4 MiB tree

End-to-end host clock in ms, P50 of 18 VMs per arm: **156.47** shared,
**97.92** tmpfs plus bulk export, **92.25** tmpfs plus pack and host import.
Compared with shared, paired bulk-export difference was **−56.76 ms**
[−68.27, −39.52], and pack **−64.77 ms** [−70.16, −48.42]. Pack's host
import and sync alone took **11.72 ms** at P50. With that cost included,
pack minus bulk export was **−5.41 ms** [−10.93, +5.09], an unresolved
difference. Prefer the simpler bulk export if intermediate writes need not
be visible to the host. Do not introduce a pack/import path or weaken sync
or ordinary shared write semantics on the strength of this comparison.

## Four-vCPU path-walk and inline LOOKUP experiments

Separate local engineering batches on Linux/KVM with Btrfs backing, host
affinity 2–7, 256 MiB, and four virtio-fs workers. Each used one warmup pair
and 16 randomized fresh-VM pairs per cell. Times are guest medians;
percentages are paired median changes with unadjusted bootstrap 95% intervals.
Profile VMs are separate from timing.

| Comparison | Before → after (ms) | Paired change [95% interval] |
| --- | ---: | ---: |
| Linux firmware, full paths → dirfd | 395.54 → 286.38 | −27.6% [−28.0%, −27.2%] |
| Rust native, full paths → dirfd | 270.80 → 238.39 | −11.0% [−12.5%, −10.1%] |
| Rust native, original tree gate workload, inline `GETATTR` → inline `GETATTR` + `LOOKUP` | 272.15 → 244.46 | −10.7% [−11.8%, −9.1%] |
| Rust native, same inline comparison on warm read | 12.07 → 12.10 | +0.4% [−0.9%, +1.5%] |

The dirfd comparison removed roughly 1,000 `LOOKUP`s per tree phase but
changes how the application resolves a path. It does not authorize caching
parent names across syscalls on a mutable share. In the separate inline
comparison, the original tree still issued 6,293 `LOOKUP`s in both profile
VMs (including startup and teardown); 6,292 executed inline in the candidate.
The two comparisons do not measure additive gains or replace the full gate.
Local records: `.data/tree-path.7zJ4g2/` and `.data/tree-inline-lookup.TQTyjE/`.
