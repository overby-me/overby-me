//! The buffer between a format and the file: `__archive_read_ahead()` and `__archive_read_consume()`.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

/// What an archive is read from.
pub trait Source {
    /// 0 at the end. The text of an error is for the user.
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize>;

    /// Goes ahead by at most `n` bytes without reading them, and returns how many that were. 0 if it cannot.
    fn skip(&mut self, n: u64) -> io::Result<u64>;
}

/// A descriptor, of which regular files are not read where that is not necessary.
pub struct Fd<'a> {
    fd: BorrowedFd<'a>,
    /// Size of the file, if there is a point in seeking.
    size: Option<u64>,
}

const BLOCK_SIZE: usize = 64 * 1024;

impl<'a> Fd<'a> {
    pub fn new(fd: BorrowedFd<'a>) -> io::Result<Self> {
        let metadata = std::fs::File::from(fd.try_clone_to_owned()?).metadata()?;
        Ok(Self {
            fd,
            size: metadata.is_file().then_some(metadata.len()),
        })
    }

    fn seek(&self, offset: i64) -> io::Result<u64> {
        // SAFETY: the descriptor is borrowed, and no memory is involved.
        let r = unsafe { libc::lseek(self.fd.as_raw_fd(), offset, libc::SEEK_CUR) };
        u64::try_from(r).map_err(|_e| io::Error::other("Error seeking"))
    }
}

impl Source for Fd<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            // SAFETY: the length is that of the buffer.
            let n = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            if let Ok(n) = usize::try_from(n) {
                return Ok(n);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                let fd = self.fd.as_raw_fd();
                return Err(io::Error::other(format!("Error reading fd {fd}")));
            }
        }
    }

    fn skip(&mut self, n: u64) -> io::Result<u64> {
        let block = BLOCK_SIZE as u64;
        let n = n / block * block;
        let Some(size) = self.size else { return Ok(0) };
        if n == 0 {
            return Ok(0);
        }
        let position = self.seek(0)?;
        if size.checked_sub(position).is_none_or(|left| n > left) {
            self.size = None;
            return Ok(0);
        }
        self.seek(n as i64)?;
        Ok(n)
    }
}

/// The end came before all was read that had to be there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Truncated;

/// Two buffers as in C: which bytes [`Self::ahead`] shows beyond those it was asked for depends on them, and in rare cases the format
/// on that.
pub struct Input<'a> {
    source: Box<dyn Source + 'a>,
    /// What was read last, and which part of it is not used up.
    block: Box<[u8]>,
    next: usize,
    block_end: usize,
    /// Data that was asked for in one piece, but is in more than one block.
    copy: Vec<u8>,
    copy_next: usize,
    end: bool,
    failed: bool,
    /// Of the last failure.
    pub error: Option<String>,
}

impl<'a> Input<'a> {
    pub fn new(source: Box<dyn Source + 'a>) -> Self {
        Self {
            source,
            block: vec![0; BLOCK_SIZE].into(),
            next: 0,
            block_end: 0,
            copy: Vec::new(),
            copy_next: 0,
            end: false,
            failed: false,
            error: None,
        }
    }

    fn block_left(&self) -> usize {
        self.block_end - self.next
    }

    fn copy_left(&self) -> usize {
        self.copy.len() - self.copy_next
    }

    /// `false` at the end and after an error.
    fn read_block(&mut self) -> bool {
        if self.end || self.failed {
            return false;
        }
        (self.next, self.block_end) = (0, 0);
        match self.source.read(&mut self.block) {
            Ok(n) => {
                self.block_end = n;
                self.end = n == 0;
            }
            Err(e) => {
                self.failed = true;
                self.error = Some(e.to_string());
            }
        }
        !self.end && !self.failed
    }

    /// At least `n` bytes, without using them up. `None` if there are not as many: see [`Self::available`] then.
    pub fn ahead(&mut self, wanted: usize) -> Option<&[u8]> {
        if self.failed {
            return None;
        }
        let n = wanted.max(1);
        loop {
            let copied = self.copy_left();
            // All that was copied is still in the block.
            if self.next >= copied && self.block_left() + copied >= n {
                self.next -= copied;
                self.copy.clear();
                self.copy_next = 0;
                return Some(&self.block[self.next..self.block_end]);
            }
            if copied >= n {
                return Some(&self.copy[self.copy_next..]);
            }
            if self.block_left() == 0 {
                if self.read_block() {
                    continue;
                }
                // Nothing is there also at the end.
                return (wanted == 0 && !self.failed).then_some(&[]);
            }
            if self.copy_next > 0 {
                self.copy.drain(..self.copy_next);
                self.copy_next = 0;
            }
            let k = (n - copied).min(self.block_left());
            self.copy
                .extend_from_slice(&self.block[self.next..self.next + k]);
            self.next += k;
        }
    }

    /// What is left after [`Self::ahead`] has failed.
    pub fn available(&self) -> usize {
        if self.failed { 0 } else { self.copy_left() }
    }

    /// Whether that is because nothing is left at all.
    pub fn at_end(&self) -> bool {
        !self.failed && self.copy_left() == 0
    }

    fn advance(&mut self, mut n: u64) -> u64 {
        if self.failed {
            return 0;
        }
        let wanted = n;
        let k = n.min(self.copy_left() as u64);
        self.copy_next += k as usize;
        n -= k;
        let k = n.min(self.block_left() as u64);
        self.next += k as usize;
        n -= k;
        while n > 0 {
            match self.source.skip(n) {
                Ok(0) => break,
                Ok(k) => n -= k,
                Err(e) => {
                    self.failed = true;
                    self.error = Some(e.to_string());
                    return 0;
                }
            }
        }
        while n > 0 && self.read_block() {
            let k = n.min(self.block_end as u64);
            self.next = k as usize;
            n -= k;
        }
        if self.failed { 0 } else { wanted - n }
    }

    /// Uses up `n` bytes.
    pub fn consume(&mut self, n: u64) -> Result<(), Truncated> {
        if n == 0 {
            return Ok(());
        }
        let done = self.advance(n);
        if done == n {
            return Ok(());
        }
        self.error = Some(format!(
            "Truncated input file (needed {n} bytes, only {done} available)"
        ));
        Err(Truncated)
    }
}
