//! What is unpacked: a reader that knows how far it is, and can look ahead.

use std::cell::{Cell, RefCell};
use std::io::{self, Read};

pub const CORRUPT: &str = "Compressed data is corrupt";
pub const UNKNOWN: &str = "File format not recognized";
pub const UNSUPPORTED: &str = "Unsupported options";
const TOO_SHORT: &str = "Unexpected end of input";

pub fn problem(message: &str) -> io::Error {
    let kind = match message {
        TOO_SHORT => io::ErrorKind::UnexpectedEof,
        _ => io::ErrorKind::InvalidData,
    };
    io::Error::new(kind, message)
}

/// The words of the library are about its own code.
pub fn in_our_words(e: io::Error) -> io::Error {
    match e.kind() {
        io::ErrorKind::UnexpectedEof => problem(TOO_SHORT),
        _ if e.raw_os_error().is_some() => e,
        _ => problem(CORRUPT),
    }
}

/// Read by `&Input`, so that it can be asked while a decoder has it.
pub struct Input<R> {
    source: RefCell<Source<R>>,
    count: Cell<u64>,
    has_missed: Cell<bool>,
    has_zeros: Cell<bool>,
}

struct Source<R> {
    reader: R,
    buffer: Vec<u8>,
    at: usize,
}

impl<R: Read> Source<R> {
    const SIZE: usize = 1 << 16;

    /// Until `wanted` bytes are there, or no more come.
    fn fill(&mut self, wanted: usize) -> io::Result<()> {
        while self.buffer.len() - self.at < wanted {
            self.buffer.drain(..self.at);
            self.at = 0;
            let length = self.buffer.len();
            self.buffer.resize(length + Self::SIZE, 0);
            let read = self.reader.read(&mut self.buffer[length..]);
            let is_interrupted = |e: &io::Error| e.kind() == io::ErrorKind::Interrupted;
            self.buffer
                .truncate(length + read.as_ref().copied().unwrap_or(0));
            match read {
                Ok(0) => break,
                Err(e) if !is_interrupted(&e) => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }
}

impl<R: Read> Input<R> {
    pub fn new(reader: R) -> Self {
        let source = Source {
            reader,
            buffer: Vec::new(),
            at: 0,
        };
        Self {
            source: RefCell::new(source),
            count: Cell::new(0),
            has_missed: Cell::new(false),
            has_zeros: Cell::new(false),
        }
    }

    /// How many bytes were read.
    pub fn count(&self) -> u64 {
        self.count.get()
    }

    /// What comes next, at most `wanted` bytes of it.
    pub fn peek(&self, wanted: usize) -> io::Result<Vec<u8>> {
        let mut source = self.source.borrow_mut();
        source.fill(wanted)?;
        let rest = &source.buffer[source.at..];
        Ok(rest[..wanted.min(rest.len())].to_vec())
    }

    pub fn is_at_end(&self) -> io::Result<bool> {
        Ok(self.peek(1)?.is_empty())
    }

    pub fn bytes<const N: usize>(&self) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        let mut reader = self;
        reader.read_exact(&mut bytes).map_err(in_our_words)?;
        Ok(bytes)
    }

    /// From now on zeros come after the last byte, without an end.
    pub fn add_zeros(&self) {
        self.has_zeros.set(true);
    }

    /// The decoder of LZMA makes up what is not there, instead of ending with an error.
    pub fn check_end(&self) -> io::Result<()> {
        match self.has_missed.get() {
            true => Err(problem(TOO_SHORT)),
            false => Ok(()),
        }
    }
}

impl<R: Read> Read for &Input<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let mut source = self.source.borrow_mut();
        source.fill(1)?;
        let rest = &source.buffer[source.at..];
        let length = bytes.len().min(rest.len());
        bytes[..length].copy_from_slice(&rest[..length]);
        source.at += length;
        self.count.set(self.count.get() + length as u64);
        if length == 0 && self.has_zeros.get() {
            bytes.fill(0);
            return Ok(bytes.len());
        }
        if length == 0 && !bytes.is_empty() {
            self.has_missed.set(true);
        }
        Ok(length)
    }
}
