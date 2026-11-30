#!/usr/bin/env python3
"""Boot an image whose kernel was built by OCTAGRAM itself.

Phase one (``qemu_kernel_self_build_test.py`` with
``OCTAGRAM_SELF_BUILD_IMAGE_DEVICE``) compiles the kernel with the guest's own
rustc/ld, builds a bootable image on a second disk, and replaces its ESP kernel
with the guest-built ELF. This harness boots that disk and requires the kernel
banner to name the self-build stamp, which the original kernel never prints:

    OCTAGRAM-OS kernel v0.1.0 rev=self-build epoch=0

Environment:
    SERIAL              QEMU serial log (default /tmp/serial-self-built.log)
    OCTAGRAM_BOOT_TIMEOUT  seconds to wait for the kernel (default 1800)
    OCTAGRAM_EXPECT_STAMP  build stamp text to require (default rev=self-build)
"""

from __future__ import annotations

import os
import re
import sys
import time

SERIAL = os.environ.get("SERIAL", "/tmp/serial-self-built.log")
BOOT_TIMEOUT = int(os.environ.get("OCTAGRAM_BOOT_TIMEOUT", "1800"))
EXPECT_STAMP = os.environ.get("OCTAGRAM_EXPECT_STAMP", "rev=self-build")
HEARTBEAT_SECONDS = 30
FAIL_TAIL_CHARS = 12000

PROMPT = re.compile(r"octagram:[^\n]*\$ ")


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


def wait_until(check, timeout: int, label: str) -> bool:
    start = time.monotonic()
    deadline = start + timeout
    next_beat = start + HEARTBEAT_SECONDS
    while True:
        text = serial_text()
        if check(text):
            return True
        now = time.monotonic()
        if now >= deadline:
            return False
        if now >= next_beat:
            print(
                f"[self-built] waiting for {label}: {int(now - start)}s/{timeout}s, "
                f"last: {last_line(text)}",
                flush=True,
            )
            next_beat += HEARTBEAT_SECONDS
        time.sleep(0.5)


def fail(message: str) -> int:
    print(f"SELF-BUILT-BOOT-FAIL: {message}")
    print(f"---- last {FAIL_TAIL_CHARS} serial characters ----")
    print(serial_text()[-FAIL_TAIL_CHARS:])
    return 1


def main() -> int:
    if not wait_until(
        lambda text: EXPECT_STAMP in text and "OCTAGRAM-OS kernel v" in text,
        BOOT_TIMEOUT,
        "self-built kernel banner",
    ):
        return fail(
            f"no kernel banner carrying {EXPECT_STAMP!r}; the firmware may have "
            "booted the original kernel or nothing at all"
        )
    banner = next(
        line
        for line in serial_text().splitlines()
        if EXPECT_STAMP in line and "OCTAGRAM-OS kernel v" in line
    )
    if not wait_until(lambda text: PROMPT.search(text) is not None, BOOT_TIMEOUT, "shell prompt"):
        return fail("the self-built kernel booted but never reached the shell prompt")

    print(f"SELF-BUILT-KERNEL-BANNER: {banner.strip()}")
    print("OCTAGRAM-SELF-BUILT-IMAGE-BOOT-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
