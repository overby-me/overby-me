//! `src/import/import-raw.c`

use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::{FileStat, Mode, fstat};
use nix::unistd::{Whence, fsync, ftruncate, lseek, unlink};
use sd_basic::copy::{CopyFlags, copy_times, copy_xattr, reflink};
use sd_basic::fd_util::fd_nonblock;
use sd_basic::format_util::format_bytes;
use sd_basic::io_util::{loop_write, sparse_write};
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::stat_util::stat_verify_regular_or_block;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info};
use sd_event::{EventLoop, Handler};
use sd_shared::compressor::{
    COMPRESS_PIPE_BUFFER_SIZE, Compression, Compressor, decompressor_detect, decompressor_force_off,
};
use sd_shared::import_util::import_set_nocow_and_log;
use sd_shared::install_file::{InstallFileFlags, install_file};
use sd_shared::log_error_synthetic;
use sd_shared::pretty_print::clear_progress_bar;
use systemd_import::import_common::{
    ImportFlags, Progress, event_add_io_or_defer, import_validate_local, import_zero_fill,
};
use systemd_import::qcow2_util::{qcow2_convert, qcow2_detect};

use crate::import_tar::Input;

fn is_type(st: &FileStat, kind: libc::mode_t) -> bool {
    st.st_mode & libc::S_IFMT == kind
}

struct Output {
    fd: OwnedFd,
    stat: FileStat,
}

pub struct RawImport {
    image_root: String,
    local: String,
    flags: ImportFlags,

    temp_path: Option<String>,
    final_path: Option<String>,

    input: Option<Input>,
    output: Option<Output>,

    compress: Option<Compressor>,

    buffer: Vec<u8>,
    buffer_size: usize,

    written_compressed: u64,
    written_uncompressed: u64,

    progress: Progress,

    /// `None` to replace the whole file.
    offset: Option<u64>,
    size_max: Option<u64>,
}

fn unlink_temporary(path: &mut Option<String>) {
    if let Some(path) = path.take() {
        let _ = unlink(path.as_str());
    }
}

impl Drop for RawImport {
    fn drop(&mut self) {
        unlink_temporary(&mut self.temp_path);
    }
}

impl RawImport {
    pub fn new(image_root: &str) -> Self {
        Self {
            image_root: image_root.to_owned(),
            local: String::new(),
            flags: ImportFlags::empty(),
            temp_path: None,
            final_path: None,
            input: None,
            output: None,
            compress: None,
            buffer: vec![0; COMPRESS_PIPE_BUFFER_SIZE],
            buffer_size: 0,
            written_compressed: 0,
            written_uncompressed: 0,
            progress: Progress::new("Imported"),
            offset: None,
            size_max: None,
        }
    }

    fn input(&self) -> Result<&Input> {
        self.input.as_ref().ok_or(Errno::EBADF)
    }

    fn output(&self) -> Result<&Output> {
        self.output.as_ref().ok_or(Errno::EBADF)
    }

    fn report_progress(&mut self) {
        if let Some(input) = &self.input
            && is_type(&input.stat, libc::S_IFREG)
        {
            self.progress
                .report(self.written_compressed, input.stat.st_size as u64);
        }
    }

    fn maybe_convert_qcow2(&mut self) -> Result {
        if !self.flags.contains(ImportFlags::CONVERT_QCOW2)
            || self.flags.contains(ImportFlags::DIRECT)
        {
            return Ok(());
        }
        let Some(final_path) = &self.final_path else {
            return Ok(());
        };
        let output = self.output.as_mut().ok_or(Errno::EBADF)?;
        if !qcow2_detect(output.fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to detect whether this is a QCOW2 image"))?
        {
            return Ok(());
        }

        let t = tempfn_random(final_path, None)?;
        let flags =
            OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
        let converted_fd = open(t.as_str(), flags, Mode::from_bits_truncate(0o664))
            .map_err(|e| log_error_errno!(e, "Failed to create {t}"))?;
        import_set_nocow_and_log(converted_fd.as_fd(), &t);

        log_info!("Unpacking QCOW2 file.");
        if let Err(e) = qcow2_convert(output.fd.as_fd(), converted_fd.as_fd()) {
            log_error_errno!(e, "Failed to convert qcow2 image");
            unlink_temporary(&mut Some(t));
            return Err(e);
        }

        unlink_temporary(&mut self.temp_path);
        self.temp_path = Some(t);
        output.fd = converted_fd;
        Ok(())
    }

    fn finish(&mut self) -> Result {
        let output = self.output()?;
        if self.flags.contains(ImportFlags::ZERO_FILL)
            && let (Some(offset), Some(size_max)) = (self.offset, self.size_max)
        {
            import_zero_fill(
                output.fd.as_fd(),
                offset,
                size_max,
                self.written_uncompressed,
            )?;
        }

        if is_type(&output.stat, libc::S_IFBLK) {
            if self.flags.contains(ImportFlags::SYNC) {
                fsync(&output.fd)
                    .map_err(|e| log_error_errno!(e, "Failed to synchronize block device"))?;
            }
            return Ok(());
        }

        // With an offset only a part of the file is ours, so its properties stay.
        if self.offset.is_none() {
            // The end of a sparse file is not written.
            if self.written_uncompressed > 0 {
                ftruncate(&output.fd, self.written_uncompressed as libc::off_t)
                    .map_err(|e| log_error_errno!(e, "Failed to truncate file"))?;
            }

            self.maybe_convert_qcow2()?;

            let (input, output) = (self.input()?, self.output()?);
            if is_type(&input.stat, libc::S_IFREG) {
                let (input, output) = (input.fd.as_fd(), output.fd.as_fd());
                let _ = copy_times(input, output, CopyFlags::CRTIME);
                let _ = copy_xattr(input, "", output, "", CopyFlags::empty());
            }
        }

        let mut flags = InstallFileFlags::empty();
        flags.set(
            InstallFileFlags::REPLACE,
            self.flags.contains(ImportFlags::FORCE),
        );
        flags.set(
            InstallFileFlags::READ_ONLY,
            self.flags.contains(ImportFlags::READ_ONLY),
        );
        flags.set(
            InstallFileFlags::FSYNC_FULL,
            self.flags.contains(ImportFlags::SYNC),
        );
        let source = self.temp_path.as_ref().unwrap_or(&self.local);
        install_file(
            AT_FDCWD,
            source,
            AT_FDCWD,
            self.final_path.as_deref(),
            flags,
        )
        .map_err(|e| log_error_errno!(e, "Failed to move image into place"))?;
        self.temp_path = None;

        log_info!("Wrote {}.", format_bytes(self.written_uncompressed));
        Ok(())
    }

    fn open_disk(&mut self) -> Result {
        let base = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
        let mode = Mode::from_bits_truncate(0o664);
        let fd = if self.flags.contains(ImportFlags::DIRECT) {
            let _ = mkdir_parents_label(&self.local, 0o700);

            // Like ">" of a shell, except with an offset: then we work on a part of something that exists.
            let whole = if self.offset.is_none() {
                OFlag::O_TRUNC | OFlag::O_CREAT
            } else {
                OFlag::empty()
            };
            let fd = open(self.local.as_str(), base | whole, mode)
                .map_err(|e| log_error_errno!(e, "Failed to open destination '{}'", self.local))?;
            if self.offset.is_none() {
                import_set_nocow_and_log(fd.as_fd(), &self.local);
            }
            fd
        } else {
            let final_path = format!("{}/{}.raw", self.image_root, self.local);
            let t = tempfn_random(&final_path, None)?;
            self.final_path = Some(final_path);
            let t = self.temp_path.insert(t);
            let _ = mkdir_parents_label(t, 0o700);
            let fd = open(t.as_str(), base | OFlag::O_CREAT | OFlag::O_EXCL, mode)
                .map_err(|e| log_error_errno!(e, "Failed to open destination '{t}'"))?;
            import_set_nocow_and_log(fd.as_fd(), t);
            fd
        };

        let stat = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat() output file"))?;
        let output = self.output.insert(Output { fd, stat });
        stat_verify_regular_or_block(&stat).map_err(|e| {
            log_error_synthetic!(e, "Target file is not a regular file or block device.")
        })?;
        if let Some(offset) = self.offset {
            lseek(&output.fd, offset as libc::off_t, Whence::SeekSet)
                .map_err(|e| log_error_errno!(e, "Failed to seek to offset"))?;
        }
        Ok(())
    }

    fn try_reflink(&self) -> Result<bool> {
        if self
            .compress
            .as_ref()
            .is_none_or(|c| c.compression() != Compression::None)
            || self.offset.is_some()
            || self.size_max.is_some()
        {
            return Ok(false);
        }
        let (input, output) = (self.input()?, self.output()?);
        if !is_type(&input.stat, libc::S_IFREG) || !is_type(&output.stat, libc::S_IFREG) {
            return Ok(false);
        }

        // Only if we read from the beginning of the file.
        let p = lseek(&input.fd, 0, Whence::SeekCur)
            .map_err(|e| log_error_errno!(e, "Failed to read file offset of input file"))?;
        if p as u64 != self.buffer_size as u64 {
            return Ok(false);
        }

        match reflink(input.fd.as_fd(), output.fd.as_fd()) {
            Ok(()) => Ok(true),
            Err(e) => {
                log_debug_errno!(e, "Couldn't establish reflink, using copy");
                Ok(false)
            }
        }
    }

    /// Decodes what is in the buffer and writes it.
    fn push(&mut self) -> Result {
        let (Some(compress), Some(output)) = (&mut self.compress, &self.output) else {
            return Err(Errno::EBADF);
        };
        let (written, offset, size_max) =
            (&mut self.written_uncompressed, self.offset, self.size_max);
        let sparse = is_type(&output.stat, libc::S_IFREG) && offset.is_none();
        let write = |p: &[u8]| {
            if *written >= u64::MAX - p.len() as u64 {
                return Err(log_error_synthetic!(
                    Errno::EOVERFLOW,
                    "File too large, overflow"
                ));
            }
            // We have the data already, so what still fits is written.
            let left = size_max.map_or(u64::MAX, |max| max.saturating_sub(*written));
            let n = left.min(p.len() as u64) as usize;
            if n > 0 {
                if sparse {
                    let l = sparse_write(output.fd.as_fd(), &p[..n], 64)
                        .map_err(|e| log_error_errno!(e, "Failed to write file"))?;
                    if l < n {
                        return Err(log_error_synthetic!(Errno::EIO, "Short write"));
                    }
                } else {
                    loop_write(output.fd.as_fd(), &p[..n])
                        .map_err(|e| log_error_errno!(e, "Failed to write file"))?;
                }
                *written += n as u64;
            }
            if n < p.len() {
                return Err(log_error_synthetic!(Errno::E2BIG, "File too large"));
            }
            Ok(())
        };
        let mut write = write;
        compress
            .push(&self.buffer[..self.buffer_size], &mut write)
            .map_err(|e| log_error_errno!(e, "Failed to decode and write"))
    }

    /// Reads and processes the next piece. False as long as there is more to come.
    fn step(&mut self) -> Result<bool> {
        let input = self.input.as_ref().ok_or(Errno::EBADF)?;
        let l = match nix::unistd::read(&input.fd, &mut self.buffer[self.buffer_size..]) {
            Err(Errno::EAGAIN) => return Ok(false),
            r => r.map_err(|e| log_error_errno!(e, "Failed to read input file"))?,
        };
        self.buffer_size += l;

        if self.compress.is_none() {
            if l == 0 {
                log_debug!(
                    "File too short to be compressed, as no compression signature fits in, thus assuming uncompressed."
                );
                decompressor_force_off(&mut self.compress);
            } else if !decompressor_detect(&mut self.compress, &self.buffer[..self.buffer_size])
                .map_err(|e| log_error_errno!(e, "Failed to detect file compression"))?
            {
                return Ok(false);
            }
            self.open_disk()?;
            if self.try_reflink()? {
                return Ok(true);
            }
        }

        self.push()?;
        self.written_compressed += self.buffer_size as u64;
        self.buffer_size = 0;

        if l == 0 {
            return Ok(true);
        }
        self.report_progress();
        Ok(false)
    }

    /// The handler of the event source. Returns the result once the import is over.
    pub fn process(&mut self) -> Option<Result> {
        match self.step() {
            Ok(false) => None,
            Ok(true) => {
                if isatty_safe(std::io::stderr().as_fd()) {
                    clear_progress_bar(None);
                }
                Some(self.finish())
            }
            Err(e) => Some(Err(e)),
        }
    }

    /// `handler` has to call [`RawImport::process`].
    pub fn start<M: 'static>(
        &mut self,
        event: &mut EventLoop<M>,
        handler: Handler<M>,
        fd: OwnedFd,
        local: &str,
        (offset, size_max): (Option<u64>, Option<u64>),
        flags: ImportFlags,
    ) -> Result {
        if !import_validate_local(local, flags) {
            return Err(Errno::EINVAL);
        }
        if self.input.is_some() {
            return Err(Errno::EBUSY);
        }
        fd_nonblock(fd.as_fd(), true)?;
        self.local = local.to_owned();
        self.flags = flags;
        self.offset = offset;
        self.size_max = size_max;
        let stat = fstat(&fd)?;
        event_add_io_or_defer(event, fd.as_raw_fd(), libc::EPOLLIN, handler)?;
        self.input = Some(Input { fd, stat });
        Ok(())
    }
}
