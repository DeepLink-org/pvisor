# pvisor-kernel: Rust native kernel

An experimental second guest kernel alongside the Linux firmware in `../fw`.
The selected kernel is compiled directly from the trimmed source in this
directory. No kernel repository is cloned or downloaded during a build.
The pVisor VMM, virtio-MMIO devices, virtio-fs root filesystem and guest
supervisor remain the execution architecture. Linux remains the default.

## Source layout

- `kernel/`: kernel assembler, syscall/VFS/process implementation and selected drivers.
- `ostd/`: low-level Rust CPU, memory and interrupt framework.
- `osdk/`: local kernel build tooling and allocators.
- `vdso/`: the patched x86_64 and pinned aarch64 userspace ABI helpers.
- `IMPORT.md`, `IMPORT-files.json`, `provenance.json`: original source attribution,
  imported-file hashes and local changes.

ext2/exFAT disk filesystems, DRM/simpledrm, i8042, NVMe, MLS disk,
virtio block/input drivers, RISC-V/LoongArch
architectures, upstream CI/distribution and upstream branding assets are not
imported. The kernel does not scan partitions or register block devices.
Legacy PCI probing is disabled on this MMIO profile.
Confidential-guest default features are disabled.
Root filesystem boot accepts only the `/dev/root` virtio-fs tag and `virtiofs`
filesystem type; other root devices or unsupported filesystem candidates fail.
External initramfs images are rejected. PID 1 is selected by `init=` on the
mounted root, or by the usual rootfs init search when `init=` is absent.
All registered filesystem types are `nodev` in `/proc/filesystems`: a virtio-fs
mount source is a tag, not a path to a block device. Pseudo-filesystems and the
in-memory bootstrap filesystem remain available.

Upstream dependency names, URLs, copyright and license notices retain their
real attribution. The kernel package, runtime selection and diagnostics use
the Rust native kernel identity.

## Build

On Linux or macOS, selecting the host architecture by default:

```sh
mise run kernel -- build --prepare-toolchain -j4
# Cross-build the ARM64 guest on either host architecture:
mise run kernel -- build --architecture aarch64 --prepare-toolchain -j4
```

The kernel shares the main workspace's dated Rust nightly and selected Rustup
home (`RUSTUP_HOME`, when set). `--prepare-toolchain` installs the additional
kernel components and bare-metal target there; toolchain installation is not
stored inside Cargo's `target/` cache. Later builds can omit this flag.
Rust and Cargo dependency acquisition still
need network access on the first build. `--offline` requires those dependencies
to be available locally.
The builder resolves that nightly's executables and places them before host
tools for OSDK and its child processes; a stable Cargo from mise or `PATH`
cannot select the kernel compiler.

Inputs are snapshotted into a fresh content-addressed build directory.
The command prints a bundle directory containing `kernel.bin`, `kernel.json`
and `pvisor-kernel.SOURCE`. The receipt includes source, toolchain, dependency
lock and artifact hashes. Compilation is independent of the main Rust workspace.

## Experimental selection

Linux x86_64/aarch64 and Apple Silicon macOS product builds (CLI, daemon and wheels) compile
and embed this payload alongside the default Linux firmware. Both use the
existing compressed in-executable kernel storage. No separate kernel files
are installed or needed at runtime.

```sh
export PVISOR_GUEST_KERNEL=rust-native
```

Selection applies to the existing Docker-compatible and Agent VM workflows,
not a separate public execution command.

On Linux x86_64/KVM, pVisor enables the Rust guest's virtio-MMIO balloon
reporting queue by default. Set `PVISOR_DIAG_NATIVE_FREE_PAGE_REPORTING=0` to
disable it. The allocator offers
newly coalesced, aligned 2 MiB blocks when at least 8 MiB appears free.
At most one block is reserved until the host returns the descriptor. A
simultaneous free while that slot is occupied is not retried, and small
free blocks are not reported. Returned blocks are not offered again by
the return operation. There is no periodic scan or balloon inflation.
Linux firmware does not receive this setting.

For a KVM check, build `vm_api_case` with the native bundle as described under
[KVM memory acceptance](#kvm-memory-acceptance), then run:

```sh
cc -O2 -static pvisor-kernel/tests/free_report_guest.c -o target/native-report-guest
python3 pvisor-kernel/tests/free_report.py \
  --binary target/debug/examples/vm_api_case --guest target/native-report-guest \
  --require-reclaim
```

The probe checks that reallocated anonymous memory is zero and a separate
live mapping keeps its contents. `--require-reclaim` checks for an incremental
PSS drop on the single-vCPU fixture with THP disabled. Host PSS and anonymous
huge-page residency are not a guaranteed discard quota.

Selection never downloads, compiles or reads an external kernel at runtime.
Unset `PVISOR_GUEST_KERNEL` to return to Linux. If a standalone Cargo
build did not embed this payload, selection fails rather than reading a bundle
or falling back to Linux.

The build script validates the metadata, boot addresses, size and SHA-256
before embedding bytes. Product builds always prepare both kernels; there is
no user-facing bundle-path configuration and no build-time kernel choice.
The runtime selector does not affect which payloads are included in a product.
The combined product firmware receipt retains both payloads' source identities.
`--firmware` cannot override the Rust native payload; it is rejected for this
selection instead of loading a file or falling back to Linux.

The profile requires a fresh VM without EFI, TEE, snapshots or restore.
Linux x86_64/KVM accepts **1–64 vCPUs**, with at least **16 MiB**
or **1.5 MiB per vCPU rounded up**, whichever is larger. That is 16 MiB for
1–10 vCPUs, 17 MiB for 11, 24 MiB for 16, 48 MiB for 32 and 96 MiB for 64.
These are launch limits, not a guarantee that an arbitrary workload fits.
The MADT lists each configured vCPU; the kernel reports the scheduling CPU
through both `getcpu(2)` and the Linux vDSO.
New processes and threads inherit the creator's CPU affinity mask for initial
placement. Changing an existing task's mask does not migrate it.
On x86 KVM the BSP sends INIT and one SIPI, then waits for all configured
CPUs to report online. A missing CPU fails startup rather than reducing the
guest's CPU count. Other x86 APIC platforms retain the timed startup sequence.
In x2APIC mode an IPI is one ICR write, without error-status or delivery
polling.
Linux aarch64/KVM and macOS aarch64/HVF still require one vCPU and at least 256 MiB.
ARM64 uses the existing RAM base `0x80000000`, an Image/header entry at
`0x80200000`, FDT in `x0`, GICv3, the architectural timer and PSCI.
The Image header branches to `_start`; entering the ELF `_start` directly
does not establish the link register required by its load-address check.
The VMM copies the image into ordinary guest RAM and reserves the FDT tail.
Linux ARM KVM hosts without GICv3 fail explicitly for this kernel.
Captured task streams use raw virtio-serial character devices, separate from
the primary TTY. PID 1 discovers their names under `/sys/class/virtio-ports`.
Control sends poll the completion cursor and only synchronize with the device
when consuming a completion.
The default console is `hvc0`; `console=ttyS0` selects a serial console when
available. `/dev/console`, `/dev/tty` and PTYs remain available. Graphical VTs,
framebuffer devices and evdev are not built. An unsupported or unavailable
console fails initialization.
The guest supervisor can configure the virtio Ethernet device's IPv4 address,
netmask and on-link default gateway through socket ioctls. These operations
require `CAP_NET_ADMIN`; arbitrary route entries and device selection via
`SIOCADDRT` are unsupported.
`/proc/net/tcp` exposes IPv4 listeners; it does not enumerate established
connections or provide real queue and timer statistics.
Do not treat this as Linux syscall or workload compatibility.

The [direct IPv4 stream probe](../crates/pvisor-vm/README.md#experimental-direct-ipv4-stream)
exercises one host-paired IPv4 tuple over an internal virtio stream. It leaves
the application socket family and addresses unchanged and does not enable
direct routing for ordinary workloads.

The virtio stream driver notifies the device once per ready send burst and
once after replenishing a receive burst. It does not wait for additional
payload to fill a burst. Standalone control submissions still notify
immediately, subject to the device's notification suppression flag.

### Single-vCPU idle handoff

On Linux x86_64/KVM, opt in through `VmConfiguration::guest_idle_handoff`.
The embedded guest uses ABI v2 only with one vCPU; Linux-specific compaction
policy and SMP are unsupported for this guest. In idle, the APIC uses a
one-shot for the earliest pending guest timer. Host offers are capped at five
seconds. Elapsed time still advances from the TSC. Device interrupts can wake
the guest earlier. The handoff is independent of [tickless](#single-vcpu-tickless).
Clock reads on x86 interpolate from the TSC, including both coarse clocks
at millisecond resolution. Clock maintenance adds no idle deadline. Pending
guest timers still shorten offers, including the load-average timer at about
five seconds. Offload requires more than one second remaining by default.

On KVM with MSI injection, the guest registers a dedicated APIC wake vector
before enabling event-driven acquisition. The host sends one interrupt on arm
so a guest already in `HLT` can offer promptly; the interrupt grants no lease.
Steady-state unarmed idle needs neither probe-only wakeups nor PIO probes.
Without the negotiated extension, ABI v2 retains a
50 ms probe retry. Without opt-in, the guest does not offer a host lease.
The VMM parks the vCPU on an accepted offer until wake or claim. A claimed
pause requires explicit Host resume; the offer does not reclaim RAM.

The hardware fixture exercises arming after the guest blocks, claiming the
lease, revoking on virtio input while explicitly paused, and resuming on the
guest timer. It verifies both monotonic clocks advance across that wait and checks that a
long idle offer admits file-backed RAM offload at the default threshold.
Build with the native bundle embedded and run:

```sh
mkdir -p target
cc -static -O2 -Wall -Wextra -Werror pvisor-kernel/tests/idle_handoff.c \
  -o target/pvisor-native-idle-guest
export PVISOR_BUILD_NATIVE_KERNEL_BUNDLE="$(mise run kernel -- build -j4)"
PVISOR_CASE_IDLE_GUEST="$PWD/target/pvisor-native-idle-guest" \
  mise run test -- pvisor-vm -- --test native_idle_handoff --run-ignored only
```

### Filesystem transport

The [inline metadata path](../crates/pvisor-vm/README.md#virtio-fs-并发与冻结契约)
negotiates device feature bit 23. An idle ordinary queue can use bit 31 in its
MMIO notification value for `LOOKUP` or `GETATTR`. The guest checks the used
ring on return and waits for the ordinary IRQ if the worker owns the request.
On eligible Linux x86_64/KVM shares it defaults on for single-vCPU guests
or a single ordinary queue. On SMP, bit 25 enables synchronous foreground
`GETATTR`; bit 26 also enables `LOOKUP`. Other operations keep parallel workers.
Set `PVISOR_VM_FS_INLINE_METADATA=0` to disable it.

On eligible single-vCPU mutable passthrough roots, `PVISOR_VM_FS_QUEUE_HANDOFF`
defaults to `auto`. A request after an idle gap still uses inline metadata
when available, or ordinary worker notification. Closely spaced requests on
the same queue can instead poll the used ring briefly; repeated misses back
off. The poll samples only the used cursor. The guest rearms interrupts before
the synchronized completion read. On an `auto` miss, eligible metadata can
still complete inline if no worker has claimed it. `0` disables handoff; `1`
forces the bounded polling policy, not hardware eligibility. Neither mode
buffers writes across syscalls. See the
[transport contract and measurements](../benchmark/evidence/native-queue-handoff.md).

**IRQ read-to-ack.** For a Rust native guest on Linux x86_64/KVM, the VMM
offers private virtio-fs feature bit 22 under the MMIO vendor ID `pVis`
(little endian). Set `PVISOR_VM_FS_IRQ_READ_ACK=0` to disable it.
Only a modern x86 MMIO filesystem
driver that selects the bit and completes `FEATURES_OK` and `DRIVER_OK` uses
the private register. Other devices, PCI, and older hosts/guests keep their
normal interrupt protocol. [Linux firmware](../fw/README.md#linux-virtio-fs-notifications)
negotiates the same transport. Native-kernel snapshots remain unsupported.

One aligned 32-bit read at MMIO offset `0x1fc` atomically takes the pending
causes before callbacks: bit 0 drains used rings, bit 1 signals a config
change, both dispatch both, and zero dispatches neither. The ordinary
`InterruptStatus` read remains observational and `InterruptACK` still works.
The private read does not clear causes before activation, after failure or
after reset; reset requires fresh negotiation. The producer still publishes
the used entry, sets the cause and signals irqfd. A cause arriving after the
take remains pending for its IRQ; a delayed pulse can find nothing to do.
Interrupt-controller EOI, queue notification suppression and FUSE replies
are unchanged. This removes one synchronous MMIO access per handled fs IRQ,
not one IRQ per write. It does not buffer writes or poll the CPU.

Path-based `stat`, `lstat`, `newfstatat` and default-sync `statx` can reuse
attributes obtained for the final inode during that lookup. If none were
obtained, or `statx` specifies `AT_STATX_FORCE_SYNC` or `AT_STATX_DONT_SYNC`,
the kernel uses the resolved path's normal metadata operation. Mount IDs
still come from the resolved mount. This does not extend TTLs, change
directory search checks or change descriptor-only queries.

In directories that revalidate positive entries, inserting a cached name
above a soft target of 1,024 entries checks at most two candidates for
reclamation. A successful removal moves the newest name into the vacated
slot. The next insertion probes that slot again, advancing after 32 removals
or immediately past a protected entry. A stream of one-use names therefore
does not cycle through the entire resident set on every pass.
Virtio-fs drops negative entries or unused metadata-only entries
with expired entry TTLs; it does not issue sibling `LOOKUP`s to prune.
Live paths, mountpoints, page caches and inode extensions such as watches
can keep a directory above the target. Lookup of the requested name still
uses the filesystem's normal revalidation rules. Dropped inodes release
their full lookup counts outside VFS locks: a mount queues the first
release immediately and groups pending releases into batches of up to 128.
The [directory-cache
comparison](../benchmark/evidence/native-guest-wide-directory.md) separates
first traversal from repeated scans of a working set larger than the cache.

On staged OverlayFS with explicitly immutable lowers and a guest-exclusive
upper, virtio-fs can import positive entries with the Linux firmware's
`READINDEX` protocol when DAX and host writeback are off.
Four distinct successful host lookups in a directory
admit a 16 KiB page. A hit and at least three quarters consumption can admit
one continuation of up to 512 KiB. Each mount retains at most one such image.
Already imported entries can revalidate matching live dentries in the same
directory, credential context and request generation. Guest requests that
may change names or attributes invalidate that generation. Directory search
permissions still run through VFS; unimported names, negative lookups and
userspace enumeration use ordinary FUSE. Imported attributes do not extend
ordinary inode TTLs. Set `PVISOR_VM_FS_RNGK_READINDEX=0` to disable the
default-on path. `PVISOR_VM_GUEST_CACHE=0` also disables the protocol.

### Immutable lower data in the Rust guest

Linux-hosted Rust guests automatically use the
[immutable-data OPEN protocol](../crates/pvisor-vm/README.md#independent-immutable-lower-data-objects)
on eligible overlay files. Neither an immutable rootfs nor an entirely immutable
workspace is required: read-only files from an immutable physical layer or a
pinned stable content provider qualify even when another layer is live.
Every open still resolves the merged name on the host. Only a read-only handle
with an immutable object receipt gets a separate fixed-size guest page cache.
Reads and file-backed faults use that backing even after copy-up, truncation,
replacement or unlink. Shared writable mappings are denied; private mappings
use copy-on-write. Adjacent misses in the existing read-fault window can share
one FUSE request. A fallback open uses the ordinary inode path, not previously
retained immutable pages. The option does not change shared-directory TTLs,
write acknowledgement, stage recording, or who may apply changes.

After the last open or mapping closes, each mount may retain up to 1024
objects, with a resident-page budget of `min(guest usable RAM / 32, 16 MiB)`.
Empty caches and objects larger than the budget in resident bytes are not
retained. Reopening an evicted object refetches bytes through the new handle.
This is a bound on **idle data pages per mount**, not on active mappings or
total VM memory. `PVISOR_VM_FS_LOWER_DATA_CACHE=0` disables the automatic
data policy. Plain mutable passthrough and unqualified bind mounts are unchanged.

### Lazy read-only open on immutable shares

On an explicit `immutable_filesystem` attachment without synthetic entries,
pVisor can advertise the native guest's immutable-open capability. The first
plain read-only open of a regular inode still needs a successful host `OPEN`.
With the same wire credentials and flags, later opens can stay guest-local.
Read, `mmap`, `SEEK_END`, and sync bind once with the opener's saved
credentials. Closing an unbound file does not issue `RELEASE`.

The inode remains referenced while the file is open. The optimization relies
on the caller keeping the share's bytes, metadata, ancestors and aliases
unchanged. Ordinary read-only passthrough, overlays, and older hosts keep
eager opens. `PVISOR_VM_GUEST_CACHE=0` disables the capability.
See the [KVM contract and request counts](../benchmark/evidence/native-lazy-open.md).

### Wall-clock deadline diagnostic

Wall-clock timer queues request their earliest APIC deadline instead of
being scanned by the scheduler tick. The idle loop uses that same hardware
deadline. Runqueue changes arm a one-shot preemption deadline when there is
competition. Only the first item queued behind an empty work queue notifies;
it wakes an idle worker on the submitting CPU, which needs no IPI and does
not preempt the submitter. A busy local worker drains the item when its
current item returns, and the pool monitor is woken to watch for a stall.
A CPU without a worker wakes an idle remote worker, or else the monitor.
The monitor creates a missing worker
immediately, then adds one only after 100 ms without a completed item while
work remains queued.
The wall-only diagnostic
keeps the 1 kHz tick while busy for CPU-time accounting and POSIX CPU-time timers.

To compare the periodic and wall-only modes, use the same native-enabled
`vm_api_case` on Linux x86_64/KVM:

```sh
root=$(mktemp -d "$PWD/target/wall-deadline.XXXXXX")
cc -static -pthread -O2 -Wall -Wextra -Werror pvisor-kernel/tests/wall_deadline.c -o "$root/probe"
for mode in periodic deadline; do
    mkdir "$root/$mode"
    cp "$root/probe" "$root/$mode/probe"
    enabled=0
    if [ "$mode" = deadline ]; then enabled=1; fi
    PVISOR_GUEST_KERNEL=rust-native PVISOR_DIAG_NATIVE_TICKLESS=0 \
        PVISOR_DIAG_NATIVE_WALL_DEADLINE="$enabled" \
        timeout 20 target/release/examples/vm_api_case \
        --rootfs "$root/$mode" --cpus 1 --memory 256 -- /probe "$mode"
done
```

The fixture verifies deadline replacement, cancellation, periodic timerfd
and futex timeouts. It checks that idle hardware interrupts and busy timer
softirqs decrease without removing the busy-time tick. The final 256 samples
measure wake lateness relative to a 200 µs timerfd deadline, not throughput.

To check preemption without voluntary yields and alarm delivery through
the worker pool, also build `tests/deadline_scheduler.c` with
`cc -static -pthread -O2 -Wall -Wextra -Werror`. Run the resulting probe with
no arguments and the same VM settings as the `deadline` arm.
Expect `DEADLINE_SCHEDULER_OK` and an authenticated exit of zero.

### Multi-vCPU idle tickless

Multi-vCPU Rust native guests on Linux x86_64/KVM default to per-vCPU idle
tick suppression and one-shot preemption. The boot CPU owns the shared wall
timer deadlines; remote changes request a rearm without waiting.
Busy vCPUs retain the 1 kHz CPU accounting tick so process timers continue to
include work done by threads running on different vCPUs. To restore periodic
mode, set `PVISOR_DIAG_NATIVE_TICKLESS=0` and leave
`PVISOR_DIAG_NATIVE_WALL_DEADLINE` unset. Host idle handoff remains single-vCPU.

To validate, run `wall_deadline.c` with four vCPUs, once with
`PVISOR_DIAG_NATIVE_TICKLESS=0` and `/probe smp-periodic`, then with both
diagnostic variables unset and `/probe smp-deadline`. Both runs must report `SMP_DEADLINE_OK` after
validating an earlier wall deadline on an AP and a process CPU timer that
expires while a peer thread runs on a different vCPU. The second run must
also observe the reduction in idle IRQs.

### Single-vCPU tickless

The pVisor VMM defaults to tickless for single-vCPU Rust native guests on
Linux x86_64/KVM, independently of idle handoff. On aarch64, the Rust guest
uses the architectural counter for interval accounting and delivers CPU
timer events on the existing periodic interrupt. Set
`PVISOR_DIAG_NATIVE_TICKLESS=0` for the sampled-accounting control on ARM.
With KVM steal time the execution clock deducts host scheduling delay. Without
that facility it charges elapsed TSC time, including host preemption during
a running task’s interval.

Set `PVISOR_DIAG_NATIVE_TICKLESS=0` to restore the periodic path when idle
handoff is disabled. With handoff enabled, the guest still uses one-shots while
idle. `PVISOR_DIAG_NATIVE_WALL_DEADLINE=1` selects wall and preemption
deadlines with a busy-time accounting tick. An explicit
`PVISOR_DIAG_NATIVE_TICKLESS=1` takes precedence over the wall-only setting.

The APIC wakes for wall timers, CPU-runtime timers, and scheduler deadlines.
Explicitly recurring workload and load-average timers still run.

Set `PVISOR_DIAG_NATIVE_TIMER_STATS=1` to append one
`pvisor_tsc_deadline_writes <cpu> <writes>` row per vCPU to guest
`/proc/stat`. Subtract readings around the workload. The count includes
periodic rearms, one-shot arms, and writes of zero to disarm. A count-mode
APIC reports zero. Run the static `tests/wall_deadline.c` probe with
`timer-stats` in the instrumented guest or `timer-stats-off` in a default
guest to check the rows around a sleep. Host KVM exit counts require
separate host measurements.

The CPU clock samples time at user/kernel transitions and task switches. A CPU-time timer rechecks
the charged runtime when the APIC fires and rearms if not yet due. KVM
steal time does not distinguish time spent in host exit handling or a
deliberate pause of a busy vCPU; this mode does not provide exact accounting
for those intervals. HVF includes time spent handling an exit and host descheduling
in the active interval. A blocked or idle task accrues no CPU time.

With both diagnostic variables unset, run `wall_deadline.c` with `tickless`
to check that a lone busy task no longer sees the periodic tick. Build
`tests/cpu_runtime.c` with `cc -static -O2 -Wall -Wextra -Werror` and run it with `ordinary`, or
with `contended` while a CPU-bound host process competes on the same logical
CPU. It verifies that sleeping does not advance thread CPU time, and that
process and thread CPU timers wait for execution time, not just wall time.
The profiling timer checks total CPU time and compares it with the enclosing
`getrusage` deltas; the workload does not require a fixed system-time share.
The `burst` case schedules 250 half-millisecond bursts two milliseconds apart.
It checks the process clock, `getrusage`, task stat ticks and root cgroup CPU usage.
See the [CPU-runtime engineering measurements](../benchmark/evidence/native-cpu-runtime.md)
for the measured cost of this mode.

## Tests and hardware acceptance

On Linux x86_64/KVM `vm_api_case` runs the guest supervisor and a static
workload on a writable virtio-fs root. The workload checks the boot ID, reads
back its write, rejects forged exit ioctls, and exits with code 7.
On Apple Silicon, the aarch64 Rust guest passed this workload on HVF with
one vCPU and 256 MiB. The VM used the embedded Rust kernel and supervisor,
returned exit code 7, and persisted the expected file on the host. ARM KVM
workload acceptance remains pending.

`tests/clock_refresh.c` calls both coarse clocks directly through the guest
vDSO after a 1.25 s sleep and during a 400 ms userspace loop. It checks the
coarse values against raw clock syscalls. Build it as a static Linux binary
for the guest architecture and run it as `/probe` with a 15 s host timeout.
On aarch64/HVF it returned `CLOCK_REFRESH_OK` with exit code zero using the
existing periodic architectural timer. The same guest passed
`wall_deadline.c periodic`, `cpu_runtime.c ordinary` and the short-burst
accounting regression. The two-thread scheduling probe passed
`SCHED_OTHER`, `SCHED_RR`, thread join and signal delivery. For the paired sampled control and interval results,
see the [engineering record](../benchmark/evidence/native-cpu-runtime.md#apple-silicon-hvf-short-burst-accounting).

To repeat the clock probe on Apple Silicon, run from the repository root
with the development toolchain, Zig and Python 3. Set `PVISOR_KRUNFW_PATH`
to the host-loadable firmware library if the runner also needs embedded
Linux firmware.

```sh
export PVISOR_BUILD_NATIVE_KERNEL_BUNDLE="$(mise run kernel -- build --architecture aarch64)"
mise exec -- cargo build --locked -p pvisor-vm --features init-blob --example vm_api_case
run_dir=$(mktemp -d)
cp target/debug/examples/vm_api_case "$run_dir/runner"
codesign --force --sign - --entitlements crates/pvisor/macos-hypervisor.entitlements "$run_dir/runner"
mkdir -p "$run_dir/root"/{dev,proc,sys,tmp}
zig cc -target aarch64-linux-musl -O2 -static pvisor-kernel/tests/clock_refresh.c -o "$run_dir/root/probe"
PVISOR_GUEST_KERNEL=rust-native python3 - "$run_dir" <<'PYTHON'
import pathlib, subprocess, sys
work = pathlib.Path(sys.argv[1])
subprocess.run([work / "runner", "--rootfs", work / "root", "--cpus", "1",
                "--memory", "256", "--task-stdio", "--", "/probe"],
               stdin=subprocess.DEVNULL, timeout=15, check=True)
PYTHON
```

```sh
mise run kernel -- test
mise run test -- pvisor-vm
mise run test-doc -- pvisor-vm
```

Tests cover source trimming, local build inputs, ELF layout, selector
validation and bundle integrity. They also check that repository ignore rules
do not exclude build inputs, including the OSDK's source directory named `build`.
Clean-source build validation must use a Git export rather than local untracked files.
Real VM acceptance additionally requires
shared-rootfs reads/writes, the unmodified guest supervisor and authenticated
exit codes. A boot or successful compilation alone does not meet that bar.

An ARM64 boot-only diagnostic can run on an x86 host with `qemu-system-aarch64`:

```sh
python3 pvisor-kernel/tests/boot_arm.py --qemu /path/to/qemu-system-aarch64 \
  --bundle /absolute/path/printed/by/the/aarch64/build
```

It checks CPU/MMU/FDT/GICv3 initialization, the first kernel thread and PSCI
shutdown after the expected missing-virtio-fs-root error. It uses QEMU's FDT
and an entry trampoline, not the pVisor VMM. It supplies no rootfs, does not
execute a workload and does not establish KVM/HVF compatibility.

A static hardware workload is provided in `tests/guest.rs`:

```sh
mise exec -- rustc --edition=2021 --target x86_64-unknown-linux-musl \
  -C linker=rust-lld pvisor-kernel/tests/guest.rs -o target/native-kernel-smoke-guest
```

Copy it to a fresh disposable rootfs as `/probe` and use the test-only
`vm_api_case` example with argument `7` under a caller-owned deadline.
The probe must be built with the native payload embedded for native selection.
It checks file write/read,
stdout/stderr emission and rejection of forged supervisor ioctls from a
non-PID-1 process. The expected authenticated exit code is 7.
For the buffered-read regression, prepare a 4 MiB `/read-fixture` with
byte `i` equal to `(i / 4096 + i % 251) % 256` (integer division) and
append `--check-read-fixture` after `7`. The workload warms one page,
verifies an unaligned multi-batch read spanning it, and checks the short
read at EOF. See the [filesystem A/B](../benchmark/evidence/rust-kernel-filesystem.md).

On a mutable virtio-fs root, a buffered `readv` or `preadv` validates the open
file once for the whole syscall, not once per nonempty destination. It applies
the same size/mtime invalidation as `pread`, then copies the contiguous file
range under the inode read lock. This benefits callers scattering records into
separate buffers. It does not establish a snapshot against concurrent host
writes, extend a TTL, batch discontiguous file offsets, or remove validation
from a loop of independent `pread` calls. Direct I/O still reads from the host.
`lseek(SEEK_SET)` and `lseek(SEEK_CUR)` do not need the file length and no
longer issue an EOF query. `SEEK_END` still validates live EOF.

The standalone scatter probe checks contents, file position, short reads, EOF,
and a fault after a completed segment. Run it in a fresh writable root:

```sh
root=$(mktemp -d "$PWD/target/readv.XXXXXX")
cc -static -O2 pvisor-kernel/tests/readv.c -o "$root/probe"
PVISOR_GUEST_KERNEL=rust-native timeout 30 /path/to/vm_api_case \
  --rootfs "$root" --cpus 1 --memory 256 -- /probe check /records
```

For request counts only, run with `PVISOR_FS_PROFILE=1` and `profile` instead
of `check`. After warming all pages it issues 128 `preadv` calls, each with
eight nonempty fields. `SCATTER_BEGIN` / `SCATTER_END` bracket just this loop.
Compare the same protocol instance's cumulative checkpoints across it; the
trailing `fstat` adds one `GETATTR`. With a zero attribute TTL, expect 129
`GETATTR` versus 1,025 on #212, and no data `READ` in either delta. Neither
the diagnostic pauses nor these request counts are throughput measurements.
`profile-seek` uses the same shuffled offsets and checkpoints, with 128 pairs
of `lseek(SEEK_SET)` and scalar `read`. Expect 129 versus 257 `GETATTR`,
including the checkpoint, and zero `READ`.

`7 --check-tmpfs-read` needs only a fresh root and the guest's `/dev/shm`.
It checks that sparse reads return zeros and leave the destination past EOF
untouched, including with two readers racing a truncate/regrow loop. Run on
two vCPUs with 64 MiB under a 30-second deadline. Reading every page of a
96 MiB hole must complete with authenticated exit 7.

`--check-write-cache` instead tests sparse write-only I/O, a subsequent
buffered read or shared mapping, and truncate/regrow. After exit, `/mapped`
and `/buffered` must each contain 8192 zero bytes followed by `78 00 00`
(hex). On two vCPUs it also races first mapping against a write to a warmed
file, dirties a byte through that mapping and unmaps before `fsync`; verify
`/write-map-race` contains exactly `WM` on the host. The guest also tests
set-ID bits and file-capability removal on its own tmpfs before and after
dropping effective `CAP_FSETID`.

To check full, short and failed host write acknowledgments on Linux x86_64/KVM,
run the following in Bash with `vm_api_case` built against the candidate kernel.
The file-size limit applies to the host runner, not the guest application.
The fixture creates a sparse file on a fresh passthrough root.

```sh
root=$(mktemp -d "$PWD/target/write-ack.XXXXXX")
mise exec -- rustc --edition=2021 --target x86_64-unknown-linux-musl \
  -C linker=rust-lld pvisor-kernel/tests/write_ack.rs -o "$root/probe"
(
  trap '' XFSZ
  PVISOR_GUEST_KERNEL=rust-native timeout 30 prlimit --fsize=1073741824 \
    target/release/examples/vm_api_case --rootfs "$root" --cpus 1 --memory 256 \
    -- /probe write /subject
) && "$root/probe" verify "$root/subject"
python3 pvisor-kernel/tests/warm_write.py --binary target/release/examples/vm_api_case \
  --guest "$root/probe"
```

The second probe warms two pages through a reader, changes neighboring bytes
on the host, then issues a short write and a failing write on a guest writer.
The host checks the accepted prefix, untouched neighbors and length **before**
the guest calls `fsync` and again after exit.

On virtio-fs, buffered reads alone use a private clean page cache. A write
evicts overlapping pages under the inode lock and sends only the caller's
bytes on its own file handle. It returns the host's accepted count or error;
subsequent buffered reads refill evicted pages from the server. `fsync` does
not scan this clean cache, but still sends and waits for the server `FSYNC`.
Handing out the cache VMO (including for `mmap`) switches the inode to its
mapped write-through and flush path under the same lock. This transition is
permanent: a dirty page can remain after a mapping ends.
See the [write-path experiment](../benchmark/evidence/rust-kernel-write-path.md).

When the server returns `FOPEN_KEEP_CACHE`, closing a cached file still
flushes dirty pages but retains clean pages. Opens without the flag still
invalidate cached data. To verify copy-up across this boundary, start the
smoke guest with `7 --check-keep-cache-copy-up` on a staged OverlayFS root
whose immutable lower contains `/keep-cache-source` (8192 `a` bytes).
Expect exit 7, an unchanged lower, and an upper with `new` at offset 4095.

For ordinary writes, virtio-fs can reuse the absence of set-ID bits until
the server's original attribute deadline. Writes expire general attributes
without extending that deadline. A mode change refreshes or invalidates the
cached result; an expired result and files with set-ID bits keep the normal
privilege checks.

`syncfs` sends `FUSE_SYNCFS` and propagates backend errors to the caller and
the guest supervisor's exit check. A legacy server's `ENOSYS` retains the
write-through behavior and is not a durable-stage acknowledgement.

The [write-path probe](tests/write_path.rs) runs as UID/GID 1000 without
effective capabilities. It tests set-ID clearing after `chmod`, then writes
4 MiB in 1 KiB calls. `shared` writes and publishes on virtio-fs; `local`
writes on guest tmpfs and exports one new file to virtio-fs in larger chunks.
The probe reports separate write, local completion and publication times.
It does not provide an overlay importer or crash recovery for guest RAM.

```sh
root=$(mktemp -d "$PWD/target/write-path-root.XXXXXX")
mkdir -m 0777 "$root/output"
mise exec -- rustc --edition=2021 --target x86_64-unknown-linux-musl \
  -C linker=rust-lld -O pvisor-kernel/tests/write_path.rs -o "$root/probe"
PVISOR_GUEST_KERNEL=rust-native timeout 30 /path/to/vm_api_case \
  --rootfs "$root" --cpus 1 --memory 512 -- /probe shared
"$root/probe" --verify "$root/output/ready"
```

Use a new root with `local` for the comparison. Neither arm counts VM
startup, exit or the separate host byte verification in its phase times.

The [directory probe](tests/readdir.rs) checks short buffers, retry after
`EINVAL`, resume from a directory cookie, rewind, EOF and exact names across
several buffer sizes. Rust native virtio-fs sizes `READDIR` from the caller's
buffer, between one page and 32 KiB, without caching directory entries across
calls. To run it with a native-enabled `vm_api_case`:

```sh
root=$(mktemp -d "$PWD/target/readdir-root.XXXXXX")
mkdir "$root/readdir-fixture"
python3 - "$root/readdir-fixture" <<'PY'
from pathlib import Path
import sys

directory = Path(sys.argv[1])
for index in range(8192):
    (directory / f"entry-{index:05}").touch()
PY
mise exec -- rustc --edition=2021 --target x86_64-unknown-linux-musl \
  -C linker=rust-lld -O pvisor-kernel/tests/readdir.rs -o "$root/probe"
PVISOR_GUEST_KERNEL=rust-native timeout 30 /path/to/vm_api_case \
  --rootfs "$root" --cpus 1 --memory 512 -- /probe
```

Expect exit 0 and four `READDIR_OK` records. The reported time covers one
resident scan and decoding, not VM startup, close or exit.

The [reader-fanout probe](tests/read_handles.rs) opens one regular file
1, 32 or 256 times, then reads 1,024 shuffled pages through the first fd.
Create `/subject` with 1,027 × 4,096 bytes, byte `i` equal to
`(i / 4096 + i % 251) % 256` (integer division). Use the same static
probe build and fresh-root VM recipe above, passing the handle count as
its only argument. Each run verifies the bytes, continued reads with
mixed-access and closed handles, and EOF before printing `READ_HANDLES_OK`.
See the [paired results and limits](../benchmark/evidence/native-fs-boundaries.md).

To verify captured streams on Linux x86_64/KVM, run the same static workload
with the embedded-kernel probe:

```sh
python3 pvisor-kernel/tests/task_stdio.py --binary /path/to/vm_api_case \
  --guest target/native-kernel-smoke-guest
```

This checks immediate EOF and a multi-page binary input, byte-exact stdout,
separate stderr, shared-rootfs contents and exit status in fresh two-vCPU VMs.
It also checks that graphical devices are absent, a PTY pair can transfer data,
and a block-special inode can be created but cannot open a character device
with the same major and minor numbers.

### Signal delivery on syscall return

When both the thread and process pending queues are empty, the return path
skips locking the process signal dispositions. It still converts internal
restart errors and restores temporary signal masks. A nonempty queue uses
the normal locked selection path, even if its signals are masked or ignored.
The [KVM regression probe](tests/signal_return.c) checks mask restoration,
interrupted versus restarted pipe reads, and concurrent process- and
thread-directed delivery. See the [syscall and pipe comparison](../benchmark/evidence/native-guest-signal-return.md).

### KVM metadata acceptance

On Linux x86_64/KVM, validate `newfstatat` against host mutations with inline
metadata enabled and disabled. This probe disables handoff to isolate inline dispatch:

```sh
cc -static -O2 pvisor-kernel/tests/stat_visibility.c -o target/native-stat-visibility
python3 pvisor-kernel/tests/stat_visibility.py --binary target/release/examples/vm_api_case \
  --guest target/native-stat-visibility
```

CI runs the same checks and verifies that the default and disabled modes
use different paths. To reproduce the full check with native-enabled
`vm_api_case` and `guest_metadata_case`:

```sh
mise exec -- rustc --edition=2021 --target x86_64-unknown-linux-musl -C linker=rust-lld -O \
  crates/pvisor-vm/src/probes/guest_metadata_guest.rs -o target/metadata-guest
python3 pvisor-kernel/tests/fs_metadata.py \
  --vm-api target/release/examples/vm_api_case --stat-guest target/native-stat-visibility \
  --metadata-case target/release/examples/guest_metadata_case --metadata-guest target/metadata-guest \
  --output target/native-fs-metadata --seed 1 --seed 314159 --seed 57596
```

Use a fresh output directory per run. The staged probe checks paged lookup,
rename over an existing entry, an open fd across rename, deletion and recreation,
copy-up, and non-root directory search. Each `--seed` adds a fresh two-vCPU VM
with two request queues, concurrent stats and seeded namespace changes. It
checks old descriptors and final file state. The seed controls the operations,
not thread scheduling.
On a mutable root the wide-directory probe adds 3,072 positive and 3,072
negative lookups and checks the increase in host `LOOKUP` requests. It also
checks an open fd across rename, an inotify watch, and a nested tmpfs mount
while the directory cache is under pressure. A separate 512-name scan compares
`LOOKUP` and `GETATTR` counts for `newfstatat`, default `statx` and its two
explicit synchronization modes at zero TTL.
The nested scan also checks that walking one extra directory costs a `LOOKUP`
but not a second `GETATTR` per file: the same walk uses the directory lookup
reply for its search-permission check. No observation crosses a mount change
or is retained for a later syscall.
The exclusive-create probe checks that `open(O_CREAT | O_EXCL)` uses FUSE
`CREATE` rather than separate `MKNOD` and `OPEN` calls, and verifies mode,
content, and an existing file's non-truncation. `ENOSYS` falls back to the
separate operations; other server errors propagate.
Exclusive create reuses the parent attributes from the same walk and lets
atomic `CREATE` decide absence when no positive dentry appeared. The fallback
still checks absence before creating separately.
The removal probe checks trailing-slash errors and a non-writable parent.
`unlink` and `rmdir` can use attributes from the same parent path walk for
the permission check; post-unlink link count and notification behavior are unchanged.
The open probe compares buffered, direct and truncating open request counts,
symlink following, and permission denial after a mode change. Ordinary buffered
regular-file opens use the terminal lookup's observation for the access check;
truncation and direct I/O still use the ordinary permission lookup.
These are correctness checks, not timing gates.

### KVM memory acceptance

Run on Linux x86_64 with KVM, host KSM advice support, and permission to
read `/proc/<child>/mem` and `/proc/<child>/pagemap` for child runners.
Use a directory on a disk filesystem for `--backing-dir`; tmpfs cannot
demonstrate a reduction in file-backed residency.

```sh
# Set to the bundle directory printed by `mise run kernel -- build`.
export PVISOR_BUILD_NATIVE_KERNEL_BUNDLE=/absolute/path/to/bundle
mise exec -- cargo build --locked -p pvisor --example native_memory_case
mise exec -- rustc --edition=2024 --target x86_64-unknown-linux-musl \
  -C linker=rust-lld -C opt-level=2 pvisor-kernel/tests/memory_guest.rs \
  -o target/native-memory-guest
python3 pvisor-kernel/tests/memory.py --binary target/debug/examples/native_memory_case \
  --guest target/native-memory-guest --backing-dir target
```

Repeat with `--firmware /absolute/path/to/libkrunfw.so.5` to run the same
memory checks on the Linux guest. Use the path printed by `mise run fw -- build`.

The probe checks KSM advice and guest readback without claiming KSM merges or
changing the host scanner. It measures host residency before and after manual
file-backed offload, then verifies the same workload's bytes after resume. Two
separate VMs must map identical workload pages to the same physical-pool file
slots before one writes. The writer verifies its changes, the other VM verifies
the original bytes, and both must exit through the guest supervisor.

These are host memory mechanisms. The memory probe does not exercise
cooperative idle offload. Snapshot/restore COW is unsupported; the physical
pool tests live sharing, not snapshot-backed cloning.

### x86_64 vCPU/RAM matrix

Build the native payload and the VM API probe, then run the matrix on a host
with `/dev/kvm`. Use the static guest compiled above:

```sh
export PVISOR_BUILD_NATIVE_KERNEL_BUNDLE="$(mise run kernel -- build -j4)"
mise exec -- cargo build --locked -p pvisor-vm --example vm_api_case
python3 pvisor-kernel/tests/resource_matrix.py \
  --binary target/debug/examples/vm_api_case \
  --guest target/native-kernel-smoke-guest --repeat 3
```

The matrix covers odd CPU counts, the 16→17 MiB admission step, and up to
64 vCPUs. Each case checks that the initial affinity mask contains exactly the
configured CPUs and that concurrent userspace threads actually execute on
every vCPU. It also checks named stdio, shared-rootfs contents and authenticated
exit status. Use `--case VCPUS:MIB` (repeatable) to target particular pairs.
Each run gets a fresh rootfs and has a 30-second deadline; increase `--timeout`
on hosts with fewer physical CPUs.

`tests/affinity.c` checks that `fork` and `pthread_create` inherit a singleton
CPU mask, run on that CPU, and keep the inherited mask after the creator
changes its own. Compile with `cc -static -O2 -Wall -Wextra -Werror -pthread`
and run as `/probe` in a fresh root with two vCPUs. Expect
`AFFINITY_INHERITANCE_OK` and exit zero.

On an AMD Ryzen 7 9700X KVM host, the matrix passed at 10 vCPUs with 16 MiB
and 64 vCPUs with 96 MiB. Alpine through `pvisor run` also reported the
configured CPU count at both sizes. With admission bypassed
for diagnosis, a single-vCPU probe passed at 8 MiB but the image did not fit
at 7 MiB. Before boot-stack reclamation, a 16-vCPU boot at 16 MiB exhausted
the kernel heap. These observations do not extend the supported sizes.

The x86 image starts at 2 MiB rather than 128 MiB. The guest uses 64 KiB task
stacks. Virtio-fs small DMA pools grow on demand per device. Each direction
retains at most one control buffer of up to one page for the next request of
the same length. Reuse requires exclusive ownership: neither an in-flight
descriptor nor a caller parsing a reply may still hold the buffer. This saves
allocation, not FUSE requests, and does not extend metadata validity.
Each direction's large arena is shared across devices and reserved on its first allocation over
one page. Together the arenas use at most one eighth of usable RAM (up to
16 MiB total); requests that do not fit use per-request DMA. Network pools
are created only for a discovered NIC: RX pages are posted at device start,
and TX pages are allocated on use. Each AP releases its boot stack
after switching to its first task. Startup still needs all of those stacks
and the per-CPU kernel workers still consume RAM as vCPU count rises.

For a footprint comparison, build `tests/boot_memory.rs` like `tests/guest.rs`
and run it with `vm_api_case --task-stdio` in a fresh root. Keep stdin open.
At `BOOT_MEMORY_READY`, record the guest's `MemFree` and the runner's
`/proc/<pid>/smaps_rollup` `Pss`, then write `!` to stdin and require exit 0.
Compare identical guest binaries, vCPU/RAM and shares. Guest free pages and
host residency are different measurements; neither is a VM density limit.
The [KVM engineering comparison](../benchmark/evidence/native-guest-boot-resources.md)
separates AP startup, headless VT allocation, and DMA pools.

## License

This imported source is primarily MPL-2.0, not Apache-2.0. See `LICENSE-MPL`,
`.licenserc.yaml`, per-file notices and `IMPORT.md`. Keep modified source and
applicable license notices with redistributed kernels. See `IMPORT.md` for
the matching Linux vDSO sources and rebuild procedure.
