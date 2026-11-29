# Rust native kernel source import

This is an in-tree, trimmed source import, not a Git submodule or a build-time
download. The upstream is Asterinas v0.19.0 at
`c4b7ed575b7b32773475b194d2ad41fb6d03765b`.
Repository: <https://github.com/asterinas/asterinas>.
Archive and toolchain identities are recorded in `provenance.json`.
`IMPORT-files.json` records hashes before and after the local source import.
These are provenance records, not an approval ledger.

Included: x86_64/aarch64 kernel, OSTD, local OSDK build tooling, allocators and shared
libraries needed for the existing virtio-MMIO/virtio-fs execution model.
Excluded: RISC-V/LoongArch kernel architectures, DRM/simpledrm, i8042, NVMe, MLS disk,
virtio block/input drivers, ext2/exFAT disk filesystems, upstream CI, distribution, application tests and
the upstream logo. Generic PCI abstractions remain.

Local changes:

- Use the pVisor Rust native kernel identity and package name `pvisor-kernel`.
  Upstream URLs, copyright and license notices retain their actual attribution.
- Boot from the existing `/dev/root` virtio-fs tag without a block rootfs.
- Remove initramfs unpacking, runtime block-device registration and partition
  scanning. The page-cache kernel tests retain the block I/O mock backend.
- Remove graphical virtual terminals, framebuffer and evdev; use `hvc0`
  by default and retain serial consoles and PTYs.
- Remove ext2/exFAT implementations and registration; reject block-device root
  selection instead of retaining a second root filesystem boot path.
- Derive FUSE request credentials from kernel tasks; forward only the existing
  PID-1 claim/report directory ioctls.
- Discover the primary console and named virtio-serial ports through control
  messages and expose raw streams through devtmpfs and sysfs.
- Disable legacy PCI probing on the MMIO-only pVisor platform.
- Disable confidential-guest defaults and repair the upstream no-feature x86
  build's conditional imports.
- Copy the dependency lock into OSDK-generated build crates and preserve the
  original ELF header when preparing a separate QEMU boot artifact.
- Restore the pinned ARM CPU/MMU, GICv3, timer, PSCI, signal and UART sources.
  Set ARM DRAM to `0x80000000` and kernel load/virtual addresses to
  `0x80200000`/`0xffffffff80200000` for pVisor's existing memory map.
  Enter the ARM64 Image header with the existing FDT, rather than the ELF entry.

Imported files retain their original MPL-2.0 or per-file licenses, including
the Apache-2.0/MIT exceptions in the component tooling. This directory is not
relicensed under the parent project's Apache-2.0 license.

The aarch64 vDSO is the Linux 6.8.0 binary from the archive recorded in
`provenance.json`. Its input archive omits the corresponding source and
license texts. A redistribution must supply these alongside the kernel.

The x86_64 vDSO is built from Linux 6.2.10 with `vdso/x86-tickless.patch`.
The patch makes coarse clocks and `time()` interpolate from TSC. The
64-bit clock path uses a wide intermediate for long intervals between
kernel updates. Retain the upstream source and per-file notices when
redistributing the modified library.

To rebuild, unpack the [Linux 6.2.10 source](https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.2.10.tar.xz)
(SHA-256 `57c562c3cd2753f232549cab05c8ad770ed848ae86401619c7581bdffaeea4fe`).
Use LLVM 23.1.4 and its `clang`, `ld.lld`, and `llvm-strip` on PATH.
With `src` set to the extracted source, `build` to an empty absolute build
directory, and the working directory set to `pvisor-kernel`, prepare the
x86 headers on Linux and build the ELF.

```sh
patch -d "$src" -p1 < vdso/x86-tickless.patch
make -C "$src" O="$build" ARCH=x86_64 LLVM=1 x86_64_defconfig
"$src/scripts/config" --file "$build/.config" -d UNWINDER_ORC -e UNWINDER_FRAME_POINTER \
    -d STACK_VALIDATION -d X86_KERNEL_IBT -d FTRACE -d RETPOLINE -d TIME_NS \
    -e X86_X2APIC -e CRYPTO -e CRYPTO_SHA256 -e X86_SGX
make -C "$src" O="$build" ARCH=x86_64 LLVM=1 olddefconfig prepare
vdso/rebuild-x86.sh "$src" "$build" vdso/vdso_x86_64.so
```
