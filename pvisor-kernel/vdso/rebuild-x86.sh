#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
set -euo pipefail

if [[ $# != 3 ]]; then
    echo "usage: $0 PATCHED_LINUX_SOURCE CONFIGURED_HEADER_DIR OUTPUT_SO" >&2
    exit 2
fi
src=$(cd "$1" && pwd)
build=$(cd "$2" && pwd)
out=$3
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
vdso="$src/arch/x86/entry/vdso"
flags=(
    -target x86_64-linux-gnu
    -I"$src/arch/x86/include" -I"$build/arch/x86/include/generated"
    -I"$src/include" -I"$build/include"
    -I"$src/arch/x86/include/uapi" -I"$build/arch/x86/include/generated/uapi"
    -I"$src/include/uapi" -I"$build/include/generated/uapi"
    -include "$src/include/linux/kconfig.h" -include "$src/include/linux/compiler_types.h"
    -D__KERNEL__ -DBUILD_VDSO -DDISABLE_BRANCH_PROFILING
    -ffreestanding -fPIC -mno-red-zone -O2 -fno-stack-protector -fno-asynchronous-unwind-tables
)
for name in vclock_gettime vgetcpu; do
    clang "${flags[@]}" -c "$vdso/$name.c" -o "$work/$name.o"
done
for name in vdso-note vsgx; do
    clang "${flags[@]}" -D__ASSEMBLY__ -c "$vdso/$name.S" -o "$work/$name.o"
done
clang "${flags[@]}" -D__ASSEMBLY__ -DLINKER_SCRIPT -E -P -x assembler-with-cpp \
    "$vdso/vdso.lds.S" -o "$work/vdso.lds"
ld.lld -shared --hash-style=both --eh-frame-hdr --no-undefined -soname linux-vdso.so.1 \
    -z max-page-size=4096 -T "$work/vdso.lds" "$work/vdso-note.o" "$work/vclock_gettime.o" \
    "$work/vgetcpu.o" "$work/vsgx.o" -o "$work/vdso.so"
llvm-strip --strip-all -o "$out" "$work/vdso.so"
