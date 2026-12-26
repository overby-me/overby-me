//! `print!()` and its relatives that carry on when the output fails, as printf() does. Those of the standard library abort the
//! program, for example on a full disk or on a terminal that has hung up. The root of a crate takes them over with
//! `#[macro_use(println)] extern crate sd_basic;`, naming the ones it uses.

use std::fmt::Arguments;
use std::io::Write;

#[doc(hidden)]
pub fn print(args: Arguments<'_>) {
    let _ = std::io::stdout().write_fmt(args);
}

#[doc(hidden)]
pub fn eprint(args: Arguments<'_>) {
    let _ = std::io::stderr().write_fmt(args);
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::stdio::print(::std::format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! println {
    () => { $crate::stdio::print(::std::format_args!("\n")) };
    ($($arg:tt)*) => { $crate::stdio::print(::std::format_args!("{}\n", ::std::format_args!($($arg)*))) };
}

#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => { $crate::stdio::eprint(::std::format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! eprintln {
    () => { $crate::stdio::eprint(::std::format_args!("\n")) };
    ($($arg:tt)*) => { $crate::stdio::eprint(::std::format_args!("{}\n", ::std::format_args!($($arg)*))) };
}
