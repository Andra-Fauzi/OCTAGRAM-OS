#!/usr/bin/env python3
"""Give gix-prompt an OCTAGRAM terminal backend.

Cargo reaches `gix-prompt` through gix, and gix-prompt's Unix implementation
imports `rustix::termios`. rustix keeps its termios module Linux-only, so
`cargo build -p cargo` for x86_64-unknown-octagram stops at "unresolved import
rustix::termios" no matter how much of the C stack compiles.

OCTAGRAM's libc already implements tcgetattr()/tcsetattr() over
ioctl(TCGETS/TCSETS), so this patch replaces the backend with a small direct
FFI version that keeps the same behaviour: ECHO is cleared while a hidden prompt
is read and ECHONL is set so the user still sees the line end. The declarations
live in the patched crate, so the vendor manifest and Cargo.lock stay untouched.
"""

from __future__ import annotations

import argparse
import re
from pathlib import Path

VERSION = "0.19.1"

LIB_OLD = """///\npub mod unix;\n#[cfg(unix)]\nuse unix::imp;\n"""

LIB_NEW = """///\n#[cfg(all(unix, not(target_os = \"octagram\")))]\npub mod unix;\n#[cfg(all(unix, not(target_os = \"octagram\")))]\nuse unix::imp;\n\n// rustix has no OCTAGRAM termios backend, so the guest reads prompts through\n// its own tcgetattr()/tcsetattr().\n#[cfg(target_os = \"octagram\")]\n#[path = \"octagram.rs\"]\nmod octagram;\n#[cfg(target_os = \"octagram\")]\nuse octagram::imp;\n"""

# The OCTAGRAM backend calls the guest libc directly, so the crate-wide
# `forbid(unsafe_code)` has to step aside for that target only.
FORBID_OLD = "#![forbid(unsafe_code)]"
FORBID_NEW = '#![cfg_attr(not(target_os = "octagram"), forbid(unsafe_code))]'

OCTAGRAM_MODULE = '''//! OCTAGRAM terminal backend for gix-prompt.
//!
//! rustix::termios is Linux-only, but OCTAGRAM's libc implements tcgetattr()
//! and tcsetattr() over ioctl(TCGETS/TCSETS), so the hidden-prompt path keeps
//! switching ECHO off while the answer is typed.

use std::{
    fs::File,
    io::{BufRead, Read, Write},
    os::fd::AsRawFd,
};

use gix_error::{ErrorExt, Message, Result, ResultExt, message};

use crate::{Mode, Options};

/// The Unix module is not compiled for OCTAGRAM, so the default TTY lives here.
const TTY_PATH: &str = "/dev/tty";

/// Matches user/include/termios.h: 4 x u32, one u8, 32 control bytes, 2 x u32.
#[repr(C)]
#[derive(Clone, Copy)]
struct Termios {
    c_iflag: u32,
    c_oflag: u32,
    c_cflag: u32,
    c_lflag: u32,
    c_line: u8,
    c_cc: [u8; 32],
    c_ispeed: u32,
    c_ospeed: u32,
}

const TCSAFLUSH: i32 = 2;
const ECHO: u32 = 0x0008;
const ECHONL: u32 = 0x0040;

unsafe extern "C" {
    fn tcgetattr(fd: i32, termios_state: *mut Termios) -> i32;
    fn tcsetattr(fd: i32, action: i32, termios_state: *const Termios) -> i32;
}

fn tty_io() -> Message {
    gix_error::message!(
        "Failed to open terminal at {TTY_PATH:?} for writing prompt, or to write it"
    )
}

fn terminal_configuration() -> Message {
    message("Failed to obtain or set terminal configuration")
}

struct RestoreTerminalStateOnDrop {
    fd: File,
    state: Termios,
}

impl Read for RestoreTerminalStateOnDrop {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.fd.read(buf)
    }
}

impl Write for RestoreTerminalStateOnDrop {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.fd.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.fd.flush()
    }
}

impl Drop for RestoreTerminalStateOnDrop {
    fn drop(&mut self) {
        let _ = restore(&self.fd, &self.state);
    }
}

impl RestoreTerminalStateOnDrop {
    fn into_inner(mut self) -> Result<()> {
        restore(&self.fd, &self.state).map_err(|_| terminal_configuration().raise())
    }
}

fn restore(fd: &File, state: &Termios) -> std::io::Result<()> {
    // SAFETY: `state` is a valid Termios captured from the same terminal.
    let status = unsafe { tcsetattr(fd.as_raw_fd(), TCSAFLUSH, state) };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn save_term_state_and_disable_echo(fd: File) -> Result<RestoreTerminalStateOnDrop> {
    // SAFETY: the guest libc writes a full Termios into the provided pointer.
    let mut previous: Termios = unsafe { std::mem::zeroed() };
    if unsafe { tcgetattr(fd.as_raw_fd(), &mut previous) } != 0 {
        return Err(terminal_configuration().raise());
    }
    let mut hidden = previous;
    hidden.c_lflag &= !ECHO;
    hidden.c_lflag |= ECHONL;
    if restore(&fd, &hidden).is_err() {
        return Err(terminal_configuration().raise());
    }
    Ok(RestoreTerminalStateOnDrop { fd, state: previous })
}

fn read_line(mut in_out: impl Read + Write) -> Result<String> {
    let mut buf_read = std::io::BufReader::with_capacity(64, in_out);
    let mut out = String::with_capacity(64);
    buf_read.read_line(&mut out).or_raise(tty_io)?;
    out.pop();
    if out.ends_with('\\r') {
        out.pop();
    }
    Ok(out)
}

pub(crate) fn ask(prompt: &str, Options { mode, .. }: &Options) -> Result<String> {
    match mode {
        Mode::Disable => Err(message("Terminal prompts are disabled").raise()),
        Mode::Hidden => {
            let mut in_out = save_term_state_and_disable_echo(
                std::fs::OpenOptions::new()
                    .write(true)
                    .read(true)
                    .open(TTY_PATH)
                    .or_raise(tty_io)?,
            )?;
            in_out.write_all(prompt.as_bytes()).or_raise(tty_io)?;
            let answer = read_line(&mut in_out);
            in_out.into_inner()?;
            answer
        }
        Mode::Visible => {
            let mut in_out = std::fs::OpenOptions::new()
                .write(true)
                .read(true)
                .open(TTY_PATH)
                .or_raise(tty_io)?;
            in_out.write_all(prompt.as_bytes()).or_raise(tty_io)?;
            read_line(in_out)
        }
    }
}

/// lib.rs dispatches through `octagram::imp::ask`, matching unix.rs.
pub(crate) mod imp {
    pub(crate) use super::ask;
}
'''


def patch_package(package: Path) -> bool:
    lib = package / "src/lib.rs"
    unix = package / "src/unix.rs"
    if not lib.is_file() or not unix.is_file():
        raise SystemExit(f"incomplete gix-prompt {VERSION} source tree: {package}")

    manifest = (package / "Cargo.toml").read_text(encoding="utf-8")
    if not re.search(rf'(?m)^version = "{re.escape(VERSION)}"$', manifest):
        raise SystemExit(f"unexpected gix-prompt version in {package}/Cargo.toml")

    source = lib.read_text(encoding="utf-8")
    changed = False
    if "octagram::imp" not in source:
        if source.count(LIB_OLD) != 1:
            raise SystemExit(
                f"gix-prompt module selection does not match the pinned {VERSION} "
                f"source in {lib}"
            )
        source = source.replace(LIB_OLD, LIB_NEW, 1)
        lib.write_text(source, encoding="utf-8")
        changed = True

    if FORBID_OLD in source:
        source = source.replace(FORBID_OLD, FORBID_NEW, 1)
        lib.write_text(source, encoding="utf-8")
        changed = True

    module = package / "src/octagram.rs"
    if not module.is_file() or module.read_text(encoding="utf-8") != OCTAGRAM_MODULE:
        module.write_text(OCTAGRAM_MODULE, encoding="utf-8")
        changed = True

    if not (package / ".cargo-ok").is_file():
        raise SystemExit(f"gix-prompt {VERSION} is missing its extraction marker: {package}")
    return changed


def verify(package: Path) -> None:
    source = (package / "src/lib.rs").read_text(encoding="utf-8")
    module = (package / "src/octagram.rs").read_text(encoding="utf-8")
    if "use rustix" in module:
        raise SystemExit(f"the OCTAGRAM gix-prompt backend still imports rustix: {package}")
    if 'unsafe extern "C"' not in module or "tcgetattr" not in module:
        raise SystemExit(
            f"the OCTAGRAM gix-prompt backend does not call the guest libc: {package}"
        )
    if 'not(target_os = "octagram")' not in source:
        raise SystemExit(f"gix-prompt's rustix backend is not gated away: {package}")
    if '#[cfg(target_os = "octagram")]\nuse octagram::imp;' not in source:
        raise SystemExit(f"gix-prompt does not select its OCTAGRAM backend: {package}")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--registry-root", required=True, type=Path)
    args = parser.parse_args()

    packages = sorted(args.registry_root.glob(f"*/gix-prompt-{VERSION}"))
    if not packages:
        raise SystemExit(
            f"gix-prompt {VERSION} is missing from Cargo's registry cache; fetch the "
            "Cargo submodule dependencies before patching it"
        )

    patched = sum(int(patch_package(package)) for package in packages)
    for package in packages:
        verify(package)

    print(
        "RUST-GIX-PROMPT-OCTAGRAM-PASS: "
        f"checked {len(packages)} gix-prompt {VERSION} source tree(s); patched "
        f"{patched}; OCTAGRAM prompts through its libc tcgetattr()/tcsetattr() "
        "instead of rustix::termios"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
