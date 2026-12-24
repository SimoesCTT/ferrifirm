//! Allocation-free, bounded panic diagnostics for FerriFirm.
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
}
