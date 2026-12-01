#!/usr/bin/env python3
"""Assert which disk the kernel selects as its persistent root in QEMU.

The kernel scans for a marked root on internal SATA disks first and falls back
to USB mass storage, so a boot with an installed image attached as a USB
storage device must report `usb0p2`, while a boot that also has a SATA
installation must keep reporting `sata0p2`.

Start QEMU with a serial log (and, for the USB case, an installed image on
`-device usb-storage`), then run:

    SERIAL=/tmp/serial-usb-root.log EXPECT_ROOT=usb0p2 \
        python3 tools/qemu_root_selection_test.py

`EXPECT_ROOT` is the block device the kernel must pick. Every other selected
device fails the test, so a USB boot where SATA wins is reported instead of
silently passing.
"""

from __future__ import annotations

import os
import re
import sys
import time

SERIAL = os.environ.get("SERIAL", "/tmp/serial-root-selection.log")
EXPECT_ROOT = os.environ.get("EXPECT_ROOT", "usb0p2")
BOOT_TIMEOUT = int(os.environ.get("OCTAGRAM_BOOT_TIMEOUT", "600"))
HEARTBEAT_SECONDS = 30
FAIL_TAIL_CHARS = 12000

SELECTED = re.compile(r"\[rootfs\] persistent EXT2 root selected from (\S+)")
RAMFS = "[rootfs] WARNING: no installed SATA or USB root found; using volatile RAMFS"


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


def wait_for_decision(timeout: int) -> tuple[bool, list[str]]:
    """Wait for a selected root or the RAMFS fallback; return all selections."""
    start = time.monotonic()
    deadline = start + timeout
    next_beat = start + HEARTBEAT_SECONDS
    seen_size = 0
    while True:
        text = serial_text()
        selected = SELECTED.findall(text)
        if selected or RAMFS in text:
            return True, selected
        now = time.monotonic()
        if now >= deadline:
            return False, selected
        if now >= next_beat:
            print(
                f"[root-selection] waiting for a root decision: "
                f"{int(now - start)}s/{timeout}s, {len(text)} serial chars, "
                f"last: {last_line(text)}",
                flush=True,
            )
            next_beat += HEARTBEAT_SECONDS
        if len(text) != seen_size:
            seen_size = len(text)
        time.sleep(0.5)


def fail(message: str, selected: list[str]) -> int:
    print(f"ROOT-SELECTION-FAIL: {message}")
    print(f"expected root: {EXPECT_ROOT}; selected roots: {selected or ['<none>']}")
    print(f"---- last {FAIL_TAIL_CHARS} serial characters ----")
    print(serial_text()[-FAIL_TAIL_CHARS:])
    return 1


def main() -> int:
    decided, selected = wait_for_decision(BOOT_TIMEOUT)
    if not decided:
        return fail("kernel never reported a persistent root decision", selected)
    if not selected:
        return fail("kernel fell back to the volatile RAMFS", selected)
    if EXPECT_ROOT not in selected:
        return fail(
            f"kernel did not select {EXPECT_ROOT}",
            selected,
        )
    unexpected = [device for device in selected if device != EXPECT_ROOT]
    if unexpected:
        return fail(
            "kernel also selected a different root",
            selected,
        )

    print(f"ROOT-SELECTION-{EXPECT_ROOT.upper()}-PASS: kernel mounted {EXPECT_ROOT}")
    print("OCTAGRAM-ROOT-SELECTION-QEMU-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
