#![cfg_attr(not(test), no_std)]
#![cfg_attr(not(test), no_main)]

use core::arch::asm;

use limine::BaseRevision;
use limine::request::{
    ExecutableCmdlineRequest, ExecutableFileRequest, RequestsEndMarker, RequestsStartMarker,
    StackSizeRequest,
};

/// Sets the base revision to the latest revision supported by the crate.
/// See specification for further info.
/// Be sure to mark all limine requests with #[used], otherwise they may be removed by the compiler.
#[used]
// The .requests section allows limine to find the requests faster and more safely.
#[unsafe(link_section = ".requests")]
static BASE_REVISION: BaseRevision = BaseRevision::new();

#[used]
#[unsafe(link_section = ".requests")]
static STACK_SIZE_REQUEST: StackSizeRequest = StackSizeRequest::new().with_size(256 * 1024);

/// Lets the Live installer copy the exact kernel ELF loaded by Limine.
#[used]
#[unsafe(link_section = ".requests")]
pub static EXECUTABLE_FILE_REQUEST: ExecutableFileRequest = ExecutableFileRequest::new();

/// Cmdline of the bootloader entry that loaded this kernel. The A/B image sets
/// `octagram.slot=a` or `octagram.slot=b` so the kernel mounts the matching
/// root partition instead of always taking the first one on the disk.
#[used]
#[unsafe(link_section = ".requests")]
static EXECUTABLE_CMDLINE_REQUEST: ExecutableCmdlineRequest = ExecutableCmdlineRequest::new();

/// Slot requested by the bootloader entry, as 1 = A and 2 = B.
pub fn boot_slot() -> Option<u8> {
    let response = EXECUTABLE_CMDLINE_REQUEST.get_response()?;
    for token in response.cmdline().to_bytes().split(|byte| *byte == b' ') {
        if let Some(value) = token.strip_prefix(b"octagram.slot=") {
            return match value {
                b"a" | b"A" => Some(1),
                b"b" | b"B" => Some(2),
                _ => None,
            };
        }
    }
    None
}

/// Define the stand and end markers for Limine requests.
#[used]
#[unsafe(link_section = ".requests_start_marker")]
static _START_MARKER: RequestsStartMarker = RequestsStartMarker::new();
#[used]
#[unsafe(link_section = ".requests_end_marker")]
static _END_MARKER: RequestsEndMarker = RequestsEndMarker::new();

mod arch;
mod auth;
mod drivers;
pub mod elf;
pub mod fs;
mod graphics;
mod image_builder;
mod installer;
mod klog;
mod memory;
pub mod network;
mod rsdp;
mod selfupdate;
mod sha256;
mod shell;
pub mod storage;
pub mod task;
mod terminal;
pub mod toolchain;

extern crate alloc;

/// Injected by `build.rs`: source revision, dirty flag and build epoch. Printed
/// first so a kernel image that is not the one just built is obvious.
const BUILD_STAMP: &str = env!("OCTAGRAM_BUILD_STAMP");
/// Emit a marker on QEMU debugcon port 0xE9 so CI can distinguish kernel
/// entry from a firmware-only boot. Harmless on physical hardware.
#[inline]
fn qemu_debugcon(message: &str) {
    for byte in message.bytes() {
        unsafe {
            asm!(
                "out dx, al",
                in("dx") 0xE9u16,
                in("al") byte,
                options(nomem, nostack, preserves_flags)
            );
        }
    }
}


#[unsafe(no_mangle)]
unsafe extern "C" fn kmain() -> ! {
    // All limine requests must also be referenced in a called function, otherwise they may be
    // removed by the linker.
    assert!(BASE_REVISION.is_supported());
    drivers::early_init();

    if let Some(framebuffer) = graphics::Framebuffer::get() {
        for i in 0..100_u64 {
            let pixel_offset = i * framebuffer.pitch() + i * 4;
            unsafe {
                framebuffer
                    .addr()
                    .add(pixel_offset as usize)
                    .cast::<u32>()
                    .write(0xFFFFFFFF)
            };
        }
    }
    unsafe { asm!("cli") };

    unsafe { arch::x86_64::fpu::init() };
    println!(
        "OCTAGRAM-OS kernel v{} {}",
        env!("CARGO_PKG_VERSION"),
        BUILD_STAMP
    );
    unsafe { arch::x86_64::gdt::load_gdt() };
    println!("GDT LOADED");
    unsafe { arch::x86_64::idt::load_idt() };
    println!("IDT LOADED");
    rsdp::test_rsdp();
    arch::x86_64::apic::disable_pic();
    arch::x86_64::apic::LAPIC.call_once(|| unsafe { arch::x86_64::apic::init_lapic() });
    unsafe { arch::x86_64::apic::init_ioapic() };

    unsafe { asm!("sti") };
    memory::init();
    // Storage drivers must register internal SATA block devices before the
    // VFS chooses between an installed EXT2 root and the RAMFS rescue fallback.
    unsafe { drivers::initialize() };
    fs::init();
    qemu_debugcon("OCTAGRAM_QEMU_BOOT_OK\n");
    network::restore_saved_lease();

    let lapic = arch::x86_64::apic::LAPIC
        .get()
        .expect("LAPIC must be initialized before the scheduler timer");
    unsafe {
        lapic.start_periodic_timer(arch::x86_64::interrupt::TIMER_VECTOR, 1_000_000);
    }

    task::spawn(async {
        println!("Cooperative task executor is ready");
    });
    for terminal in 0..terminal::TERMINAL_COUNT {
        let shell_handle = task::spawn(shell::run(terminal));
        drivers::keyboard::set_input_waker(terminal, shell_handle);
    }
    hcf();
}

#[cfg(not(test))]
#[panic_handler]
fn rust_panic(_info: &core::panic::PanicInfo) -> ! {
    print!("\n{:#?}\n", _info);
    hcf();
}

fn hcf() -> ! {
    loop {
        if !task::run_ready() {
            unsafe {
                #[cfg(target_arch = "x86_64")]
                {
                    asm!("cli");
                    if task::has_ready_tasks() {
                        asm!("sti");
                    } else {
                        asm!("sti; hlt");
                    }
                }
                #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
                if !task::has_ready_tasks() {
                    asm!("wfi");
                }
                #[cfg(target_arch = "loongarch64")]
                if !task::has_ready_tasks() {
                    asm!("idle 0");
                }
            }
        }

        // Report unknown external interrupts from task/idle context rather
        // than formatting strings inside the interrupt handler.
        if let Some((vector, error_code, rip)) =
            arch::x86_64::interrupt::take_unknown_external_interrupt()
        {
            println!(
                "Unhandled external interrupt vector={} error_code={:#x} rip={:#x}",
                vector, error_code, rip
            );
        }

        // Deferred driver work runs after interrupt completion.
        unsafe { drivers::poll_deferred() };
        // A failed QCA9377 bring-up is restarted from the idle loop, never from
        // the shell task, because one chip reset blocks for several seconds.
        // The driver is disabled for now (`qca9377::QCA9377_ENABLED = false`).
        if drivers::qca9377::QCA9377_ENABLED {
            unsafe { drivers::qca9377::poll_retry() };
        }
        crate::network::poll_tcp();
    }
}
