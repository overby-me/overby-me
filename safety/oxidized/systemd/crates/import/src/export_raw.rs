//! `src/import/export-raw.c`

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::unlink;
use sd_basic::copy::{CopyFlags, copy_times, copy_xattr, reflink};
use sd_basic::fd_util::fd_nonblock;
use sd_basic::fs_util::open_parent;
use sd_basic::stat_util::stat_verify_regular;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::{Errno, Result, log_error_errno};
use sd_event::{EventLoop, Handler};
use sd_shared::compressor::{COMPRESS_PIPE_BUFFER_SIZE, Compression, Compressor, compressor_new};
use sd_shared::pretty_print::clear_progress_bar;
use systemd_import::import_common::{Progress, event_add_io_or_defer};

pub struct RawExport {
    input_fd: Option<OwnedFd>,
    output_fd: Option<OwnedFd>,

    compress: Option<Compressor>,

    buffer: Vec<u8>,
    /// How much of the buffer is written already.
    buffer_offset: usize,

    written_uncompressed: u64,

    size: u64,
    progress: Progress,

    eof: bool,
    tried_reflink: bool,
    tried_sendfile: bool,
}

fn sendfile(output: BorrowedFd, input: BorrowedFd, count: usize) -> Result<usize> {
    // SAFETY: without an offset there is no pointer to anything.
    let l = unsafe {
        libc::sendfile(
            output.as_raw_fd(),
            input.as_raw_fd(),
            std::ptr::null_mut(),
            count,
        )
    };
    Errno::result(l).map(|l| l as usize)
}

/// A copy of the file as it is now, that has no name and shares its blocks.
fn reflink_snapshot(fd: BorrowedFd, path: &str) -> Result<OwnedFd> {
    let mode = Mode::from_bits_truncate(0o600);
    let flags = OFlag::O_CLOEXEC | OFlag::O_RDWR;
    let new_fd = match open_parent(path, flags | OFlag::O_TMPFILE, mode) {
        Ok(fd) => fd,
        Err(_) => {
            let t = tempfn_random(path, None)?;
            let fd = open(t.as_str(), flags | OFlag::O_CREAT | OFlag::O_NOCTTY, mode)?;
            let _ = unlink(t.as_str());
            fd
        }
    };
    reflink(fd, new_fd.as_fd())?;
    Ok(new_fd)
}

impl RawExport {
    pub fn new() -> Self {
        Self {
            input_fd: None,
            output_fd: None,
            compress: None,
            buffer: Vec::new(),
            buffer_offset: 0,
            written_uncompressed: 0,
            size: 0,
            progress: Progress::new("Exported"),
            eof: false,
            tried_reflink: false,
            tried_sendfile: false,
        }
    }

    /// Processes the next piece. False as long as there is more to come.
    fn step(&mut self) -> Result<bool> {
        let (Some(input_fd), Some(output_fd), Some(compress)) =
            (&self.input_fd, &self.output_fd, &mut self.compress)
        else {
            return Err(Errno::EBADF);
        };

        if compress.compression() == Compression::None {
            if !self.tried_reflink {
                if reflink(input_fd.as_fd(), output_fd.as_fd()).is_ok() {
                    return Ok(true);
                }
                self.tried_reflink = true;
            }
            if !self.tried_sendfile {
                let count = COMPRESS_PIPE_BUFFER_SIZE;
                match sendfile(output_fd.as_fd(), input_fd.as_fd(), count) {
                    Err(Errno::EAGAIN) => return Ok(false),
                    Err(_) => self.tried_sendfile = true,
                    Ok(0) => return Ok(true),
                    Ok(l) => {
                        self.written_uncompressed += l as u64;
                        self.progress.report(self.written_uncompressed, self.size);
                        return Ok(false);
                    }
                }
            }
        }

        while self.buffer_offset >= self.buffer.len() {
            if self.eof {
                return Ok(true);
            }
            let mut input = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
            let l = nix::unistd::read(input_fd, &mut input)
                .map_err(|e| log_error_errno!(e, "Failed to read raw file"))?;
            self.buffer.clear();
            self.buffer_offset = 0;
            if l == 0 {
                self.eof = true;
                compress.finish(&mut self.buffer)
            } else {
                self.written_uncompressed += l as u64;
                compress.start(&input[..l], &mut self.buffer)
            }
            .map_err(|e| log_error_errno!(e, "Failed to encode"))?;
        }

        match nix::unistd::write(output_fd, &self.buffer[self.buffer_offset..]) {
            Err(Errno::EAGAIN) => return Ok(false),
            r => {
                self.buffer_offset +=
                    r.map_err(|e| log_error_errno!(e, "Failed to write output file"))?;
            }
        }
        self.progress.report(self.written_uncompressed, self.size);
        Ok(false)
    }

    /// The handler of the event source. Returns the result once the export is over.
    pub fn process(&mut self) -> Option<Result> {
        let r = match self.step() {
            Ok(false) => return None,
            r => r.map(drop),
        };
        if r.is_ok() {
            if isatty_safe(std::io::stderr().as_fd()) {
                clear_progress_bar(None);
            }
            if let (Some(input_fd), Some(output_fd)) = (&self.input_fd, &self.output_fd) {
                let (input, output) = (input_fd.as_fd(), output_fd.as_fd());
                let _ = copy_times(input, output, CopyFlags::CRTIME);
                let _ = copy_xattr(input, "", output, "", CopyFlags::empty());
            }
        }
        Some(r)
    }

    /// `handler` has to call [`RawExport::process`].
    pub fn start<M: 'static>(
        &mut self,
        event: &mut EventLoop<M>,
        handler: Handler<M>,
        path: &str,
        fd: OwnedFd,
        compress: Compression,
    ) -> Result {
        if self.output_fd.is_some() {
            return Err(Errno::EBUSY);
        }
        fd_nonblock(fd.as_fd(), true)?;

        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
        let sfd = open(path, flags, Mode::empty())?;
        let st = fstat(&sfd)?;
        stat_verify_regular(&st)?;
        self.size = st.st_size as u64;

        // With a snapshot the export is atomic.
        self.input_fd = Some(match reflink_snapshot(sfd.as_fd(), path) {
            Ok(tfd) => tfd,
            Err(_) => sfd,
        });

        self.compress = Some(compressor_new(compress)?);
        event_add_io_or_defer(event, fd.as_raw_fd(), libc::EPOLLOUT, handler)?;
        self.output_fd = Some(fd);
        Ok(())
    }
}
