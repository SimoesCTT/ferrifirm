#![no_std]
#![no_main]

mod sec;
mod pei;
mod dxe;
mod interrupts;

use core::arch::asm;
use core::panic::PanicInfo;

use ferrifirm_diagnostics::{write_panic_report, ByteSink, PanicLocation};

#[no_mangle]
pub extern "C" fn sec_main() -> ! {
    // Load the exception IDT first, so a CPU exception anywhere in SEC,
    // PEI or DXE prints a register dump instead of triple-faulting.
    crate::interrupts::install_exception_handlers();

    unsafe {
        for &byte in b"FERRIFIRM: RUST SEC INITIALIZED\r\n" {
            asm!(
                "out dx, al",
                in("dx") 0xE9u16,
                in("al") byte,
                options(nomem, nostack, preserves_flags)
            );
        }
    }

    crate::pei::pei_main();
}

/// QEMU debug console (port 0xE9), the firmware's diagnostic output.
pub(crate) struct DebugConsole;

impl ByteSink for DebugConsole {
    fn write_byte(&mut self, byte: u8) {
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

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // Report before halting: a silent halt is indistinguishable from a
    // hang. The report is allocation-free and length-bounded (see the
    // ferrifirm-diagnostics subcrate), so it is safe to run here.
    let location = info.location().map(|location| PanicLocation {
        file: location.file(),
        line: location.line(),
        column: location.column(),
    });
    write_panic_report(&mut DebugConsole, Some(&info.message()), location);

    loop {
        unsafe {
            asm!("cli", "hlt", options(nomem, nostack));
        }
    }
}
