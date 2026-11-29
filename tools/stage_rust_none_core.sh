#!/bin/sh
# Stage libcore for x86_64-unknown-none from the stage-1 compiler built by
# this exact Rust checkout. The runner's stage0 rustup compiler is a different
# revision and its .rlib metadata must not be mixed with the shipped rustc.
set -eu

rust_checkout=
stage_dir=
target=x86_64-unknown-none

while [ "$#" -gt 0 ]; do
    case "$1" in
        --rust-checkout) rust_checkout=$2; shift 2 ;;
        --stage-dir) stage_dir=$2; shift 2 ;;
        --target) target=$2; shift 2 ;;
        -h|--help)
            echo "Usage: $0 --rust-checkout DIR --stage-dir DIR [--target TRIPLE]"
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

build_host=x86_64-unknown-linux-gnu
stage1_root="$rust_checkout/build/$build_host/stage1"
stage1_rustc="$stage1_root/bin/rustc"
target_libdir="$stage1_root/lib/rustlib/$target/lib"

[ -x "$stage1_rustc" ] || {
    echo "stage_rust_none_core: stage-1 host compiler is missing: $stage1_rustc" >&2
    echo "Build it from the pinned checkout with x.py before staging target core." >&2
    exit 1
}

source_commit=$(git -C "$rust_checkout" rev-parse HEAD)
compiler_commit=$("$stage1_rustc" -vV | sed -n 's/^commit-hash: //p' | head -n 1)
if [ -z "$compiler_commit" ] || [ "$compiler_commit" != "$source_commit" ]; then
    echo "stage_rust_none_core: stage-1 compiler does not match the pinned source checkout" >&2
    echo "  source:   $source_commit" >&2
    echo "  compiler: ${compiler_commit:-unknown}" >&2
    exit 1
fi

[ -d "$target_libdir" ] || {
    echo "stage_rust_none_core: stage-1 target library directory is missing: $target_libdir" >&2
    exit 1
}
set -- "$target_libdir"/libcore-*.rlib
[ -f "$1" ] || {
    echo "stage_rust_none_core: libcore for $target is missing in $target_libdir" >&2
    exit 1
}

destination="$stage_dir/lib/rustlib/$target/lib"
mkdir -p "$destination"
# Keep the complete target sysroot output from this x.py build, not only
# libcore: depending on the compiler revision this can also contain
# compiler_builtins and rustc's target-side support archives.
cp -a "$target_libdir"/. "$destination/"
set -- "$destination"/libcore-*.rlib
[ -f "$1" ] || {
    echo "stage_rust_none_core: libcore copy verification failed in $destination" >&2
    exit 1
}

echo "STAGE-RUST-NONE-CORE-PASS: $target $(basename "$1")"
echo "  stage1 compiler: $stage1_rustc ($compiler_commit)"
