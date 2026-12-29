//! Allocation-free, bounded panic and CPU-exception diagnostics for
//! FerriFirm.
//!
//! The firmware panic handler used to halt silently, so a panic anywhere in
//! SEC, PEI or DXE was indistinguishable from a hang. This crate formats a
//! panic report — message plus source location — for any byte sink (the
//! firmware writes to the QEMU debug console port), with three guarantees
//! that matter in a panic handler:
//!
//! * no allocation and no formatting machinery beyond `core::fmt`,
//! * the message and file path are length-capped, so a pathological panic
//!   payload cannot flood the console or loop forever, and
//! * non-printable bytes are replaced with `.`, so a panic message cannot
//!   inject terminal escape sequences or forge extra log lines.
//!
//! It also formats a CPU exception report — vector, error code, fault
//! address (CR2 for a page fault) and a full general-register dump — and
//! encodes 64-bit IDT gate descriptors, so the firmware's exception path
//! (which previously had no IDT at all, and so triple-faulted) shares the
//! same host-tested formatting. Register values are fixed-width hex and
//! every length is bounded by construction, so the exception report cannot
//! allocate, panic or loop either.
//!
//! It is a separate `no_std` subcrate, like `ferrifirm-allocator`, so the
//! formatting logic is unit-tested on the host.

#![no_std]

use core::fmt::{self, Display, Write as _};

/// Maximum panic-message bytes emitted before truncation.
pub const MAX_MESSAGE_BYTES: usize = 256;
/// Maximum source-file path bytes emitted before truncation.
pub const MAX_FILE_BYTES: usize = 128;

/// A destination for diagnostic bytes, e.g. the debug console port.
pub trait ByteSink {
    fn write_byte(&mut self, byte: u8);

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_byte(byte);
        }
    }
}

/// Source location of a panic, mirroring `core::panic::Location`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanicLocation<'a> {
    pub file: &'a str,
    pub line: u32,
    pub column: u32,
}

/// A `core::fmt::Write` adapter that forwards at most `budget` sanitized
/// bytes to a sink and remembers whether anything was dropped.
///
/// Sanitizing happens per byte: printable ASCII and tab pass through,
/// everything else (including the bytes of multi-byte UTF-8, CR and LF)
/// becomes `.`. That keeps one panic report on its own lines.
struct BoundedWriter<'a, S: ByteSink> {
    sink: &'a mut S,
    budget: usize,
    written: usize,
    truncated: bool,
}

impl<'a, S: ByteSink> BoundedWriter<'a, S> {
    fn new(sink: &'a mut S, budget: usize) -> Self {
        Self {
            sink,
            budget,
            written: 0,
            truncated: false,
        }
    }

    fn finish(self) {
        if self.truncated {
            self.sink.write_bytes(b"...");
        }
    }
}

impl<S: ByteSink> fmt::Write for BoundedWriter<'_, S> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for &byte in text.as_bytes() {
            if self.written >= self.budget {
                self.truncated = true;
                // Keep consuming input so the caller's formatting completes
                // normally; the bytes are simply not emitted.
                continue;
            }
            let clean = if byte == b'\t' || (0x20..0x7f).contains(&byte) {
                byte
            } else {
                b'.'
            };
            self.sink.write_byte(clean);
            self.written += 1;
        }
        Ok(())
    }
}

fn write_u32<S: ByteSink>(sink: &mut S, mut value: u32) {
    // u32::MAX is 10 digits; format into a fixed buffer, no allocation.
    let mut digits = [0u8; 10];
    let mut count = 0usize;
    loop {
        digits[count] = b'0' + (value % 10) as u8;
        count += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    while count > 0 {
        count -= 1;
        sink.write_byte(digits[count]);
    }
}

/// Write a complete panic report to `sink`:
///
/// ```text
/// FERRIFIRM PANIC: <message>
///   at <file>:<line>:<column>
/// FERRIFIRM: HALTED
/// ```
///
/// The `at ...` line is omitted when `location` is `None`. A missing or
/// empty message still produces the header and halt lines, so a panic is
/// never silent. This function cannot panic: all writes are infallible and
/// all lengths are bounded.
pub fn write_panic_report<S: ByteSink>(
    sink: &mut S,
    message: Option<&dyn Display>,
    location: Option<PanicLocation<'_>>,
) {
    sink.write_bytes(b"\r\nFERRIFIRM PANIC");
    if let Some(message) = message {
        sink.write_bytes(b": ");
        let mut writer = BoundedWriter::new(sink, MAX_MESSAGE_BYTES);
        // BoundedWriter never errors; ignore the result rather than risk a
        // second panic inside the panic handler.
        let _ = write!(writer, "{}", message);
        writer.finish();
    }
    sink.write_bytes(b"\r\n");

    if let Some(location) = location {
        sink.write_bytes(b"  at ");
        let mut writer = BoundedWriter::new(sink, MAX_FILE_BYTES);
        let _ = writer.write_str(location.file);
        writer.finish();
        sink.write_byte(b':');
        write_u32(sink, location.line);
        sink.write_byte(b':');
        write_u32(sink, location.column);
        sink.write_bytes(b"\r\n");
    }

    sink.write_bytes(b"FERRIFIRM: HALTED\r\n");
}

/// Type/attribute byte for a present, ring-0, 64-bit interrupt gate
/// (P=1, DPL=0, type=0xE). An interrupt gate clears IF on entry, so the
/// dump cannot be re-entered by a maskable interrupt.
pub const IDT_INTERRUPT_GATE: u8 = 0x8E;

/// Encode one 64-bit IDT gate descriptor for `handler` in code segment
/// `selector`, with IST index 0 (the interrupted stack is used; FerriFirm
/// has no TSS yet, so there is no separate exception stack).
///
/// Layout (Intel SDM, 64-bit IDT gate): offset[15:0], selector, IST,
/// type/attributes, offset[31:16], offset[63:32], reserved. Keeping the
/// encoding here means the byte layout is host-tested instead of being
/// assembled unchecked in the firmware.
pub fn encode_idt_entry(handler: u64, selector: u16) -> [u8; 16] {
    let mut entry = [0u8; 16];
    entry[0..2].copy_from_slice(&(handler as u16).to_le_bytes());
    entry[2..4].copy_from_slice(&selector.to_le_bytes());
    entry[4] = 0; // IST index: use the current stack.
    entry[5] = IDT_INTERRUPT_GATE;
    entry[6..8].copy_from_slice(&((handler >> 16) as u16).to_le_bytes());
    entry[8..12].copy_from_slice(&((handler >> 32) as u32).to_le_bytes());
    // entry[12..16] is reserved and must be zero.
    entry
}

/// Human-readable name for a CPU exception vector (0-31). Vectors above 31
/// are external interrupts, which FerriFirm does not enable yet; they are
/// still named rather than printing an empty string.
pub fn exception_name(vector: u8) -> &'static str {
    match vector {
        0 => "divide error",
        1 => "debug",
        2 => "non-maskable interrupt",
        3 => "breakpoint",
        4 => "overflow",
        5 => "bound range exceeded",
        6 => "invalid opcode",
        7 => "device not available",
        8 => "double fault",
        9 => "coprocessor segment overrun",
        10 => "invalid TSS",
        11 => "segment not present",
        12 => "stack-segment fault",
        13 => "general protection fault",
        14 => "page fault",
        15 => "reserved",
        16 => "x87 floating-point error",
        17 => "alignment check",
        18 => "machine check",
        19 => "SIMD floating-point error",
        20 => "virtualization error",
        21 => "control protection error",
        28 => "hypervisor injection error",
        29 => "VMM communication error",
        30 => "security error",
        22..=27 | 31 => "reserved",
        _ => "external interrupt",
    }
}

/// Whether the CPU pushes an error code for this exception vector. The
/// firmware stubs push a dummy zero for the others so every handler sees
/// the same stack layout; this table decides whether that slot is a real
/// error code (which may legitimately be zero) or the dummy.
pub fn exception_has_error_code(vector: u8) -> bool {
    matches!(vector, 8 | 10 | 11 | 12 | 13 | 14 | 17 | 21 | 29 | 30)
}

/// General-purpose registers at the point of the exception, excluding
/// `rsp`, which the CPU itself pushes and which is reported separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GeneralRegisters {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
}

/// Everything the exception report prints. `error_code` is `None` for
/// vectors where the CPU pushes none, and `fault_address` is `Some(cr2)`
/// only for a page fault, where CR2 holds the faulting linear address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExceptionFrame {
    pub vector: u8,
    pub error_code: Option<u64>,
    pub fault_address: Option<u64>,
    pub instruction_pointer: u64,
    pub code_segment: u64,
    pub flags: u64,
    pub stack_pointer: u64,
    pub stack_segment: u64,
    pub registers: GeneralRegisters,
}

fn write_hex_u64<S: ByteSink>(sink: &mut S, value: u64) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    sink.write_bytes(b"0x");
    for shift in (0..16).rev() {
        sink.write_byte(HEX[((value >> (shift * 4)) & 0xF) as usize]);
    }
}

fn write_named_hex<S: ByteSink>(sink: &mut S, name: &[u8], value: u64) {
    sink.write_bytes(name);
    sink.write_byte(b'=');
    write_hex_u64(sink, value);
}

/// Write a complete CPU exception report to `sink`:
///
/// ```text
/// FERRIFIRM EXCEPTION #14 page fault
///   error=0x0000000000000002 cr2=0x0000000100000000
///   rip=0x... cs=0x... rflags=0x...
///   rsp=0x... ss=0x...
///   rax=0x... rbx=0x... rcx=0x... rdx=0x...
///   rsi=0x... rdi=0x... rbp=0x... r8=0x...
///   r9=0x... r10=0x... r11=0x... r12=0x...
///   r13=0x... r14=0x... r15=0x...
/// FERRIFIRM: HALTED
/// ```
///
/// The `error=`/`cr2=` line appears only when at least one of them is
/// present. All values are fixed-width, so the report length is bounded
/// and this function cannot panic.
pub fn write_exception_report<S: ByteSink>(sink: &mut S, frame: &ExceptionFrame) {
    sink.write_bytes(b"\r\nFERRIFIRM EXCEPTION #");
    write_u32(sink, u32::from(frame.vector));
    sink.write_byte(b' ');
    sink.write_bytes(exception_name(frame.vector).as_bytes());
    sink.write_bytes(b"\r\n");

    if frame.error_code.is_some() || frame.fault_address.is_some() {
        sink.write_bytes(b"  ");
        if let Some(error_code) = frame.error_code {
            write_named_hex(sink, b"error", error_code);
        }
        if let Some(fault_address) = frame.fault_address {
            if frame.error_code.is_some() {
                sink.write_byte(b' ');
            }
            write_named_hex(sink, b"cr2", fault_address);
        }
        sink.write_bytes(b"\r\n");
    }

    let r = &frame.registers;
    sink.write_bytes(b"  ");
    write_named_hex(sink, b"rip", frame.instruction_pointer);
    sink.write_byte(b' ');
    write_named_hex(sink, b"cs", frame.code_segment);
    sink.write_byte(b' ');
    write_named_hex(sink, b"rflags", frame.flags);
    sink.write_bytes(b"\r\n  ");
    write_named_hex(sink, b"rsp", frame.stack_pointer);
    sink.write_byte(b' ');
    write_named_hex(sink, b"ss", frame.stack_segment);

    let rows: [(&[u8], u64); 15] = [
        (b"rax", r.rax),
        (b"rbx", r.rbx),
        (b"rcx", r.rcx),
        (b"rdx", r.rdx),
        (b"rsi", r.rsi),
        (b"rdi", r.rdi),
        (b"rbp", r.rbp),
        (b"r8", r.r8),
        (b"r9", r.r9),
        (b"r10", r.r10),
        (b"r11", r.r11),
        (b"r12", r.r12),
        (b"r13", r.r13),
        (b"r14", r.r14),
        (b"r15", r.r15),
    ];
    for (index, (name, value)) in rows.iter().enumerate() {
        if index % 4 == 0 {
            sink.write_bytes(b"\r\n  ");
        } else {
            sink.write_byte(b' ');
        }
        write_named_hex(sink, name, *value);
    }
    sink.write_bytes(b"\r\nFERRIFIRM: HALTED\r\n");
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::string::String;
    use std::vec::Vec;

    #[derive(Default)]
    struct VecSink(Vec<u8>);

    impl ByteSink for VecSink {
        fn write_byte(&mut self, byte: u8) {
            self.0.push(byte);
        }
    }

    fn report(message: Option<&dyn Display>, location: Option<PanicLocation<'_>>) -> String {
        let mut sink = VecSink::default();
        write_panic_report(&mut sink, message, location);
        String::from_utf8(sink.0).expect("report is ASCII")
    }

    #[test]
    fn full_report_with_message_and_location() {
        let text = report(
            Some(&"index out of bounds"),
            Some(PanicLocation {
                file: "src/pei.rs",
                line: 412,
                column: 9,
            }),
        );
        assert_eq!(
            text,
            "\r\nFERRIFIRM PANIC: index out of bounds\r\n  at src/pei.rs:412:9\r\nFERRIFIRM: HALTED\r\n"
        );
    }

    #[test]
    fn missing_message_and_location_still_reports() {
        assert_eq!(
            report(None, None),
            "\r\nFERRIFIRM PANIC\r\nFERRIFIRM: HALTED\r\n"
        );
    }

    #[test]
    fn location_without_message() {
        let text = report(
            None,
            Some(PanicLocation {
                file: "src/main.rs",
                line: 1,
                column: 1,
            }),
        );
        assert_eq!(
            text,
            "\r\nFERRIFIRM PANIC\r\n  at src/main.rs:1:1\r\nFERRIFIRM: HALTED\r\n"
        );
    }

    #[test]
    fn formatted_message_arguments_are_rendered() {
        let text = report(Some(&format_args!("free range {} < {}", 3, 7)), None);
        assert!(text.contains("FERRIFIRM PANIC: free range 3 < 7\r\n"));
    }

    #[test]
    fn control_bytes_cannot_forge_log_lines_or_escapes() {
        let text = report(Some(&"boom\r\nFERRIFIRM: OK \u{1b}[31m"), None);
        assert_eq!(
            text,
            "\r\nFERRIFIRM PANIC: boom..FERRIFIRM: OK .[31m\r\nFERRIFIRM: HALTED\r\n"
        );
    }

    #[test]
    fn long_message_is_capped_with_ellipsis() {
        let long = "x".repeat(MAX_MESSAGE_BYTES + 500);
        let text = report(Some(&long.as_str()), None);
        let expected = std::format!(
            "\r\nFERRIFIRM PANIC: {}...\r\nFERRIFIRM: HALTED\r\n",
            "x".repeat(MAX_MESSAGE_BYTES)
        );
        assert_eq!(text, expected);
    }

    #[test]
    fn message_exactly_at_cap_is_not_truncated() {
        let exact = "y".repeat(MAX_MESSAGE_BYTES);
        let text = report(Some(&exact.as_str()), None);
        assert!(!text.contains("..."));
        assert!(text.contains(&exact));
    }

    #[test]
    fn long_file_path_is_capped_but_line_and_column_survive() {
        let long_file = "a/".repeat(MAX_FILE_BYTES);
        let text = report(
            Some(&"boom"),
            Some(PanicLocation {
                file: &long_file,
                line: 4294967295,
                column: 0,
            }),
        );
        assert!(text.contains("...:4294967295:0\r\n"));
    }

    #[test]
    fn tab_is_preserved_and_non_ascii_is_dotted() {
        let text = report(Some(&"a\tb\u{2603}c"), None);
        assert!(text.contains("FERRIFIRM PANIC: a\tb...c\r\n"));
    }

    fn exception_text(frame: &ExceptionFrame) -> String {
        let mut sink = VecSink::default();
        write_exception_report(&mut sink, frame);
        String::from_utf8(sink.0).expect("report is ASCII")
    }

    fn sample_frame() -> ExceptionFrame {
        ExceptionFrame {
            vector: 14,
            error_code: Some(2),
            fault_address: Some(0x1_0000_0000),
            instruction_pointer: 0xFFF0_1234,
            code_segment: 0x18,
            flags: 0x2,
            stack_pointer: 0x11_FFF0,
            stack_segment: 0x10,
            registers: GeneralRegisters {
                rax: 0x1111_1111_1111_1111,
                rbx: 2,
                rcx: 3,
                rdx: 4,
                rsi: 5,
                rdi: 6,
                rbp: 7,
                r8: 8,
                r9: 9,
                r10: 10,
                r11: 11,
                r12: 12,
                r13: 13,
                r14: 14,
                r15: 0xFFFF_FFFF_FFFF_FFFF,
            },
        }
    }

    #[test]
    fn page_fault_report_is_exact() {
        let text = exception_text(&sample_frame());
        assert_eq!(
            text,
            "\r\nFERRIFIRM EXCEPTION #14 page fault\r\n  \
             error=0x0000000000000002 cr2=0x0000000100000000\r\n  \
             rip=0x00000000fff01234 cs=0x0000000000000018 \
             rflags=0x0000000000000002\r\n  \
             rsp=0x000000000011fff0 ss=0x0000000000000010\r\n  \
             rax=0x1111111111111111 rbx=0x0000000000000002 \
             rcx=0x0000000000000003 rdx=0x0000000000000004\r\n  \
             rsi=0x0000000000000005 rdi=0x0000000000000006 \
             rbp=0x0000000000000007 r8=0x0000000000000008\r\n  \
             r9=0x0000000000000009 r10=0x000000000000000a \
             r11=0x000000000000000b r12=0x000000000000000c\r\n  \
             r13=0x000000000000000d r14=0x000000000000000e \
             r15=0xffffffffffffffff\r\nFERRIFIRM: HALTED\r\n"
        );
    }

    #[test]
    fn exception_without_error_code_or_fault_address_omits_that_line() {
        let mut frame = sample_frame();
        frame.vector = 6;
        frame.error_code = None;
        frame.fault_address = None;
        let text = exception_text(&frame);
        assert!(text.starts_with("\r\nFERRIFIRM EXCEPTION #6 invalid opcode\r\n  rip="));
        assert!(!text.contains("error="));
        assert!(!text.contains("cr2="));
    }

    #[test]
    fn zero_error_code_is_reported_not_confused_with_absent() {
        // A supervisor read of a non-present page faults with error code 0;
        // it must still print, unlike a vector with no error code at all.
        let mut frame = sample_frame();
        frame.error_code = Some(0);
        frame.fault_address = None;
        let text = exception_text(&frame);
        assert!(text.contains("  error=0x0000000000000000\r\n"));
        assert!(!text.contains("cr2="));
    }

    #[test]
    fn fault_address_without_error_code_still_prints() {
        let mut frame = sample_frame();
        frame.error_code = None;
        let text = exception_text(&frame);
        assert!(text.contains("  cr2=0x0000000100000000\r\n"));
        assert!(!text.contains("error="));
    }

    #[test]
    fn exception_names_cover_reserved_and_external_vectors() {
        assert_eq!(exception_name(0), "divide error");
        assert_eq!(exception_name(8), "double fault");
        assert_eq!(exception_name(13), "general protection fault");
        assert_eq!(exception_name(15), "reserved");
        assert_eq!(exception_name(21), "control protection error");
        assert_eq!(exception_name(27), "reserved");
        assert_eq!(exception_name(31), "reserved");
        assert_eq!(exception_name(32), "external interrupt");
        assert_eq!(exception_name(255), "external interrupt");
        for vector in 0..=255u8 {
            assert!(!exception_name(vector).is_empty());
        }
    }

    #[test]
    fn error_code_vectors_match_the_architecture() {
        let with_error: Vec<u8> = (0..32u8)
            .filter(|&vector| exception_has_error_code(vector))
            .collect();
        assert_eq!(with_error, std::vec![8, 10, 11, 12, 13, 14, 17, 21, 29, 30]);
        assert!(!exception_has_error_code(32));
        assert!(!exception_has_error_code(255));
    }

    #[test]
    fn idt_entry_encoding_is_exact() {
        // Handler in the firmware ROM range, 64-bit code selector 0x18.
        let entry = encode_idt_entry(0x0000_0000_FFF0_1234, 0x18);
        assert_eq!(
            entry,
            [
                0x34, 0x12, // offset[15:0]
                0x18, 0x00, // selector
                0x00, // IST index
                0x8E, // present ring-0 interrupt gate
                0xF0, 0xFF, // offset[31:16]
                0x00, 0x00, 0x00, 0x00, // offset[63:32]
                0x00, 0x00, 0x00, 0x00, // reserved
            ]
        );
        // Every handler bit lands in the offset fields, nowhere else.
        let entry = encode_idt_entry(0x1122_3344_5566_7788, 0xBEEF);
        assert_eq!(&entry[0..2], &[0x88, 0x77]);
        assert_eq!(&entry[2..4], &[0xEF, 0xBE]);
        assert_eq!(entry[4], 0);
        assert_eq!(entry[5], IDT_INTERRUPT_GATE);
        assert_eq!(&entry[6..8], &[0x66, 0x55]);
        assert_eq!(&entry[8..12], &[0x44, 0x33, 0x22, 0x11]);
        assert_eq!(&entry[12..16], &[0, 0, 0, 0]);
    }
}
