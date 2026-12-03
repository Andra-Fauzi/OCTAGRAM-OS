#!/usr/bin/env python3
"""Boot the installed SATA/EXT2 image and execute its staged rustc and Cargo."""

from __future__ import annotations

import os
import re
import socket
import sys
import time

# Path of the QEMU monitor socket. MONITOR below holds the connected socket,
# so the path has its own name: assigning the socket to MONITOR here would
# shadow it (an annotated `MONITOR = None` did exactly that and made
# connect_monitor() call socket.connect(None)).
MONITOR_PATH = os.environ.get("MON", "/tmp/mon-toolchain.sock")
SERIAL = os.environ.get("SERIAL", "/tmp/serial-toolchain.log")

# The runner emulates the guest in software (TCG). Streaming a ~140 MiB static
# rustc off the emulated SATA disk and running it is slow there, so each guest
# command gets a generous budget; a hung guest is told apart from a slow one by
# the heartbeat lines and the CPU snapshot printed on failure.
BOOT_TIMEOUT = int(os.environ.get("OCTAGRAM_BOOT_TIMEOUT", "600"))
EXEC_TIMEOUT = int(os.environ.get("OCTAGRAM_EXEC_TIMEOUT", "1800"))
HEARTBEAT_SECONDS = 30
FAIL_TAIL_CHARS = 12000

KEY_NAMES = {
    "/": "slash",
    "=": "equal",
    "-": "minus",
    ".": "dot",
    "_": "shift-minus",
    " ": "spc",
    "\n": "ret",
}


def serial_text() -> str:
    try:
        with open(SERIAL, "r", encoding="utf-8", errors="replace") as handle:
            return handle.read()
    except FileNotFoundError:
        return ""


PROMPT = re.compile(r"octagram:[^\n]*\$ ")
NONZERO_EXIT = re.compile(r"program exited with status (?!0\b)\d+")

# The kernel prints this record for a user fault that it cannot fix up and
# then terminates that process, which frees its user mappings. `gva2gpa` can
# only translate them while they exist, so the CPU is stopped as soon as the
# record appears: the dump then describes the instruction that faulted
# instead of a mapping that is already gone.
FAULT = re.compile(
    r"User (?:page )?fault error_code=(0x[0-9a-fA-F]+) "
    r"rip=(0x[0-9a-fA-F]+) address=(0x[0-9a-fA-F]+)"
)
FAULT_DUMPED = False
MONITOR: socket.socket | None = None


class Progress:
    """Tracks whether the guest is still writing to the serial console."""

    def __init__(self) -> None:
        self.size = 0
        self.last_change = time.monotonic()

    def update(self, size: int) -> None:
        if size != self.size:
            self.size = size
            self.last_change = time.monotonic()

    def silent_for(self) -> float:
        return time.monotonic() - self.last_change


PROGRESS = Progress()


def last_line(text: str) -> str:
    for line in reversed(text.splitlines()):
        if line.strip():
            return line.strip()[:160]
    return "<no output>"


def wait_until(
    check,
    offset: int,
    timeout: int,
    label: str,
    abort: re.Pattern[str] | None = None,
) -> bool:
    """Poll the serial log until check holds, an abort pattern appears, or time runs out.

    A heartbeat is printed every HEARTBEAT_SECONDS so the CI log shows whether
    the guest is slow (serial still growing) or stuck (serial silent). A guest
    process that has already exited unsuccessfully is reported immediately.
    """
    start = time.monotonic()
    deadline = start + timeout
    next_beat = start + HEARTBEAT_SECONDS
    while True:
        full = serial_text()
        PROGRESS.update(len(full))
        text = full[offset:]
        if dump_fault_instruction():
            return False
        if check(text):
            return True
        if abort is not None:
            failure = abort.search(text)
            if failure is not None:
                print(
                    f"[smoke] aborting {label}: guest {failure.group(0)}",
                    flush=True,
                )
                return False
        now = time.monotonic()
        if now >= deadline:
            return False
        if now >= next_beat:
            print(
                f"[smoke] waiting for {label}: {int(now - start)}s/{timeout}s, "
                f"+{len(text)} serial chars, quiet {int(PROGRESS.silent_for())}s, "
                f"last: {last_line(text)}",
                flush=True,
            )
            next_beat += HEARTBEAT_SECONDS
        # Poll quickly enough to stop the guest while the faulting process is
        # still inside the kernel's fault report, before its pages are freed.
        time.sleep(0.02)

def wait_for_prompt(timeout: int, offset: int = 0) -> bool:
    # The kernel keeps logging (USB hotplug, ...) after the prompt, so the
    # serial log does not end with it; look for a prompt after `offset`.
    return wait_until(lambda text: PROMPT.search(text) is not None, offset, timeout, "shell prompt")


def wait_for_pattern(pattern: re.Pattern[str], offset: int, timeout: int) -> bool:
    return wait_until(
        lambda text: pattern.search(text) is not None,
        offset,
        timeout,
        f"/{pattern.pattern}/",
        abort=NONZERO_EXIT,
    )


def wait_for_text(value: str, offset: int, timeout: int) -> bool:
    return wait_until(
        lambda text: value in text,
        offset,
        timeout,
        repr(value),
        abort=NONZERO_EXIT,
    )


def command_failure(offset: int, fallback: str) -> str:
    failure = NONZERO_EXIT.search(serial_text()[offset:])
    if failure is not None:
        return f"guest command {failure.group(0)}"
    return fallback

def connect_monitor() -> socket.socket:
    monitor = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    monitor.settimeout(2)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            monitor.connect(MONITOR_PATH)
            try:
                monitor.recv(4096)
            except OSError:
                pass
            return monitor
        except OSError:
            time.sleep(0.25)
    raise RuntimeError(f"cannot connect to QEMU monitor: {MONITOR_PATH}")


def send_line(monitor: socket.socket, command: str) -> None:
    for character in command:
        key = KEY_NAMES.get(character)
        if key is None:
            key = "shift-" + character.lower() if character.isupper() else character
        monitor.sendall(f"sendkey {key}\n".encode("ascii"))
        time.sleep(0.06)
    monitor.sendall(b"sendkey ret\n")
    time.sleep(0.5)



ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")


def monitor_command(monitor: socket.socket, command: str) -> str:
    """Run one QEMU monitor command and return its text output."""
    monitor.settimeout(0.5)
    try:
        while monitor.recv(65536):
            pass
    except OSError:
        pass
    try:
        monitor.sendall(command.encode("ascii") + b"\n")
    except OSError as error:
        return f"<monitor write failed: {error}>"
    chunks: list[bytes] = []
    try:
        while True:
            data = monitor.recv(65536)
            if not data:
                break
            chunks.append(data)
    except OSError:
        pass
    text = b"".join(chunks).decode("utf-8", errors="replace").replace("\r", "")
    return ANSI.sub("", text).strip()


def dump_fault_instruction() -> bool:
    """Dump the instruction that faulted, through the QEMU monitor.

    Returns true once a fault record has been dumped. The guest CPU is stopped
    first so the process's user pages are still mapped while `gva2gpa` walks
    them; when translation fails anyway, the monitor's own reply is printed
    instead of guessing at bytes.
    """
    global FAULT_DUMPED
    if FAULT_DUMPED or MONITOR is None:
        return FAULT_DUMPED
    match = None
    for match in FAULT.finditer(serial_text()):
        pass
    if match is None:
        return False
    FAULT_DUMPED = True
    error_code = int(match.group(1), 16)
    rip = int(match.group(2), 16)
    fault_address = int(match.group(3), 16)
    print(
        f"[smoke] guest fault: error_code={error_code:#x} rip={rip:#x} "
        f"address={fault_address:#x}"
    )
    print("[smoke] stopping the guest to keep the faulting mappings alive", flush=True)
    monitor_command(MONITOR, "stop")
    for label, address, width in (("rip", rip, 16), ("address", fault_address, 8)):
        if address == 0:
            continue
        reply = monitor_command(MONITOR, f"gva2gpa {address:#x}")
        print(f"[smoke] gva2gpa {label}={address:#x}: {reply[:200]}")
        physical = re.search(r"0x[0-9a-fA-F]+", reply)
        if physical is None:
            continue
        dump = monitor_command(MONITOR, f"xp /{width}xb {physical.group(0)}")
        print(f"[smoke] xp /{width}xb {physical.group(0)} ({label}):")
        print(dump[:1200])
    # Read the faulting instruction through the CPU's current address space as
    # well: it works even when `gva2gpa` cannot walk a page-table entry.
    virtual = monitor_command(MONITOR, f"x /16xb {rip:#x}")
    print(f"[smoke] x /16xb {rip:#x} (virtual):")
    print(virtual[:1200])
    return True


def guest_snapshot(monitor: socket.socket) -> None:
    """Print what the guest CPU is doing, to separate a hang from slow progress."""
    print("---- guest CPU snapshot (QEMU monitor) ----")
    print(monitor_command(monitor, "info cpus")[:1500])
    addresses = []
    for sample in range(3):
        registers = monitor_command(monitor, "info registers")
        match = re.search(r"RIP=([0-9a-f]+)", registers)
        addresses.append(match.group(1) if match else "?")
        if sample == 0:
            print(registers[:2500])
        time.sleep(1)
    print(f"RIP samples 1s apart: {', '.join(addresses)}")
    if len(set(addresses)) == 1 and addresses[0] != "?":
        print("verdict: the CPU stays at one address (halted/idle wait or a tight loop).")
    else:
        print("verdict: the CPU keeps moving, so the guest is busy rather than deadlocked.")
    print("-------------------------------------------")


def report_failure(monitor: socket.socket | None, label: str, message: str) -> None:
    print(f"TOOLCHAIN-{label.upper()}-FAIL: {message}")
    print(f"[smoke] serial quiet for {int(PROGRESS.silent_for())}s at failure time")
    if monitor is not None:
        guest_snapshot(monitor)
    print(f"---- last {FAIL_TAIL_CHARS} serial characters ----")
    print(serial_text()[-FAIL_TAIL_CHARS:])


def main() -> int:
    if not wait_for_prompt(BOOT_TIMEOUT):
        report_failure(
            None,
            "boot",
            "shell prompt never appeared; SATA/EXT2 root may not have mounted",
        )
        return 1

    global MONITOR
    try:
        MONITOR = connect_monitor()
        monitor = MONITOR
    except RuntimeError as error:
        print(f"TOOLCHAIN-MONITOR-FAIL: {error}")
        print(serial_text()[-3000:])
        return 1

    try:
        # Dynamic TLS has no host-built executable: gcc emits the TLSGD/DTPOFF
        # object at build time (with the real `- 4` addend), and only the
        # guest's native ld can turn it into an OCTAGRAM binary. Link it on the
        # guest with the staged crt1.o/libc.a, then run it so the descriptor,
        # __tls_get_addr and the synthesised __init_array_* bounds are
        # exercised together, not just inspected.
        tls_started = time.monotonic()
        offset = len(serial_text())
        tls_link = (
            "ld /lib/tcc/crt1.o /bin/dyn-tls-gd.o /bin/dyn-tls-gd-lib.o "
            "/lib/tcc/libc.a -o /bin/dyn-tls-gd"
        )
        print(f"[smoke] running: {tls_link}", flush=True)
        send_line(monitor, tls_link)
        if not wait_for_text("ld: wrote", offset, EXEC_TIMEOUT):
            report_failure(
                monitor,
                "dyn-tls-link",
                command_failure(offset, "the native ld did not link the TLS program"),
            )
            return 1
        offset = len(serial_text())
        send_line(monitor, "run /bin/dyn-tls-gd")
        if not wait_for_text("dynamic TLS initialized", offset, EXEC_TIMEOUT):
            report_failure(
                monitor,
                "dyn-tls-run",
                command_failure(offset, "the global-dynamic TLS program did not start"),
            )
            return 1
        if not wait_for_text("program exited with status 0", offset, EXEC_TIMEOUT):
            report_failure(
                monitor,
                "dyn-tls-exit",
                command_failure(offset, "the global-dynamic TLS program failed"),
            )
            return 1
        print(f"TOOLCHAIN-DYN-TLS-PASS ({time.monotonic() - tls_started:.0f}s)")

        # The Rust target sysroot has no host-linked executable: core, alloc and
        # compiler_builtins were built with `-Z build-std` for
        # x86_64-unknown-octagram and the probe is a relocatable object. Only the
        # guest's native ld can turn them into an OCTAGRAM binary, so link and
        # run it here rather than checking the archives on the host alone.
        core_started = time.monotonic()
        offset = len(serial_text())
        core_link = (
            "ld /lib/tcc/crt1.o /bin/core-rlib-probe.o /bin/core-rlib-probe-shim.o "
            "/lib/rust-core/libcore.rlib /lib/rust-core/liballoc.rlib "
            "/lib/rust-core/libcompiler_builtins.rlib /lib/tcc/libc.a "
            "-o /bin/core-rlib-probe"
        )
        print(f"[smoke] running: {core_link}", flush=True)
        send_line(monitor, core_link)
        if not wait_for_text("ld: wrote", offset, EXEC_TIMEOUT):
            report_failure(
                monitor,
                "core-rlib-link",
                command_failure(offset, "the native ld did not link the core/alloc probe"),
            )
            return 1
        offset = len(serial_text())
        send_line(monitor, "run /bin/core-rlib-probe")
        if not wait_for_text("CORE-RLIB-PASS", offset, EXEC_TIMEOUT):
            report_failure(
                monitor,
                "core-rlib-run",
                command_failure(offset, "the core/alloc probe did not reach its marker"),
            )
            return 1
        if not wait_for_text("program exited with status 0", offset, EXEC_TIMEOUT):
            report_failure(
                monitor,
                "core-rlib-exit",
                command_failure(offset, "the core/alloc probe failed"),
            )
            return 1
        print(f"TOOLCHAIN-CORE-RLIB-PASS ({time.monotonic() - core_started:.0f}s)")

        guest_sysroot = os.environ.get("OCTAGRAM_GUEST_SYSROOT", "/toolchain")
        # No --sysroot anywhere below: rustc derives it from dladdr() on its own
        # ELF image, and that is what the static-binary dladdr implementation
        # in user/runtime.c has to get right for a compile to start at all.
        tests = [
            (f"{guest_sysroot}/bin/rustc --version", re.compile(r"\brustc\s+\d"), "rustc"),
            (f"{guest_sysroot}/bin/cargo --version", re.compile(r"\bcargo\s+\d"), "cargo"),
            (
                f"{guest_sysroot}/bin/rustc --print sysroot",
                re.compile(rf"(?m)^{re.escape(guest_sysroot)}[ \t\r]*$"),
                "sysroot",
            ),
        ]
        # The artifact-only workflow checks the critical executable startup path
        # without spending extra TCG time compiling a crate. The regular workflow
        # keeps the no_std compile probe enabled.
        if os.environ.get("OCTAGRAM_FAST_SMOKE") != "1":
            tests.append(
                (
                    f"{guest_sysroot}/bin/rustc "
                    "--target x86_64-unknown-none --crate-type lib --emit=obj "
                    "/home/octagram/rust-none-core-smoke.rs -o /tmp/rust-none-core-smoke.o",
                    None,
                    "none-core",
                )
            )
        for command, version_pattern, label in tests:
            started = time.monotonic()
            offset = len(serial_text())
            print(f"[smoke] running: {command}", flush=True)
            send_line(monitor, command)
            if version_pattern is not None and not wait_for_pattern(
                version_pattern, offset, EXEC_TIMEOUT
            ):
                report_failure(
                    monitor,
                    label,
                    command_failure(
                        offset,
                        f"expected compiler output not observed within {EXEC_TIMEOUT}s",
                    ),
                )
                return 1
            if not wait_for_text("program exited with status 0", offset, EXEC_TIMEOUT):
                report_failure(
                    monitor,
                    label,
                    command_failure(offset, "command did not exit successfully"),
                )
                return 1
            marker = serial_text().find("program exited with status 0", offset)
            if marker < 0 or not wait_for_prompt(30, marker):
                report_failure(monitor, label, "shell prompt did not return")
                return 1
            suffix = {"none-core": "COMPILE", "sysroot": "SYSROOT"}.get(
                label, "VERSION"
            )
            print(f"TOOLCHAIN-{label.upper()}-{suffix}-PASS ({time.monotonic() - started:.0f}s)")

        print("OCTAGRAM-TOOLCHAIN-DISK-QEMU-PASS")
        return 0
    finally:
        monitor.close()


if __name__ == "__main__":
    sys.exit(main())
