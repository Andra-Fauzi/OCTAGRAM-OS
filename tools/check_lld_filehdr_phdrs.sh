#!/bin/sh
# Prove that the LLD used for the guest honours FILEHDR/PHDRS in
# user/linker.ld. It must allocate the ELF header and program headers into a
# PT_LOAD; otherwise the loader reports AT_PHDR as 0 and a static guest
# program cannot describe itself ("Failed finding sysroot: dladdr failed").
#
# usage: check_lld_filehdr_phdrs.sh [ld.lld]
set -eu

ld=${1:-ld.lld}
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

cat >"$work/probe.S" <<'EOF'
    .text
    .globl _start
    .type _start,@function
_start:
    ret
    .section .text.start,"ax"
    .globl octagram_probe_start
    .type octagram_probe_start,@function
octagram_probe_start:
    ret
EOF

as --64 -o "$work/probe.o" "$work/probe.S"
"$ld" --version
"$ld" -m elf_x86_64 -T "$root/user/linker.ld" -o "$work/probe.elf" "$work/probe.o"
# The validator rejects this probe when the linker script's keywords were
# ignored and the headers stayed outside every PT_LOAD.
python3 "$root/tools/check_rust_octagram_elf.py" "$work/probe.elf"
