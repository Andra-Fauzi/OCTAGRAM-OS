#!/usr/bin/env python3
"""Build the OCTAGRAM kernel from source with the guest's native rustc and cargo.

The disk image carries the kernel source tree plus vendored copies of its
crates.io dependencies at ``/opt/octagram-self-build``. This harness boots the
installed image, runs ``cargo build --offline --locked --target
x86_64-unknown-none`` inside the guest, and requires a non-empty
``octagram-kernel`` ELF plus a successful exit status.

This is the M5 gate ("native kernel build"). The guest build uses no build
script and no proc-macro: the staged tree has ``build.rs`` removed, the link
argument and build stamp live in ``.cargo/config.toml``, and the kernel's
``seq-macro`` dependency is gone. The only target-side tool besides rustc is
GNU ``ld`` built by ``tools/build_binutils_ld_octagram.sh`` and installed as
``/toolchain/bin/ld``. A failure here is a real capability gap, not a flaky
test, so the harness prints the last serial output and the exact command.

Environment:
    MON                 QEMU monitor socket (default /tmp/mon-self-build.sock)
    SERIAL              QEMU serial log (default /tmp/serial-self-build.log)
    OCTAGRAM_BOOT_TIMEOUT   seconds to wait for the shell prompt (default 300)
    OCTAGRAM_EXEC_TIMEOUT   seconds to wait for cargo (default 3600)
    OCTAGRAM_SELF_BUILD_IMAGE_DEVICE
                            also write the built kernel into a bootable image
                            on this disk (e.g. sata1) for the second phase
    OCTAGRAM_IMAGE_TIMEOUT  seconds to wait for mkimage (default 3600)
    OCTAGRAM_COPY_TIMEOUT   seconds to wait for the kernel copy (default 1800)
    OCTAGRAM_SELF_BUILD_KERNEL_MAX_MIB
                            largest kernel the 80 MiB image ESP accepts
                            (default 76)
"""

from __future__ import annotations

import os
import re
import socket
import sys
import time

MONITOR = os.environ.get("MON", "/tmp/mon-self-build.sock")
SERIAL = os.environ.get("SERIAL", "/tmp/serial-self-build.log")

BOOT_TIMEOUT = int(os.environ.get("OCTAGRAM_BOOT_TIMEOUT", "300"))
EXEC_TIMEOUT = int(os.environ.get("OCTAGRAM_EXEC_TIMEOUT", "3600"))
HEARTBEAT_SECONDS = 30
FAIL_TAIL_CHARS = 16000

BUILD_DIR = os.environ.get("OCTAGRAM_SELF_BUILD_DIR", "/opt/octagram-self-build")
KERNEL_DIR = BUILD_DIR + "/kernel"
CORE_MANIFEST = KERNEL_DIR + "/Cargo.toml"
KERNEL_ELF = KERNEL_DIR + "/target/x86_64-unknown-none/debug/octagram-kernel"

# When set, the harness also builds a bootable image on this disk and replaces
# its ESP kernel with the one the guest just built.
IMAGE_DEVICE = os.environ.get("OCTAGRAM_SELF_BUILD_IMAGE_DEVICE", "")
IMAGE_TIMEOUT = int(os.environ.get("OCTAGRAM_IMAGE_TIMEOUT", "3600"))
COPY_TIMEOUT = int(os.environ.get("OCTAGRAM_COPY_TIMEOUT", "1800"))
# mkimage's ESP is 80 MiB; leave room for the loader, config and manifest.
KERNEL_MAX_MIB = int(os.environ.get("OCTAGRAM_SELF_BUILD_KERNEL_MAX_MIB", "76"))

PROMPT = re.compile(r"octagram:[^\n]*\$ ")
EXIT_STATUS = re.compile(r"program exited with status (\d+)")

KEY_NAMES = {
    "/": "slash",
    "=": "equal",
    "-": "minus",
    ".": "dot",
    "_": "shift-minus",
    " ": "spc",
}


def serial_text() -> str:
    try:
        with open(SERIAL, "r", encoding="utf-8", errors="replace") as handle:
            return handle.read()
    except FileNotFoundError:
        return ""


def last_line(text: str) -> str:
    for line in reversed(text.splitlines()):
        if line.strip():
            return line.strip()[:160]
    return "<no output>"


def wait_until(check, offset: int, timeout: int, label: str) -> bool:
    start = time.monotonic()
    deadline = start + timeout
    next_beat = start + HEARTBEAT_SECONDS
    while True:
        text = serial_text()[offset:]
        if check(text):
            return True
        now = time.monotonic()
        if now >= deadline:
            return False
        if now >= next_beat:
            print(
                f"[self-build] waiting for {label}: {int(now - start)}s/{timeout}s, "
                f"+{len(text)} serial chars, last: {last_line(text)}",
                flush=True,
            )
            next_beat += HEARTBEAT_SECONDS
        time.sleep(0.5)


def wait_for_prompt(offset: int, timeout: int) -> bool:
    return wait_until(lambda text: PROMPT.search(text) is not None, offset, timeout, "prompt")


def connect_monitor() -> socket.socket:
    monitor = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    monitor.settimeout(2)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            monitor.connect(MONITOR)
            try:
                monitor.recv(4096)
            except OSError:
                pass
            return monitor
        except OSError:
            time.sleep(0.25)
    raise RuntimeError(f"cannot connect to QEMU monitor: {MONITOR}")


def send_line(monitor: socket.socket, command: str) -> None:
    for character in command:
        key = KEY_NAMES.get(character)
        if key is None:
            key = "shift-" + character.lower() if character.isupper() else character
        monitor.sendall(f"sendkey {key}\n".encode("ascii"))
        time.sleep(0.06)
    monitor.sendall(b"sendkey ret\n")
    time.sleep(0.5)


def send_monitor_command(monitor: socket.socket, command: str) -> None:
    """Send a QEMU monitor (HMP) command, ignoring a socket that is gone."""
    try:
        monitor.sendall(f"{command}\n".encode("ascii"))
        time.sleep(0.5)
    except OSError:
        pass


def fail(message: str) -> int:
    print(f"KERNEL-SELF-BUILD-FAIL: {message}")
    print("---- last serial characters ----")
    print(serial_text()[-FAIL_TAIL_CHARS:])
    return 1


def main() -> int:
    if not wait_for_prompt(0, BOOT_TIMEOUT):
        print("KERNEL-SELF-BUILD-FAIL: shell prompt never appeared")
        print(serial_text()[-3000:])
        return 1
    try:
        monitor = connect_monitor()
    except RuntimeError as error:
        print(f"KERNEL-SELF-BUILD-MONITOR-FAIL: {error}")
        return 1

    try:
        offset = len(serial_text())
        send_line(monitor, "cd " + KERNEL_DIR)
        if not wait_for_prompt(offset, 30):
            return fail("cd into the staged kernel tree failed")

        # cargo needs a home for its offline caches and must find the compiler
        # (the shell does not export either by default).
        for assignment in (
            "export HOME=/home/octagram",
            "export CARGO_HOME=/home/octagram/.cargo",
            "export RUSTC=/toolchain/bin/rustc",
        ):
            offset = len(serial_text())
            send_line(monitor, assignment)
            if not wait_for_prompt(offset, 30):
                return fail(f"'{assignment}' did not return to the prompt")

        # No --sysroot: rustc derives it through dladdr() on its own binary.
        command = (
            "/toolchain/bin/cargo build --offline --locked --manifest-path "
            + CORE_MANIFEST
            + " --target x86_64-unknown-none"
        )
        print(f"[self-build] running: {command}", flush=True)
        offset = len(serial_text())
        send_line(monitor, command)
        if not wait_until(
            lambda text: EXIT_STATUS.search(text) is not None,
            offset,
            EXEC_TIMEOUT,
            "cargo build",
        ):
            return fail(f"cargo build produced no exit status within {EXEC_TIMEOUT}s")
        status = int(EXIT_STATUS.search(serial_text()[offset:]).group(1))
        if status != 0:
            return fail(f"cargo build exited with status {status}")

        # A successful exit alone is not proof: require the kernel artifact and
        # a plausible size, so an empty or missing output cannot pass.
        offset = len(serial_text())
        send_line(monitor, "stat " + KERNEL_ELF)
        if not wait_until(
            lambda text: KERNEL_ELF in text, offset, 60, "kernel artifact stat"
        ):
            return fail("cargo build succeeded but the kernel ELF is missing")
        stat_line = next(
            line for line in serial_text()[offset:].splitlines() if KERNEL_ELF in line
        )
        match = re.search(r"(\d+) bytes", stat_line)
        if match is None or int(match.group(1)) == 0:
            return fail(f"kernel ELF is empty: {stat_line.strip()}")

        kernel_size = int(match.group(1))
        print(f"KERNEL-SELF-BUILD-ARTIFACT: {stat_line.strip()}")

        if IMAGE_DEVICE:
            limit = KERNEL_MAX_MIB * 1024 * 1024
            if kernel_size > limit:
                return fail(
                    f"the built kernel is {kernel_size} bytes, larger than the "
                    f"{KERNEL_MAX_MIB} MiB image ESP can hold"
                )

            def run(
                command: str, marker: str | None, timeout: int, label: str
            ) -> tuple[bool, int]:
                offset = len(serial_text())
                send_line(monitor, command)
                if marker is not None and not wait_until(
                    lambda text: marker in text, offset, timeout, label
                ):
                    return False, offset
                # Long commands print their marker before the prompt returns,
                # and the prompt itself can take as long as the command.
                if not wait_for_prompt(offset, timeout):
                    return False, offset
                return True, offset

            ok, _ = run(
                f"mkimage {IMAGE_DEVICE} MKIMAGE-ERASE",
                f"Image read-back verification passed: {IMAGE_DEVICE}",
                IMAGE_TIMEOUT,
                "mkimage",
            )
            if not ok:
                return fail(f"mkimage on {IMAGE_DEVICE} failed")
            ok, _ = run(
                f"mount {IMAGE_DEVICE}p1 /mnt fat32",
                f"mounted {IMAGE_DEVICE}p1 at /mnt (FAT32, read-write)",
                120,
                "mount ESP",
            )
            if not ok:
                return fail("mounting the new image ESP failed")
            # Replace the running kernel that mkimage copied with the one this
            # guest built; FAT32 write does not shrink an existing file.
            ok, _ = run("rm /mnt/boot/kernel", None, 120, "remove old kernel")
            if not ok:
                return fail("could not remove the old kernel from the image ESP")
            ok, offset = run(
                f"cp {KERNEL_ELF} /mnt/boot/kernel", None, COPY_TIMEOUT, "copy kernel"
            )
            if not ok:
                return fail("copying the built kernel into the image ESP failed")

            offset = len(serial_text())
            send_line(monitor, "stat /mnt/boot/kernel")
            if not wait_until(
                lambda text: "/mnt/boot/kernel" in text, offset, 60, "image kernel stat"
            ):
                return fail("the copied kernel is missing from the image ESP")
            image_line = next(
                line
                for line in serial_text()[offset:].splitlines()
                if "/mnt/boot/kernel" in line
            )
            image_match = re.search(r"(\d+) bytes", image_line)
            if image_match is None or int(image_match.group(1)) != kernel_size:
                return fail(f"copied kernel size mismatch: {image_line.strip()}")
            if not wait_for_prompt(offset, 60):
                return fail("prompt did not return after checking the image kernel")

            ok, _ = run("umount /mnt", "unmounted /mnt", 120, "unmount ESP")
            if not ok:
                return fail("unmounting the new image ESP failed")
            # Shut QEMU down through the monitor so it flushes the second disk
            # before the next CI step boots that same file in a new QEMU.
            send_monitor_command(monitor, "quit")
            print(
                f"SELF-BUILD-IMAGE-READY: {IMAGE_DEVICE} carries the guest-built "
                f"kernel ({kernel_size} bytes)"
            )

        print("OCTAGRAM-KERNEL-SELF-BUILD-QEMU-PASS")
        return 0
    finally:
        monitor.close()


if __name__ == "__main__":
    sys.exit(main())
