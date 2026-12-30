//! `archive_write.c` and `archive_write_open_fd.c`, the part below the formats: compression, and blocks.

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::FileExt;
use std::time::{SystemTime, UNIX_EPOCH};

use nix::fcntl::OFlag;
use sd_basic::tmpfile_util::open_tmpfile_unlinkable;
use sd_compress::{Compression, Compressor};

use crate::{Error, Result};

/// The size of the whole output is a multiple of it, unless it is a regular file.
const BLOCK_SIZE: u64 = 10240;
/// So much is written in one go.
const BUFFER_SIZE: usize = 128 * 1024;

pub(crate) struct Output<'a> {
    fd: BorrowedFd<'a>,
    pad: bool,
    compressor: Option<Compressor>,
    /// gzip has the time in its header, which the compressor does not know.
    gzip_time: Option<[u8; 4]>,
    buffer: Vec<u8>,
    written: u64,
    /// Before compression.
    pub position: u64,
}

impl<'a> Output<'a> {
    pub fn new(fd: BorrowedFd<'a>, compression: Compression) -> Result<Self> {
        // SAFETY: the structure is plain data.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: the descriptor is borrowed, and the structure has the right type.
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } < 0 {
            return Err(Error(format!("Couldn't stat fd {}", fd.as_raw_fd())));
        }
        let kind = st.st_mode & libc::S_IFMT;
        let compressor = match compression {
            Compression::None => None,
            c => Some(
                Compressor::new(c)
                    .map_err(|_e| Error::from("Internal error initializing compression library"))?,
            ),
        };
        Ok(Self {
            fd,
            pad: matches!(kind, libc::S_IFCHR | libc::S_IFBLK | libc::S_IFIFO)
                || fd.as_raw_fd() == libc::STDOUT_FILENO,
            compressor,
            gzip_time: (compression == Compression::Gzip).then(|| {
                let now = SystemTime::now().duration_since(UNIX_EPOCH);
                (now.map_or(0, |t| t.as_secs()) as u32).to_le_bytes()
            }),
            buffer: Vec::with_capacity(BUFFER_SIZE),
            written: 0,
            position: 0,
        })
    }

    fn write_all(&mut self, mut data: &[u8]) -> Result {
        while !data.is_empty() {
            // SAFETY: the length is that of the slice.
            let n = unsafe { libc::write(self.fd.as_raw_fd(), data.as_ptr().cast(), data.len()) };
            match usize::try_from(n) {
                Ok(n) => {
                    self.written += n as u64;
                    data = &data[n..];
                }
                Err(_) if sd_basic::Errno::last() == sd_basic::Errno::EINTR => {}
                Err(_) => return Err("Write error".into()),
            }
        }
        Ok(())
    }

    fn flush(&mut self, least: usize) -> Result {
        if self.buffer.len() < least || self.buffer.is_empty() {
            return Ok(());
        }
        // The time is in the bytes 4 to 7.
        if self.gzip_time.is_some()
            && let Some(header) = self.buffer.get_mut(4..8)
            && let Some(time) = self.gzip_time.take()
        {
            header.copy_from_slice(&time);
        }
        let mut buffer = std::mem::take(&mut self.buffer);
        let r = self.write_all(&buffer);
        buffer.clear();
        self.buffer = buffer;
        r
    }

    pub fn write(&mut self, data: &[u8]) -> Result {
        self.position += data.len() as u64;
        if let Some(compressor) = &mut self.compressor {
            compressor
                .write(data, &mut self.buffer)
                .map_err(|_e| Error::from("Compression failed"))?;
            return self.flush(BUFFER_SIZE);
        }
        if self.buffer.len() + data.len() < BUFFER_SIZE {
            self.buffer.extend_from_slice(data);
            return Ok(());
        }
        self.flush(1)?;
        if data.len() < BUFFER_SIZE {
            self.buffer.extend_from_slice(data);
            return Ok(());
        }
        self.write_all(data)
    }

    pub fn write_zeros(&mut self, mut n: u64) -> Result {
        const ZEROS: [u8; 1024] = [0; 1024];
        while n > 0 {
            let k = n.min(ZEROS.len() as u64);
            self.write(&ZEROS[..k as usize])?;
            n -= k;
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result {
        if let Some(mut compressor) = self.compressor.take() {
            compressor
                .finish(&mut self.buffer)
                .map_err(|_e| Error::from("Compression failed"))?;
        }
        if self.pad {
            let size = self.written + self.buffer.len() as u64;
            let missing = size.next_multiple_of(BLOCK_SIZE) - size;
            self.buffer.resize(self.buffer.len() + missing as usize, 0);
        }
        self.flush(1)
    }
}

/// Contents that have to wait for what comes before them in the archive and depends on them.
#[derive(Default)]
pub(crate) struct Temporary {
    file: Option<File>,
    pub size: u64,
}

impl Temporary {
    pub fn write(&mut self, data: &[u8]) -> Result {
        if data.is_empty() {
            return Ok(());
        }
        let file = match &mut self.file {
            Some(f) => f,
            none => none.insert(
                open_tmpfile_unlinkable(None, OFlag::O_RDWR | OFlag::O_CLOEXEC)
                    .map_err(|_e| Error::from("Couldn't create temporary file"))?
                    .into(),
            ),
        };
        file.write_all(data)
            .map_err(|_e| Error::from("write function failed"))?;
        self.size += data.len() as u64;
        Ok(())
    }

    /// Writes a part of it to the archive.
    pub fn copy(&self, offset: u64, size: u64, out: &mut Output) -> Result {
        let mut buffer = vec![0; BUFFER_SIZE.min(size as usize)];
        let (mut at, end) = (offset, offset + size);
        while at < end {
            let n = (end - at).min(BUFFER_SIZE as u64) as usize;
            let file = self.file.as_ref().ok_or("Can't read temporary file")?;
            file.read_exact_at(&mut buffer[..n], at)
                .map_err(|_e| Error::from("Can't read temporary file"))?;
            out.write(&buffer[..n])?;
            at += n as u64;
        }
        Ok(())
    }
}
