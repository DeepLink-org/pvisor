# Rust native CPU-runtime deadlines

Engineering diagnostic for [B-VM-GUEST-ENG](../REGISTRY.md#b-vm-guest-eng).
Can the native guest stop the remaining 1 kHz tick without advancing
CPU-time timers while the host has descheduled its vCPU?

## Correctness on KVM

The single-vCPU fixture verified fair and round-robin preemption,
wall-clock alarms, process virtual/profiling timers, and a thread CPU-time
timer. The full tickless configuration also passed six idle-handoff runs.
With a busy host process sharing the same logical CPU, the guest's 120 ms
virtual and profiling timers were observed after 240.45 ms and 238.98 ms
of wall time, respectively, but at 120.21 ms and 120.05 ms of charged
process CPU time. These are functional observations, not timing bounds.
KVM steal time covers host runqueue delay, not all time spent outside
guest execution, such as voluntary busy-vCPU pause or VMM exit handling.

## Initial same-artifact comparison

All 16 randomized pairs per workload completed on a Ryzen 7 9700X,
Linux `7.3.3-300.fc45.x86_64`, host affinity `2-5`, 1 vCPU/256 MiB. The
runner and guest image are identical in both arms. Both use wall and
preemption deadlines; only the tickless arm enables interval accounting
and disables the compatibility tick. Neither enables idle handoff.

| Workload | Compatibility | Tickless | Paired median change, 95% interval |
| --- | ---: | ---: | ---: |
| Hardware IRQs in a 150 ms busy loop | 153 | 3 | −98.04% [−98.04%, −98.04%] |
| 200 µs timerfd median lateness (µs) | 10.32 | 8.69 | −15.56% [−26.21%, −11.94%] |
| Spaced warm reads (ms, waits excluded) | 4.224 | 4.214 | −0.66% [−4.07%, +2.45%] |
| 8 million integer iterations (ms) | 8.873 | 8.824 | −0.54% [−0.85%, −0.19%] |
| 131,072 `getpid` calls (ms) | 9.546 | 14.984 | +59.15% [+56.00%, +71.04%] |
| 4,096 pipe round trips (ms) | 11.042 | 74.220 | +567.75% [+555.55%, +584.54%] |

Intervals resample whole blocks (10,000 draws). The pipe workload's
whole-runner CPU also increased from 82.71 to 144.33 ms, so the elapsed
slowdown is not explained by waiting alone. Disabling the tick works, but
the measured context-switch and syscall costs rule out enabling this
implementation by default.

Raw logs, frozen binary digests, and the batch plan are in
`benchmark/vm/.data/cpu-runtime.rNMr2K/`.

The unchanged standard gate against `530fba64` ran all 45 cells per cohort
and **failed (27/30 product checks passed)** on this build. The failures
were Linux `tmpfs-read` (+54.76%), Linux `tmpfs-shuffled-read` (+34.88%),
and Rust native `memory-copy` (+28.39%). The gate does not enable either
experimental deadline profile, so these results do not measure the
opt-in syscall or pipe costs above.

## Retain the earlier APIC interrupt

The pipe alternates between waking its peer (which can arm a preemption
deadline) and blocking before the slice expires. The compatibility tick
often supplied an earlier interrupt and hid this timer programming cost.
The follow-up keeps an already programmed earlier interrupt when a
preemption deadline moves later or is removed, and rechecks all current
deadlines when it fires. An earlier new deadline still programs the APIC
immediately. Wall and CPU-timer changes retain their previous behavior.

Another 16 same-build pairs per workload gave these results. This is a
separate batch; its relative gaps are measured against its own control.

| Workload | Compatibility | Tickless | Paired median change, 95% interval |
| --- | ---: | ---: | ---: |
| Hardware IRQs in a 150 ms busy loop | 152 | 3 | −98.04% [−98.36%, −98.03%] |
| 200 µs timerfd median lateness (µs) | 10.21 | 8.87 | −11.77% [−19.74%, −3.35%] |
| Spaced warm reads (ms, waits excluded) | 4.179 | 4.306 | +2.47% [−2.36%, +7.18%] |
| 8 million integer iterations (ms) | 8.867 | 8.813 | −0.74% [−1.44%, −0.06%] |
| 131,072 `getpid` calls (ms) | 9.874 | 15.006 | +52.92% [+38.45%, +59.87%] |
| 4,096 pipe round trips (ms) | 11.111 | 12.693 | +14.55% [+12.28%, +15.72%] |

The large pipe penalty did not recur after the APIC change; the remaining
interval still crosses the 15% threshold. This experiment does not count
APIC register writes. The `getpid` cost remains the clearest blocker:
each round trip still samples the KVM-corrected clock twice. The standard
gate above was not rerun on the follow-up, which only changes the
tickless preemption path. Follow-up artifacts and samples are in
`benchmark/vm/.data/cpu-runtime-apic.5bU5yS/`.

## Syscall boundary sampling

Both user/kernel transitions still record a timestamp. The optimized path
reads TSC between two checks of the KVM steal-time version without
serializing the whole guest instruction stream. Linux KVM publishes the
steal delta before resuming the vCPU; a sample crossing a publication
retries. User/kernel boundary accounting records the elapsed segment and
the next privilege level in one update. No syscall is exempt from
accounting.

The correctness probe drives `ITIMER_PROF` with repeated raw `getpid`
syscalls and checks that it charges both user and system time. With a host
busy loop pinned to the same logical CPU, the 120 ms virtual and profiling
timers reported 120.18 ms and 120.05 ms of charged process CPU time after
238.93 ms and 240.62 ms of wall time. The thread CPU-time timer and
competitive fair/RR scheduler probes also passed.

The follow-up compares four arms in each shuffled block: before/after
the sampler change, with/without CPU-runtime deadlines in each build.
Wall and scheduler deadlines stay enabled in all arms; idle handoff
stays off. `getpid` uses the unchanged gate probe (131,072 actual syscalls
with a PID check). Ryzen 7 9700X, Linux `7.3.3-300.fc45.x86_64`, host
affinity `2-5`, fresh 1-vCPU/256 MiB guests: 20 blocks per workload and
400 valid runs across the five workloads, with no exclusions.

| Workload | Tickless before (ms) | Tickless after (ms) | After vs. before, tickless paired change | After: tickless vs. compatibility, paired change |
| --- | ---: | ---: | ---: | ---: |
| 131,072 `getpid` calls | 14.873 | 11.028 | −25.72% [−26.94%, −24.78%] | +12.56% [+12.10%, +13.32%] |
| 4,096 pipe round trips | 12.439 | 12.016 | −3.63% [−4.88%, −2.54%] | +8.71% [+7.23%, +10.64%] |

Intervals use 10,000 bootstrap resamples of complete blocks. Before the
sampler change, `getpid` was +54.99% [+53.61%, +56.76%] over its own
compatibility arm. After the change, its same-binary reference took
9.818 ms. Both measured hot paths are below 15% in this diagnostic; the
unchanged standard gate was not rerun. In the same follow-up the busy-loop
interrupt median was still 3 with tickless enabled versus 153 in
compatibility mode. Logs, digests, order, and per-VM samples are in
`benchmark/vm/.data/cpu-runtime-getpid.pdANHg/`.

## Multi-vCPU idle tick suppression and hot paths

The multi-vCPU mode centralizes wall deadlines on the BSP and uses local
one-shots for preemption. Busy CPUs keep the CPU-accounting tick. An armed
accounting tick can be reused on a short idle/wake round trip; if it fires
while idle, it is not restarted. In separate functional boots, 250 ms of
idle produced 508 → 19 hardware IRQs at 2 vCPUs, 1010 → 27 at 4, 2011 → 28
at 8, and 4004 → 34 at 16. Each run checked a wall deadline inserted from an
AP and a process CPU timer that accumulated runtime on another vCPU.

On the same KVM host, with affinity `4-7`, 256 MiB, no host idle handoff,
and the unchanged VM guest probe, each row uses 16 balanced fresh-VM pairs.
The ranges are the 4th and 13th order statistics of paired changes.

| Workload | Comparison | Paired median change |
| --- | --- | ---: |
| 1-vCPU `getpid` | Optimized vs `bdde9671`, both fully tickless | −7.14% [−8.67%, −6.57%] |
| 1-vCPU pipe | Optimized vs `bdde9671`, both fully tickless | −3.10% [−8.68%, +0.18%] |
| 1-vCPU `getpid` | Optimized tickless vs its periodic override | +25.29% [+18.16%, +27.56%] |
| 1-vCPU pipe | Optimized tickless vs its periodic override | +13.08% [+10.98%, +15.08%] |
| 2-vCPU pipe | Optimized idle tickless vs its periodic default | +4.22% [+1.38%, +5.21%] |

Before reusing the already armed accounting tick, the 2-vCPU mode comparison
was +28.70% [+25.38%, +30.66%] in a separate paired batch. These are targeted
diagnostics, not the full regression gate. The single-vCPU `getpid` lower
bound still exceeds 15%. Logs, digests, and all 160 measured runs are in
`benchmark/vm/.data/smp-idle-tickless-opt.m8zaTK/`.

## Default SMP mode and the four-vCPU gate

The expanded local B-VM-GUEST-ENG gate compared `e6fa999f` with the candidate
that defaults to idle tick suppression on SMP. Each revision used its own
defaults, with the same probe, pinned Firecracker reference, and host affinity
`4-7`. Both revisions completed all 102 cells. In the 4-vCPU set, all 34
product checks passed and all 17 reference cells completed. Rust native
cross-vCPU pipe wake changed by +5.75% at 2 vCPUs and +6.69% at 4 vCPUs in
the sequential cohorts. The 4-vCPU probe verified both guest CPU count and
distinct placement for the cross-vCPU wake case.

The overall gate still failed: the 16-pair replay confirmed the 1-vCPU
`getpid` (+26.52%, lower bound +23.76%) and pipe roundtrip (+16.29%, lower
bound +15.14%) regressions against the unchanged 15% threshold. Logs,
manifests, hashes, and estimates are in `benchmark/vm/.data/gate-4vcpu.J6OiEH/`.

### Temporary engineering waiver

Tickless correctness and diagnostic work may proceed with the two single-vCPU
failures above. The default gate continues to report the measured failures.
Retire the waiver when both paired median costs are within 15% of the
same-binary periodic override and the original gate passes its replay.

## Apple Silicon HVF short-burst accounting

A fresh aarch64 Rust guest ran `tests/cpu_runtime.c burst` with one vCPU and
256 MiB. The probe uses an absolute monotonic deadline every 2 ms, busy-reads
the clock for 0.5 ms, and repeats 250 times. The busy span is elapsed wall
time. The process clock and `getrusage` include syscall time. The root
cgroup also includes other guest tasks.

Two alternating pairs used the same kernel image (SHA-256
`8eb485ad49c32f43bdf94825b962d27b908fab44ba79c62cc19be996fba07bbf`).
The sampled control set `PVISOR_DIAG_NATIVE_TICKLESS=0`. The interval arm
used the default. Both arms retained the 1 kHz ARM timer.

| Run | Busy wall (ms) | Process CPU (ms) | getrusage (ms) | /proc/self/stat ticks | Root cpu.stat (µs) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Sampled 1 | 125.011 | 0.000 | 0.000 | 0 | 0 |
| Interval 1 | 125.084 | 126.823 | 126.832 | 126 | 127,314 |
| Sampled 2 | 125.000 | 0.000 | 0.000 | 0 | 0 |
| Interval 2 | 125.004 | 126.659 | 126.670 | 127 | 127,281 |

Both sampled runs failed the 100 ms lower bound. Both interval runs passed.
HVF provides no steal-time correction, so these samples include host
descheduling while a task is active. These are accounting checks. The x86
getpid and pipe performance gate requires its own paired replay.
