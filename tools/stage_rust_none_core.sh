#!/bin/sh
# Stage the matching x86_64-unknown-none core libraries beside native rustc.
#
# The target component is built by the same pinned Rust commit as the OCTAGRAM
# compiler. Mixing rustc metadata from a different nightly is rejected.
set -eu

rust_checkout=
stage_dir=
target=x86_64-unknown-none
rustc_bin=rustc

while [ "$#" -gt 0 ]; do
    case "$1" in
        --rust-checkout) rust_checkout=$2; shift 2 ;;
        --stage-dir) stage_dir=$2; shift 2 ;;
        --target) target=$2; shift 2 ;;
        --rustc) rustc_bin=$2; shift 2 ;;
        -h|--help)
            echo "Usage: $0 --rust-checkout DIR --stage-dir DIR [--target TRIPLE] [--rustc PATH]"
            exit 0
            ;;
        *) echo "stage_rust_none_core: unknown argument '$1'" >&2; exit 2 ;;
    esac
done

[ -n "$rust_checkout" ] && [ -n "$stage_dir" ] || {
    echo "stage_rust_none_core: --rust-checkout and --stage-dir are required" >&2
    exit 2
}
[ -d "$rust_checkout/.git" ] || {
    echo "stage_rust_none_core: Rust checkout is missing: $rust_checkout" >&2
    exit 1
}
[ -d "$stage_dir/lib/rustlib" ] || {
    echo "stage_rust_none_core: staged rustlib directory is missing: $stage_dir/lib/rustlib" >&2
    exit 1
}
command -v "$rustc_bin" >/dev/null 2>&1 || {
    echo "stage_rust_none_core: rustc not found: $rustc_bin" >&2
    exit 1
}

source_commit=$(git -C "$rust_checkout" rev-parse HEAD)
compiler_commit=$("$rustc_bin" -vV | sed -n 's/^commit-hash: //p' | head -n 1)
if [ -z "$compiler_commit" ] || [ "$compiler_commit" != "$source_commit" ]; then
    echo "stage_rust_none_core: rustc commit does not match the pinned source checkout" >&2
    echo "  source:   $source_commit" >&2
    echo "  compiler: ${compiler_commit:-unknown}" >&2
    echo "Install the stage0 nightly built from this exact Rust commit; refusing incompatible .rlib metadata." >&2
    exit 1
fi

target_libdir=$("$rustc_bin" --print target-libdir --target "$target")
[ -d "$target_libdir" ] || {
    echo "stage_rust_none_core: target library directory is missing: $target_libdir" >&2
    echo "Install the rustup target component for $target before bootstrapping." >&2
    exit 1
}
set -- "$target_libdir"/libcore-*.rlib
[ -f "$1" ] || {
    echo "stage_rust_none_core: libcore for $target is missing in $target_libdir" >&2
    exit 1
}

destination="$stage_dir/lib/rustlib/$target/lib"
mkdir -p "$destination"
cp -a "$target_libdir/." "$destination/"
set -- "$destination"/libcore-*.rlib
[ -f "$1" ] || {
    echo "stage_rust_none_core: libcore copy verification failed in $destination" >&2
    exit 1
}

echo "STAGE-RUST-NONE-CORE-PASS: $target $(basename "$1")"
