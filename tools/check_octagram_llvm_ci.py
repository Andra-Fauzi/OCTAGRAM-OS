#!/usr/bin/env python3
"""Guard the resumable LLVM CI contract.

GitHub terminates a hosted job at six hours and never runs its remaining
steps, and its dependency cache is 10 GB per repository by default. A full
libLLVM cross-build does not fit in one run, so the workflow must:

  * stop itself before the six-hour ceiling (--time-budget < timeout-minutes);
  * keep the CMake build tree and save it after a budget stop or safe external cancellation;
  * key install and build caches by the exact build-input fingerprint;
  * restore that checkpoint and pass --resume on the next run;
  * never cache a partial install tree under the "install" key.

A stop that hangs is as bad as no stop: GitHub would kill the job at six hours
and the checkpoint save step would never run. Budget stops escalate from SIGINT
to SIGTERM and SIGKILL; explicit cancellation uses a bounded signal handler to
quiesce Ninja before the always-run cache-save step. The rustc checkpoint also drops the stage0
compiler tree, which the next run re-copies from the pinned toolchain, so the
multi-GB checkpoint fits the 10 GB repository cache quota.

These are text assertions on the workflow and the build script. They catch the
regression that matters: an edit that silently makes the build start over, or
that reports an unfinished build as done. No LLVM build is needed.

Usage:
    tools/check_octagram_llvm_ci.py
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
WORKFLOW = REPO / ".github" / "workflows" / "octagram-native-toolchain.yml"
BUILD = REPO / "tools" / "build_llvm_octagram.sh"
BOOTSTRAP = REPO / "tools" / "bootstrap_rustc_octagram.sh"
STD_PATCH = REPO / "tools" / "patch_rust_std_octagram.py"
HOST_TARGET_PATCH = REPO / "tools" / "apply_rust_octagram_host_target.py"
GETRANDOM_PATCH = REPO / "tools" / "patch_getrandom_octagram.py"
ERRNO_PATCH = REPO / "tools" / "patch_errno_octagram.py"
TEMPFILE_PATCH = REPO / "tools" / "patch_tempfile_octagram.py"
FILETIME_PATCH = REPO / "tools" / "patch_filetime_octagram.py"
SOCKET2_PATCH = REPO / "tools" / "patch_socket2_octagram.py"
TERMINAL_SIZE_PATCH = REPO / "tools" / "patch_terminal_size_octagram.py"
LIBLOADING_PATCH = REPO / "tools" / "patch_libloading_octagram.py"
CTRLC_PATCH = REPO / "tools" / "patch_ctrlc_octagram.py"
NIX_PATCH = REPO / "tools" / "patch_nix_octagram.py"
OPENSSL_SRC_PATCH = REPO / "tools" / "patch_openssl_src_octagram.py"
RUSTIX_PATCHER = REPO / "tools" / "patch_rustix_octagram.py"
RUSTIX_PATCH = REPO / "patches" / "rustix-1.1.6-octagram.patch"
TERMINAL_SIZE_PATCH = REPO / "tools" / "patch_terminal_size_octagram.py"
LIBC_MODULE = REPO / "patches" / "rust-libc" / "octagram" / "mod.rs"
LIBC_PATCHER = REPO / "tools" / "apply_rust_libc_octagram.py"
RUNTIME = REPO / "user" / "runtime.c"
POSIX_EXTRA = REPO / "user" / "posix_extra.c"
STAGE2_DEPS_CHECK = REPO / "tools" / "check_rust_stage2_deps.sh"
STAGE2_GRAPH_CHECK = REPO / "tools" / "check_stage2_cargo_graph.py"
GITHUB_JOB_LIMIT_MINUTES = 360

failures: list[str] = []


def fail(message: str) -> None:
    failures.append(message)
    print(f"FAIL: {message}")


def job_block(text: str, name: str) -> str:
    """Return the YAML text of one top-level job."""
    match = re.search(rf"^  {re.escape(name)}:\n(.*?)(?=^  [a-z][a-z0-9-]*:\n|\Z)", text, re.M | re.S)
    if not match:
        fail(f"workflow has no '{name}' job")
        return ""
    return match.group(1)


def require(haystack: str, needle: str, message: str) -> None:
    if needle not in haystack:
        fail(message)


def step_block(job: str, name: str) -> str:
    """Return one step's YAML, from its name to the next step."""
    start = job.find(f"name: {name}")
    if start < 0:
        return ""
    following = job.find("\n      - ", start)
    return job[start:] if following < 0 else job[start:following]


def main() -> int:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    build = BUILD.read_text(encoding="utf-8")
    bootstrap = BOOTSTRAP.read_text(encoding="utf-8")
    std_patch = STD_PATCH.read_text(encoding="utf-8")
    host_target_patch = HOST_TARGET_PATCH.read_text(encoding="utf-8")
    getrandom_patch = GETRANDOM_PATCH.read_text(encoding="utf-8")
    errno_patch = ERRNO_PATCH.read_text(encoding="utf-8")
    tempfile_patch = TEMPFILE_PATCH.read_text(encoding="utf-8")
    filetime_patch = FILETIME_PATCH.read_text(encoding="utf-8")
    socket2_patch = SOCKET2_PATCH.read_text(encoding="utf-8")
    terminal_size_patch = TERMINAL_SIZE_PATCH.read_text(encoding="utf-8")
    libloading_patch = LIBLOADING_PATCH.read_text(encoding="utf-8")
    ctrlc_patch = CTRLC_PATCH.read_text(encoding="utf-8")
    nix_patch = NIX_PATCH.read_text(encoding="utf-8")
    openssl_src_patch = OPENSSL_SRC_PATCH.read_text(encoding="utf-8")
    rustix_patcher = RUSTIX_PATCHER.read_text(encoding="utf-8")
    rustix_patch = RUSTIX_PATCH.read_text(encoding="utf-8")
    terminal_size_patch = TERMINAL_SIZE_PATCH.read_text(encoding="utf-8")
    libc_module = LIBC_MODULE.read_text(encoding="utf-8")
    libc_patcher = LIBC_PATCHER.read_text(encoding="utf-8")
    runtime = RUNTIME.read_text(encoding="utf-8")
    posix_extra = POSIX_EXTRA.read_text(encoding="utf-8")
    stage2_deps_check = STAGE2_DEPS_CHECK.read_text(encoding="utf-8")
    stage2_graph_check = STAGE2_GRAPH_CHECK.read_text(encoding="utf-8")

    # --- the build script ---------------------------------------------------
    for flag in ("--time-budget", "--resume", "--status", "--print-build-inputs-stamp"):
        require(build, flag, f"build_llvm_octagram.sh no longer accepts {flag}")
    require(
        build,
        "exit 75",
        "build_llvm_octagram.sh must exit 75 (EX_TEMPFAIL) when the budget runs out",
    )
    require(
        build,
        "octagram-build-state.json",
        "build_llvm_octagram.sh must record build state for the incomplete marker",
    )
    # A budget stop must always reach the state file. SIGINT alone is not enough
    # when an edge ignores it: the job would then run into GitHub's six-hour
    # limit and never save the checkpoint.
    require(
        build,
        "for signal in INT TERM KILL",
        "build_llvm_octagram.sh must escalate the budget stop from SIGINT to SIGTERM and SIGKILL",
    )
    require(
        build,
        "wait_for_stopped_children",
        "build_llvm_octagram.sh must wait for the stopped build children before checkpointing",
    )
    require(
        build,
        '"stop_signal": "$stop_signal"',
        "build_llvm_octagram.sh must record which signal stopped the build",
    )
    require(
        build,
        "external_cancel_checkpoint",
        "build_llvm_octagram.sh must quiesce Ninja when the GitHub job is cancelled",
    )
    require(
        build,
        "trap 'external_cancel_checkpoint INT' INT",
        "build_llvm_octagram.sh must trap external SIGINT while Ninja is running",
    )
    require(
        build,
        "trap 'external_cancel_checkpoint TERM' TERM",
        "build_llvm_octagram.sh must trap external SIGTERM while Ninja is running",
    )
    require(
        build,
        "-C -",
        "build_llvm_octagram.sh must resume an interrupted LLVM tarball download",
    )

    # --- the llvm job -------------------------------------------------------
    llvm = job_block(workflow, "llvm")
    timeout = re.search(r"^    timeout-minutes: (\d+)$", llvm, re.M)
    if not timeout:
        fail("llvm job has no timeout-minutes")
        timeout_minutes = GITHUB_JOB_LIMIT_MINUTES
    else:
        timeout_minutes = int(timeout.group(1))
        if timeout_minutes > GITHUB_JOB_LIMIT_MINUTES:
            fail(
                f"llvm timeout-minutes is {timeout_minutes}; GitHub kills hosted jobs at "
                f"{GITHUB_JOB_LIMIT_MINUTES} and the checkpoint save would never run"
            )
        if timeout_minutes < 60:
            fail(f"llvm timeout-minutes is only {timeout_minutes}; a checkpoint save needs room")

    budget = re.search(r"^\s+time_budget:\n(?:.*\n)*?\s+default: \"(\d+)\"", workflow, re.M)
    if not budget:
        fail("workflow_dispatch has no time_budget input")
    else:
        budget_minutes = int(budget.group(1))
        if budget_minutes >= timeout_minutes:
            fail(
                f"default time_budget {budget_minutes}m is not below timeout-minutes "
                f"{timeout_minutes}m; the job would be killed before it saves a checkpoint"
            )
        if timeout_minutes - budget_minutes < 20:
            fail(
                f"only {timeout_minutes - budget_minutes}m between the time budget and the "
                "job timeout; cache restore and the checkpoint save need more room"
            )
    require(workflow, "fresh_build:", "workflow_dispatch has no fresh_build input")

    # Compute one fingerprint and use it for both LLVM install and build caches.
    fingerprint = step_block(llvm, "Compute exact LLVM build input fingerprint")
    if not fingerprint:
        fail("llvm job does not compute the exact build-input fingerprint before cache restore")
    else:
        require(
            fingerprint,
            "--print-build-inputs-stamp",
            "cache fingerprint step must call the build script's stamp function",
        )
    # The build step must pass the budget, resume a restored tree, and turn the
    # script's exit 75 into a successful job with incomplete=true.
    require(llvm, "--time-budget", "the llvm build step does not pass --time-budget")
    require(llvm, "--resume", "the llvm build step never resumes a restored build tree")
    require(
        llvm,
        '"$status" -eq 75',
        "the llvm build step does not handle the script's exit 75",
    )
    require(
        llvm,
        "incomplete=true",
        "the llvm build step does not publish incomplete=true to the job output",
    )
    if re.search(r'"\$status" -eq 75\)\n(?:\s+.*\n){0,6}?\s+exit 1\n', llvm):
        fail("the llvm build step turns exit 75 into a failure instead of a checkpoint")
    # --- the rustc bootstrap script ----------------------------------------
    for flag in ("--time-budget", "--resume", "--status"):
        require(bootstrap, flag, f"bootstrap_rustc_octagram.sh no longer accepts {flag}")
    require(
        bootstrap,
        "exit 75",
        "bootstrap_rustc_octagram.sh must exit 75 (EX_TEMPFAIL) when the budget runs out",
    )
    require(
        bootstrap,
        "octagram-build-state.json",
        "bootstrap_rustc_octagram.sh must record build state for the incomplete marker",
    )
    require(
        bootstrap,
        "for signal in INT TERM KILL",
        "bootstrap_rustc_octagram.sh must escalate the budget stop from SIGINT to SIGTERM and SIGKILL",
    )
    require(
        bootstrap,
        "wait_for_stopped_children",
        "bootstrap_rustc_octagram.sh must wait for the stopped build children before checkpointing",
    )
    require(
        bootstrap,
        '"stop_signal": "$stop_signal"',
        "bootstrap_rustc_octagram.sh must record which signal stopped the build",
    )
    # The concurrency group cancels a running rustc job as soon as a newer push
    # arrives, so the cancellation path is the normal way a long bootstrap ends.
    # It has to stop x.py itself and leave a resumable state, or the always-run
    # checkpoint step archives a tree that is still being written.
    require(
        bootstrap,
        "trap 'on_external_cancel INT' INT",
        "bootstrap_rustc_octagram.sh must stop the build when the job is cancelled",
    )
    require(
        bootstrap,
        "write_state cancelled",
        "bootstrap_rustc_octagram.sh must record a cancelled bootstrap as resumable",
    )
    # The rustc checkpoint is the largest cache entry: drop the stage0 compiler
    # tree, which bootstrap re-copies from the pinned toolchain, instead of
    # pushing the repository past its 10 GB cache quota.
    require(
        bootstrap,
        "prune_checkpoint",
        "bootstrap_rustc_octagram.sh must prune the checkpoint before saving it",
    )
    # stage0 lives under the *build* triple, so pruning build/$HOST/stage0 only
    # matched nothing in a cross bootstrap and left the copied toolchain in
    # every checkpoint. The glob is the contract.
    require(
        bootstrap,
        '"$rust_checkout"/build/*/stage0',
        "prune_checkpoint must drop stage0 under the build triple, not only under $HOST",
    )
    require(
        bootstrap,
        "CHECKPOINT-SIZE:",
        "bootstrap_rustc_octagram.sh must report the checkpoint size against its budget",
    )
    require(
        bootstrap,
        "submodules = false",
        "Rust bootstrap should not initialize the full llvm-project source submodule",
    )
    require(
        bootstrap,
        "optimized-compiler-builtins = false",
        "Rust bootstrap must use the Rust-only compiler-builtins implementation when llvm-project is intentionally absent",
    )

    require(
        bootstrap,
        "cargo fetch",
        "Rust bootstrap must fetch the exact libc crate before patching its registry source",
    )
    for needle, message in (
        ('LIBC_CARGO_VERSION=0.2.186', "bootstrap must pin Cargo's libc lockfile version"),
        ('GETRANDOM_CARGO_VERSION=0.3.4', "bootstrap must pin Cargo's getrandom 0.3.4"),
        ('GETRANDOM_MODERN_VERSION=0.4.3', "bootstrap must pin getrandom 0.4.3"),
        ('TEMPFILE_CARGO_VERSION=3.27.0', "bootstrap must pin Cargo's tempfile 3.27.0"),
        ('RUSTIX_VERSION=1.1.5', "bootstrap must pin Rust workspace rustix 1.1.5"),
        ('RUSTIX_CARGO_VERSION=1.1.4', "bootstrap must pin Cargo rustix 1.1.4"),
        ('fetch_locked_crate rustix "$RUSTIX_VERSION"', "bootstrap must fetch Rust workspace rustix"),
        ('fetch_locked_crate rustix "$RUSTIX_CARGO_VERSION"', "bootstrap must fetch Cargo rustix"),
        ('fetch_locked_crate libc "$LIBC_VERSION"', "bootstrap must fetch Rust workspace libc 0.2.191"),
        ('fetch_locked_crate libc "$LIBC_CARGO_VERSION"', "bootstrap must fetch Cargo libc 0.2.186"),
    ):
        require(bootstrap, needle, message)
    require(
        bootstrap,
        '"$cargo_home"/registry/src/*/libc-"$libc_version"',
        "Rust bootstrap must locate each extracted libc lockfile source Cargo actually compiles",
    )
    require(
        bootstrap,
        '"$registry_source" --allow-unpinned',
        "Rust bootstrap must apply the OCTAGRAM patch to the Cargo registry source, not only the upstream checkout",
    )
    require(
        bootstrap,
        "RUST-LIBC-CARGO-REGISTRY-PATCH-PASS",
        "Rust bootstrap must fail unless at least one Cargo registry libc source was patched",
    )
    require(
        bootstrap,
        "libc_checkout=$repo_root/$libc_checkout",
        "relative upstream libc checkout paths must resolve from the repository root",
    )

    require(
        bootstrap,
        'OCTAGRAM_RUST_STD_ROOT="$rust_checkout/library/std/src"',
        "Rust bootstrap must patch the pinned library/std sources that x.py build-std actually compiles",
    )
    require(
        bootstrap,
        'python3 "$repo_root/tools/patch_rust_std_octagram.py"',
        "Rust bootstrap must invoke the OCTAGRAM std PAL patch before building std",
    )
    require(
        std_patch,
        "OCTAGRAM_RUST_STD_ROOT",
        "the std PAL patcher must accept an explicit source checkout, not only installed rust-src",
    )
    require(
        std_patch,
        "if new in source:",
        "the std PAL patcher must be safe to rerun after a restored bootstrap checkpoint",
    )
    require(
        std_patch,
        'pub(crate) mod octagram;',
        "the std PAL patcher must register the OCTAGRAM os module for Unix fs/raw extensions",
    )
    require(
        std_patch,
        'pub fn set_name(_name: &CStr)',
        "the std PAL patcher must provide the OCTAGRAM Unix thread set_name implementation",
    )
    # Do not enable Linux-only helpers whose consumers are intentionally not
    # compiled for OCTAGRAM. Otherwise they trigger -D warnings or accidentally
    # rely on Linux-only syscalls.
    for excluded in (
        "io/stdio.rs",
        "sys/fs/mod.rs",
        "sys/pal/unix/weak/mod.rs",
        "sys/process/mod.rs",
        "sys/process/unix/mod.rs",
        "sys/process/unix/unix.rs",
        "sys/process/unix/common.rs",
        "os/net/linux_ext/mod.rs",
    ):
        require(
            std_patch,
            f'"{excluded}"',
            f"the std PAL patcher must keep Linux-only code out of {excluded}",
        )
    require(
        std_patch,
        "def restore_linux_only_cfg_gates(std: Path)",
        "the std patcher must restore Linux-only cfgs in cached OCTAGRAM std checkouts",
    )
    require(
        std_patch,
        'for relative in ("os/net/linux_ext/mod.rs", "sys/process/unix/common.rs")',
        "the std patcher must keep Linux networking extensions and pidfd process state Linux-only",
    )
    require(
        std_patch,
        "restore_linux_only_cfg_gates(std)",
        "the std patcher must restore cached cfgs before applying the global Linux PAL widening",
    )
    require(
        std_patch,
        "def gate_linux_extension_modules(std: Path)",
        "the std patcher must keep Linux ancillary/TCP extension modules out of OCTAGRAM",
    )
    require(
        std_patch,
        "gate_linux_extension_modules(std)",
        "the std patcher must gate Linux-only networking extension modules",
    )
    require(
        std_patch,
        "def allow_octagram_internal_socket_addr_ext(std: Path)",
        "the std patcher must handle the internal abstract-socket trait without disabling it",
    )
    require(
        std_patch,
        'cfg_attr(target_os = "octagram", allow(dead_code))',
        "only the intentionally internal OCTAGRAM SocketAddrExt helper may allow dead_code",
    )
    require(
        std_patch,
        "allow_octagram_internal_socket_addr_ext(std)",
        "the std patcher must apply the OCTAGRAM abstract-socket helper visibility fix",
    )
    require(
        std_patch,
        "RUST-STD-OCTAGRAM-LINUX-EXTENSIONS-PASS",
        "the std patcher must report that Linux-only extension modules remain gated",
    )
    require(
        std_patch,
        "def preserve_linux_socket_option_cfgs(std: Path)",
        "the std patcher must keep unsupported Linux socket-option helpers out of OCTAGRAM",
    )
    for method in (
        "set_quickack",
        "quickack",
        "set_deferaccept",
        "deferaccept",
        "set_passcred",
        "passcred",
    ):
        require(
            std_patch,
            f'("{method}",',
            f"the std patcher must retain the Linux-only cfg gate for Socket::{method}",
        )
    require(
        std_patch,
        "preserve_linux_socket_option_cfgs(std)",
        "the std patcher must apply Linux-only socket-option gates after widening shared Unix cfgs",
    )
    require(
        std_patch,
        "RUST-STD-OCTAGRAM-LINUX-SOCKET-OPTIONS-PASS",
        "the std patcher must report that unsupported Linux socket-option methods were excluded",
    )
    require(
        std_patch,
        "RUST-STD-OCTAGRAM-LINUX-ONLY-CFG-PASS",
        "the std patcher must report restoration of cached Linux-only cfgs",
    )
    if 'pub(in crate::sys) use cfm::CachedFileMetadata;' in std_patch:
        fail("OCTAGRAM must use generic io::copy, not export Linux-only CachedFileMetadata")
    require(
        std_patch,
        '"sys/process/mod.rs"',
        "the std PAL patcher must not enable the Linux-only PidFd re-export for OCTAGRAM",
    )
    require(
        std_patch,
        'target_os = "octagram" => unsafe {',
        "std socket accept must use the OCTAGRAM accept()+fcntl fallback, not accept4",
    )
    require(
        std_patch,
        "widened_accept_select = octagram_accept_select.replace(",
        "the std socket accept patch must remain idempotent after Linux cfg widening on checkpoint resume",
    )
    require(
        std_patch,
        "if octagram_accept_select in socket_source or widened_accept_select in socket_source:",
        "the std socket accept patch must recognize both pristine and already-widened checkpoint states",
    )
    require(
        std_patch,
        'RUST-STD-OCTAGRAM-ACCEPT-FALLBACK-PASS',
        "the std PAL patcher must verify the accept4 fallback for OCTAGRAM",
    )
    require(
        std_patch,
        "def install_octagram_current_exe(std: Path)",
        "std::env::current_exe must resolve the executable instead of reporting Unsupported; Cargo passes it to rustc as $CARGO",
    )
    require(
        std_patch,
        "octagram_executable_path",
        "std::env::current_exe must read the executable path from the OCTAGRAM C runtime",
    )
    require(
        std_patch,
        'RUST-STD-OCTAGRAM-CURRENT-EXE-PASS',
        "the std patcher must report the OCTAGRAM current_exe implementation",
    )
    require(
        std_patch,
        'stack_overflow_mod = std / "sys/pal/unix/stack_overflow/mod.rs"',
        "the std PAL patcher must avoid Linux pthread stack introspection on OCTAGRAM",
    )
    require(
        std_patch,
        'RUST-STD-OCTAGRAM-STACK-OVERFLOW-NONE-PASS',
        "the std PAL patcher must report the OCTAGRAM stack-overflow fallback",
    )
    require(
        std_patch,
        'os_mod = std / "os/mod.rs"',
        "the std PAL patcher must keep the Linux-specific public os module under review",
    )
    require(
        std_patch,
        'RUST-STD-OCTAGRAM-LINUX-OS-MODULE-PASS',
        "the std PAL patcher must keep std::os::linux unselected on OCTAGRAM",
    )
    require(
        std_patch,
        "condition == '#[cfg(target_os = \"linux\")]'",
        "the std PAL patcher must recognize the restored Linux-only os::linux cfg",
    )
    # Cargo's --print=file-names probe parses rustc's unsupported-crate-type
    # diagnostic to skip Dylib/ProcMacro on this static-only target. Never
    # suppress that warning: doing so shifts Cargo's output-line parser.
    require(
        host_target_patch,
        'crate-type = ["rlib"]',
        "the OCTAGRAM rustc_driver must be an rlib linked into the static rustc-main executable",
    )
    require(
        host_target_patch,
        "RUST-OCTAGRAM-STATIC-RUSTC-DRIVER-PASS",
        "the Rust target patch must report the static rustc_driver strategy",
    )
    require(
        host_target_patch,
        "if rustc_driver.is_file() {",
        "bootstrap must strip rustc_driver only when a shared driver artifact exists",
    )
    require(
        host_target_patch,
        "RUST-OCTAGRAM-STATIC-BOOTSTRAP-PASS",
        "the Rust target patch must report the static driver bootstrap adjustment",
    )
    require(
        host_target_patch,
        "Keep rustc's unsupported-crate-type warning intact.",
        "the Rust target patch must preserve the diagnostic Cargo uses for unsupported crate types",
    )
    require(
        host_target_patch,
        "RUST-OCTAGRAM-CRATE-TYPE-DIAGNOSTICS-PASS",
        "the Rust target patch must report that Cargo crate-type diagnostics are preserved",
    )
    require(
        host_target_patch,
        "if new_diagnostic in passes_source:",
        "the Rust target patch must restore the original diagnostic in cached checkouts",
    )
    require(
        host_target_patch,
        "elif old_diagnostic not in passes_source:",
        "the Rust target patch must fail safely when neither known diagnostic form is present",
    )
    require(
        host_target_patch,
        "passes_source = passes_source.replace(new_diagnostic, old_diagnostic, 1)",
        "the Rust target patch must remove the stale OCTAGRAM-only Dylib warning suppression",
    )

    # errno 0.3.14 uses both strerror_r and errno_location on Unix. The
    # OCTAGRAM ABI exports strerror_r and __errno_location, so both the libc
    # binding and errno crate's link_name must be verified before stage 2.
    require(
        libc_module,
        "pub fn strerror_r(",
        "the OCTAGRAM Rust libc module must expose the runtime's strerror_r symbol",
    )
    require(
        runtime,
        "int strerror_r(int error, char *buffer, size_t length)",
        "the OCTAGRAM runtime must implement the POSIX strerror_r ABI",
    )
    require(
        runtime,
        "int *__errno_location(void)",
        "the OCTAGRAM runtime must export the errno accessor used by Rust crates",
    )
    require(
        posix_extra,
        "int madvise(void *address, size_t length, int advice)",
        "the Rust mmap dependency needs the existing OCTAGRAM madvise stub",
    )
    require(
        posix_extra,
        "errno = ENOSYS;",
        "unsupported madvise must fail honestly with ENOSYS",
    )

    # The legacy crate::unix::* glob already re-exports the OCTAGRAM module.
    # The new module patcher must remove the previous duplicate glob that caused
    # E0659 ambiguous-name errors for flock/unlink/link/rename and related APIs.
    for symbol in (
        "strerror_r",
        "unlink",
        "unlinkat",
        "link",
        "linkat",
        "rename",
        "renameat",
        "flock",
        "fdopendir",
        "opendir",
        "closedir",
        "readdir",
        "openat",
        "faccessat",
        "statvfs",
        "fstatvfs",
        "msync",
        "madvise",
        "LOCK_SH",
        "LOCK_EX",
        "LOCK_NB",
        "LOCK_UN",
    ):
        require(
            libc_module,
            f"pub fn {symbol}(" if symbol not in ("LOCK_SH", "LOCK_EX", "LOCK_NB", "LOCK_UN") else f"pub const {symbol}:",
            f"OCTAGRAM libc module is missing {symbol}",
        )
    require(
        libc_patcher,
        "all other target symbols already arrive via src/unix",
        "the libc patcher must avoid duplicate public re-exports from the new module",
    )
    require(
        libc_patcher,
        "legacy_export_re = re.compile(",
        "the libc patcher must identify the exact stale OCTAGRAM export block",
    )
    require(
        libc_patcher,
        "legacy_export_count = legacy_export_re.subn",
        "the libc patcher must remove only the stale export block, never a broad cfg_if region",
    )
    require(
        libc_patcher,
        "if legacy_export_count > 1:",
        "the libc patcher must reject duplicate stale OCTAGRAM export blocks",
    )
    require(
        libc_patcher,
        "pub use crate::unix::octagram::strerror_r;",
        "the libc new module must re-export only the missing strerror_r API",
    )

    require(
        socket2_patch,
        'VERSIONS = ("0.6.4", "0.6.5")',
        "the socket2 patcher must cover both locked crate versions",
    )
    require(
        socket2_patch,
        "type IovLen = usize;",
        "the socket2 patcher must select the 64-bit size_t iovlen ABI",
    )
    require(
        socket2_patch,
        'target_os = "octagram"',
        "the socket2 patcher must add the OCTAGRAM cfg to the size_t branch",
    )
    require(
        libc_patcher,
        "unistd_import = (",
        "the libc patcher must preserve the internal unistd module import",
    )
    require(
        libc_module,
        "pub const O_RDONLY:",
        "OCTAGRAM libc must define the POSIX O_RDONLY flag",
    )
    require(
        libc_module,
        "pub const O_RDONLY:",
        "OCTAGRAM libc module must define O_RDONLY for the legacy Unix re-export",
    )
    require(
        stage2_deps_check,
        "check_octagram_file_abi",
        "the early target check must compile-check the POSIX filesystem ABI for each lockfile",
    )

    for symbol in (
        "RTLD_DEFAULT",
        "R_OK",
        "W_OK",
        "X_OK",
        "F_OK",
        "AT_EACCESS",
        "AT_SYMLINK_FOLLOW",
        "O_SYNC",
        "UTIME_NOW",
        "EBADMSG",
        "ECANCELED",
        "EHOSTDOWN",
        "EIDRM",
        "EMULTIHOP",
        "ENODATA",
        "ENOLINK",
        "ENOMSG",
        "ENOSR",
        "ENOSTR",
        "EPFNOSUPPORT",
        "EPROTO",
        "ETIME",
        "ETOOMANYREFS",
        "MS_ASYNC",
        "MS_INVALIDATE",
        "MS_SYNC",
        "MADV_NORMAL",
        "MADV_RANDOM",
        "MADV_SEQUENTIAL",
        "MADV_WILLNEED",
        "MADV_DONTNEED",
    ):
        require(
            libc_module,
            f"pub const {symbol}:",
            f"OCTAGRAM libc module is missing rustix compatibility constant {symbol}",
        )
    require(
        libc_module,
        "pub struct statvfs",
        "OCTAGRAM libc module must match the public sys/statvfs.h layout",
    )
    require(
        errno_patch,
        'target_os = "octagram",',
        "the errno patcher must map errno_location to OCTAGRAM's __errno_location symbol",
    )
    require(
        errno_patch,
        'link_name = "__errno_location"',
        "the errno patcher must retain the actual OCTAGRAM errno symbol name",
    )
    require(
        bootstrap,
        "ERRNO_VERSION=0.3.14",
        "Rust bootstrap must pin the errno version whose Unix backend is patched",
    )
    require(
        bootstrap,
        "patch_errno_octagram.py",
        "Rust bootstrap must patch the errno Cargo registry source before x.py",
    )
    require(
        bootstrap,
        'fetch_locked_crate errno "$ERRNO_VERSION"',
        "Rust bootstrap must fetch errno before x.py",
    )

    # tempfile is a direct compiler dependency and pulls rustix on Unix by
    # default. OCTAGRAM's tempfile path uses std::fs for rename/unlink instead,
    # keeping unsupported Linux/BSD libc APIs out of this target.
    for needle, message in (
        ("TEMPFILE_RUSTIX_VERSIONS = {", "the tempfile patcher must declare its supported lockfile versions"),
        ('"3.23.0": "1.0.0"', "the patcher must match Rust workspace tempfile 3.23.0/rustix 1.0.0"),
        ('"3.27.0": "1.1.4"', "the patcher must match Cargo tempfile 3.27.0/rustix 1.1.4"),
        ("REOPEN_327_OLD", "tempfile 3.27.0 must replace its rustix fstat implementation"),
        ("std::os::unix::fs::MetadataExt", "tempfile 3.27.0 must use the std metadata API on OCTAGRAM"),
    ):
        require(tempfile_patch, needle, message)
    require(
        tempfile_patch,
        "NEW_MANIFEST_HEADER",
        "the tempfile patcher must exclude OCTAGRAM from the rustix dependency",
    )
    require(
        tempfile_patch,
        "fs::remove_file(path)",
        "the OCTAGRAM tempfile backend must unlink through std::fs",
    )
    require(
        tempfile_patch,
        "fs::rename(old_path, new_path)",
        "the OCTAGRAM tempfile backend must rename through std::fs",
    )
    require(bootstrap, "TEMPFILE_VERSION=3.23.0", "Rust bootstrap must pin tempfile 3.23.0")
    require(bootstrap, "TEMPFILE_CARGO_VERSION=3.27.0", "Rust bootstrap must pin Cargo tempfile 3.27.0")
    require(
        bootstrap,
        "patch_tempfile_octagram.py",
        "Rust bootstrap must patch tempfile before x.py",
    )

    # All getrandom versions in the two pinned lockfiles must use the same
    # OCTAGRAM syscall ABI, including the newer 0.4 backend used by Cargo.
    require(
        getrandom_patch,
        'GETRANDOM_VERSIONS = ("0.3.3", "0.3.4", "0.4.3")',
        "the getrandom patcher must cover both lockfiles' active crate versions",
    )
    for version in ("0.3.3", "0.3.4", "0.4.3"):
        require(getrandom_patch, version, f"getrandom patcher is missing version {version}")

    # filetime is present in both Rust and Cargo lockfiles. Its generic
    # fallback would call lutimes(), which OCTAGRAM does not export; select
    # the existing utimensat backend instead.
    for needle, message in (
        ('FILETIME_VERSIONS = ("0.2.27", "0.2.29")', "filetime patcher must cover both lockfile versions"),
        ('target_os = "octagram",', "filetime patcher must add the OCTAGRAM target selector"),
        ("mod utimensat;", "filetime patcher must keep the POSIX utimensat backend"),
        ("RUST-FILETIME-OCTAGRAM-BACKEND-PASS", "filetime patcher must emit a verifiable pass marker"),
    ):
        require(filetime_patch, needle, message)
    require(
        bootstrap,
        'FILETIME_VERSION=0.2.27',
        "Rust bootstrap must pin workspace filetime 0.2.27",
    )
    require(
        bootstrap,
        'FILETIME_CARGO_VERSION=0.2.29',
        "Rust bootstrap must pin Cargo submodule filetime 0.2.29",
    )
    require(
        bootstrap,
        'fetch_locked_crate filetime "$FILETIME_VERSION"',
        "Rust bootstrap must fetch filetime 0.2.27 before stage 2",
    )
    require(
        bootstrap,
        'patch_filetime_octagram.py',
        "Rust bootstrap must patch filetime before stage 2",
    )

    require(
        bootstrap,
        'SOCKET2_VERSION=0.6.5',
        "Rust bootstrap must pin workspace socket2 0.6.5",
    )
    require(
        bootstrap,
        'SOCKET2_CARGO_VERSION=0.6.4',
        "Rust bootstrap must pin Cargo submodule socket2 0.6.4",
    )
    require(
        bootstrap,
        'fetch_locked_crate socket2 "$SOCKET2_VERSION"',
        "Rust bootstrap must fetch socket2 0.6.5 before stage 2",
    )
    require(
        bootstrap,
        "patch_socket2_octagram.py",
        "Rust bootstrap must patch socket2 before stage 2",
    )

    require(
        bootstrap,
        'RUSTIX_VERSION=1.1.5',
        "Rust bootstrap must pin rustix 1.1.5 for the Rust workspace lockfile",
    )
    require(
        bootstrap,
        'RUSTIX_CARGO_VERSION=1.1.4',
        "Rust bootstrap must pin rustix 1.1.4 for the Cargo submodule lockfile",
    )
    require(
        bootstrap,
        'fetch_locked_crate rustix "$RUSTIX_VERSION"',
        "Rust bootstrap must fetch rustix 1.1.5 before stage 2",
    )
    require(
        bootstrap,
        'fetch_locked_crate rustix "$RUSTIX_CARGO_VERSION"',
        "Rust bootstrap must fetch rustix 1.1.4 before stage 2",
    )
    require(
        bootstrap,
        "patch_rustix_octagram.py",
        "Rust bootstrap must patch rustix before stage 2",
    )

    require(
        bootstrap,
        'TERMINAL_SIZE_VERSION=0.4.4',
        "Rust bootstrap must pin terminal_size 0.4.4",
    )
    require(
        bootstrap,
        'fetch_locked_crate terminal_size "$TERMINAL_SIZE_VERSION"',
        "Rust bootstrap must fetch terminal_size 0.4.4 before stage 2",
    )
    require(
        bootstrap,
        "patch_terminal_size_octagram.py",
        "Rust bootstrap must patch terminal_size before stage 2",
    )

    require(
        bootstrap,
        'LIBLOADING_VERSION=0.9.0',
        "Rust bootstrap must pin libloading 0.9.0 for rustc_metadata",
    )
    require(
        bootstrap,
        'fetch_locked_crate libloading "$LIBLOADING_VERSION"',
        "Rust bootstrap must fetch libloading 0.9.0 before stage 2",
    )
    require(
        bootstrap,
        "patch_libloading_octagram.py",
        "Rust bootstrap must patch libloading's RTLD table before stage 2",
    )
    require(
        libloading_patch,
        'VERSION = "0.9.0"',
        "libloading patcher must cover the locked 0.9.0 release",
    )
    require(
        libloading_patch,
        'target_os = "octagram"',
        "libloading patcher must add OCTAGRAM to the RTLD constant table",
    )

    require(
        bootstrap,
        'CTRLC_VERSION=3.5.1',
        "Rust bootstrap must pin ctrlc 3.5.1 for rustc_driver's Ctrl-C handler",
    )
    require(
        bootstrap,
        'fetch_locked_crate ctrlc "$CTRLC_VERSION"',
        "Rust bootstrap must fetch ctrlc 3.5.1 before stage 2",
    )
    require(
        bootstrap,
        "patch_ctrlc_octagram.py",
        "Rust bootstrap must replace ctrlc's nix backend for OCTAGRAM",
    )
    require(
        ctrlc_patch,
        'VERSION = "3.5.1"',
        "ctrlc patcher must cover the locked 3.5.1 release",
    )
    for needle in ("fn sigaction", "init_os_handler", "block_ctrl_c"):
        require(
            ctrlc_patch,
            needle,
            "ctrlc patcher must provide a complete OCTAGRAM signal backend",
        )
    # Cargo resolves a crate's dependency edges from the registry index
    # metadata, not from the Cargo.toml it extracts, so rewriting the manifest
    # changes nothing about the graph. The patcher replaces the backend only,
    # and tools/patch_nix_octagram.py compiles the nix build that stays in the
    # graph as an empty crate.
    require(
        ctrlc_patch,
        "index metadata",
        "ctrlc patcher must record why the nix dependency cannot be patched away",
    )
    if "MANIFEST_OLD" in ctrlc_patch or "MANIFEST_NEW" in ctrlc_patch:
        fail(
            "ctrlc patcher must not rewrite the extracted manifest: Cargo "
            "resolves dependencies from the index metadata"
        )
    require(
        ctrlc_patch,
        "MANIFEST_NIX_SELECTOR",
        "ctrlc patcher must still assert that the nix dependency it works around exists",
    )

    require(
        bootstrap,
        'NIX_VERSION=0.30.1',
        "Rust bootstrap must pin nix 0.30.1 for ctrlc's host dependency",
    )
    require(
        bootstrap,
        'fetch_locked_crate nix "$NIX_VERSION"',
        "Rust bootstrap must fetch nix 0.30.1 before stage 2",
    )
    require(
        bootstrap,
        "patch_nix_octagram.py",
        "Rust bootstrap must compile nix empty for the OCTAGRAM host",
    )
    # Cargo's git2/curl stack vendors OpenSSL through openssl-src, whose target
    # table has no OCTAGRAM arm: without the mapping the stage-2 cargo tool
    # cannot even configure the C library.
    require(
        bootstrap,
        'OPENSSL_SRC_VERSION=300.6.1+3.6.3',
        "Rust bootstrap must pin the openssl-src release the Cargo lockfile selects",
    )
    require(
        bootstrap,
        'fetch_locked_crate openssl-src "$OPENSSL_SRC_VERSION"',
        "Rust bootstrap must fetch openssl-src before stage 2",
    )
    require(
        bootstrap,
        "patch_openssl_src_octagram.py",
        "Rust bootstrap must teach openssl-src the OCTAGRAM Configure target",
    )
    require(
        openssl_src_patch,
        '"x86_64-unknown-octagram" => "linux-x86_64"',
        "openssl-src patcher must select the Linux x86-64 Configure target",
    )
    require(
        openssl_src_patch,
        'configure.arg("no-afalgeng");',
        "openssl-src patcher must drop the AF_ALG engine OCTAGRAM cannot use",
    )

    require(
        nix_patch,
        'VERSION = "0.30.1"',
        "nix patcher must cover the locked 0.30.1 release",
    )
    require(
        nix_patch,
        'not(target_os = "octagram")',
        "nix patcher must gate the crate away from OCTAGRAM",
    )

    # getrandom 0.3.3 must use OCTAGRAM libc's real getrandom() API,
    # not an unsupported-target bypass or a CPU-specific substitute.
    require(
        getrandom_patch,
        'target_os = "octagram"',
        "the getrandom patcher must add an OCTAGRAM-specific backend",
    )
    require(
        getrandom_patch,
        "mod octagram;",
        "the getrandom patcher must select its native OCTAGRAM backend",
    )
    require(
        getrandom_patch,
        "SYS_GETRANDOM: isize = 121",
        "the OCTAGRAM backend must use the documented getrandom syscall number",
    )
    require(
        getrandom_patch,
        '"int 0x80"',
        "the OCTAGRAM backend must use the native syscall interrupt ABI",
    )
    require(
        getrandom_patch,
        "Error::from_neg_error_code",
        "the OCTAGRAM backend must preserve negative syscall errno values",
    )
    require(
        getrandom_patch,
        "OLD_MANIFEST_BLOCK",
        "the getrandom patcher must remove the stale libc dependency from cached checkouts",
    )
    require(
        getrandom_patch,
        "RUST-GETRANDOM-OCTAGRAM-BACKEND-PASS",
        "the getrandom patcher must emit a verifiable pass marker",
    )
    require(
        bootstrap,
        'GETRANDOM_VERSION=0.3.3',
        "the bootstrap must pin the getrandom source version it patches",
    )
    require(
        bootstrap,
        'fetch_locked_crate getrandom "$GETRANDOM_VERSION"',
        "the bootstrap must fetch getrandom before stage-2 compilation",
    )
    require(
        bootstrap,
        'patch_getrandom_octagram.py',
        "the bootstrap must apply the OCTAGRAM getrandom backend patch",
    )
    require(
        bootstrap,
        '--registry-root "$cargo_home/registry/src"',
        "the bootstrap must patch the getrandom Cargo registry source used by stage 2",
    )

    # Check the dependencies that already failed in stage 2 before the
    # multi-hour LLVM build. This target check builds patched core/alloc/std
    # plus the locked Rust/Cargo dependency slices and does not consume libLLVM.
    preflight = job_block(workflow, "preflight")
    rust_install = step_block(preflight, "Install Rust nightly")
    require(
        rust_install,
        "--component rust-src",
        "the early target dependency check needs the nightly rust-src component",
    )
    dependency_step = step_block(
        preflight,
        "Check Rust stage-2 dependency compatibility (no LLVM build)",
    )
    require(
        dependency_step,
        "tools/check_rust_stage2_deps.sh",
        "preflight must compile the known stage-2 dependency slice before LLVM",
    )
    for needle, message in (
        ("rust-workspace", "dependency preflight must create an isolated Rust workspace lockfile test"),
        ("cargo-submodule", "dependency preflight must create an isolated Cargo submodule lockfile test"),
        ("getrandom-modern/src", "dependency preflight must test getrandom 0.4.3 separately"),
        ("cargo-active-deps", "dependency preflight must compile active Cargo Unix dependencies that pull rustix"),
        (
            'rustix = { version = "=1.1.4", default-features = false }',
            "the active Cargo dependency probe must pin the rustix version the "
            "Cargo lockfile selects",
        ),
        ("rustc-build-deps/src", "dependency preflight must compile rustc's own build dependencies such as jobserver"),
        ('jobserver = { version = "=0.1.34"', "dependency preflight must compile the locked jobserver crate"),
        ('libloading = { version = "=0.9.0"', "dependency preflight must compile the locked libloading crate"),
        ("patch_libloading_octagram.py", "dependency check must patch libloading's RTLD table"),
        ('ctrlc = { version = "=3.5.1"', "dependency preflight must compile the locked ctrlc crate"),
        ("patch_ctrlc_octagram.py", "dependency check must give ctrlc an OCTAGRAM backend without nix"),
        ("patch_nix_octagram.py", "dependency check must compile nix empty for the OCTAGRAM host"),
        (
            "check_stage2_cargo_graph.py",
            "dependency check must compile the resolved stage-2 dependency graphs, not only hand-written probes",
        ),
        (
            "RUST_PIN=342d74463af7dd3018ef6aa04dd5500c2deb5bd1",
            "dependency check must resolve rustc at the pinned revision",
        ),
        (
            "CARGO_PIN=f93c676e3e7ab1aee08dc95d869700f6b99a1a20",
            "dependency check must resolve Cargo at the submodule revision the rust pin records",
        ),
        (
            "ls-tree HEAD src/tools/cargo",
            "dependency check must verify CARGO_PIN against the rust checkout's submodule gitlink",
        ),
        (
            "clone_pinned_checkout",
            "dependency check must fetch the pinned checkouts it resolves the graphs from",
        ),
        (
            'check_cargo_graph rust-graph-checkout rustc-main',
            "dependency check must compile the graph of the rustc workspace stage 2 builds",
        ),
        (
            'check_cargo_graph cargo-graph-checkout cargo',
            "dependency check must compile the graph of the Cargo workspace stage 2 builds",
        ),
        (
            "--skip gix-prompt",
            "the Cargo graph check must name the one crate whose OCTAGRAM port is still missing",
        ),
        ("rustix-cargo-locked/src", "dependency preflight must compile the Cargo submodule's locked rustix 1.1.4"),
        ('gix-index = { version = "=0.58.0"', "Cargo preflight must include gix-index 0.58.0"),
        ('terminal_size = { version = "=0.4.4"', "Cargo preflight must include terminal_size 0.4.4"),
        ("0.2.191 0.3.3 3.23.0", "Rust workspace preflight must use its exact lockfile dependency versions"),
        ("0.2.186 0.3.4 3.27.0", "Cargo submodule preflight must use its exact lockfile dependency versions"),
        (
            'rustix = { version = "=$rustix_version", default-features = false }',
            "dependency preflight must pin rustix, or a new crates.io release "
            "is compiled without the OCTAGRAM patch",
        ),
        (
            "0.2.191 0.3.3 3.23.0 0.2.27 0.6.5 1.1.5",
            "Rust workspace preflight must pin the rustix version its lockfile selects",
        ),
        (
            "0.2.186 0.3.4 3.27.0 0.2.29 0.6.4 1.1.4",
            "Cargo submodule preflight must pin the rustix version its lockfile selects",
        ),
        ("-Zbuild-std=core,alloc,std", "dependency check must compile target core, alloc, and std before checking std-based crates"),
        ("cargo \"+$toolchain\" tree", "dependency check must inspect the resolved OCTAGRAM dependency graph"),
        ("rustc \"+$toolchain\" -Z unstable-options --print cfg --target", "dependency check must inspect the custom target cfg values"),
        ('target_os != "octagram"', "dependency check must verify OCTAGRAM target-specific cfg selectors"),
        ("CARGO_CFG_TARGET_OS", "dependency check must verify Cargo sees the custom target OS"),
        ("Cargo target cfg mismatch", "dependency check must fail early if Cargo does not honor the custom target cfg"),
        ("^rustix v", "dependency check must report rustix when the custom target selector is not applied"),
        ("check_and_compile", "dependency check must compile each isolated dependency group"),
        ("patch_tempfile_octagram.py", "dependency check must patch tempfile's Unix backend"),
        ("filetime = { version = \"=$filetime_version\" }", "dependency check must compile the locked filetime crate"),
        ("0.2.191 0.3.3 3.23.0 0.2.27 0.6.5", "Rust workspace preflight must include filetime 0.2.27 and socket2 0.6.5"),
        ("0.2.186 0.3.4 3.27.0 0.2.29 0.6.4", "Cargo submodule preflight must include filetime 0.2.29 and socket2 0.6.4"),
        ('socket2 = { version = "=$socket2_version" }', "dependency preflight must compile the locked socket2 crate"),
        ("libc::F_SETLK", "dependency preflight must compile the POSIX record-lock surface rustc_data_structures uses"),
        ("libc::umask", "dependency preflight must compile Cargo's umask/setsid process surface"),
        ("libc::backtrace", "dependency preflight must compile rustc's signal-handler and dladdr surface"),
        ("patch_filetime_octagram.py", "dependency check must patch filetime to utimensat"),
        ("patch_socket2_octagram.py", "dependency check must patch socket2 msghdr ABI for OCTAGRAM"),
        ("patch_rustix_octagram.py", "dependency check must patch rustix before Cargo target compilation"),
        ("patch_terminal_size_octagram.py", "dependency check must avoid unsupported rustix termios in terminal_size"),
        ("patch_rust_std_octagram.py", "dependency check must patch installed rust-src before compiling std-based dependencies"),
        ("OCTAGRAM_RUST_STD_ROOT", "dependency check must patch the exact rust-src standard library it compiles"),
        ("CARGO_TARGET_DIR=$check_root/target-octagram", "dependency checks must share build-std artifacts to avoid compiling std three times"),
        ("apply_rust_libc_octagram.py", "dependency check must apply the OCTAGRAM libc bindings"),
        ("patch_errno_octagram.py", "dependency check must patch errno's errno accessor"),
        ("patch_getrandom_octagram.py", "dependency check must patch all getrandom target backends"),
    ):
        require(stage2_deps_check, needle, message)

    for needle, message in (
        (
            '"tree"',
            "the graph check must ask Cargo for the resolved dependency graph",
        ),
        (
            '"--edges"',
            "the graph check must resolve normal dependencies only, not dev-dependencies",
        ),
        (
            '"check"',
            "the graph check must compile what cargo tree resolved",
        ),
        (
            'LINKS_KEY',
            "the graph check must skip crates that build C for the target before the sysroot exists",
        ),
        (
            'proc-macro',
            "the graph check must leave proc-macro crates to the build platform",
        ),
        (
            'OCTAGRAM-CARGO-GRAPH-CHECK-PASS',
            "the graph check must emit a verifiable pass marker",
        ),
    ):
        require(stage2_graph_check, needle, message)

    for needle, message in (
        ('VERSIONS = ("0.6.4", "0.6.5")', "socket2 patcher must cover both locked versions"),
        ('target_os = "octagram"', "socket2 patcher must add the OCTAGRAM target cfg"),
        ("type IovLen = usize;", "socket2 patcher must select size_t for msghdr.msg_iovlen"),
    ):
        require(socket2_patch, needle, message)

    require(rustix_patcher, 'VERSIONS = ("1.1.4", "1.1.5")', "rustix patcher must cover both locked rustix versions")
    require(rustix_patcher, "normalize_all_horizon_cfgs", "rustix patcher must handle the pre-hunk 1.1.4 sources")
    # An interface and the types in its signature sit behind separate Horizon
    # cfgs. Re-enabling only the function compiles a body whose signature names
    # types that are still cfg'd out, which is how the OCTAGRAM filesystem
    # re-enable first failed with E0425/E0433 in the dependency preflight.
    for needle, message in (
        (
            '"src/backend/libc/fs/types.rs", "use crate::ffi;"',
            "rustix patcher must restore the ffi import used by the Access bitflags",
        ),
        (
            '"src/backend/libc/fs/syscalls.rs", "use crate::fs::Access;"',
            "rustix patcher must import Access for the enabled access()/accessat()",
        ),
        (
            '"src/backend/libc/fs/syscalls.rs", "use crate::fs::FlockOperation;"',
            "rustix patcher must import FlockOperation for the enabled flock()",
        ),
        (
            '"src/backend/libc/fs/syscalls.rs", "use crate::fs::Timestamps;"',
            "rustix patcher must import Timestamps for the enabled utimensat()/futimens()",
        ),
    ):
        require(rustix_patcher, needle, message)
    # The guest libc has no seekdir(), so the 1.1.4 source path has to apply
    # the same Dir::seek gate the maintained patch carries; without it rustix
    # fails to compile as soon as a workspace enables its fs Dir iterator.
    require(
        rustix_patcher,
        'src/backend/libc/fs/dir.rs',
        "rustix patcher must gate Dir::seek away from OCTAGRAM, whose libc has no seekdir()",
    )
    require(
        rustix_patcher,
        'not(target_os = "octagram")))]',
        "rustix patcher must install the seekdir-free Dir::seek cfg",
    )
    require(rustix_patcher, '["patch", "-p1"', "rustix patcher must apply the version-pinned compatibility diff")
    require(rustix_patch, 'target_os = "octagram"', "rustix compatibility diff must use OCTAGRAM cfg gates")
    require(terminal_size_patch, 'VERSION = "0.4.4"', "terminal_size patcher must target the Cargo lockfile version")
    require(terminal_size_patch, 'cfg(not(target_os = "octagram"))', "terminal_size patcher must cfg-gate its rustix termios path")
    require(terminal_size_patch, 'cfg(target_os = "octagram")', "terminal_size patcher must provide the no-size OCTAGRAM fallback")
    require(terminal_size_patch, "rustix::termios::{isatty, tcgetwinsize}", "terminal_size patcher must guard the rustix termios implementation")
    # --- the rustc-cargo job -----------------------------------------------
    rustc = job_block(workflow, "rustc-cargo")
    require(
        rustc,
        "needs.llvm.outputs.incomplete != 'true'",
        "rustc-cargo must not run on an incomplete libLLVM",
    )
    rustc_timeout = re.search(r"^    timeout-minutes: (\d+)$", rustc, re.M)
    if not rustc_timeout:
        fail("rustc-cargo job has no timeout-minutes")
    elif int(rustc_timeout.group(1)) > GITHUB_JOB_LIMIT_MINUTES:
        fail(
            f"rustc-cargo timeout-minutes is {rustc_timeout.group(1)}; GitHub kills hosted "
            "jobs at 360 and the checkpoint save would never run"
        )
    require(rustc, "TIME_BUDGET", "rustc-cargo does not pass a time budget to the bootstrap")
    require(rustc, "--time-budget", "the rustc build step does not pass --time-budget")
    require(rustc, "--resume", "the rustc build step never resumes a restored checkout")
    require(
        rustc,
        '"$status" -eq 75',
        "the rustc build step does not handle the bootstrap's exit 75",
    )
    require(
        rustc,
        "incomplete=true",
        "the rustc build step does not publish incomplete=true to the job output",
    )

    rustc_restore = step_block(rustc, "Restore rustc bootstrap checkpoint")
    if not rustc_restore:
        fail("rustc-cargo job does not restore a bootstrap checkpoint")
    else:
        require(
            rustc_restore,
            "actions/cache/restore@v4",
            "rustc checkpoint must be restored with actions/cache/restore@v4",
        )
        rustc_prefix = re.search(r"restore-keys: \|\n\s+(\S.*)$", rustc_restore, re.M)
        if not rustc_prefix:
            fail("rustc checkpoint restore has no restore-keys prefix")
        elif not rustc_prefix.group(1).strip().endswith("-"):
            fail("rustc checkpoint restore-keys must be a prefix ending in '-'")

    rustc_save = step_block(rustc, "Save rustc bootstrap checkpoint")
    if not rustc_save:
        fail("rustc-cargo job has no bootstrap checkpoint save step")
    else:
        require(
            rustc_save,
            "incomplete == 'true'",
            "rustc checkpoint must be saved for an incomplete bootstrap",
        )
        require(
            rustc_save,
            "steps.rustc-build.outcome == 'failure'",
            "a failed rustc bootstrap must keep its checkpoint for the next run",
        )
        require(
            rustc_save,
            "cancelled()",
            "the rustc checkpoint save must run in the cancelled workflow context",
        )
        require(
            rustc_save,
            "actions/cache/save@v4",
            "rustc checkpoint must be saved with actions/cache/save@v4",
        )
    require(
        step_block(rustc, "Verify staged toolchain"),
        "incomplete != 'true'",
        "rustc-cargo must not verify or publish a toolchain from an incomplete bootstrap",
    )

    # A checkpoint must be restorable by exact-input prefix and saved after a
    # budget stop or a safely handled external cancellation.
    restore = step_block(llvm, "Restore libLLVM build checkpoint")
    if not restore:
        fail("llvm job does not restore a build checkpoint")
    else:
        require(
            restore,
            "steps.llvm-inputs.outputs.stamp",
            "LLVM build checkpoint key must use the exact build-input fingerprint",
        )
        require(
            restore,
            "actions/cache/restore@v4",
            "build checkpoint must be restored with actions/cache/restore@v4",
        )
        prefix = re.search(r"restore-keys: \|\n\s+(\S.*)$", restore, re.M)
        if not prefix:
            fail("build checkpoint restore has no restore-keys prefix")
        elif not prefix.group(1).strip().endswith("-"):
            fail("build checkpoint restore-keys must be a prefix ending in '-'")

    save = step_block(llvm, "Save libLLVM build checkpoint")
    if not save:
        fail("llvm job has no build checkpoint save step")
    else:
        require(
            save,
            "actions/cache/save@v4",
            "build checkpoint must be saved with actions/cache/save@v4",
        )
        require(
            save,
            "incomplete == 'true'",
            "budget-stopped LLVM checkpoints must still be saved",
        )
        require(
            save,
            "steps.llvm-build.outcome == 'cancelled'",
            "a safely stopped LLVM build must also be saved after user cancellation",
        )
        require(
            save,
            "cancelled()",
            "checkpoint save must run in the cancelled workflow context",
        )

    # The install tree is the "done" marker: it may only be saved after the
    # verifier accepted it, otherwise the next run skips the build entirely.
    install_restore = step_block(llvm, "Restore libLLVM install tree")
    if "actions/cache/restore@v4" not in install_restore:
        fail("libLLVM install tree must be restored with actions/cache/restore@v4")
    require(
        install_restore,
        "steps.llvm-inputs.outputs.stamp",
        "libLLVM install cache key must use the exact build-input fingerprint",
    )
    if "restore-keys:" in install_restore:
        fail("libLLVM install cache must not use a broad restore prefix")
    install_save = step_block(llvm, "Save libLLVM install tree")
    if not install_save:
        fail("libLLVM install tree has no explicit save step")
    else:
        require(
            install_save,
            "actions/cache/save@v4",
            "libLLVM install tree must be saved with actions/cache/save@v4",
        )
        require(
            install_save,
            "incomplete != 'true'",
            "install tree must not be cached when the build is incomplete",
        )
    verify_at = llvm.find("name: Verify libLLVM install")
    install_save_at = llvm.find("name: Save libLLVM install tree")
    if verify_at < 0:
        fail("llvm job has no install verifier")
    elif install_save_at < verify_at:
        fail("install tree is cached before it is verified")

    # --- the build-input stamp ---------------------------------------------
    # The cache key itself is the stamp; the install verifier remains a second
    # line of defence against a damaged or manually populated cache.
    require(
        build,
        ".octagram-build-inputs",
        "build_llvm_octagram.sh must write the build-input stamp into the install prefix",
    )
    require(
        build,
        "write_input_stamp",
        "build_llvm_octagram.sh must write the stamp after a successful install",
    )
    require(
        build,
        "OCTAGRAM-LLVM-INSTALL-INPUTS-MATCH",
        "build_llvm_octagram.sh must answer --check-install-inputs with a pass marker",
    )
    require(
        build,
        "--check-install-inputs",
        "build_llvm_octagram.sh must accept --check-install-inputs",
    )
    require(
        build,
        "required_install_tools=llvm-config,octagram-llvm-config,llc,llvm-nm,llvm-cov",
        "the install stamp must change when the required LLVM tool set changes",
    )
    require(
        build,
        "llvm-cov",
        "a complete LLVM install must include llvm-cov for Rust bootstrap",
    )
    stamp_fn = re.search(r"^build_inputs_stamp\(\) \{\n(.*?)^\}\n", build, re.M | re.S)
    if not stamp_fn:
        fail("build_llvm_octagram.sh has no build_inputs_stamp()")
    else:
        for needle, what in (
            ("$llvm_version", "the LLVM version"),
            ("$toolchain_file", "the toolchain file"),
            ("$sysroot", "the sysroot contents"),
            ("cmake_flags", "the CMake flag vector"),
        ):
            require(
                stamp_fn.group(1),
                needle,
                f"the build-input stamp must cover {what}",
            )
    # Reusing a prefix is decided by the stamp, and a mismatch has to discard the
    # build tree too: an old CMakeCache would mix the old and new inputs.
    reuse = re.search(r"if install_complete && \[ \"\$clean\" -eq 0 \]; then(.*?)\nfi\n", build, re.S)
    if not reuse:
        fail("build_llvm_octagram.sh no longer decides reuse from install_complete")
    else:
        require(
            reuse.group(1),
            "installed_input_stamp",
            "build_llvm_octagram.sh must compare the installed stamp before reusing a prefix",
        )
        require(
            reuse.group(1),
            'rm -rf "$install_prefix" "$cmake_build"',
            "a prefix whose stamp does not match must be discarded with its build tree",
        )

    install_check = step_block(llvm, "Verify the restored libLLVM inputs")
    if not install_check:
        fail("llvm job does not verify a restored tree against its build-input stamp")
    else:
        require(
            install_check,
            "--check-install-inputs",
            "the restored libLLVM tree must be checked with --check-install-inputs",
        )
        require(
            install_check,
            'rm -rf "$prefix"',
            "a restored libLLVM tree whose stamp does not match must be deleted",
        )
        require(install_check, "usable=true", "the install check must publish usable=true")
        require(install_check, "usable=false", "the install check must publish usable=false")
    check_at = llvm.find("name: Verify the restored libLLVM inputs")
    build_at = llvm.find("name: Build libLLVM")
    save_at = llvm.find("name: Save libLLVM install tree")
    if check_at < 0 or build_at < 0:
        fail("llvm job has no install-input check or no build step")
    else:
        if check_at > build_at:
            fail("the install-input stamp is checked after the build starts")
        if save_at >= 0 and check_at > save_at:
            fail("the install tree is saved before its build-input stamp is checked")
    for step_name in ("Build libLLVM", "Save libLLVM install tree"):
        require(
            step_block(llvm, step_name),
            "steps.llvm-install.outputs.usable != 'true'",
            f"'{step_name}' must only run for an install tree this run can trust",
        )

    # --- behaviour that does not need a build -------------------------------
    cases = [
        (BUILD, "build_llvm_octagram.sh", ["--help"], 0, "--time-budget"),
        (BUILD, "build_llvm_octagram.sh", ["--status"], 1, "no build state"),
        (BUILD, "build_llvm_octagram.sh", ["--time-budget", "soon"], 2, "whole minutes"),
        (BUILD, "build_llvm_octagram.sh", ["--clean", "--resume"], 2, "contradict"),
        (BOOTSTRAP, "bootstrap_rustc_octagram.sh", ["--help"], 0, "--time-budget"),
        (BOOTSTRAP, "bootstrap_rustc_octagram.sh", ["--status"], 1, "no build state"),
        (BOOTSTRAP, "bootstrap_rustc_octagram.sh", ["--time-budget", "soon"], 2, "whole minutes"),
        (BOOTSTRAP, "bootstrap_rustc_octagram.sh", ["--clean", "--resume"], 2, "contradict"),
    ]
    # Point both scripts at an empty build root: a developer machine that has
    # already run a build must not change what these cases observe.
    with tempfile.TemporaryDirectory() as empty_build:
        environment = dict(os.environ, OCTAGRAM_TOOLCHAIN_BUILD=empty_build)
        for script, label, arguments, expected_status, expected_text in cases:
            result = subprocess.run(
                ["sh", str(script), *arguments],
                cwd=REPO,
                capture_output=True,
                text=True,
                check=False,
                env=environment,
            )
            output = result.stdout + result.stderr
            if result.returncode != expected_status:
                fail(
                    f"{label} {' '.join(arguments)} exited "
                    f"{result.returncode}, expected {expected_status}"
                )
            if expected_text not in output:
                fail(
                    f"{label} {' '.join(arguments)} did not mention "
                    f"'{expected_text}'"
                )

    # The cache fingerprint is content-based: identical sysroots must
    # produce the same key, while a sysroot content change must produce a new one.
    with tempfile.TemporaryDirectory() as temp_root:
        temp = Path(temp_root)
        sysroot = temp / "sysroot"
        library = sysroot / "usr" / "lib" / "libc++.a"
        library.parent.mkdir(parents=True)
        library.write_bytes(b"fixture-libcxx-v1")
        fingerprint_env = dict(os.environ, OCTAGRAM_SYSROOT=str(sysroot))
        # Keep the default build root so the relative cache-restore prefix
        # resolves to the same install directory as the build's absolute path.
        fingerprint_env.pop("OCTAGRAM_TOOLCHAIN_BUILD", None)

        def fingerprint(*extra_args: str) -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                [
                    "sh", str(BUILD), "--print-build-inputs-stamp",
                    "--llvm-version", "22.1.8", *extra_args,
                ],
                cwd=REPO,
                capture_output=True,
                text=True,
                check=False,
                env=fingerprint_env,
            )

        first = fingerprint()
        repeated = fingerprint()
        relative_prefix = fingerprint("--prefix", "build/toolchain/llvm-22.1.8-octagram")
        if first.returncode != 0 or not re.fullmatch(r"[0-9a-f]{64}", first.stdout.strip()):
            fail(
                f"LLVM input fingerprint command failed (status {first.returncode}): "
                f"{first.stdout}{first.stderr}"
            )
        if repeated.returncode != 0 or repeated.stdout != first.stdout:
            fail("LLVM input fingerprint is not deterministic for an unchanged sysroot")
        if relative_prefix.returncode != 0 or relative_prefix.stdout != first.stdout:
            fail("relative --prefix produced a different LLVM cache fingerprint")
        library.write_bytes(b"fixture-libcxx-v2")
        changed = fingerprint()
        if changed.returncode != 0 or changed.stdout == first.stdout:
            fail("LLVM input fingerprint did not change when sysroot contents changed")

    # Begin with the previous libc-backed patch state. The new patcher must
    # migrate a cached checkout, remove the stale dependency, install the new
    # backend, and remain idempotent.
    with tempfile.TemporaryDirectory() as temp_root:
        registry_root = Path(temp_root) / "registry" / "src"
        package = registry_root / "index.test" / "getrandom-0.3.3"
        (package / "src" / "backends").mkdir(parents=True)
        (package / "Cargo.toml").write_text(
            "[package]\n"
            'name = "getrandom"\n'
            'version = "0.3.3"\n'
            "\n"
            """[target.'cfg(target_os = "octagram")'.dependencies]\n"""
            'libc = { version = "0.2.154", default-features = false }\n'
            "\n"
            "[lints.rust.unexpected_cfgs]\n"
            'level = "warn"\n',
            encoding="utf-8",
        )
        (package / "src" / "backends.rs").write_text(
            "cfg_if! {\n"
            '    } else if #[cfg(target_os = "octagram")] {\n'
            "        mod getrandom;\n"
            "        pub use getrandom::*;\n"
            "    } else if #[cfg(any(\n"
            '        target_os = "android",\n'
            '        target_os = "linux",\n'
            '        target_os = "dragonfly",\n',
            encoding="utf-8",
        )
        patch_runs = []
        for _ in range(2):
            patch_runs.append(
                subprocess.run(
                    [sys.executable, str(GETRANDOM_PATCH), "--registry-root", str(registry_root)],
                    cwd=REPO,
                    capture_output=True,
                    text=True,
                    check=False,
                )
            )
        if any(result.returncode != 0 for result in patch_runs):
            fail(
                "getrandom patcher fixture failed: "
                + " | ".join(result.stdout + result.stderr for result in patch_runs)
            )
        patched_manifest = (package / "Cargo.toml").read_text(encoding="utf-8")
        patched_backends = (package / "src" / "backends.rs").read_text(encoding="utf-8")
        patched_native = (package / "src" / "backends" / "octagram.rs").read_text(encoding="utf-8")
        if 'target_os = "octagram"' in patched_manifest:
            fail("getrandom patcher left the stale OCTAGRAM libc dependency in Cargo.toml")
        if patched_backends.count("mod octagram;") != 1:
            fail("getrandom patcher did not add exactly one native OCTAGRAM backend")
        if 'target_os = "octagram")] {\n        mod getrandom;' in patched_backends:
            fail("getrandom patcher did not migrate the old libc-backed backend selection")
        if "SYS_GETRANDOM: isize = 121" not in patched_native or '"int 0x80"' not in patched_native:
            fail("getrandom patcher did not install the syscall-121 backend source")

    # The errno patcher must migrate a cached registry source and be
    # idempotent, so a resumed bootstrap does not lose its target symbol map.
    with tempfile.TemporaryDirectory() as temp_root:
        registry_root = Path(temp_root) / "registry" / "src"
        package = registry_root / "index.test" / "errno-0.3.14"
        (package / "src").mkdir(parents=True)
        (package / "Cargo.toml").write_text(
            '[package]\nname = "errno"\nversion = "0.3.14"\n',
            encoding="utf-8",
        )
        (package / "src" / "unix.rs").write_text(
            """extern "C" {
    #[cfg_attr(
        any(
            target_os = "linux",
            target_os = "hurd",
            target_os = "redox",
            target_os = "dragonfly",
            target_os = "emscripten",
        ),
        link_name = "__errno_location"
    )]
    fn errno_location() -> *mut c_int;
}
""",
            encoding="utf-8",
        )
        patch_runs = []
        for _ in range(2):
            patch_runs.append(
                subprocess.run(
                    [sys.executable, str(ERRNO_PATCH), "--registry-root", str(registry_root)],
                    cwd=REPO,
                    capture_output=True,
                    text=True,
                    check=False,
                )
            )
        if any(result.returncode != 0 for result in patch_runs):
            fail(
                "errno patcher fixture failed: "
                + " | ".join(result.stdout + result.stderr for result in patch_runs)
            )
        patched_errno = (package / "src" / "unix.rs").read_text(encoding="utf-8")
        if patched_errno.count('target_os = "octagram"') != 1:
            fail("errno patcher did not add exactly one OCTAGRAM errno symbol mapping")
        if not (package / ".cargo-ok").is_file():
            fail("errno patcher did not preserve the registry extraction marker")

    # Verify tempfile's registry patch handles Cargo's normalized manifest,
    # removes rustix only for OCTAGRAM, and remains idempotent.
    with tempfile.TemporaryDirectory() as temp_root:
        registry_root = Path(temp_root) / "registry" / "src"
        package = registry_root / "index.test" / "tempfile-3.23.0"
        (package / "src" / "file" / "imp").mkdir(parents=True)
        (package / "Cargo.toml").write_text(
            """[package]
name = "tempfile"
version = "3.23.0"

[target.'cfg(any(unix, target_os = "wasi"))'.dependencies.rustix]
features = ["fs"]
version = "1.0.0"
""",
            encoding="utf-8",
        )
        (package / "src" / "file" / "imp" / "unix.rs").write_text(
            """use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

#[cfg(not(target_os = "redox"))]
use {
    rustix::fs::{rename, unlink},
    std::fs::hard_link,
};
""",
            encoding="utf-8",
        )
        patch_runs = []
        for _ in range(2):
            patch_runs.append(
                subprocess.run(
                    [sys.executable, str(TEMPFILE_PATCH), "--registry-root", str(registry_root)],
                    cwd=REPO,
                    capture_output=True,
                    text=True,
                    check=False,
                )
            )
        if any(result.returncode != 0 for result in patch_runs):
            fail(
                "tempfile patcher fixture failed: "
                + " | ".join(result.stdout + result.stderr for result in patch_runs)
            )
        patched_manifest = (package / "Cargo.toml").read_text(encoding="utf-8")
        patched_unix = (package / "src" / "file" / "imp" / "unix.rs").read_text(encoding="utf-8")
        if 'not(target_os = "octagram")' not in patched_manifest:
            fail("tempfile patcher did not exclude OCTAGRAM from the rustix dependency")
        if 'use rustix::fs::{rename, unlink};' not in patched_unix:
            fail("tempfile patcher removed rustix for all Unix targets")
        if "fs::rename(old_path, new_path)" not in patched_unix or "fs::remove_file(path)" not in patched_unix:
            fail("tempfile patcher did not install the OCTAGRAM std filesystem fallbacks")
        if not (package / ".cargo-ok").is_file():
            fail("tempfile patcher did not preserve the Cargo registry extraction marker")

    # Exercise the Cargo submodule's newer tempfile 3.27.0 source too. It uses
    # rustix for fstat in reopen(), a path absent from tempfile 3.23.0.
    with tempfile.TemporaryDirectory() as temp_root:
        registry_root = Path(temp_root) / "registry" / "src"
        package = registry_root / "index.test" / "tempfile-3.27.0"
        (package / "src" / "file" / "imp").mkdir(parents=True)
        (package / "Cargo.toml").write_text(
            """[package]
name = "tempfile"
version = "3.27.0"

[target.'cfg(any(unix, target_os = "wasi"))'.dependencies.rustix]
version = "1.1.4"
features = ["fs"]
""",
            encoding="utf-8",
        )
        (package / "src" / "file" / "imp" / "unix.rs").write_text(
            """use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use {
    rustix::fs::{rename, unlink},
    std::fs::hard_link,
};

pub fn reopen(file: &File, path: &Path) -> io::Result<File> {
    let new_file = OpenOptions::new().read(true).write(true).open(path)?;
    let old_meta = rustix::fs::fstat(file)?;
    let new_meta = rustix::fs::fstat(&new_file)?;
    if old_meta.st_dev != new_meta.st_dev || old_meta.st_ino != new_meta.st_ino {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "original tempfile has been replaced",
        ));
    }
    Ok(new_file)
}
""",
            encoding="utf-8",
        )
        patch_runs = []
        for _ in range(2):
            patch_runs.append(
                subprocess.run(
                    [sys.executable, str(TEMPFILE_PATCH), "--registry-root", str(registry_root)],
                    cwd=REPO,
                    capture_output=True,
                    text=True,
                    check=False,
                )
            )
        if any(result.returncode != 0 for result in patch_runs):
            fail(
                "tempfile 3.27.0 patcher fixture failed: "
                + " | ".join(result.stdout + result.stderr for result in patch_runs)
            )
        patched_manifest = (package / "Cargo.toml").read_text(encoding="utf-8")
        patched_unix = (package / "src" / "file" / "imp" / "unix.rs").read_text(encoding="utf-8")
        if 'not(target_os = "octagram")' not in patched_manifest:
            fail("tempfile 3.27.0 patcher did not exclude OCTAGRAM from rustix")
        if "rustix::fs::fstat" in patched_unix:
            fail("tempfile 3.27.0 patcher left rustix fstat in reopen()")
        if "std::os::unix::fs::MetadataExt" not in patched_unix:
            fail("tempfile 3.27.0 patcher did not use MetadataExt in reopen()")
        if "fs::rename(old_path, new_path)" not in patched_unix or "fs::remove_file(path)" not in patched_unix:
            fail("tempfile 3.27.0 patcher did not install std filesystem wrappers")
        if not (package / ".cargo-ok").is_file():
            fail("tempfile 3.27.0 patcher did not preserve the Cargo registry extraction marker")

    # Both Cargo.lock files use socket2, but its Unix msghdr cfg omits custom
    # operating systems. Verify the OCTAGRAM size_t arm is patched idempotently.
    with tempfile.TemporaryDirectory() as temp_root:
        registry_root = Path(temp_root) / "registry" / "src"
        for version in ("0.6.4", "0.6.5"):
            package = registry_root / "index.test" / f"socket2-{version}"
            (package / "src" / "sys").mkdir(parents=True)
            (package / "Cargo.toml").write_text(
                f'[package]\nname = "socket2"\nversion = "{version}"\n',
                encoding="utf-8",
            )
            (package / ".cargo-ok").write_text('{"v":1}', encoding="utf-8")
            (package / "src" / "sys" / "unix.rs").write_text(
                """#[cfg(any(
    target_os = "linux",
    target_os = "android",
))]
pub(crate) use libc::SO_LINGER_SEC;

#[cfg(any(
    all(
        target_os = "linux",
        any(target_env = "gnu", all(target_env = "uclibc", target_pointer_width = "64"))
    ),
    target_os = "android",
))]
type IovLen = usize;

#[cfg(target_os = "freebsd")]
type IovLen = c_int;
""",
                encoding="utf-8",
            )
        patch_runs = []
        for _ in range(2):
            patch_runs.append(
                subprocess.run(
                    [sys.executable, str(SOCKET2_PATCH), "--registry-root", str(registry_root)],
                    cwd=REPO,
                    capture_output=True,
                    text=True,
                    check=False,
                )
            )
        if any(result.returncode != 0 for result in patch_runs):
            fail(
                "socket2 patcher fixture failed: "
                + " | ".join(result.stdout + result.stderr for result in patch_runs)
            )
        for version in ("0.6.4", "0.6.5"):
            source = (
                registry_root / "index.test" / f"socket2-{version}" / "src" / "sys" / "unix.rs"
            ).read_text(encoding="utf-8")
            iovlen_cfg = re.search(
                r'(?ms)^#\[cfg\(any\(\n(?P<body>(?:(?!^#\[cfg).)*?)^\)\)\]\ntype IovLen = usize;',

                source,
            )
            if source.count('target_os = "octagram"') != 1:
                fail(f"socket2 {version} patcher did not add one OCTAGRAM IovLen arm")
            if not iovlen_cfg or 'target_os = "octagram"' not in iovlen_cfg.group("body"):
                fail(f"socket2 {version} patcher modified a preceding cfg block instead of IovLen")

    # terminal_size's Unix implementation imports rustix::termios, which
    # OCTAGRAM intentionally does not expose. Verify its no-size fallback.
    with tempfile.TemporaryDirectory() as temp_root:
        registry_root = Path(temp_root) / "registry" / "src"
        package = registry_root / "index.test" / "terminal_size-0.4.4"
        (package / "src").mkdir(parents=True)
        (package / "Cargo.toml").write_text(
            """[package]
name = "terminal_size"
version = "0.4.4"

[target."cfg(unix)".dependencies.rustix]
version = "1.0.1"
features = ["termios"]
""",
            encoding="utf-8",
        )
        (package / ".cargo-ok").write_text('{"v":1}', encoding="utf-8")
        (package / "src" / "unix.rs").write_text(
            """pub fn terminal_size_of<Fd: AsFd>(fd: Fd) -> Option<(Width, Height)> {
    use rustix::termios::{isatty, tcgetwinsize};
    if !isatty(&fd) {
        return None;
    }
    let winsize = tcgetwinsize(&fd).ok()?;
    Some((Width(winsize.ws_col), Height(winsize.ws_row)))
}
""",
            encoding="utf-8",
        )
        patch_runs = []
        for _ in range(2):
            patch_runs.append(
                subprocess.run(
                    [sys.executable, str(TERMINAL_SIZE_PATCH), "--registry-root", str(registry_root)],
                    cwd=REPO,
                    capture_output=True,
                    text=True,
                    check=False,
                )
            )
        if any(result.returncode != 0 for result in patch_runs):
            fail(
                "terminal_size patcher fixture failed: "
                + " | ".join(result.stdout + result.stderr for result in patch_runs)
            )
        patched_manifest = (package / "Cargo.toml").read_text(encoding="utf-8")
        patched_unix = (package / "src" / "unix.rs").read_text(encoding="utf-8")
        if 'cfg(all(unix, not(target_os = "octagram")))' not in patched_manifest:
            fail("terminal_size patcher did not exclude rustix on OCTAGRAM")
        if '#[cfg(not(target_os = "octagram"))]\npub fn terminal_size_of<Fd: AsFd>(fd: Fd)' not in patched_unix:
            fail("terminal_size patcher did not gate the rustix termios implementation")
        if '#[cfg(target_os = "octagram")]\npub fn terminal_size_of<Fd: AsFd>(_fd: Fd)' not in patched_unix:
            fail("terminal_size patcher did not install the no-size fallback on OCTAGRAM")

    # Test both pinned filetime crate sources and ensure OCTAGRAM selects
    # utimensat instead of the generic utimes/lutimes fallback.
    for version in ("0.2.27", "0.2.29"):
        with tempfile.TemporaryDirectory() as temp_root:
            registry_root = Path(temp_root) / "registry" / "src"
            package = registry_root / "index.test" / f"filetime-{version}"
            (package / "src" / "unix").mkdir(parents=True)
            (package / "Cargo.toml").write_text(
                f'[package]\nname = "filetime"\nversion = "{version}"\n',
                encoding="utf-8",
            )
            (package / "src" / "unix" / "mod.rs").write_text(
                """cfg_if::cfg_if! {
    if #[cfg(target_os = "linux")] {
        mod linux;
        pub use self::linux::*;
    } else if #[cfg(any(target_os = "aix",
                        target_os = "openbsd",
                        target_os = "haiku"))] {
        mod utimensat;
        pub use self::utimensat::*;
    } else {
        mod utimes;
        pub use self::utimes::*;
    }
}
""",
                encoding="utf-8",
            )
            patch_runs = []
            for _ in range(2):
                patch_runs.append(
                    subprocess.run(
                        [sys.executable, str(FILETIME_PATCH), "--registry-root", str(registry_root)],
                        cwd=REPO,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                )
            if any(result.returncode != 0 for result in patch_runs):
                fail(
                    f"filetime {version} patcher fixture failed: "
                    + " | ".join(result.stdout + result.stderr for result in patch_runs)
                )
            patched = (package / "src" / "unix" / "mod.rs").read_text(encoding="utf-8")
            if patched.count('target_os = "octagram"') != 1 or "mod utimensat;" not in patched:
                fail(f"filetime {version} patcher did not select utimensat for OCTAGRAM")
            if not (package / ".cargo-ok").is_file():
                fail(f"filetime {version} patcher did not preserve the registry marker")

    if failures:
        print(f"OCTAGRAM-LLVM-CI-FAIL ({len(failures)})")
        return 1
    print(
        "OCTAGRAM-LLVM-CI-PASS: build jobs stay below the six-hour cap, "
        "escalate budget stops, quiesce external cancellations, restore "
        "checkpoints by exact-input prefix, save cancelled checkpoints, and "
        "cache only verified installs whose input fingerprint matches"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
