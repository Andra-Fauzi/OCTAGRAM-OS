//! Stub interrupt/exception level rendah: naked-asm entry point yang
//! nyimpen semua general-purpose register, panggil handler Rust biasa
//! (`common_interrupt_handler`), lalu restore & `iretq`.
//!
//! `interrupt_stub!` generate satu fungsi naked per vector. Daftar vector
//! ditulis eksplisit (bukan lewat proc-macro `seq!`) supaya crate kernel bisa
//! dibangun toolchain native yang belum punya dukungan proc-macro; nama fungsi
//! mengikuti nomor vector (`irq33`..`irq254`).

// Field individual di struct berikut cuma dibaca lewat memory layout
// (CPU yang isi lewat `push`, kode Rust cuma butuh sebagian field-nya
// misalnya `instruction_pointer` buat logging) -- bukan dead code yang
// sengaja tak terpakai.
#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct InterruptStackFrame {
    pub instruction_pointer: u64,
    pub code_segment: u64,
    pub cpu_flags: u64,
    pub stack_pointer: u64,
    pub stack_segment: u64,
}

#[allow(dead_code)]
#[repr(C)]
pub struct InterruptFrame {
    // register yang kita push manual, urutannya harus cocok dengan urutan push di asm
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,

    pub vector: u64,     // nomor interrupt (kita push sendiri)
    pub error_code: u64, // error code asli/dummy

    pub stack_frame: InterruptStackFrame, // ini yang di-push CPU otomatis
}

use core::arch::naked_asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::arch::x86_64::apic;
use crate::drivers::keyboard;

pub const TIMER_VECTOR: u8 = 32;
/// Local APIC spurious-interrupt vector programmed in the SVR.
pub const SPURIOUS_VECTOR: u8 = 255;
const SPURIOUS_VECTOR_U64: u64 = SPURIOUS_VECTOR as u64;

static UNKNOWN_EXTERNAL_REPORTED: AtomicBool = AtomicBool::new(false);
/// Set once the fatal CPU-exception record has been written out.
///
/// A fault that repeats (or one that happens inside the reporter) must not
/// re-enter it: every entry would print another partial record and the screen
/// would end up covered in fragments instead of the original vector and RIP.
static FATAL_REPORTED: AtomicBool = AtomicBool::new(false);
static UNKNOWN_EXTERNAL_PENDING: AtomicBool = AtomicBool::new(false);
static UNKNOWN_EXTERNAL_VECTOR: AtomicU64 = AtomicU64::new(0);
static UNKNOWN_EXTERNAL_ERROR: AtomicU64 = AtomicU64::new(0);
static UNKNOWN_EXTERNAL_RIP: AtomicU64 = AtomicU64::new(0);

/// Return the first unhandled external interrupt captured by the ISR.
///
/// The interrupt handler only records scalar values; formatted output runs in
/// the main loop after the LAPIC EOI has been sent.
pub fn take_unknown_external_interrupt() -> Option<(u64, u64, u64)> {
    if !UNKNOWN_EXTERNAL_PENDING.swap(false, Ordering::Acquire) {
        return None;
    }
    Some((
        UNKNOWN_EXTERNAL_VECTOR.load(Ordering::Relaxed),
        UNKNOWN_EXTERNAL_ERROR.load(Ordering::Relaxed),
        UNKNOWN_EXTERNAL_RIP.load(Ordering::Relaxed),
    ))
}

fn record_unknown_external_interrupt(frame: &InterruptFrame) {
    // Preserve the first event so an interrupt storm cannot overwrite the
    // original vector/RIP before the main loop prints the diagnostic.
    if UNKNOWN_EXTERNAL_REPORTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        UNKNOWN_EXTERNAL_VECTOR.store(frame.vector, Ordering::Relaxed);
        UNKNOWN_EXTERNAL_ERROR.store(frame.error_code, Ordering::Relaxed);
        UNKNOWN_EXTERNAL_RIP.store(frame.stack_frame.instruction_pointer, Ordering::Relaxed);
        UNKNOWN_EXTERNAL_PENDING.store(true, Ordering::Release);
    }
}

macro_rules! interrupt_stub {
    ($name:ident, $vector:expr, no_error_code) => {
        #[unsafe(naked)]
        pub unsafe extern "C" fn $name() -> ! {
            naked_asm!(
                "push 0",         // dummy error code
                "push {vector}",
                "jmp {common}",
                vector = const $vector,
                common = sym stub_common,
            )
        }
    };
    ($name:ident, $vector:expr, has_error_code) => {
        #[unsafe(naked)]
        pub unsafe extern "C" fn $name() -> ! {
            naked_asm!(
                "push {vector}",
                "jmp {common}",
                vector = const $vector,
                common = sym stub_common,
            )
        }
    };
}

#[unsafe(naked)]
unsafe extern "C" fn stub_common() -> ! {
    naked_asm!(
        "push rax",
        "push rbx",
        "push rcx",
        "push rdx",
        "push rsi",
        "push rdi",
        "push rbp",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",

        "mov rdi, rsp",
        "and rsp, -16",
        "call {handler}",
        "mov rsp, rax",

        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rbp",
        "pop rdi",
        "pop rsi",
        "pop rdx",
        "pop rcx",
        "pop rbx",
        "pop rax",

        "add rsp, 16",
        "iretq",

        handler = sym common_interrupt_handler,
    )
}

#[unsafe(no_mangle)]
extern "C" fn common_interrupt_handler(frame: *mut InterruptFrame) -> *mut InterruptFrame {
    let frame = unsafe { &mut *frame };
    let return_frame = match frame.vector {
        32 => crate::elf::handle_timer(frame),
        33 => {
            keyboard::handle_ps2_irq();
            frame as *mut InterruptFrame
        }
        // Vector 45: QCA9377 MSI (`drivers::qca9377::QCA9377_MSI_VECTOR`).
        45 => {
            let _ = crate::drivers::qca9377::handle_irq();
            frame as *mut InterruptFrame
        }
        // Vector 44: xHCI. Hanya set flag -- TIDAK mengambil lock apa pun.
        // `XHCI_INSTANCE`/`KBD_STATE`/`MOUSE_STATE` juga dipakai jalur normal
        // dengan interrupt aktif, jadi `lock()` di dalam ISR bisa deadlock
        // (spin selamanya karena pemegang lock di-interupsi oleh dirinya
        // sendiri). Pemrosesan event dilakukan di luar ISR oleh
        // `usb::xhci::poll_interrupt_deferred()` dari idle loop.
        44 => {
            crate::drivers::usb::xhci::note_interrupt();
            frame as *mut InterruptFrame
        }
        // The APIC spurious vector has no device source and must not send EOI.
        SPURIOUS_VECTOR_U64 => frame as *mut InterruptFrame,
        128 => crate::elf::handle_syscall(frame),
        // Unknown external IRQs are handled before the user-CPL exception arm:
        // a hardware interrupt may arrive while a user task is running.
        _ if frame.vector >= 32 => {
            record_unknown_external_interrupt(frame);
            frame as *mut InterruptFrame
        }
        _ if frame.stack_frame.code_segment & 3 == 3 => {
            if frame.vector == 14 {
                let fault_address: u64;
                unsafe {
                    core::arch::asm!(
                        "mov {}, cr2",
                        out(reg) fault_address,
                        options(nomem, nostack, preserves_flags)
                    );
                }
                // The user stack starts small and grows on demand. Even this
                // successful retry must pass through the shared return-context
                // restoration below before the CPU resumes ring 3.
                if crate::elf::grow_user_stack(fault_address, frame.error_code) {
                    frame as *mut InterruptFrame
                } else if repair_lost_thread_pointer(frame.error_code) {
                    frame as *mut InterruptFrame
                } else {
                    // The faulting RIP is in a mapped user executable page.
                    // Capture its first bytes and saved GPRs so guest faults can
                    // be decoded from serial output without guessing at TLS or
                    // loader behavior.
                    let rip = frame.stack_frame.instruction_pointer;
                    let mut instruction = [0u8; 8];
                    for (offset, byte) in instruction.iter_mut().enumerate() {
                        let address = rip.saturating_add(offset as u64);
                        if crate::memory::paging::translate(address).is_ok() {
                            *byte = unsafe {
                                core::ptr::read_volatile(address as *const u8)
                            };
                        }
                    }
                    let (pid, tid, is_thread, process_active, initial_tls, process_tls, actual_fs) =
                        crate::elf::current_user_tls_debug();
                    crate::println!(
                        "User page fault error_code={:#x} rip={:#x} address={:#x} fs_base={:#x} bytes={:02x?}",
                        frame.error_code,
                        rip,
                        fault_address,
                        actual_fs,
                        instruction
                    );
                    crate::println!(
                        "User fault task pid={pid} tid={tid} is_thread={is_thread} process_active={process_active} initial_tls={initial_tls:#x} process_tls={process_tls:#x} actual_fs={actual_fs:#x}"
                    );
                    crate::println!(
                        "User fault regs rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x} rbp={:#x} rsp={:#x} r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x}",
                        frame.rax, frame.rbx, frame.rcx, frame.rdx,
                        frame.rsi, frame.rdi, frame.rbp,
                        frame.stack_frame.stack_pointer,
                        frame.r8, frame.r9, frame.r10, frame.r11,
                        frame.r12, frame.r13, frame.r14, frame.r15
                    );
                    crate::elf::terminate_user(frame, u64::MAX)
                }
            } else {
                crate::println!(
                    "User exception vector={} error_code={:#x} rip={:#x} fs_base={:#x}",
                    frame.vector,
                    frame.error_code,
                    frame.stack_frame.instruction_pointer,
                    crate::arch::x86_64::thread_pointer::read()
                );
                crate::elf::terminate_user(frame, u64::MAX)
            }
        }
        _ => {
            // Do not use println! here: it takes the terminal lock and writes
            // to the framebuffer, either of which may have caused this fault.
            // Record the crash once, to COM1 and to the framebuffer, then halt.
            if !FATAL_REPORTED.swap(true, Ordering::AcqRel) {
                let fault_address = if frame.vector == 14 {
                    let address: u64;
                    unsafe {
                        core::arch::asm!(
                            "mov {}, cr2",
                            out(reg) address,
                            options(nomem, nostack, preserves_flags)
                        );
                    }
                    Some(address)
                } else {
                    None
                };
                crate::drivers::serial::write_kernel_exception(
                    frame.vector,
                    frame.error_code,
                    frame.stack_frame.instruction_pointer,
                    frame.stack_frame.code_segment,
                    frame.stack_frame.cpu_flags,
                    fault_address,
                );
                crate::terminal::show_kernel_exception(
                    frame.vector,
                    frame.error_code,
                    frame.stack_frame.instruction_pointer,
                    fault_address,
                );
            }
            loop {
                core::hint::spin_loop();
            }
        }
    };
    // Acknowledge all external vectors handled above except the architectural
    // APIC spurious vector (255), which explicitly does not receive an EOI.
    if frame.vector >= 32 && frame.vector != 128 && frame.vector != SPURIOUS_VECTOR_U64 {
        if let Some(lapic) = apic::LAPIC.get() {
            unsafe {
                lapic.send_eoi();
            }
        }
    }

    // One finalization point for every interrupt vector: whichever handler
    // selected the return frame, restore that task's TLS and FPU state before
    // the assembly stub reaches iretq. The helper is a no-op for ring-0 frames.
    crate::elf::restore_user_context(return_frame);
    return_frame
}

static TLS_REPAIR_REPORTED: AtomicBool = AtomicBool::new(false);
static TLS_REPAIR_COUNT: AtomicU64 = AtomicU64::new(0);

/// A not-present user fault while FS_BASE is 0 but the running task owns a TLS
/// base means the CPU lost FS across a context handoff (the task's own state is
/// intact). Reinstall the base and let the instruction retry. Bounded so a
/// persistent mismatch still ends in the normal fault report.
fn repair_lost_thread_pointer(error_code: u64) -> bool {
    if error_code & 1 != 0 || TLS_REPAIR_COUNT.load(Ordering::Relaxed) >= 10_000 {
        return false;
    }
    let (pid, tid, is_thread, active, _anchor, tls, fs) =
        crate::elf::current_user_tls_debug();
    if !active || fs != 0 || tls == 0 {
        return false;
    }
    crate::arch::x86_64::thread_pointer::write(tls);
    if crate::arch::x86_64::thread_pointer::read() != tls {
        return false;
    }
    TLS_REPAIR_COUNT.fetch_add(1, Ordering::Relaxed);
    if !TLS_REPAIR_REPORTED.swap(true, Ordering::AcqRel) {
        crate::println!(
            "[tls] FS_BASE was 0 for pid={pid} tid={tid} is_thread={is_thread}; restored {tls:#x}"
        );
    }
    true
}

interrupt_stub!(divide_error_stub, 0, no_error_code);
interrupt_stub!(timer_irq_stub, 32, no_error_code);
interrupt_stub!(debug_stub, 1, no_error_code);
interrupt_stub!(nmi_stub, 2, no_error_code);
interrupt_stub!(breakpoint_stub, 3, no_error_code);
interrupt_stub!(double_fault_stub, 8, has_error_code);
interrupt_stub!(general_protection_fault_stub, 13, has_error_code);
interrupt_stub!(page_fault_stub, 14, has_error_code);

interrupt_stub!(exception_stub4, 4, no_error_code);
interrupt_stub!(exception_stub5, 5, no_error_code);
interrupt_stub!(exception_stub6, 6, no_error_code);
interrupt_stub!(exception_stub7, 7, no_error_code);
interrupt_stub!(exception_stub9, 9, no_error_code);
interrupt_stub!(exception_stub10, 10, has_error_code);
interrupt_stub!(exception_stub11, 11, has_error_code);
interrupt_stub!(exception_stub12, 12, has_error_code);
interrupt_stub!(exception_stub15, 15, no_error_code);
interrupt_stub!(exception_stub16, 16, no_error_code);
interrupt_stub!(exception_stub17, 17, has_error_code);
interrupt_stub!(exception_stub18, 18, no_error_code);
interrupt_stub!(exception_stub19, 19, no_error_code);
interrupt_stub!(exception_stub20, 20, no_error_code);
interrupt_stub!(exception_stub21, 21, has_error_code);
interrupt_stub!(exception_stub22, 22, no_error_code);
interrupt_stub!(exception_stub23, 23, no_error_code);
interrupt_stub!(exception_stub24, 24, no_error_code);
interrupt_stub!(exception_stub25, 25, no_error_code);
interrupt_stub!(exception_stub26, 26, no_error_code);
interrupt_stub!(exception_stub27, 27, no_error_code);
interrupt_stub!(exception_stub28, 28, no_error_code);
interrupt_stub!(exception_stub29, 29, has_error_code);
interrupt_stub!(exception_stub30, 30, has_error_code);
interrupt_stub!(exception_stub31, 31, no_error_code);

// stub generic buat semua vector yang belum di-handle spesifik.
// nama fungsinya: irq33, irq34, ..., irq254
interrupt_stub!(irq33, 33, no_error_code);
interrupt_stub!(irq34, 34, no_error_code);
interrupt_stub!(irq35, 35, no_error_code);
interrupt_stub!(irq36, 36, no_error_code);
interrupt_stub!(irq37, 37, no_error_code);
interrupt_stub!(irq38, 38, no_error_code);
interrupt_stub!(irq39, 39, no_error_code);
interrupt_stub!(irq40, 40, no_error_code);
interrupt_stub!(irq41, 41, no_error_code);
interrupt_stub!(irq42, 42, no_error_code);
interrupt_stub!(irq43, 43, no_error_code);
interrupt_stub!(irq44, 44, no_error_code);
interrupt_stub!(irq45, 45, no_error_code);
interrupt_stub!(irq46, 46, no_error_code);
interrupt_stub!(irq47, 47, no_error_code);
interrupt_stub!(irq48, 48, no_error_code);
interrupt_stub!(irq49, 49, no_error_code);
interrupt_stub!(irq50, 50, no_error_code);
interrupt_stub!(irq51, 51, no_error_code);
interrupt_stub!(irq52, 52, no_error_code);
interrupt_stub!(irq53, 53, no_error_code);
interrupt_stub!(irq54, 54, no_error_code);
interrupt_stub!(irq55, 55, no_error_code);
interrupt_stub!(irq56, 56, no_error_code);
interrupt_stub!(irq57, 57, no_error_code);
interrupt_stub!(irq58, 58, no_error_code);
interrupt_stub!(irq59, 59, no_error_code);
interrupt_stub!(irq60, 60, no_error_code);
interrupt_stub!(irq61, 61, no_error_code);
interrupt_stub!(irq62, 62, no_error_code);
interrupt_stub!(irq63, 63, no_error_code);
interrupt_stub!(irq64, 64, no_error_code);
interrupt_stub!(irq65, 65, no_error_code);
interrupt_stub!(irq66, 66, no_error_code);
interrupt_stub!(irq67, 67, no_error_code);
interrupt_stub!(irq68, 68, no_error_code);
interrupt_stub!(irq69, 69, no_error_code);
interrupt_stub!(irq70, 70, no_error_code);
interrupt_stub!(irq71, 71, no_error_code);
interrupt_stub!(irq72, 72, no_error_code);
interrupt_stub!(irq73, 73, no_error_code);
interrupt_stub!(irq74, 74, no_error_code);
interrupt_stub!(irq75, 75, no_error_code);
interrupt_stub!(irq76, 76, no_error_code);
interrupt_stub!(irq77, 77, no_error_code);
interrupt_stub!(irq78, 78, no_error_code);
interrupt_stub!(irq79, 79, no_error_code);
interrupt_stub!(irq80, 80, no_error_code);
interrupt_stub!(irq81, 81, no_error_code);
interrupt_stub!(irq82, 82, no_error_code);
interrupt_stub!(irq83, 83, no_error_code);
interrupt_stub!(irq84, 84, no_error_code);
interrupt_stub!(irq85, 85, no_error_code);
interrupt_stub!(irq86, 86, no_error_code);
interrupt_stub!(irq87, 87, no_error_code);
interrupt_stub!(irq88, 88, no_error_code);
interrupt_stub!(irq89, 89, no_error_code);
interrupt_stub!(irq90, 90, no_error_code);
interrupt_stub!(irq91, 91, no_error_code);
interrupt_stub!(irq92, 92, no_error_code);
interrupt_stub!(irq93, 93, no_error_code);
interrupt_stub!(irq94, 94, no_error_code);
interrupt_stub!(irq95, 95, no_error_code);
interrupt_stub!(irq96, 96, no_error_code);
interrupt_stub!(irq97, 97, no_error_code);
interrupt_stub!(irq98, 98, no_error_code);
interrupt_stub!(irq99, 99, no_error_code);
interrupt_stub!(irq100, 100, no_error_code);
interrupt_stub!(irq101, 101, no_error_code);
interrupt_stub!(irq102, 102, no_error_code);
interrupt_stub!(irq103, 103, no_error_code);
interrupt_stub!(irq104, 104, no_error_code);
interrupt_stub!(irq105, 105, no_error_code);
interrupt_stub!(irq106, 106, no_error_code);
interrupt_stub!(irq107, 107, no_error_code);
interrupt_stub!(irq108, 108, no_error_code);
interrupt_stub!(irq109, 109, no_error_code);
interrupt_stub!(irq110, 110, no_error_code);
interrupt_stub!(irq111, 111, no_error_code);
interrupt_stub!(irq112, 112, no_error_code);
interrupt_stub!(irq113, 113, no_error_code);
interrupt_stub!(irq114, 114, no_error_code);
interrupt_stub!(irq115, 115, no_error_code);
interrupt_stub!(irq116, 116, no_error_code);
interrupt_stub!(irq117, 117, no_error_code);
interrupt_stub!(irq118, 118, no_error_code);
interrupt_stub!(irq119, 119, no_error_code);
interrupt_stub!(irq120, 120, no_error_code);
interrupt_stub!(irq121, 121, no_error_code);
interrupt_stub!(irq122, 122, no_error_code);
interrupt_stub!(irq123, 123, no_error_code);
interrupt_stub!(irq124, 124, no_error_code);
interrupt_stub!(irq125, 125, no_error_code);
interrupt_stub!(irq126, 126, no_error_code);
interrupt_stub!(irq127, 127, no_error_code);
interrupt_stub!(irq128, 128, no_error_code);
interrupt_stub!(irq129, 129, no_error_code);
interrupt_stub!(irq130, 130, no_error_code);
interrupt_stub!(irq131, 131, no_error_code);
interrupt_stub!(irq132, 132, no_error_code);
interrupt_stub!(irq133, 133, no_error_code);
interrupt_stub!(irq134, 134, no_error_code);
interrupt_stub!(irq135, 135, no_error_code);
interrupt_stub!(irq136, 136, no_error_code);
interrupt_stub!(irq137, 137, no_error_code);
interrupt_stub!(irq138, 138, no_error_code);
interrupt_stub!(irq139, 139, no_error_code);
interrupt_stub!(irq140, 140, no_error_code);
interrupt_stub!(irq141, 141, no_error_code);
interrupt_stub!(irq142, 142, no_error_code);
interrupt_stub!(irq143, 143, no_error_code);
interrupt_stub!(irq144, 144, no_error_code);
interrupt_stub!(irq145, 145, no_error_code);
interrupt_stub!(irq146, 146, no_error_code);
interrupt_stub!(irq147, 147, no_error_code);
interrupt_stub!(irq148, 148, no_error_code);
interrupt_stub!(irq149, 149, no_error_code);
interrupt_stub!(irq150, 150, no_error_code);
interrupt_stub!(irq151, 151, no_error_code);
interrupt_stub!(irq152, 152, no_error_code);
interrupt_stub!(irq153, 153, no_error_code);
interrupt_stub!(irq154, 154, no_error_code);
interrupt_stub!(irq155, 155, no_error_code);
interrupt_stub!(irq156, 156, no_error_code);
interrupt_stub!(irq157, 157, no_error_code);
interrupt_stub!(irq158, 158, no_error_code);
interrupt_stub!(irq159, 159, no_error_code);
interrupt_stub!(irq160, 160, no_error_code);
interrupt_stub!(irq161, 161, no_error_code);
interrupt_stub!(irq162, 162, no_error_code);
interrupt_stub!(irq163, 163, no_error_code);
interrupt_stub!(irq164, 164, no_error_code);
interrupt_stub!(irq165, 165, no_error_code);
interrupt_stub!(irq166, 166, no_error_code);
interrupt_stub!(irq167, 167, no_error_code);
interrupt_stub!(irq168, 168, no_error_code);
interrupt_stub!(irq169, 169, no_error_code);
interrupt_stub!(irq170, 170, no_error_code);
interrupt_stub!(irq171, 171, no_error_code);
interrupt_stub!(irq172, 172, no_error_code);
interrupt_stub!(irq173, 173, no_error_code);
interrupt_stub!(irq174, 174, no_error_code);
interrupt_stub!(irq175, 175, no_error_code);
interrupt_stub!(irq176, 176, no_error_code);
interrupt_stub!(irq177, 177, no_error_code);
interrupt_stub!(irq178, 178, no_error_code);
interrupt_stub!(irq179, 179, no_error_code);
interrupt_stub!(irq180, 180, no_error_code);
interrupt_stub!(irq181, 181, no_error_code);
interrupt_stub!(irq182, 182, no_error_code);
interrupt_stub!(irq183, 183, no_error_code);
interrupt_stub!(irq184, 184, no_error_code);
interrupt_stub!(irq185, 185, no_error_code);
interrupt_stub!(irq186, 186, no_error_code);
interrupt_stub!(irq187, 187, no_error_code);
interrupt_stub!(irq188, 188, no_error_code);
interrupt_stub!(irq189, 189, no_error_code);
interrupt_stub!(irq190, 190, no_error_code);
interrupt_stub!(irq191, 191, no_error_code);
interrupt_stub!(irq192, 192, no_error_code);
interrupt_stub!(irq193, 193, no_error_code);
interrupt_stub!(irq194, 194, no_error_code);
interrupt_stub!(irq195, 195, no_error_code);
interrupt_stub!(irq196, 196, no_error_code);
interrupt_stub!(irq197, 197, no_error_code);
interrupt_stub!(irq198, 198, no_error_code);
interrupt_stub!(irq199, 199, no_error_code);
interrupt_stub!(irq200, 200, no_error_code);
interrupt_stub!(irq201, 201, no_error_code);
interrupt_stub!(irq202, 202, no_error_code);
interrupt_stub!(irq203, 203, no_error_code);
interrupt_stub!(irq204, 204, no_error_code);
interrupt_stub!(irq205, 205, no_error_code);
interrupt_stub!(irq206, 206, no_error_code);
interrupt_stub!(irq207, 207, no_error_code);
interrupt_stub!(irq208, 208, no_error_code);
interrupt_stub!(irq209, 209, no_error_code);
interrupt_stub!(irq210, 210, no_error_code);
interrupt_stub!(irq211, 211, no_error_code);
interrupt_stub!(irq212, 212, no_error_code);
interrupt_stub!(irq213, 213, no_error_code);
interrupt_stub!(irq214, 214, no_error_code);
interrupt_stub!(irq215, 215, no_error_code);
interrupt_stub!(irq216, 216, no_error_code);
interrupt_stub!(irq217, 217, no_error_code);
interrupt_stub!(irq218, 218, no_error_code);
interrupt_stub!(irq219, 219, no_error_code);
interrupt_stub!(irq220, 220, no_error_code);
interrupt_stub!(irq221, 221, no_error_code);
interrupt_stub!(irq222, 222, no_error_code);
interrupt_stub!(irq223, 223, no_error_code);
interrupt_stub!(irq224, 224, no_error_code);
interrupt_stub!(irq225, 225, no_error_code);
interrupt_stub!(irq226, 226, no_error_code);
interrupt_stub!(irq227, 227, no_error_code);
interrupt_stub!(irq228, 228, no_error_code);
interrupt_stub!(irq229, 229, no_error_code);
interrupt_stub!(irq230, 230, no_error_code);
interrupt_stub!(irq231, 231, no_error_code);
interrupt_stub!(irq232, 232, no_error_code);
interrupt_stub!(irq233, 233, no_error_code);
interrupt_stub!(irq234, 234, no_error_code);
interrupt_stub!(irq235, 235, no_error_code);
interrupt_stub!(irq236, 236, no_error_code);
interrupt_stub!(irq237, 237, no_error_code);
interrupt_stub!(irq238, 238, no_error_code);
interrupt_stub!(irq239, 239, no_error_code);
interrupt_stub!(irq240, 240, no_error_code);
interrupt_stub!(irq241, 241, no_error_code);
interrupt_stub!(irq242, 242, no_error_code);
interrupt_stub!(irq243, 243, no_error_code);
interrupt_stub!(irq244, 244, no_error_code);
interrupt_stub!(irq245, 245, no_error_code);
interrupt_stub!(irq246, 246, no_error_code);
interrupt_stub!(irq247, 247, no_error_code);
interrupt_stub!(irq248, 248, no_error_code);
interrupt_stub!(irq249, 249, no_error_code);
interrupt_stub!(irq250, 250, no_error_code);
interrupt_stub!(irq251, 251, no_error_code);
interrupt_stub!(irq252, 252, no_error_code);
interrupt_stub!(irq253, 253, no_error_code);
interrupt_stub!(irq254, 254, no_error_code);

interrupt_stub!(xhci_irq_stub, 44, no_error_code);
interrupt_stub!(qca9377_irq_stub, 45, no_error_code);
interrupt_stub!(spurious_interrupt_stub, 255, no_error_code);
interrupt_stub!(syscall_stub, 128, no_error_code);

#[cfg(test)]
mod tests {
    use super::{InterruptFrame, InterruptStackFrame};

    #[test]
    fn interrupt_frame_matches_the_assembly_save_layout() {
        assert_eq!(core::mem::offset_of!(InterruptFrame, vector), 120);
        assert_eq!(core::mem::offset_of!(InterruptFrame, stack_frame), 136);
        assert_eq!(
            core::mem::size_of::<InterruptFrame>(),
            15 * core::mem::size_of::<u64>()
                + 2 * core::mem::size_of::<u64>()
                + core::mem::size_of::<InterruptStackFrame>()
        );
    }
}
