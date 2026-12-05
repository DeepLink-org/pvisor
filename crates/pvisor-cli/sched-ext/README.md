# Bundled pvisor_fair policy

The Linux CLI embeds `pvisor-fair.service`, `bundled/fair.bpf.o` and one
`bundled/pvisor-fair.<arch>` at compile time. Cargo builds, including static
musl CLI builds used for wheels, do not run a BPF compiler or probe the build
machine's kernel. Only the extracted service loader requires a glibc system
with `libbpf.so.1`. Policy installation never uses files from the caller's
working directory.

`fair.bpf.c` is the GPL-2.0-only source for the independent BPF program.
`load.c` builds the small native PIE loaders. Neither libbpf nor glibc is
copied into the bundle. The little-endian BPF ELF retains its CO-RE relocation
and BTF sections; CO-RE does not make the sched_ext kfunc ABI stable.

## Updating the payload

Run `sh bundle.sh` from this directory after changing either C source. It
builds both native ELF loaders and the BPF object before copying the results
into `bundled/`. Review and commit those generated files with the sources.
The script takes absolute **build-time** input paths:

| Variable | Reference input used for the bundled files |
|---|---|
| `VMLINUX_H` | Fedora kernel-devel `7.3.3-300.fc45.x86_64` `vmlinux.h` (SHA-256 `b9dc16172ae87f1e6140362406e1d343ec7d2c59ac1b3644ece1f9f216134a8e`) |
| `LIBBPF_INCLUDE` | Same kernel-devel tree's `tools/bpf/resolve_btfids/libbpf/include` |
| `LIBBPF_X86_64` | x86-64 `libbpf.so.1.7.0` |
| `LIBBPF_AARCH64` | AArch64 `libbpf.so.1.5.0` (Debian `libbpf1` 1:1.5.0-3) |

Reference tools: Clang 23.1.5 with the `bpfel` backend, GNU `objcopy` with
BPF ELF support, and Zig 0.16.0 targeting the glibc 2.17 ABI. The libraries
are link inputs only; the generator does not download or execute them.

Verify the installation from an empty directory with `pvisor sched-ext install
--destdir DIR`. Before deploying on a new kernel or architecture, run the
[opt-in scheduler test](../../../examples/pvisor/10-cpu-scheduling/README.md)
on an isolated node and verify detach as well as attach.

`fair-test churn` tests slot reuse at capacity: one process opts out but stays
alive, 31 enrolled processes sleep, and 96 successive four-thread processes
join and leave the last slot. Registration and last-member removal serialize
on a lock; dispatch and CPU accounting do not take that lock. Only run this
test without other enrolled groups. More than 32 *simultaneous* groups still
causes a scheduler-wide error.
