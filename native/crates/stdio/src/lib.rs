//! `println!` and `eprintln!` for a process whose reader can go away. The macros of `std` panic when the write fails,
//! so a launcher that closes its end of the pipe would take the app down with it.
//!
//! A crate root replaces the macros of `std` in all its modules with
//! `#[cfg(not(test))] #[macro_use(eprintln, println)] extern crate stdio;`. Unit tests keep those of `std`, whose output
//! the test harness captures.

#![forbid(unsafe_code)]

use std::fmt::Arguments;
use std::io::Write;

/// `std::eprintln!`, but a line that cannot be written is dropped.
#[macro_export]
macro_rules! eprintln {
    ($($arg:tt)*) => {
        $crate::write_line(::std::io::stderr().lock(), ::std::format_args!($($arg)*))
    };
}

/// `std::println!`, but a line that cannot be written is dropped.
#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {
        $crate::write_line(::std::io::stdout().lock(), ::std::format_args!($($arg)*))
    };
}

/// Writes a line and ignores a failed write.
#[doc(hidden)]
pub fn write_line(mut stream: impl Write, line: Arguments) {
    let _ = stream.write_fmt(format_args!("{line}\n"));
}
