#!/bin/sh
# Regenerate the checked-in payload. Normal Cargo builds do not invoke this script.
set -eu
cd "$(dirname "$0")"
: "${VMLINUX_H:?set VMLINUX_H to the reference kernel vmlinux.h}"
: "${LIBBPF_INCLUDE:?set LIBBPF_INCLUDE to the directory containing bpf/libbpf.h}"
: "${LIBBPF_X86_64:?set LIBBPF_X86_64 to an x86-64 libbpf.so.1}"
: "${LIBBPF_AARCH64:?set LIBBPF_AARCH64 to an AArch64 libbpf.so.1}"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cp "$VMLINUX_H" "$tmp/vmlinux.h"
"${CLANG:-clang}" -target bpfel -mcpu=v3 -O2 -g -fdebug-compilation-dir=. \
    "-fdebug-prefix-map=$tmp=." "-fdebug-prefix-map=$LIBBPF_INCLUDE=include" \
    -I"$tmp" -I"$LIBBPF_INCLUDE" -c fair.bpf.c -o "$tmp/fair.o"
"${OBJCOPY:-objcopy}" --strip-debug "$tmp/fair.o" "$tmp/fair.bpf.o"
for arch in x86_64 aarch64; do
    case "$arch" in
        x86_64) lib=$LIBBPF_X86_64 ;;
        aarch64) lib=$LIBBPF_AARCH64 ;;
    esac
    zig cc -target "$arch-linux-gnu.2.17" -O2 -fPIE -pie -s \
        -I"$LIBBPF_INCLUDE" load.c "$lib" -o "$tmp/pvisor-fair.$arch"
done
mkdir -p bundled
for file in fair.bpf.o pvisor-fair.x86_64 pvisor-fair.aarch64; do
    install -m 644 "$tmp/$file" "bundled/$file"
done
