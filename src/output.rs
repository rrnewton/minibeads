//! Terminal output that treats a closed pipe as the reader's choice.
//!
//! `mb list | head -1` closes our stdout after one line. std's `println!`
//! turns the `EPIPE` that follows into a panic: exit status 101 and a
//! "failed printing to stdout" message. Most commands print only after their
//! work is durable, so the panic reports a failure for a write that landed.
//!
//! The usual cure, restoring SIGPIPE's default action, needs `unsafe` (not
//! allowed in this crate) and would end the process wherever it happened to be
//! printing. This module shadows `print!`, `println!`, `eprint!` and
//! `eprintln!` for every module the crate root declares after it, so existing
//! call sites and new ones get the same behavior without naming a helper:
//!
//! - A write that fails because the reader went away ends that stream for the
//!   rest of the process. Later prints to it are dropped, and the command runs
//!   to its normal end with its normal exit status.
//! - Any other write failure (a full disk behind `> file`, say) still panics
//!   with std's message. Dropping that output silently would lose data.
//! - Unit tests keep std's macros, so the test harness still captures output.
//!
//! The crate root includes this module with `#[macro_use]` before every other
//! module; macro scope is textual, so order matters.

// Each crate root uses a subset of the four macros and the two streams.
#![allow(dead_code, unused_macros)]

use std::fmt::Arguments;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether a print ends its line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineEnd {
    /// `print!` and `eprint!`: the text as given.
    Open,
    /// `println!` and `eprintln!`: the text, then a newline.
    Newline,
}

/// One output stream of the process and whether its reader has gone away.
pub(crate) struct Stream {
    name: &'static str,
    reader_gone: AtomicBool,
}

impl Stream {
    pub(crate) const fn new(name: &'static str) -> Self {
        Self {
            name,
            reader_gone: AtomicBool::new(false),
        }
    }

    /// Whether a write already found the reader gone.
    pub(crate) fn reader_gone(&self) -> bool {
        self.reader_gone.load(Ordering::Relaxed)
    }

    /// Write `text` to `sink`, or drop it once the reader is known to be gone.
    pub(crate) fn emit(&self, mut sink: impl Write, text: Arguments<'_>, end: LineEnd) {
        if self.reader_gone() {
            return;
        }
        let written = sink.write_fmt(text).and_then(|()| match end {
            LineEnd::Open => Ok(()),
            LineEnd::Newline => sink.write_all(b"\n"),
        });
        match written {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                self.reader_gone.store(true, Ordering::Relaxed);
            }
            Err(error) => panic!("failed printing to {}: {error}", self.name),
        }
    }
}

static STDOUT: Stream = Stream::new("stdout");
static STDERR: Stream = Stream::new("stderr");

/// The target of `print!` and `println!`.
pub(crate) fn stdout(text: Arguments<'_>, end: LineEnd) {
    if cfg!(test) {
        return match end {
            LineEnd::Open => ::std::print!("{text}"),
            LineEnd::Newline => ::std::println!("{text}"),
        };
    }
    STDOUT.emit(io::stdout().lock(), text, end);
}

/// The target of `eprint!` and `eprintln!`.
pub(crate) fn stderr(text: Arguments<'_>, end: LineEnd) {
    if cfg!(test) {
        return match end {
            LineEnd::Open => ::std::eprint!("{text}"),
            LineEnd::Newline => ::std::eprintln!("{text}"),
        };
    }
    STDERR.emit(io::stderr().lock(), text, end);
}

/// Like std's `print!`, but a closed pipe ends the stream quietly.
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::output::stdout(format_args!($($arg)*), $crate::output::LineEnd::Open)
    };
}

/// Like std's `println!`, but a closed pipe ends the stream quietly.
macro_rules! println {
    () => {
        $crate::output::stdout(format_args!(""), $crate::output::LineEnd::Newline)
    };
    ($($arg:tt)*) => {
        $crate::output::stdout(format_args!($($arg)*), $crate::output::LineEnd::Newline)
    };
}

/// Like std's `eprint!`, but a closed pipe ends the stream quietly.
macro_rules! eprint {
    ($($arg:tt)*) => {
        $crate::output::stderr(format_args!($($arg)*), $crate::output::LineEnd::Open)
    };
}

/// Like std's `eprintln!`, but a closed pipe ends the stream quietly.
macro_rules! eprintln {
    () => {
        $crate::output::stderr(format_args!(""), $crate::output::LineEnd::Newline)
    };
    ($($arg:tt)*) => {
        $crate::output::stderr(format_args!($($arg)*), $crate::output::LineEnd::Newline)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sink whose reader is gone, or that fails some other way, and that
    /// counts the writes it was asked to take.
    struct FailingSink {
        kind: io::ErrorKind,
        attempts: usize,
    }

    impl Write for FailingSink {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            self.attempts += 1;
            Err(io::Error::from(self.kind))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn failing(kind: io::ErrorKind) -> FailingSink {
        FailingSink { kind, attempts: 0 }
    }

    #[test]
    fn a_line_is_the_text_then_a_newline() {
        let stream = Stream::new("test");
        let mut bytes = Vec::new();
        stream.emit(
            &mut bytes,
            format_args!("{} {}", "Closed", "t-1"),
            LineEnd::Newline,
        );
        stream.emit(&mut bytes, format_args!("> "), LineEnd::Open);
        assert_eq!(String::from_utf8(bytes).unwrap(), "Closed t-1\n> ");
        assert!(!stream.reader_gone());
    }

    #[test]
    fn a_closed_pipe_ends_the_stream_without_a_panic() {
        let stream = Stream::new("test");
        let mut sink = failing(io::ErrorKind::BrokenPipe);
        stream.emit(&mut sink, format_args!("first"), LineEnd::Newline);
        assert!(stream.reader_gone());
        assert_eq!(sink.attempts, 1);
    }

    #[test]
    fn prints_after_the_reader_left_are_dropped_not_retried() {
        let stream = Stream::new("test");
        let mut sink = failing(io::ErrorKind::BrokenPipe);
        stream.emit(&mut sink, format_args!("first"), LineEnd::Newline);
        for _ in 0..5 {
            stream.emit(&mut sink, format_args!("later"), LineEnd::Newline);
        }
        assert_eq!(
            sink.attempts, 1,
            "only the write that found the pipe closed"
        );
    }

    #[test]
    fn a_closed_pipe_on_the_newline_alone_also_ends_the_stream() {
        struct NewlineFails(Vec<u8>);
        impl Write for NewlineFails {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes == b"\n" {
                    return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                }
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let stream = Stream::new("test");
        let mut sink = NewlineFails(Vec::new());
        stream.emit(&mut sink, format_args!("text"), LineEnd::Newline);
        assert!(stream.reader_gone());
    }

    #[test]
    #[should_panic(expected = "failed printing to test: ")]
    fn any_other_write_failure_still_panics() {
        let stream = Stream::new("test");
        let mut sink = failing(io::ErrorKind::StorageFull);
        stream.emit(&mut sink, format_args!("data"), LineEnd::Newline);
    }

    #[test]
    fn one_stream_going_away_leaves_the_other_alone() {
        let closed = Stream::new("closed");
        let open = Stream::new("open");
        closed.emit(
            failing(io::ErrorKind::BrokenPipe),
            format_args!("x"),
            LineEnd::Open,
        );
        let mut bytes = Vec::new();
        open.emit(&mut bytes, format_args!("still here"), LineEnd::Open);
        assert!(closed.reader_gone());
        assert!(!open.reader_gone());
        assert_eq!(bytes, b"still here");
    }
}
