//! `archive_read.c` and `archive_read_data_into_fd.c`: recognises the format, and hands out one entry after the other.

use std::os::fd::{AsRawFd, BorrowedFd};

use crate::charset::Charset;
use crate::entry::Entry;
use crate::input::{Fd, Input, Source, Truncated};
use crate::read_cpio::Cpio;
use crate::read_tar::Tar;
use crate::{Error, Result};

/// How bad it is, the worst first. As in C the text comes separately, and may be missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Status {
    Fatal,
    Failed,
    Warn,
    Retry,
    Good,
}

/// A step that was not entirely fine is an error, with a warning too.
pub(crate) type Step<T = ()> = std::result::Result<T, Status>;

/// The status of a step whose result is not needed.
pub(crate) fn status(r: Step) -> Status {
    r.err().unwrap_or(Status::Good)
}

/// What is read, and what the formats share.
pub(crate) struct Context<'a> {
    pub input: Input<'a>,
    pub charset: Charset,
    /// Of the last error or warning.
    pub message: Option<String>,
}

impl Context<'_> {
    pub fn fail<T>(&mut self, status: Status, message: impl Into<String>) -> Step<T> {
        self.message = Some(message.into());
        Err(status)
    }

    pub fn consume(&mut self, n: u64) -> Step {
        match self.input.consume(n) {
            Ok(()) => Ok(()),
            Err(Truncated) => {
                self.message = self.input.error.take();
                Err(Status::Fatal)
            }
        }
    }
}

/// A piece of the contents, which is at the front of the input.
pub(crate) enum Data {
    /// Offset and length.
    Piece(i64, usize),
    /// Where the file ends.
    End(i64),
}

pub(crate) trait Format {
    /// `Ok(false)` at the end of the archive.
    fn read_header(&mut self, c: &mut Context, entry: &mut Entry) -> Step<bool>;

    /// The one before is used up with this call.
    fn read_data(&mut self, c: &mut Context) -> Step<Data>;

    /// What is left of the contents.
    fn skip(&mut self, c: &mut Context) -> Step;
}

/// An archive that is read from front to back.
pub struct Reader<'a> {
    context: Context<'a>,
    format: Box<dyn Format>,
    /// The contents of the last entry were not read to the end yet.
    in_entry: bool,
    /// Nothing comes any more after the end or an error.
    done: bool,
    declared_size: Option<i64>,
}

/// So much is written in one go.
const WRITE_MAX: usize = 1024 * 1024;

fn seek(fd: BorrowedFd, offset: i64) -> Option<i64> {
    // SAFETY: the descriptor is borrowed, and no memory is involved.
    let r = unsafe { libc::lseek(fd.as_raw_fd(), offset, libc::SEEK_CUR) };
    (r >= 0).then_some(r)
}

/// What an entry is written to.
struct Target<'a> {
    fd: BorrowedFd<'a>,
    /// Where it started, if holes can be left out.
    start: Option<i64>,
    written: i64,
}

impl<'a> Target<'a> {
    fn new(fd: BorrowedFd<'a>) -> Self {
        // SAFETY: the structure is plain data.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: the descriptor is borrowed, and the structure has the right type.
        let r = unsafe { libc::fstat(fd.as_raw_fd(), &mut st) };
        let regular = r == 0 && st.st_mode & libc::S_IFMT == libc::S_IFREG;
        Self {
            fd,
            start: if regular { seek(fd, 0) } else { None },
            written: 0,
        }
    }

    fn write(&mut self, mut data: &[u8]) -> Result {
        while !data.is_empty() {
            let n = data.len().min(WRITE_MAX);
            // SAFETY: at most as long as the slice.
            let n = unsafe { libc::write(self.fd.as_raw_fd(), data.as_ptr().cast(), n) };
            let n = usize::try_from(n).map_err(|_e| Error::from("Write error"))?;
            self.written += n as i64;
            data = &data[n..];
        }
        Ok(())
    }

    /// `pad_to()`
    fn pad_to(&mut self, offset: i64) -> Result {
        if self.start.is_some() {
            if seek(self.fd, offset - self.written) != Some(offset) {
                return Err("Seek error".into());
            }
            self.written = offset;
            return Ok(());
        }
        let zeros = [0; 16384];
        while self.written < offset {
            let n = zeros.len().min((offset - self.written) as usize);
            self.write(&zeros[..n])?;
        }
        Ok(())
    }
}

impl<'a> Reader<'a> {
    /// The descriptor may be a pipe. Its offset is somewhere behind the archive in the end.
    pub fn new(fd: BorrowedFd<'a>) -> Result<Self> {
        let source =
            Fd::new(fd).map_err(|_e| Error(format!("Can't stat fd {}", fd.as_raw_fd())))?;
        Self::from_source(Box::new(source))
    }

    pub fn from_source(source: Box<dyn Source + 'a>) -> Result<Self> {
        let mut context = Context {
            input: Input::new(source),
            charset: Charset::of_environment(),
            message: None,
        };
        // Tar gets the first chance, and as long as they are not equal the higher bid wins.
        let tar = Tar::bid(&mut context.input);
        let format: Box<dyn Format> = match Cpio::new(&mut context.input) {
            Some(cpio) if cpio.bid() > tar => Box::new(cpio),
            _ if tar > 0 => Box::<Tar>::default(),
            _ => {
                let message = context.input.error.take();
                return Err(Error(
                    message.unwrap_or_else(|| "Unrecognized archive format".into()),
                ));
            }
        };
        Ok(Self {
            context,
            format,
            in_entry: false,
            done: false,
            declared_size: None,
        })
    }

    fn message(&self) -> String {
        self.context
            .message
            .clone()
            .unwrap_or_else(|| "(null)".into())
    }

    /// The next entry, with a warning if something about it is not right. `None` at the end.
    pub fn next_entry(&mut self) -> Result<Option<(Entry, Option<String>)>> {
        if self.done {
            return Ok(None);
        }
        self.context.message = None;
        let mut before = Status::Good;
        if self.in_entry {
            before = status(self.format.skip(&mut self.context));
            self.in_entry = false;
        }
        let mut entry = Entry::new();
        let read = if before == Status::Fatal {
            Err(before)
        } else {
            self.format.read_header(&mut self.context, &mut entry)
        };
        let now = match read {
            Ok(false) => {
                self.done = true;
                return Ok(None);
            }
            Ok(true) => Status::Good,
            Err(s) => s,
        };
        match now.min(before) {
            s @ (Status::Good | Status::Warn) => {
                self.in_entry = true;
                self.declared_size = entry.size;
                let warning = (s == Status::Warn).then(|| self.message());
                Ok(Some((entry, warning)))
            }
            _ => {
                self.done = true;
                Err(Error(self.message()))
            }
        }
    }

    /// `archive_read_data_block()`: a piece of the contents with its offset, or `None` and where they end.
    pub(crate) fn read_block(&mut self) -> Result<(i64, Option<&[u8]>)> {
        let data = self.format.read_data(&mut self.context);
        match data.map_err(|_e| Error(self.message()))? {
            Data::Piece(offset, length) => {
                let block = self.context.input.ahead(1).unwrap_or_default();
                Ok((offset, Some(block.get(..length).unwrap_or(block))))
            }
            Data::End(end) => Ok((end, None)),
        }
    }

    /// Writes the contents of the entry. Where it has holes the descriptor goes ahead, if that is a regular file, so somebody has to set
    /// its size in the end.
    pub fn read_data_into_fd(&mut self, fd: BorrowedFd) -> Result {
        let mut target = Target::new(fd);
        let max = self.declared_size;
        let overrun = |size: i64| {
            Err(Error(format!(
                "Actual entry size exceeds the declared size ({size}); truncated output at the declared size"
            )))
        };
        loop {
            let data = self.format.read_data(&mut self.context);
            match data.map_err(|_e| Error(self.message()))? {
                Data::Piece(offset, length) => {
                    let (mut end, mut n) = (offset, length);
                    let mut too_long = None;
                    if let Some(size) = max {
                        if offset > size {
                            (end, n) = (size, 0);
                            too_long = max;
                        } else if n as u64 > (size - offset) as u64 {
                            n = (size - offset) as usize;
                            too_long = max;
                        }
                    }
                    if end > target.written {
                        target.pad_to(end)?;
                    }
                    let block = self.context.input.ahead(1).unwrap_or_default();
                    target.write(block.get(..n).unwrap_or(block))?;
                    if let Some(size) = too_long {
                        return overrun(size);
                    }
                }
                Data::End(end) => {
                    let limit = max.filter(|size| end > target.written && end > *size);
                    let end = limit.unwrap_or(end);
                    if end > target.written {
                        target.pad_to(end)?;
                    }
                    if let Some(size) = limit {
                        return overrun(size);
                    }
                    break;
                }
            }
        }
        if let Some(start) = target.start
            && seek(fd, 0).map(|now| now - start) != Some(target.written)
        {
            return Err("Seek error".into());
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/read.rs"]
mod tests;
