# RNGK lazy open on an immutable share

Question: can repeated open/close stay in the guest on a host-certified
immutable share without removing permission checks or delaying handle binding
past the first operation that needs it? This is a scoped engineering
diagnostic, not a replacement for the mutable CLI workspace row.

On one Linux x86_64/KVM host, the same CLI-free SDK probe and native kernel
ran three interleaved pairs of fresh 2-vCPU / 512 MiB VMs pinned to CPUs
0 and 1. Each pair used the same prepared Python root, immutable regular
file (`0400`, `abc\n`) and `immutable_filesystem` attachment. The off arm
used `PVISOR_VM_GUEST_CACHE=0`; both arms collected request profiles. The
measured loop is 4,096 executes of open/close after one warmup open.

| Cache negotiation | `OPEN` on the share, including warmup | `RELEASE`, including warmup | Measured loop ms (three samples) | Median ms |
| --- | ---: | ---: | --- | ---: |
| Off | 4097 | 4097 | 250.650, 250.095, 146.030 | 250.095 |
| On | 1 | 1 | 6.096, 6.169, 6.149 | 6.149 |

The ordinary `read_only_filesystem` probe retained 4,097 `OPEN` and
4,097 `RELEASE`. A separate immutable `bind` run checked simultaneous
reads of one file description, `SEEK_END`, `fsync`, private mmap and
close-before-readback, guest write/unlink rejection, denied opens under
other credentials, and an inherited fd whose first read runs after the
child changes UID and GID. These probes completed with
`NATIVE_LAZY_OPEN_PASS`. Timing includes profiling overhead and does not
describe the default mutable overlay path.

Build using the native bundle and the existing prepared Python toolroot:

```sh
PVISOR_BUILD_NATIVE_KERNEL_BUNDLE="$NATIVE_BUNDLE" mise exec -- \
  cargo build --release --locked -p pvisor-vm --features init-blob --example native_lazy_open_case
PVISOR_GUEST_KERNEL=rust-native PVISOR_FS_PROFILE=1 \
  target/release/examples/native_lazy_open_case "$TOOLROOT" "$IMMUTABLE_SHARE" immutable close
```

The immutable share must contain `probe` with the above mode and bytes.
Use `readonly close` for the unqualified control, or `immutable bind`
for the correctness path. Raw stdout, stderr and the build receipt path
are retained under `benchmark/.data/native-lazy-open/`.

The same probe also accepts `H01`, `H02`, or `H03` in place of `close`.
For those workloads, the share must contain `hot/f000.bin` through
`hot/f127.bin` from the frozen filesystem microbenchmark fixture, and
the prepared toolroot must contain `/bench-artifacts/payload`. The probe
mounts the share and executes the existing workload binary, so input
validation, byte counts and the three resident rounds are unchanged.

## Multi-file retest without profiling in the timing samples

On the same KVM host, each hot-open variant used nine randomized pairs of
fresh RNGK VMs. Each environment ran three resident rounds over 128 verified
4 KiB files, with 4,096 measured operations per round. Both arms used the
same immutable attachment and binaries; only `PVISOR_VM_GUEST_CACHE` changed.
The 54 timing environments completed successfully with profiling off, and
the fixture bytes matched their original hashes afterwards.

Milliseconds, medians across environments after summing the three rounds.
The last two columns include the guest setup clock, but not validation
or VM startup/exit. Adding setup and loop medians would be a different
statistic.

| Workload | Timed loop off | Timed loop on | Setup + loop off | Setup + loop on |
| --- | ---: | ---: | ---: | ---: |
| H01 open/close | 741.039 | 20.382 | 787.900 | 64.776 |
| H02 open/read/close | 1303.047 | 1314.679 | 1350.602 | 1363.458 |
| H03 pre-open and reuse fd | 28.547 | 49.926 | 96.765 | 99.264 |

H01 was faster with lazy open in all nine pairs. H02 was faster in four
of nine pairs; binding moves to the first read but does not eliminate a
request when every open reads. H03 moves binding from pre-open setup into
the first measured reads. The paired median change in setup plus loop was
only +2.192 ms, compared with +20.151 ms when counting the loop alone.

Separate fresh diagnostic VMs, not part of the timing sample, gave the
following final counters on the test share. The root filesystem is a
separate device. Counts include fixture warmup, which opens and reads all
128 files once per round.

| Workload and attachment | `OPEN` off → on | `RELEASE` off → on | `READ` off → on |
| --- | ---: | ---: | ---: |
| H01 immutable | 12672 → 384 | 12672 → 384 | 384 → 384 |
| H02 immutable | 12672 → 12672 | 12672 → 12672 | 12672 → 12672 |
| H03 immutable | 768 → 768 | 768 → 768 | 768 → 768 |
| H01 ordinary read-only (cache on only) | 12672 | 12672 | 384 |

Raw files, launch settings and input hashes are in
`benchmark/.data/native-lazy-open/multi-file/`. SHA-256:

| File | Digest |
| --- | --- |
| `timing.json` | `67c83a40c28fa43eacc808c4ac3831bb376b656bdf92c649526e6cba4c5869d6` |
| `profiles.json` | `5cee2d5775468e150538be58531b443bccee3cd32c60b5a3c612b9f789015864` |
| `inputs.json` | `f454152871205fa084d89ae612515e2913eb3bd8b878f29babee773464d576d8` |
| `artifacts.json` | `b7a0173df16517c86b173e4932247d44863cad3aa7cc3b98725b5650d8a4e35d` |
