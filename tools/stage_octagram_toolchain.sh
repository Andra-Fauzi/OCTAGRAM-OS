#!/bin/sh
# stage_octagram_toolchain.sh: collect a bootstrapped rustc/cargo and verify it.
#
# Bootstrap output is easy to install by mistake: a stage2 tree can exist
# without a host `std`, or the binaries can still be host ELFs. This script
# copies only what the guest needs and refuses the common failure cases before
# the tree reaches an image:
#
#   bin/rustc, bin/cargo        must be ELF executables
#   lib/rustlib/                must contain a host std rlib
#   toolchain.json              manifest with what was validated
#
# Usage:
#   tools/stage_octagram_toolchain.sh --source DIR --output DIR \
#       [--host TRIPLE] [--target TRIPLE] [--rust-commit SHA] [--llvm-version VER]

set -eu

source_dir=
output_dir=
host=x86_64-unknown-octagram
target=x86_64-unknown-none
rust_commit=unknown
llvm_version=unknown

while [ $# -gt 0 ]; do
    case $1 in
        --source) source_dir=$2; shift 2 ;;
        --output) output_dir=$2; shift 2 ;;
        --host) host=$2; shift 2 ;;
        --target) target=$2; shift 2 ;;
        --rust-commit) rust_commit=$2; shift 2 ;;
        --llvm-version) llvm_version=$2; shift 2 ;;
        -h|--help) sed -n '2,17p' "$0"; exit 0 ;;
        *) echo "stage_octagram_toolchain: unknown argument '$1'" >&2; exit 2 ;;
    esac
done

if [ -z "$source_dir" ] || [ -z "$output_dir" ]; then
    echo "stage_octagram_toolchain: --source and --output are required" >&2
    exit 2
fi
if [ ! -f "$source_dir/bin/rustc" ]; then
    echo "stage_octagram_toolchain: error: no rustc in $source_dir/bin" >&2
    echo "stage_octagram_toolchain: did the bootstrap build fail?" >&2
    exit 1
fi

require_elf() {
    magic=$(head -c 4 "$1" | od -An -tx1 | tr -d ' \n')
    if [ "$magic" != "7f454c46" ]; then
        echo "stage_octagram_toolchain: error: $1 is not an ELF executable" >&2
        echo "stage_octagram_toolchain: a host rustc was staged instead of the target build" >&2
        exit 1
    fi
}

rm -rf "$output_dir"
mkdir -p "$output_dir/bin" "$output_dir/lib"

cp "$source_dir/bin/rustc" "$output_dir/bin/rustc"
chmod 0755 "$output_dir/bin/rustc"
require_elf "$output_dir/bin/rustc"

cargo_present=0
if [ -f "$source_dir/bin/cargo" ]; then
    cp "$source_dir/bin/cargo" "$output_dir/bin/cargo"
    chmod 0755 "$output_dir/bin/cargo"
    require_elf "$output_dir/bin/cargo"
    cargo_present=1
else
    echo "stage_octagram_toolchain: warning: no cargo was produced" >&2
fi

if [ ! -d "$source_dir/lib/rustlib" ]; then
    echo "stage_octagram_toolchain: error: no lib/rustlib in $source_dir" >&2
    echo "stage_octagram_toolchain: rustc needs core/alloc/std beside it" >&2
    exit 1
fi
cp -R "$source_dir/lib/rustlib" "$output_dir/lib/rustlib"

# The bootstrap sysroot links lib/rustlib/src/rust and lib/rustlib/rustc-src/rust
# back into the Rust checkout. `cp -R` keeps those links, and
# actions/upload-artifact follows symlinks, so the whole checkout (about 25 GiB,
# 177k files) ended up in the artifact while `du` and `find -type f` on the
# staged tree reported under 1 GiB. The links would dangle in the guest anyway,
# so record where they pointed and drop them. A real rust-src tree for
# -Z build-std has to ship as its own artifact.
symlink_list=$(find "$output_dir" -type l -print)
if [ -n "$symlink_list" ]; then
    printf '%s\n' "$symlink_list" | while IFS= read -r link; do
        echo "stage_octagram_toolchain: dropping symlink ${link#"$output_dir"/} -> $(readlink "$link")" >&2
        rm -f "$link"
    done
    # The link parents are empty once the links are gone.
    rmdir "$output_dir/lib/rustlib/src" "$output_dir/lib/rustlib/rustc-src" 2>/dev/null || true
fi

# Diagnostic audit: report the actual sysroot shape before making any pruning
# decisions. This is intentionally read-only; do not follow or rewrite symlinks.
echo "=== OCTAGRAM TOOLCHAIN STAGING AUDIT ==="
echo "--- staged tree size (largest directories) ---"
du -h --max-depth=4 "$output_dir" 2>/dev/null | sort -h | tail -15
echo "--- symlinks (first 40) ---"
find "$output_dir" -type l -print | head -40
echo "--- symlink count ---"
find "$output_dir" -type l -print | wc -l
echo "--- regular-file count ---"
find "$output_dir" -type f -print | wc -l
echo "--- rustlib top-level entries ---"
for entry in "$output_dir"/lib/rustlib/*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    if [ -d "$entry" ]; then
        printf '%s: ' "$(basename "$entry")"
        find "$entry" -type f -print | wc -l
        du -sh "$entry"
    else
        ls -ld "$entry"
    fi
done
echo "=== END STAGING AUDIT ==="

# Size guard: the staged toolchain is a few hundred MiB. Fail here, before the
# upload, if something unexpected was copied in. OCTAGRAM_STAGE_MAX_KIB
# overrides the limit (default 3 GiB).
if [ -n "$(find "$output_dir" -type l -print)" ]; then
    echo "stage_octagram_toolchain: error: symlinks remain in $output_dir; upload would follow them" >&2
    exit 1
fi
size_kib=$(du -sk "$output_dir" | cut -f1)
max_kib=${OCTAGRAM_STAGE_MAX_KIB:-3145728}
case $max_kib in
    ''|*[!0-9]*)
        echo "stage_octagram_toolchain: error: OCTAGRAM_STAGE_MAX_KIB must be an integer, got '$max_kib'" >&2
        exit 2
        ;;
esac
if [ "$size_kib" -gt "$max_kib" ]; then
    echo "stage_octagram_toolchain: error: staged tree is $size_kib KiB, limit is $max_kib KiB" >&2
    du -h --max-depth=3 "$output_dir" | sort -h | tail -10 >&2
    exit 1
fi


# A compiler without the host standard library cannot build anything.
host_std_dir=$output_dir/lib/rustlib/$host/lib
set +e
set -- "$host_std_dir"/libstd-*.rlib
set -e
if [ ! -e "$1" ]; then
    echo "stage_octagram_toolchain: error: std for $host is missing in $host_std_dir" >&2
    echo "stage_octagram_toolchain: bootstrap did not build the host std; rerun with --host $host so 'library/std' is included" >&2
    exit 1
fi
host_std=$1

# The freestanding target is part of the delivered toolchain contract.
# Fail staging instead of publishing a compiler that cannot compile its
# documented --target triple.
target_std_dir=$output_dir/lib/rustlib/$target/lib
set -- "$target_std_dir"/libcore-*.rlib
if [ ! -f "$1" ]; then
    echo "stage_octagram_toolchain: error: core for $target is missing in $target_std_dir" >&2
    echo "stage_octagram_toolchain: stage the target component from the matching pinned Rust compiler first" >&2
    exit 1
fi
target_std_json="\"$(basename "$1")\""

rustc_size=$(wc -c < "$output_dir/bin/rustc" | tr -d ' ')
cargo_size=0
if [ "$cargo_present" -eq 1 ]; then
    cargo_size=$(wc -c < "$output_dir/bin/cargo" | tr -d ' ')
fi

cat > "$output_dir/toolchain.json" <<EOF
{
  "host": "$host",
  "target": "$target",
  "rust_commit": "$rust_commit",
  "llvm_version": "$llvm_version",
  "rustc_bytes": $rustc_size,
  "cargo_bytes": $cargo_size,
  "host_std": "$(basename "$host_std")",
  "target_std": $target_std_json,
  "install_path": "/toolchain"
}
EOF

echo "staged OCTAGRAM toolchain at $output_dir"
echo "  rustc:    $rustc_size bytes ($host)"
if [ "$cargo_present" -eq 1 ]; then
    echo "  cargo:    $cargo_size bytes"
else
    echo "  cargo:    absent"
fi
echo "  host std:   $(basename "$host_std")"
echo "  target core: $(basename "$1")"
