//! Standard output with the buffer of C's stdio, and `print!()` and its relatives, which carry on when the output fails, as
//! printf() does. Those of the standard library abort the program, for example on a full disk or on a terminal that has hung up,
//! and write each line on its own, so that `systemctl | grep -q` is more likely to end with SIGPIPE. The root of a crate takes these
//! over with `#[macro_use(println)] extern crate sd_basic;`, naming the ones it uses.
//!
//! A terminal gets each line at once, a pipe or a file when 4 KiB have come together, on `flush()`, and at `exit()`. As in C it is
//! up to the caller to flush before anything else writes to the descriptor, and before exec. `_exit()` drops what is left, which
//! is what a forked child needs that has inherited it.

use std::fmt::Arguments;
use std::io::{ErrorKind, Result, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::sync::{Mutex, PoisonError};

/// `BUFSIZ`, what stdio takes if the file does not ask for less.
const MAX_SIZE: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Nothing was written yet. As in C the first write decides, so that a pager can take the place of the terminal before that.
    Unknown,
    Lines,
    Blocks,
    Unbuffered,
}

/// What stdio's `FILE` does with its output, for something that writes all or fails.
struct Buffer {
    mode: Mode,
    size: usize,
    data: Vec<u8>,
    failed: bool,
}

impl Buffer {
    const fn new() -> Self {
        Self {
            mode: Mode::Unknown,
            size: MAX_SIZE,
            data: Vec::new(),
            failed: false,
        }
    }

    /// What cannot be written is dropped, and remembered for `check()`.
    fn write_out(&mut self, data: &[u8], sink: &mut impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let r = sink(data);
        self.failed |= r.is_err();
        r
    }

    fn flush(&mut self, sink: &mut impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let data = std::mem::take(&mut self.data);
        let r = self.write_out(&data, sink);
        self.data = data;
        self.data.clear();
        r
    }

    fn write(&mut self, data: &[u8], sink: &mut impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let due = match self.mode {
            Mode::Lines => data.iter().rposition(|c| *c == b'\n').map_or(0, |i| i + 1),
            Mode::Unbuffered => data.len(),
            Mode::Blocks | Mode::Unknown => 0,
        };
        let (due, mut data) = data.split_at(due);
        if !due.is_empty() {
            if self.data.is_empty() {
                self.write_out(due, sink)?;
            } else {
                self.data.extend_from_slice(due);
                self.flush(sink)?;
            }
        }
        if self.data.len() + data.len() > self.size {
            if !self.data.is_empty() {
                let fits;
                (fits, data) = data.split_at(self.size - self.data.len());
                self.data.extend_from_slice(fits);
                self.flush(sink)?;
            }
            let (blocks, rest) = data.split_at(data.len() - data.len() % self.size);
            self.write_out(blocks, sink)?;
            data = rest;
        }
        self.data.extend_from_slice(data);
        Ok(())
    }

    /// `fflush_and_check()`: whether everything since the start could be written.
    fn check(&mut self, sink: &mut impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        self.flush(sink)?;
        if self.failed {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    }
}

static STDOUT: Mutex<Buffer> = Mutex::new(Buffer::new());

fn with_stdout<R>(f: impl FnOnce(&mut Buffer) -> R) -> R {
    f(&mut STDOUT.lock().unwrap_or_else(PoisonError::into_inner))
}

fn sink(mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        match nix::unistd::write(Stdout.as_fd(), data) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(nix::Error::EINTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// `_IO_file_doallocate()`, before the first output or a change of the mode.
fn set_up(b: &mut Buffer) {
    b.mode = if nix::unistd::isatty(Stdout) == Ok(true) {
        Mode::Lines
    } else {
        Mode::Blocks
    };
    if let Ok(st) = nix::sys::stat::fstat(Stdout)
        && let Ok(size @ 1..MAX_SIZE) = usize::try_from(st.st_blksize)
    {
        b.size = size;
    }
    // SAFETY: the handler does not unwind, and is part of the program or of a library that is never unloaded.
    unsafe { libc::atexit(flush_at_exit) };
}

/// `setlinebuf(stdout)`, for programs whose readers wait for each line.
pub fn stdout_by_lines() {
    with_stdout(|b| {
        if b.mode == Mode::Unknown {
            set_up(b);
        }
        b.mode = Mode::Lines;
    });
}

extern "C" fn flush_at_exit() {
    // Another thread that is stuck in a write must not keep the program from ending.
    if let Ok(mut b) = STDOUT.try_lock() {
        let _ = b.flush(&mut sink);
        // For handlers that run after this one.
        b.mode = Mode::Unbuffered;
    }
}

/// Standard output, to be used instead of [`std::io::Stdout`], whose own buffer would get the order wrong.
#[derive(Clone, Copy, Debug)]
pub struct Stdout;

pub fn stdout() -> Stdout {
    Stdout
}

impl Write for Stdout {
    fn write(&mut self, data: &[u8]) -> Result<usize> {
        with_stdout(|b| {
            if b.mode == Mode::Unknown {
                set_up(b);
            }
            b.write(data, &mut sink)
        })
        .map(|()| data.len())
    }

    /// `fflush_and_check()`: an error if this or anything before could not be written.
    fn flush(&mut self) -> Result<()> {
        with_stdout(|b| b.check(&mut sink))
    }
}

impl AsFd for Stdout {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: the runtime makes sure that the descriptor is open, and nothing closes it but the end of a pager.
        unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) }
    }
}

impl AsRawFd for Stdout {
    fn as_raw_fd(&self) -> RawFd {
        libc::STDOUT_FILENO
    }
}

#[doc(hidden)]
pub fn print(args: Arguments<'_>) {
    let _ = Stdout.write_fmt(args);
}

/// Standard error has no buffer, but what is printed by one call is written by one.
#[doc(hidden)]
pub fn eprint(args: Arguments<'_>) {
    let text = match args.as_str() {
        Some(s) => s.into(),
        None => std::borrow::Cow::Owned(args.to_string()),
    };
    let _ = std::io::stderr().write_all(text.as_bytes());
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The writes that come out of these calls, without the end.
    fn writes(mode: Mode, size: usize, calls: &[&str]) -> (Vec<String>, String) {
        let mut b = Buffer {
            mode,
            size,
            ..Buffer::new()
        };
        let mut out = Vec::new();
        for c in calls {
            b.write(c.as_bytes(), &mut |d| {
                out.push(String::from_utf8(d.to_vec()).unwrap());
                Ok(())
            })
            .unwrap();
        }
        (out, String::from_utf8(b.data).unwrap())
    }

    #[test]
    fn blocks() {
        let w = |calls: &[&str]| writes(Mode::Blocks, 4, calls);
        assert_eq!(w(&["a\n", "b\n"]), (vec![], "a\nb\n".into()));
        assert_eq!(w(&["a\n", "b\n", "c"]), (vec!["a\nb\n".into()], "c".into()));
        assert_eq!(
            w(&["abc", "defghijklmn"]),
            (vec!["abcd".into(), "efghijkl".into()], "mn".into())
        );
        assert_eq!(w(&["abcdefghi"]), (vec!["abcdefgh".into()], "i".into()));
    }

    #[test]
    fn lines() {
        let w = |calls: &[&str]| writes(Mode::Lines, 4, calls);
        assert_eq!(w(&["a", "b\nc"]), (vec!["ab\n".into()], "c".into()));
        assert_eq!(w(&["a\nb\nc\n"]), (vec!["a\nb\nc\n".into()], String::new()));
        assert_eq!(w(&["abcdef"]), (vec!["abcd".into()], "ef".into()));
    }

    #[test]
    fn unbuffered() {
        let (out, rest) = writes(Mode::Unbuffered, 4, &["a", "b\n"]);
        assert_eq!((out, rest), (vec!["a".into(), "b\n".into()], String::new()));
    }

    #[test]
    fn errors_are_remembered() {
        let mut b = Buffer {
            mode: Mode::Blocks,
            size: 4,
            ..Buffer::new()
        };
        let mut full = |_: &[u8]| Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
        b.write(b"abc", &mut full).unwrap();
        let e = b.write(b"def", &mut full).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOSPC));
        // What did not fit is gone, and later output is tried again.
        assert!(b.data.is_empty());
        let mut fine = |_: &[u8]| Ok(());
        b.write(b"g", &mut fine).unwrap();
        let e = b.check(&mut fine).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EIO));
    }
}
