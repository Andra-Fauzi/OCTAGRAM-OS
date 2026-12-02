#!/usr/bin/env python3
"""Validate the experimental OCTAGRAM Rust guest ELF before embedding it.

usage: check_rust_octagram_elf.py [ELF]
       check_rust_octagram_elf.py --program-headers ELF

The default mode checks the freestanding ABI contract (entry symbol,
undefined symbols, header placement). ``--program-headers`` checks only that
the ELF header and program headers live inside a PT_LOAD, which is what the
host rustc the image runs and the kernel the guest links both need.
"""

from __future__ import annotations

import hashlib
import re
import subprocess
import sys
from pathlib import Path

DEFAULT_ELF = Path("user/rust/build/rust_hello_octagram.elf")
ALLOWED_WEAK_UNDEFINED = {
    "__errno_location",
    "__h_errno_location",
    "__oct_record_initial_stack",
    "__oct_tls_initialize",
    "exit",
}


class ValidationError(Exception):
    """Raised when the guest ELF violates the freestanding ABI contract."""


def output(*args: str) -> str:
    try:
        completed = subprocess.run(args, check=True, capture_output=True, text=True)
    except FileNotFoundError as error:
        raise ValidationError(f"required tool is missing: {args[0]}") from error
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or error.stdout or str(error)).strip()
        raise ValidationError(f"{args[0]} failed: {detail}") from error
    return completed.stdout


def validate_undefined_symbols(undefined_output: str) -> None:
    for line in undefined_output.splitlines():
        fields = line.split()
        if not fields:
            continue
        if len(fields) >= 2 and fields[-2] in {"w", "v"} and fields[-1] in ALLOWED_WEAK_UNDEFINED:
            # crt0.S checks these weak optional hooks for NULL before calling them.
            continue
        raise ValidationError("ELF contains a non-optional undefined symbol: " + line.strip())


def validate_program_headers(path: Path) -> None:
    """Reject ELFs whose headers are outside every PT_LOAD.

    The loader can only report AT_PHDR when the ELF header and program headers
    are part of a loadable segment. dladdr uses that address to describe a
    static program, so an ELF without it makes every static rustc session fail
    with \"Failed finding sysroot: dladdr failed\".
    """
    header = output("readelf", "-h", str(path))
    start_match = re.search(r"(?m)^\s*Start of program headers:\s*(\d+)\s", header)
    size_match = re.search(r"(?m)^\s*Size of program headers:\s*(\d+)\s", header)
    count_match = re.search(r"(?m)^\s*Number of program headers:\s*(\d+)\s", header)
    if start_match is None or size_match is None or count_match is None:
        raise ValidationError("ELF header does not contain the program header layout")
    start = int(start_match.group(1))
    headers_end = start + int(size_match.group(1)) * int(count_match.group(1))

    # -W keeps each program header on one line; readelf otherwise wraps the
    # column layout and the continuation line loses the LOAD fields.
    layout = output("readelf", "-lW", str(path))
    for line in layout.splitlines():
        fields = line.split()
        if len(fields) < 5 or fields[0] != "LOAD":
            continue
        offset = int(fields[1], 16)
        file_size = int(fields[4], 16)
        if offset <= start and headers_end <= offset + file_size:
            return
    raise ValidationError(
        "the ELF header and program headers are not inside a PT_LOAD; "
        "AT_PHDR would be 0 and a static dladdr cannot name the executable"
    )


def validate_header_layout(path: Path) -> tuple[int, str]:
    """Require the ELF header and program headers to live inside a PT_LOAD.

    The loader can only report AT_PHDR when the ELF header and program
    headers belong to a loadable segment, and dladdr describes a running image
    through that address. This holds for every ELF the image runs or builds:
    the static guest programs, the host rustc the guest executes (EXEC or DYN),
    and the kernel the guest links with its native ld (whose entry symbol is
    kmain and which therefore has no freestanding _start to compare), so the
    entry and undefined-symbol checks belong to validate_elf instead.
    """
    if not path.is_file():
        raise ValidationError(f"ELF does not exist: {path}")

    header = output("readelf", "-h", str(path))
    for required in ("ELF64", "Advanced Micro Devices X86-64"):
        if required not in header:
            raise ValidationError(f"ELF header is missing expected field: {required}")
    if not re.search(r"(?m)^\s*Type:\s*(EXEC|DYN)\b", header):
        raise ValidationError("ELF is neither an executable nor a shared object")
    validate_program_headers(path)

    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    return path.stat().st_size, digest


def validate_elf(path: Path) -> tuple[int, str]:
    if not path.is_file():
        raise ValidationError(f"ELF does not exist: {path}")

    header = output("readelf", "-h", str(path))
    for required in ("ELF64", "EXEC (Executable file)", "Advanced Micro Devices X86-64"):
        if required not in header:
            raise ValidationError(f"ELF header is missing expected field: {required}")

    entry_match = re.search(r"(?m)^\s*Entry point address:\s*(0x[0-9a-fA-F]+)\s*$", header)
    if entry_match is None:
        raise ValidationError("ELF header does not contain a readable entry point")
    entry_address = int(entry_match.group(1), 16)

    program_headers = output("readelf", "-l", str(path))
    if not re.search(r"(?m)^\s*LOAD\s", program_headers):
        raise ValidationError("ELF has no PT_LOAD segment")
    if re.search(r"(?m)^\s*INTERP\s", program_headers):
        raise ValidationError("freestanding guest unexpectedly requests a dynamic interpreter")
    validate_program_headers(path)

    undefined = output("nm", "-u", str(path))
    validate_undefined_symbols(undefined)

    symbols = output("nm", "-n", "--defined-only", str(path))
    start_match = re.search(
        r"(?m)^\s*([0-9a-fA-F]+)\s+[Tt]\s+_start\s*$",
        symbols,
    )
    if start_match is None:
        raise ValidationError("ELF does not export the _start entry symbol")
    start_address = int(start_match.group(1), 16)
    if start_address != entry_address:
        raise ValidationError(
            f"ELF entry point {entry_address:#x} does not match _start {start_address:#x}"
        )

    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    return path.stat().st_size, digest


def main(argv: list[str] | None = None) -> int:
    arguments = list(sys.argv[1:] if argv is None else argv)
    program_headers_only = False
    if arguments and arguments[0] == "--program-headers":
        program_headers_only = True
        arguments = arguments[1:]
    if len(arguments) > 1:
        print(
            "usage: check_rust_octagram_elf.py [--program-headers] [ELF]",
            file=sys.stderr,
        )
        return 2
    path = Path(arguments[0]) if arguments else DEFAULT_ELF
    validate = validate_header_layout if program_headers_only else validate_elf
    label = "RUST-OCTAGRAM-PHDRS" if program_headers_only else "RUST-OCTAGRAM-ELF"
    try:
        size, digest = validate(path)
    except ValidationError as error:
        print(f"{label}-FAIL: {error}", file=sys.stderr)
        return 1

    print(f"{label}-PASS: {path} ({size} bytes, sha256={digest})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
