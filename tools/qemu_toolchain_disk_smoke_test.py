#!/usr/bin/env python3
"""Boot the installed SATA/EXT2 image and execute its staged rustc and Cargo."""

from __future__ import annotations

import os
import re
import socket
import time

MONITOR = os.environ.get("MON", "/tmp/mon-toolchain.sock")
SERIAL = os.environ.get("SERIAL", "/tmp/serial-toolchain.log")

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


PROMPT = re.compile(r"octagram:[^\\n]*\\$ ")


def wait_for_prompt(timeout: int, offset: int = 0) -> bool:
    # The kernel keeps logging (USB hotplug, ...) after the prompt, so the
    # serial log does not end with it; look for a prompt after `offset`.
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if PROMPT.search(serial_text()[offset:]):
            return True
        time.sleep(0.25)
    return False


def wait_for_pattern(pattern: re.Pattern[str], offset: int, timeout: int) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if pattern.search(serial_text()[offset:]):
            return True
        time.sleep(0.25)
    return False


def wait_for_text(value: str, offset: int, timeout: int) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if value in serial_text()[offset:]:
            return True
        time.sleep(0.25)
    return False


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


def main() -> int:
    if not wait_for_prompt(240):
        print("TOOLCHAIN-BOOT-FAIL: shell prompt never appeared; SATA/EXT2 root may not have mounted")
        print(serial_text()[-6000:])
        return 1

    try:
        monitor = connect_monitor()
    except RuntimeError as error:
        print(f"TOOLCHAIN-MONITOR-FAIL: {error}")
        print(serial_text()[-3000:])
        return 1

    try:
        tests = (
            ("/toolchain/bin/rustc --version", re.compile(r"\brustc\s+\d"), "rustc"),
            ("/toolchain/bin/cargo --version", re.compile(r"\bcargo\s+\d"), "cargo"),
            (
                "/toolchain/bin/rustc --target x86_64-unknown-none --crate-type lib --emit=obj /home/octagram/rust-none-core-smoke.rs -o /tmp/rust-none-core-smoke.o",
                None,
                "none-core",
            ),
        )
        for command, version_pattern, label in tests:
            offset = len(serial_text())
            send_line(monitor, command)
            if version_pattern is not None and not wait_for_pattern(version_pattern, offset, 180):
                print(f"TOOLCHAIN-{label.upper()}-FAIL: expected compiler output not observed")
                print(serial_text()[-6000:])
                return 1
            if not wait_for_text("program exited with status 0", offset, 180):
                print(f"TOOLCHAIN-{label.upper()}-FAIL: command did not exit successfully")
                print(serial_text()[-6000:])
                return 1
            marker = serial_text().find("program exited with status 0", offset)
            if marker < 0 or not wait_for_prompt(30, marker):
                print(f"TOOLCHAIN-{label.upper()}-FAIL: shell prompt did not return")
                print(serial_text()[-6000:])
                return 1
            suffix = "COMPILE" if label == "none-core" else "VERSION"
            print(f"TOOLCHAIN-{label.upper()}-{suffix}-PASS")

        print("OCTAGRAM-TOOLCHAIN-DISK-QEMU-PASS")
        return 0
    finally:
        monitor.close()


if __name__ == "__main__":
    raise SystemExit(main())
