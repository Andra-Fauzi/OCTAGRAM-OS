#!/usr/bin/env bash
# Cross-build GNU ld (binutils) as a native OCTAGRAM x86_64 executable.
#
# The guest toolchain can compile Rust but has no linker for
# x86_64-unknown-none, so the kernel cannot be linked inside OCTAGRAM. This
# script builds bfd/opcodes/ld against OCTAGRAM's own libc and linker script
# and produces build/toolchain/binutils-octagram/bin/ld, a static ET_EXEC with
# no interpreter or dynamic section. install-disk.sh then stages it into
# /toolchain/bin/ld, where the guest cargo configuration points the kernel
# build at it.
#
# Usage: tools/build_binutils_ld_octagram.sh [options]
#   --version VER    binutils release to build (default 2.42)
#   --tarball FILE   use an already downloaded binutils-VER.tar.xz
#   --jobs N         build parallelism (default: nproc)
#   --output DIR     install prefix (default build/toolchain/binutils-octagram)
#   --clean          remove the work tree first
#   -h|--help        show this help
#
# Host requirements: gcc/g++, make, python3, curl/xz, and the OCTAGRAM sysroot
# (`make -C user sysroot`). The build is host-cross: the target objects are
# produced by user/toolchain/bin/x86_64-octagram-gcc and linked with
# user/linker.ld, so no OCTAGRAM hardware/QEMU is involved.
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="2.42"
JOBS="$(nproc 2>/dev/null || echo 2)"
OUTPUT="$ROOT/build/toolchain/binutils-octagram"
WORK="$ROOT/build/toolchain/binutils-$VERSION-build"
TARBALL=""
CLEAN=0
EXPECTED_SHA256="f6e4d41fd5fc778b06b7891457b3620da5ecea1006c6a4a41ae998109f85a800"

fail() {
    echo "BINUTILS-LD-OCTAGRAM: FAIL: $*" >&2
    exit 1
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --version) VERSION="${2:-}"; shift 2 ;;
        --tarball) TARBALL="${2:-}"; shift 2 ;;
        --jobs) JOBS="${2:-}"; shift 2 ;;
        --output) OUTPUT="${2:-}"; shift 2 ;;
        --clean) CLEAN=1; shift ;;
        -h|--help) sed -n '2,23p' "$0"; exit 0 ;;
        *) fail "unknown argument '$1'" ;;
    esac
done

[[ -n "$VERSION" && -n "$JOBS" && -n "$OUTPUT" ]] || fail "empty option value"
[[ "$JOBS" =~ ^[0-9]+$ ]] && ((JOBS > 0)) || fail "--jobs must be a positive number"
[[ "$VERSION" == "2.42" ]] || fail "only binutils 2.42 is pinned and verified"

for cmd in gcc make python3 curl tar xz; do
    command -v "$cmd" >/dev/null || fail "missing host command: $cmd"
done
[[ -x "$ROOT/user/toolchain/bin/x86_64-octagram-gcc" ]] ||
    fail "missing OCTAGRAM C driver user/toolchain/bin/x86_64-octagram-gcc"
[[ -f "$ROOT/user/build/sysroot-octagram/usr/lib/octagram.ld" ]] ||
    fail "missing OCTAGRAM sysroot; run 'make -C user sysroot' first"
[[ -f "$ROOT/user/build/sysroot-octagram/usr/lib/libc.a" ]] ||
    fail "sysroot has no libc.a"

if ((CLEAN)); then
    rm -rf "$WORK" "$OUTPUT"
fi
mkdir -p "$WORK" "$OUTPUT"

# 1. Pinned source ---------------------------------------------------------
if [[ -z "$TARBALL" ]]; then
    TARBALL="$WORK/binutils-$VERSION.tar.xz"
    if [[ ! -s "$TARBALL" ]]; then
        echo "BINUTILS-LD-OCTAGRAM: downloading binutils $VERSION"
        # CI runners occasionally get a 5xx or a dropped connection from one
        # GNU mirror; fall back to the next mirror instead of failing the job.
        downloaded=0
        for url in \
            "https://ftpmirror.gnu.org/binutils/binutils-$VERSION.tar.xz" \
            "https://ftp.gnu.org/gnu/binutils/binutils-$VERSION.tar.xz" \
            "https://mirrors.kernel.org/gnu/binutils/binutils-$VERSION.tar.xz"; do
            echo "BINUTILS-LD-OCTAGRAM: trying $url"
            if curl -fsSL --retry 3 --retry-delay 2 --retry-all-errors \
                --connect-timeout 20 -o "$TARBALL.part" "$url"; then
                mv "$TARBALL.part" "$TARBALL"
                downloaded=1
                break
            fi
            rm -f "$TARBALL.part"
        done
        ((downloaded)) || fail "download failed from every GNU mirror"
    fi
fi
[[ -s "$TARBALL" ]] || fail "empty tarball: $TARBALL"
actual_sha256="$(sha256sum "$TARBALL" | awk '{print $1}')"
[[ "$actual_sha256" == "$EXPECTED_SHA256" ]] ||
    fail "binutils $VERSION tarball checksum mismatch: $actual_sha256"

SRC="$WORK/binutils-$VERSION"
if [[ ! -f "$SRC/ld/ldmain.c" ]]; then
    rm -rf "$SRC"
    tar -C "$WORK" -xf "$TARBALL"
fi
[[ -f "$SRC/ld/ldmain.c" ]] || fail "unexpected tarball layout"

# 2. Teach this release about OCTAGRAM ------------------------------------
# config.sub must canonicalise the OS token before configure can map it to a
# target vector, and bfd/ld need an explicit x86-64 ELF entry for it.
python3 - "$SRC" <<'PY'
from pathlib import Path
import sys

root = Path(sys.argv[1])

config_sub = root / "build-aux/config.sub"
if not config_sub.is_file():
    config_sub = root / "config.sub"
text = config_sub.read_text()
if "octagram*" not in text:
    if "| openbsd*" not in text:
        raise SystemExit("config.sub: cannot find the openbsd OS token")
    config_sub.write_text(text.replace("| openbsd*", "| octagram* | openbsd*", 1))

ld_tgt = root / "ld/configure.tgt"
text = ld_tgt.read_text()
anchor = "x86_64-*-elf* | x86_64-*-rtems* | x86_64-*-fuchsia* | x86_64-*-genode*)"
if "x86_64-*-octagram*" not in text:
    if anchor not in text:
        raise SystemExit("ld/configure.tgt: cannot find the x86-64 ELF case")
    ld_tgt.write_text(text.replace(anchor, "x86_64-*-octagram* | " + anchor, 1))

bfd_cfg = root / "bfd/config.bfd"
text = bfd_cfg.read_text()
anchor = "  x86_64-*-elf* | x86_64-*-rtems*"
if "x86_64-*-octagram*" not in text:
    if anchor not in text:
        raise SystemExit("bfd/config.bfd: cannot find the x86-64 ELF case")
    bfd_cfg.write_text(text.replace(anchor, "  x86_64-*-octagram* | " + anchor, 1))
PY

# 3. errno is thread-local in OCTAGRAM's <errno.h> -------------------------
# Upstream code re-declares `extern int errno;` when it cannot see the
# declaration, which conflicts with the thread-local definition. The header
# already declares it, so the extra declaration is removed.
python3 - "$SRC" <<'PY'
from pathlib import Path
import re
import sys

root = Path(sys.argv[1])
patched = 0
for path in list(root.rglob("*.c")) + list(root.rglob("*.h")):
    text = path.read_text(errors="replace")
    if "extern int errno" not in text:
        continue
    new = re.sub(
        r"^[ \t]*extern int errno;[ \t]*$",
        "/* OCTAGRAM: <errno.h> declares a thread-local errno. */",
        text,
        flags=re.M,
    )
    if new != text:
        path.write_text(new)
        patched += 1
print(f"BINUTILS-LD-OCTAGRAM: removed {patched} duplicate errno declarations")
PY

# 3b. Replace obsolete mktemp in libiberty -------------------------------
# OCTAGRAM libc intentionally exposes the safer mkstemp() API, not mktemp().
# binutils 2.42's compatibility-only choose_temp_base() still calls mktemp(),
# which is both undeclared by the target headers and unsafe. Reserve a unique
# name with mkstemp(), then release it because this legacy API returns a name
# for its caller to create later.
python3 - "$SRC/libiberty/choose-temp.c" <<'PY'
from pathlib import Path
import sys

path = Path(sys.argv[1])
text = path.read_text()
old = """  if (mktemp (temp_filename) == 0)
    abort ();
  return temp_filename;
"""
new = """  int fd = mkstemp (temp_filename);
  if (fd < 0)
    abort ();
  close (fd);
  unlink (temp_filename);
  return temp_filename;
"""
if old not in text:
    if "mkstemp (temp_filename)" not in text:
        raise SystemExit("choose-temp.c: expected legacy mktemp call was not found")
else:
    path.write_text(text.replace(old, new, 1))
print("BINUTILS-LD-OCTAGRAM: choose_temp_base uses mkstemp instead of mktemp")
PY

# 4. Configure and build ld only ------------------------------------------
BUILD="$WORK/build"
mkdir -p "$BUILD"
cd "$BUILD"

export PATH="$ROOT/user/toolchain/bin:$PATH"
export CC=x86_64-octagram-gcc
export AR=ar
export RANLIB=ranlib

# bfd's AC_ZSTD asks pkg-config for libzstd and, on a stock CI runner, finds the
# host package even though the OCTAGRAM sysroot has no zstd.h. The resulting
# HAVE_ZSTD then breaks bfd/compress.c ("zstd.h: No such file or directory")
# because this is a cross build: OCTAGRAM headers come only from the sysroot.
# zstd compressed debug sections are optional, so keep pkg-config away from the
# host's .pc files and ask for no zstd support. zlib keeps working because
# binutils builds and includes its bundled copy (--with-system-zlib is off).
export PKG_CONFIG_LIBDIR="$WORK/empty-pkgconfig"
export PKG_CONFIG_PATH=
mkdir -p "$PKG_CONFIG_LIBDIR"

if [[ ! -f Makefile ]]; then
    echo "BINUTILS-LD-OCTAGRAM: configuring binutils $VERSION for x86_64-unknown-octagram"
    "$SRC/configure" \
        --build="$(gcc -dumpmachine)" \
        --host=x86_64-unknown-octagram \
        --target=x86_64-unknown-octagram \
        --prefix=/usr \
        --without-zstd \
        --disable-nls \
        --disable-werror \
        --disable-shared \
        --enable-static \
        --disable-gold \
        --disable-gprof \
        --disable-gdb \
        --disable-sim \
        --disable-gas \
        --disable-binutils \
        --disable-doc \
        --disable-libctf > configure.log 2>&1 ||
        { tail -n 60 configure.log >&2; fail "configure failed"; }
fi

# A configure that still enabled zstd would fail much later with a confusing
# missing-header error, so reject it here and name the cause.
for config_header in "$BUILD/bfd/config.h" "$BUILD/ld/config.h"; do
    if [[ -f "$config_header" ]] && grep -q '^#define HAVE_ZSTD' "$config_header"; then
        fail "$(basename "$(dirname "$config_header")") was configured with zstd, but the OCTAGRAM sysroot has no zstd.h"
    fi
done

echo "BINUTILS-LD-OCTAGRAM: building ld with -j$JOBS"
# MAKEINFO=true: the release tarball ships generated docs, but binutils still
# invokes makeinfo for a few info files and the host may not have texinfo.
# --allow-multiple-definition: libiberty carries its own getopt/fnmatch while
# OCTAGRAM libc exports the same symbols from posix_extra.o.
if ! make -j"$JOBS" all-ld MAKEINFO=true \
    LDFLAGS="-Wl,--allow-multiple-definition" > build.log 2>&1; then
    grep -n -E "error:|undefined reference|No rule" build.log | head -n 40 >&2 || true
    tail -n 40 build.log >&2
    fail "binutils ld build failed"
fi

[[ -x "$BUILD/ld/ld-new" ]] || fail "ld was not produced"
mkdir -p "$OUTPUT/bin"
install -m 0755 "$BUILD/ld/ld-new" "$OUTPUT/bin/ld"

# 5. Verify it is an OCTAGRAM executable, not a host ELF -------------------
magic="$(head -c 4 "$OUTPUT/bin/ld" | od -An -tx1 | tr -d ' \n')"
[[ "$magic" == "7f454c46" ]] || fail "installed ld is not an ELF file"
if readelf -l "$OUTPUT/bin/ld" | grep -qE "INTERP|DYNAMIC"; then
    fail "installed ld is dynamically linked; OCTAGRAM needs a static binary"
fi
type="$(readelf -h "$OUTPUT/bin/ld" | sed -n 's/^ *Type: *//p' | awk '{print $1}')"
[[ "$type" == "EXEC" ]] || fail "installed ld is $type, expected ET_EXEC"

cat > "$OUTPUT/binutils.json" <<EOF
{
  "version": "$VERSION",
  "sha256": "$EXPECTED_SHA256",
  "host": "x86_64-unknown-octagram",
  "target": "x86_64-unknown-octagram",
  "binary": "bin/ld",
  "install_path": "/toolchain/bin/ld"
}
EOF

echo "BINUTILS-LD-OCTAGRAM: PASS: $OUTPUT/bin/ld"
echo "  size: $(stat -c %s "$OUTPUT/bin/ld") bytes ($type, statically linked)"
echo "  stage with: cp $OUTPUT/bin/ld build/toolchain/octagram-toolchain/bin/ld"
