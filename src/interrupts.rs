//! CPU exception handling: an IDT for vectors 0-31 whose handlers dump
//! the vector, error code, fault address and all general registers to the
//! debug console, then halt.
//!
//! Before this module the firmware never loaded an IDT, so the first CPU
//! exception (divide error, invalid opcode, page fault, ...) triple-faulted
//! and reset the machine with no diagnostic at all. Exceptions are still
//! fatal — there is no recovery, no interrupt-driven driver model and no
//! external-interrupt handling yet — but they are now reported instead of
//! silently resetting.
//!
//! The IDT itself lives in a fixed page of early RAM just below the PEI
//! HOB list, following the same fixed-early-address convention as the HOB
//! list (0x90000), page tables (0x100000) and BSP stack (0x110000). It
//! cannot be a Rust `static`: firmware sections link into the ROM window,
//! so a static would not be writable. Replacing these fixed addresses with
//! placement driven by memory discovery remains an open gap.
//!
//! There is no TSS, so gates use IST index 0 and handlers run on the
//! interrupted stack. An exception caused by a corrupt stack pointer (for
//! example a stack-segment fault) may therefore still escalate to a double
//! or triple fault before anything can be printed.

use core::arch::{asm, global_asm};
use core::ptr;

use ferrifirm_diagnostics::{
    encode_idt_entry, exception_has_error_code, write_exception_report, ExceptionFrame,
    GeneralRegisters,
};

use crate::DebugConsole;

/// Early-RAM page holding the IDT, immediately below the PEI HOB list at
/// 0x90000. Only the first 32 entries (512 bytes) are populated.
const IDT_BASE: usize = 0x8F000;
/// CPU exception vectors 0-31. External interrupts are not enabled.
const IDT_ENTRIES: usize = 32;
/// The 64-bit code segment from the boot GDT in `sec.rs`.
const CODE_SELECTOR: u16 = 0x18;

/// Stack layout built by the assembly stubs below, from low to high
/// addresses: the saved general registers, the vector number, the error
/// code (real, or a dummy zero the stub pushed for vectors where the CPU
/// pushes none), then the frame the CPU itself pushed.
#[repr(C)]
pub(crate) struct InterruptStackFrame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rbp: u64,
    rdi: u64,
    rsi: u64,
    rdx: u64,
    rcx: u64,
    rbx: u64,
    rax: u64,
    vector: u64,
    error_code: u64,
    instruction_pointer: u64,
    code_segment: u64,
    flags: u64,
    stack_pointer: u64,
    stack_segment: u64,
}

// The assembly stubs and this struct must agree exactly; check the layout
// at compile time rather than discovering a mismatch in a register dump.
const _: () = {
    assert!(core::mem::size_of::<InterruptStackFrame>() == 22 * 8);
    assert!(core::mem::offset_of!(InterruptStackFrame, r15) == 0);
    assert!(core::mem::offset_of!(InterruptStackFrame, rax) == 14 * 8);
    assert!(core::mem::offset_of!(InterruptStackFrame, vector) == 15 * 8);
    assert!(core::mem::offset_of!(InterruptStackFrame, error_code) == 16 * 8);
    assert!(core::mem::offset_of!(InterruptStackFrame, instruction_pointer) == 17 * 8);
    assert!(core::mem::offset_of!(InterruptStackFrame, stack_segment) == 21 * 8);
};

extern "C" {
    fn ferrifirm_exc_0();
    fn ferrifirm_exc_1();
    fn ferrifirm_exc_2();
    fn ferrifirm_exc_3();
    fn ferrifirm_exc_4();
    fn ferrifirm_exc_5();
    fn ferrifirm_exc_6();
    fn ferrifirm_exc_7();
    fn ferrifirm_exc_8();
    fn ferrifirm_exc_9();
    fn ferrifirm_exc_10();
    fn ferrifirm_exc_11();
    fn ferrifirm_exc_12();
    fn ferrifirm_exc_13();
    fn ferrifirm_exc_14();
    fn ferrifirm_exc_15();
    fn ferrifirm_exc_16();
    fn ferrifirm_exc_17();
    fn ferrifirm_exc_18();
    fn ferrifirm_exc_19();
    fn ferrifirm_exc_20();
    fn ferrifirm_exc_21();
    fn ferrifirm_exc_22();
    fn ferrifirm_exc_23();
    fn ferrifirm_exc_24();
    fn ferrifirm_exc_25();
    fn ferrifirm_exc_26();
    fn ferrifirm_exc_27();
    fn ferrifirm_exc_28();
    fn ferrifirm_exc_29();
    fn ferrifirm_exc_30();
    fn ferrifirm_exc_31();
}

/// Entry stubs, one per vector, in vector order. Which of them push a
/// dummy error code must match `exception_has_error_code` in the
/// diagnostics crate (vectors 8, 10, 11, 12, 13, 14, 17, 21, 29, 30 get a
/// real error code from the CPU).
const HANDLERS: [unsafe extern "C" fn(); IDT_ENTRIES] = [
    ferrifirm_exc_0,
    ferrifirm_exc_1,
    ferrifirm_exc_2,
    ferrifirm_exc_3,
    ferrifirm_exc_4,
    ferrifirm_exc_5,
    ferrifirm_exc_6,
    ferrifirm_exc_7,
    ferrifirm_exc_8,
    ferrifirm_exc_9,
    ferrifirm_exc_10,
    ferrifirm_exc_11,
    ferrifirm_exc_12,
    ferrifirm_exc_13,
    ferrifirm_exc_14,
    ferrifirm_exc_15,
    ferrifirm_exc_16,
    ferrifirm_exc_17,
    ferrifirm_exc_18,
    ferrifirm_exc_19,
    ferrifirm_exc_20,
    ferrifirm_exc_21,
    ferrifirm_exc_22,
    ferrifirm_exc_23,
    ferrifirm_exc_24,
    ferrifirm_exc_25,
    ferrifirm_exc_26,
    ferrifirm_exc_27,
    ferrifirm_exc_28,
    ferrifirm_exc_29,
    ferrifirm_exc_30,
    ferrifirm_exc_31,
];

#[repr(C, packed)]
struct IdtPointer {
    limit: u16,
    base: u64,
}

/// Build the IDT in early RAM and load it. Called once from SEC before PEI
/// runs, so exceptions in PEI and DXE are reported too. Interrupts stay
/// masked (`cli` at entry, never `sti`); this only changes what happens
/// when the CPU itself raises an exception.
pub fn install_exception_handlers() {
    for (vector, handler) in HANDLERS.iter().enumerate() {
        let entry = encode_idt_entry(*handler as usize as u64, CODE_SELECTOR);
        unsafe {
            ptr::copy_nonoverlapping(
                entry.as_ptr(),
                (IDT_BASE + vector * entry.len()) as *mut u8,
                entry.len(),
            );
        }
    }

    let idt_pointer = IdtPointer {
        limit: (IDT_ENTRIES * 16 - 1) as u16,
        base: IDT_BASE as u64,
    };
    unsafe {
        asm!(
            "lidt [{}]",
            in(reg) &idt_pointer,
            options(nostack, preserves_flags)
        );
    }
}

/// Called by the assembly stubs with a pointer to the saved frame. Prints
/// the register dump and halts; it never returns, so the stubs need no
/// register-restore or `iretq` path.
#[no_mangle]
pub(crate) extern "C" fn ferrifirm_exception_handler(frame: *const InterruptStackFrame) -> ! {
    // The interrupt gate already cleared IF; make the halt state explicit
    // in case this is ever reached through a trap gate instead.
    unsafe {
        asm!("cli", options(nomem, nostack, preserves_flags));
    }

    let frame = unsafe { &*frame };
    let vector = frame.vector as u8;

    // CR2 holds the faulting linear address only for a page fault; for
    // every other vector it is stale state and is not reported.
    let fault_address = if vector == 14 {
        let cr2: u64;
        unsafe {
            asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
        }
        Some(cr2)
    } else {
        None
    };

    let report = ExceptionFrame {
        vector,
        error_code: if exception_has_error_code(vector) {
            Some(frame.error_code)
        } else {
            None
        },
        fault_address,
        instruction_pointer: frame.instruction_pointer,
        code_segment: frame.code_segment,
        flags: frame.flags,
        stack_pointer: frame.stack_pointer,
        stack_segment: frame.stack_segment,
        registers: GeneralRegisters {
            rax: frame.rax,
            rbx: frame.rbx,
            rcx: frame.rcx,
            rdx: frame.rdx,
            rsi: frame.rsi,
            rdi: frame.rdi,
            rbp: frame.rbp,
            r8: frame.r8,
            r9: frame.r9,
            r10: frame.r10,
            r11: frame.r11,
            r12: frame.r12,
            r13: frame.r13,
            r14: frame.r14,
            r15: frame.r15,
        },
    };
    write_exception_report(&mut DebugConsole, &report);

    loop {
        unsafe {
            asm!("cli", "hlt", options(nomem, nostack));
        }
    }
}

global_asm!(
    r#"
.section .text,"ax"
.code64

/*
 * One entry stub per exception vector. Vectors where the CPU pushes no
 * error code push a dummy zero first, then every stub pushes its vector
 * number, so the common path always sees (from the top of stack):
 * vector, error code, then the CPU-pushed rip/cs/rflags/rsp/ss.
 * The has_error flags must match exception_has_error_code() in the
 * ferrifirm-diagnostics crate.
 */
.macro EXC_ENTRY vector, has_error
.global ferrifirm_exc_\vector
ferrifirm_exc_\vector:
    .if \has_error == 0
    push 0
    .endif
    push \vector
    jmp ferrifirm_exc_common
.endm

EXC_ENTRY 0, 0
EXC_ENTRY 1, 0
EXC_ENTRY 2, 0
EXC_ENTRY 3, 0
EXC_ENTRY 4, 0
EXC_ENTRY 5, 0
EXC_ENTRY 6, 0
EXC_ENTRY 7, 0
EXC_ENTRY 8, 1
EXC_ENTRY 9, 0
EXC_ENTRY 10, 1
EXC_ENTRY 11, 1
EXC_ENTRY 12, 1
EXC_ENTRY 13, 1
EXC_ENTRY 14, 1
EXC_ENTRY 15, 0
EXC_ENTRY 16, 0
EXC_ENTRY 17, 1
EXC_ENTRY 18, 0
EXC_ENTRY 19, 0
EXC_ENTRY 20, 0
EXC_ENTRY 21, 1
EXC_ENTRY 22, 0
EXC_ENTRY 23, 0
EXC_ENTRY 24, 0
EXC_ENTRY 25, 0
EXC_ENTRY 26, 0
EXC_ENTRY 27, 0
EXC_ENTRY 28, 0
EXC_ENTRY 29, 1
EXC_ENTRY 30, 1
EXC_ENTRY 31, 0

ferrifirm_exc_common:
    /* Save every general register the dump reports (rsp is in the
       CPU-pushed frame). Push order is the reverse of the
       InterruptStackFrame layout in interrupts.rs. */
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    /* The frame pointer is the first argument. Align the stack for the
       call; the handler never returns, so the frame above the aligned
       stack pointer is never overwritten by the handler's own frames. */
    mov rdi, rsp
    and rsp, -16
    call ferrifirm_exception_handler

    /* Unreachable: the handler halts. */
1:
    cli
    hlt
    jmp 1b
"#
);
