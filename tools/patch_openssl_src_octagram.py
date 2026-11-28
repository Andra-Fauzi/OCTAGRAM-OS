#!/usr/bin/env python3
"""Teach openssl-src that OCTAGRAM speaks the Linux x86-64 ABI.

upstream Cargo depends on git2/libgit2-sys/curl, whose openssl-sys feature builds
OpenSSL from the vendored sources in openssl-src. openssl-src maps Rust target
triples onto OpenSSL Configure targets and stops with "don't know how to
configure OpenSSL for x86_64-unknown-octagram" for anything it has no arm for,
so the stage-2 Cargo tool cannot be built at all.

OCTAGRAM's sysroot is Linux-ABI compatible (same struct layouts, same syscall
numbers, same headers for anything that is not OCTAGRAM specific), which is
exactly what openssl-src's `linux-x86_64` target describes. The AF_ALG engine is
dropped because it needs the Linux crypto socket family, which the OCTAGRAM
kernel does not implement.
"""

from __future__ import annotations

import argparse
from pathlib import Path

TARGET = "x86_64-unknown-octagram"
OPENSSL_TARGET = "linux-x86_64"
ANCHOR = f'            "x86_64-unknown-linux-gnu" => "{OPENSSL_TARGET}",\n'
MAPPING = f'            "{TARGET}" => "{OPENSSL_TARGET}",\n'
CONFIGURE_ANCHOR = "        configure.arg(os);\n"
CONFIGURE_BLOCK = (
    CONFIGURE_ANCHOR
    + "\n"
    + "        // OCTAGRAM's kernel has no AF_ALG crypto socket family, so the\n"
    + "        // engine would only fail at runtime; build it out.\n"
    + f'        if target == "{TARGET}" {{\n'
    + '            configure.arg("no-afalgeng");\n'
    + "        }\n"
)


def patch_source(path: Path) -> bool:
    source = path.read_text(encoding="utf-8")
    changed = False
    if MAPPING not in source:
        if source.count(ANCHOR) != 1:
            raise SystemExit(
                f"expected one linux-gnu arm in {path} to anchor the OCTAGRAM "
                f"mapping, found {source.count(ANCHOR)}"
            )
        source = source.replace(ANCHOR, ANCHOR + MAPPING, 1)
        changed = True

    if 'configure.arg("no-afalgeng");' not in source:
        if source.count(CONFIGURE_ANCHOR) != 1:
            raise SystemExit(
                f"expected one `configure.arg(os)` in {path}, found "
                f"{source.count(CONFIGURE_ANCHOR)}"
            )
        source = source.replace(CONFIGURE_ANCHOR, CONFIGURE_BLOCK, 1)
        changed = True

    if changed:
        path.write_text(source, encoding="utf-8")
    return changed


def verify(package: Path) -> None:
    source = (package / "src/lib.rs").read_text(encoding="utf-8")
    if MAPPING not in source:
        raise SystemExit(f"openssl-src has no {TARGET} mapping: {package}")
    if 'configure.arg("no-afalgeng");' not in source:
        raise SystemExit(f"openssl-src still builds the AF_ALG engine: {package}")
    if source.index(MAPPING) > source.index("don't know how to configure"):
        raise SystemExit(
            f"the {TARGET} arm sits after the openssl-src fallback error: {package}"
        )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--registry-root", required=True, type=Path)
    args = parser.parse_args()

    packages = sorted(
        path
        for path in args.registry_root.glob("*/openssl-src-*")
        if (path / "src/lib.rs").is_file()
    )
    if not packages:
        raise SystemExit(
            "openssl-src is missing from Cargo's registry cache; fetch the Cargo "
            "submodule dependencies before patching it"
        )

    patched = 0
    for package in packages:
        if not (package / ".cargo-ok").is_file():
            raise SystemExit(f"incomplete openssl-src registry source: {package}")
        patched += int(patch_source(package / "src/lib.rs"))
        verify(package)

    print(
        "RUST-OPENSSL-SRC-OCTAGRAM-PASS: "
        f"checked {len(packages)} openssl-src source tree(s); patched {patched}; "
        f"OCTAGRAM configures as {OPENSSL_TARGET} without the AF_ALG engine"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
