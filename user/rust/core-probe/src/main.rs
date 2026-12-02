//! Probe for the `core`/`alloc` sysroot built for `x86_64-unknown-octagram`.
//!
//! `hello` is linked by rust-lld into a host-built executable. This program is
//! emitted as one relocatable object instead, and OCTAGRAM's native `ld` links
//! it against the `.rlib` archives that `-Z build-std=core,alloc` produced for
//! the target. That makes the archives themselves part of the tested link:
//! `core::fmt` and `String::from_utf8` are non-generic functions that only the
//! archives provide, so a probe that got everything from generic
//! instantiations could not pass.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::fmt::Write as _;
use core::panic::PanicInfo;

const WRITE: u64 = 1;
const MMAP: u64 = 16;
const MUNMAP: u64 = 17;
const EXIT: u64 = 60;
const PROT_READ: u64 = 1;
const PROT_WRITE: u64 = 2;
const MAP_PRIVATE: u64 = 2;
const MAP_ANONYMOUS: u64 = 0x20;
const STDOUT: u64 = 1;

/// Issue one OCTAGRAM syscall. Arguments past the third travel in the Linux
/// `r10`/`r8`/`r9` registers, which is the ABI `user/runtime.c` also uses.
unsafe fn syscall(number: u64, arguments: [u64; 6]) -> i64 {
    let result: i64;
    unsafe {
        core::arch::asm!(
            "int 0x80",
            inlateout("rax") number as i64 => result,
            in("rdi") arguments[0],
            in("rsi") arguments[1],
            in("rdx") arguments[2],
            in("r10") arguments[3],
            in("r8") arguments[4],
            in("r9") arguments[5],
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack)
        );
    }
    result
}

fn write_all(bytes: &[u8]) -> Result<(), i64> {
    let mut written = 0usize;
    while written < bytes.len() {
        let remaining = &bytes[written..];
        let result = unsafe {
            syscall(
                WRITE,
                [
                    STDOUT,
                    remaining.as_ptr() as usize as u64,
                    remaining.len() as u64,
                    0,
                    0,
                    0,
                ],
            )
        };
        if result <= 0 {
            return Err(-5);
        }
        written += result as usize;
    }
    Ok(())
}

/// One mapping per allocation, with the mapping base and length stored in a
/// header directly before the aligned user address. `dealloc` releases the
/// whole mapping, so the probe never depends on a libc allocator.
#[repr(C)]
struct AllocationHeader {
    base: usize,
    length: usize,
}

struct MappingAllocator;

unsafe impl GlobalAlloc for MappingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let alignment = layout.align().max(16);
        let overhead = match alignment
            .checked_mul(2)
            .and_then(|bytes| bytes.checked_add(core::mem::size_of::<AllocationHeader>()))
        {
            Some(overhead) => overhead,
            None => return core::ptr::null_mut(),
        };
        let length = match layout.size().checked_add(overhead) {
            Some(length) => length,
            None => return core::ptr::null_mut(),
        };
        let result = unsafe {
            syscall(
                MMAP,
                [
                    0,
                    length as u64,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS,
                    u64::MAX,
                    0,
                ],
            )
        };
        if result < 0 {
            return core::ptr::null_mut();
        }
        let base = result as usize;
        let header_size = core::mem::size_of::<AllocationHeader>();
        let user = (base + header_size + alignment - 1) & !(alignment - 1);
        let header = (user - header_size) as *mut AllocationHeader;
        unsafe { header.write(AllocationHeader { base, length }) };
        user as *mut u8
    }

    unsafe fn dealloc(&self, pointer: *mut u8, _layout: Layout) {
        let header_size = core::mem::size_of::<AllocationHeader>();
        let header = (pointer as usize - header_size) as *const AllocationHeader;
        let header = unsafe { header.read() };
        let _ = unsafe { syscall(MUNMAP, [header.base as u64, header.length as u64, 0, 0, 0, 0]) };
    }
}

#[global_allocator]
static ALLOCATOR: MappingAllocator = MappingAllocator;

fn run() -> i32 {
    // `core::fmt` (through `write!`) and `alloc`'s `String::from_utf8` are not
    // generic, so the guest link has to resolve them from the rlib archives.
    let mut message = String::new();
    if write!(message, "core-rlib {}-{}", 64u64, "alloc").is_err() {
        return 1;
    }
    message.push_str(": PASS");
    let round_trip = match String::from_utf8(message.into_bytes()) {
        Ok(text) => text,
        Err(_) => return 2,
    };
    if round_trip.as_bytes() != b"core-rlib 64-alloc: PASS" {
        return 3;
    }

    let mut values = Vec::with_capacity(512);
    for index in 0..512u64 {
        values.push(index.wrapping_mul(0x9E37_79B9));
    }
    let expected = (0..512u64)
        .map(|index| index.wrapping_mul(0x9E37_79B9))
        .fold(0u64, u64::wrapping_add);
    if values.iter().copied().fold(0u64, u64::wrapping_add) != expected {
        return 4;
    }
    drop(values);

    // A 256 KiB allocation crosses many pages of the probe's mmap allocator.
    let mut pages = Vec::with_capacity(256 * 1024);
    pages.resize(256 * 1024, 0x5A);
    if pages.iter().any(|byte| *byte != 0x5A) {
        return 5;
    }
    drop(pages);

    if write_all(b"CORE-RLIB-PASS\n").is_err() {
        return 6;
    }
    0
}

#[no_mangle]
pub extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    run()
}

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    let _ = write_all(b"CORE-RLIB-PANIC\n");
    unsafe { syscall(EXIT, [101, 0, 0, 0, 0, 0]) };
    loop {
        core::hint::spin_loop();
    }
}

#[alloc_error_handler]
fn allocation_error(_layout: Layout) -> ! {
    let _ = write_all(b"CORE-RLIB-ALLOC-FAIL\n");
    unsafe { syscall(EXIT, [127, 0, 0, 0, 0, 0]) };
    loop {
        core::hint::spin_loop();
    }
}
