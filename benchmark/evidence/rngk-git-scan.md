# RNGK Git scan: release batching and OPEN attributes

Question: does batching independent read-only `RELEASE` submissions help
the ordinary mutable CLI Git scan without changing handle lifetime rules?
This B-FS-ENG experiment does not change the user benchmark cohort.

The candidate grouped read-only file handles **after** cache work, submitted
their ordinary `FUSE_RELEASE` requests in batches, then waited for replies.
It did not merge or suppress protocol operations. The candidate was tested
against the previous native kernel with the same release CLI source and
frozen repository fixture. Linux x86_64/KVM, affinity 0 and 1, 2 vCPUs and
512 MiB per VM, and a parent scope of two CPUs/2 GiB/no swap. Nine randomized
pairs used fresh VMs and independent stage trees, each running all three
S01 rounds with the real Git commands and the host verifier.

| Three-round S01 | Baseline | Candidate |
| --- | ---: | ---: |
| Completion median (s) | 1.503 | 1.511 |
| Scope CPU median (s) | 2.631 | 2.660 |
| Passing environments | 9/9 | 9/9 |

The candidate was faster in three of nine pairs. The median paired change
was **+10.685 ms** for completion and **−3.969 ms** for scope CPU.
The CPU clock includes launch, guest work and VM exit, but excludes the
subsequent independent host verification. These data do not support enabling
the candidate; the code change was withdrawn.

An independent profiling VM per arm counted **9,288 `OPEN`, 9,288
`RELEASE`, 9,408 `READ` and zero standalone `FLUSH`** on the workspace
share in both arms. The separate root filesystem also issued reads; they
are not included in those totals. The native path did not forward the
phase-counter ioctl used in the earlier Linux experiment, so these are
whole-workload counts, not per-command attribution.

Local raw records, driver, binaries and the withdrawn candidate patch:
`benchmark/.data/rngk-git-release/`. In `ab/`, `pairs.json` contains the
per-VM guest completion clocks and `cpu-usec` retains scope CPU per trial.

## SDK lower qualification preflight

An initial seven-block SDK probe labelled the empty `lower_mutability`
declaration “mutable”. That label was wrong: the public `VmBuilder`
uses `Immutable` for each lower when the list is empty. Its other arms
declared `[Immutable, Mutable]` explicitly (repository fixture first,
toolroot second), once with data objects enabled and once with the
lower-data switch disabled. The three medians were 1.027, 1.817 and
1.563 s, respectively. All 21 environments passed, but this is **not**
a mutable-versus-immutable comparison.

The first arm used `READINDEX` (32 requests) and issued 3,033 `READ`s on the
merged device. The mixed arms issued zero `READINDEX` and 17,759 / 17,715
`READ`s. This device includes both the executable root and repository;
counts do not prove which individual files account for the increase. The
follow-up uses explicit declarations for both layers in all arms.

## Explicit lower policies

Seven randomized blocks, same RNGK SDK probe and S01 fixture. The
toolroot was a separate private copy; repository fixture and toolroot
file digests were checked before and after. Both writeback paths were
off. All 21 timing environments passed, with profiling off; per-arm
protocol counts came from independent VM runs.

| Repository lower / toolroot lower | S01 median s | `READ` | `GETATTR` | `READINDEX` |
| --- | ---: | ---: | ---: | ---: |
| Mutable / Mutable | 1.520 | 17,642 | 320 | 0 |
| Immutable / Mutable | 1.819 | 17,811 | 9,642 | 0 |
| Immutable / Immutable | 1.408 | 10,057 | 3,460 | 32 |

Both immutable was faster than both mutable in 7/7 paired blocks
(paired median −94.461 ms); sealing only the repository was slower in
7/7 (+309.459 ms). All arms issued 9,322 `OPEN` requests in diagnostics.
The merged-device counts combine repository and toolroot activity. A
fallback `OPEN` without `KEEP_CACHE` in a data-object session can
trigger attribute refresh; the counters alone do not attribute
every additional `GETATTR` to that path. Raw observations:
`benchmark/.data/rngk-git-release/immutable-fixture/explicit/`.

## Return fallback attributes with OPEN

The mixed configuration pays a second guest–host round trip on fallback
opens that do not retain cached pages. With `PVISOR_OPEN_ATTR` negotiated,
RNGK asks for attributes in the same read-only `OPEN`. The host stats the
opened handle and appends the result; it does not skip authorization or
avoid the host stat. RNGK checks its attribute version and keeps the old
handle-based `GETATTR` for missing or stale attributes and exposed mappings
that may write back during invalidation.

The same SDK harness and host source were used in both arms, with the
previous RNGK bundle versus the candidate bundle. Linux x86_64/KVM, CPUs
0–1, 2 vCPUs and 512 MiB per fresh VM, two CPUs/2 GiB/no swap in the parent
scope. Writeback was disabled. Each environment ran three S01 rounds,
verified 1,024 files per round and passed the independent host verifier.
The lower file digests agreed before and after. Timing and protocol
profiling used separate VMs.

| Repository / toolroot | Before, median s | After, median s | Median paired change | Faster pairs |
| --- | ---: | ---: | ---: | ---: |
| Immutable / Mutable | 1.801 | 1.558 | −238.240 ms | 9/9 |
| Mutable / Mutable | 1.601 | 1.655 | +54.724 ms | 1/3 |

| Mixed lower, merged device | Before | After |
| --- | ---: | ---: |
| `GETATTR` | 9,643 | 362 |
| `OPEN` | 9,322 | 9,322 |
| `RELEASE` | 9,321 | 9,321 |
| `READ` | 17,694 | 17,788 |
| Attached attribute replies (`open_attributes_attached.units`) | 0 | 9,321 |

The mixed-lower result is about 13% lower in median guest task time in
this sample. The mutable-only negative control attached no attributes;
its three timing pairs do not establish a performance change. Neither
arm is a replacement for the ordinary CLI user matrix.

Real KVM spot checks using `pvisor-kernel/tests/immutable_lower.py`
passed the live mutable shadow transition (including continued reads through
the original fd), repeated reads of the shadow, and staged copy-up with
selective apply/drop. Raw records and SDK driver:
`benchmark/.data/rngk-open-attrs/` (`mixed-pairs.json`, `mutable-pairs.json`,
`*-profile-*/stderr`, and `transition-official/`).
