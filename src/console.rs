//! Printing that survives a closed pipe.
//!
//! `println!` panics when the reader goes away (`funkuino … | head`). These
//! exit quietly instead, with the status a shell tool killed by SIGPIPE has.

use std::fmt::Arguments;
use std::io::{self, ErrorKind, Write};

const CLOSED_PIPE_STATUS: i32 = 141;

fn write_line(mut stream: impl Write, text: Arguments) {
    if let Err(err) = stream.write_fmt(format_args!("{text}\n")).and_then(|()| stream.flush()) {
        if err.kind() == ErrorKind::BrokenPipe {
            std::process::exit(CLOSED_PIPE_STATUS);
        }
    }
}

pub fn stdout_line(text: Arguments) {
    write_line(io::stdout().lock(), text);
}

pub fn stderr_line(text: Arguments) {
    write_line(io::stderr().lock(), text);
}

#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => { $crate::console::stdout_line(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! err {
    ($($arg:tt)*) => { $crate::console::stderr_line(format_args!($($arg)*)) };
}
