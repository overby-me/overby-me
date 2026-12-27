//! `src/import/import-tar.c`

use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::{FileStat, Mode, fstat};
use sd_basic::btrfs_util::btrfs_subvol_make_fallback;
use sd_basic::fd_util::fd_nonblock;
use sd_basic::io_util::loop_write;
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::path_util::path_join;
use sd_basic::pidref::{KillOnDrop, PidRef};
use sd_basic::process_util::{WaitFlags, pidref_wait_for_terminate_and_check};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::terminal_util::isatty_safe;
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::{Errno, Result, log_debug, log_error_errno};
use sd_dissect::dissect_image::{
    DissectImageFlags, mountfsd_connect, mountfsd_make_directory, mountfsd_mount_directory_fd,
};
use sd_event::{EventLoop, Handler};
use sd_shared::compressor::{
    COMPRESS_PIPE_BUFFER_SIZE, Compressor, decompressor_detect, decompressor_force_off,
};
use sd_shared::import_util::import_assign_pool_quota_and_warn;
use sd_shared::install_file::{InstallFileFlags, install_file};
use sd_shared::pretty_print::clear_progress_bar;
use systemd_import::import_common::{
    ImportFlags, Progress, event_add_io_or_defer, import_fork_tar_x, import_make_foreign_userns,
    import_mangle_os_tree_fd, import_remove_tree, import_validate_local,
};

/// The archive that is read: a file of ours, or standard input.
pub struct Input {
    pub fd: OwnedFd,
    pub stat: FileStat,
}

pub struct TarImport {
    image_root: String,
    local: String,
    flags: ImportFlags,

    temp_path: Option<String>,
    final_path: Option<String>,

    input: Option<Input>,
    tar_fd: Option<OwnedFd>,
    tree_fd: Option<OwnedFd>,
    userns_fd: Option<OwnedFd>,

    compress: Option<Compressor>,

    buffer: Vec<u8>,
    buffer_size: usize,

    written_compressed: u64,

    tar_pid: Option<PidRef>,

    progress: Progress,
}

impl Drop for TarImport {
    fn drop(&mut self) {
        if let Some(pidref) = self.tar_pid.take() {
            drop(KillOnDrop {
                pidref,
                signal: libc::SIGKILL,
            });
        }
        if let Some(temp_path) = self.temp_path.take() {
            let _ = import_remove_tree(&temp_path, &mut self.userns_fd, self.flags);
        }
    }
}

impl TarImport {
    pub fn new(image_root: &str) -> Self {
        Self {
            image_root: image_root.to_owned(),
            local: String::new(),
            flags: ImportFlags::empty(),
            temp_path: None,
            final_path: None,
            input: None,
            tar_fd: None,
            tree_fd: None,
            userns_fd: None,
            compress: None,
            buffer: vec![0; COMPRESS_PIPE_BUFFER_SIZE],
            buffer_size: 0,
            written_compressed: 0,
            tar_pid: None,
            progress: Progress::new("Imported"),
        }
    }

    fn report_progress(&mut self) {
        if let Some(input) = &self.input
            && input.stat.st_mode & libc::S_IFMT == libc::S_IFREG
        {
            self.progress
                .report(self.written_compressed, input.stat.st_size as u64);
        }
    }

    fn wait_for_tar(&mut self) -> Result {
        if let Some(pid) = &self.tar_pid {
            let status = pidref_wait_for_terminate_and_check(Some("tar"), pid, WaitFlags::LOG)?;
            self.tar_pid = None;
            if status != libc::EXIT_SUCCESS {
                return Err(Errno::EPROTO);
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result {
        self.tar_fd = None;
        self.wait_for_tar()?;

        let tree_fd = self.tree_fd.as_ref().ok_or(Errno::EBADF)?;
        let userns_fd = self.userns_fd.as_ref().map(AsFd::as_fd);
        import_mangle_os_tree_fd(tree_fd.as_fd(), userns_fd, self.flags)?;

        let mut flags = InstallFileFlags::empty();
        if self.flags.contains(ImportFlags::FORCE) {
            flags |= InstallFileFlags::REPLACE;
        }
        if self.flags.contains(ImportFlags::READ_ONLY) {
            flags |= InstallFileFlags::READ_ONLY | InstallFileFlags::GRACEFUL;
        }
        if self.flags.contains(ImportFlags::SYNC) {
            flags |= InstallFileFlags::SYNCFS | InstallFileFlags::GRACEFUL;
        }
        let d = self.temp_path.as_ref().unwrap_or(&self.local);
        install_file(AT_FDCWD, d, AT_FDCWD, self.final_path.as_deref(), flags).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to move '{}' into place",
                self.final_path.as_ref().unwrap_or(&self.local)
            )
        })?;

        self.temp_path = None;
        Ok(())
    }

    fn make_foreign_directory(&mut self, d: &str) -> Result<OwnedFd> {
        let userns_fd = import_make_foreign_userns(&mut self.userns_fd)?;
        let mut mountfsd_link =
            mountfsd_connect().map_err(|e| log_error_errno!(e, "Failed to connect to mountfsd"))?;
        let directory_fd = mountfsd_make_directory(
            Some(&mut mountfsd_link),
            d,
            None,
            DissectImageFlags::empty(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to make directory via mountfsd"))?;
        mountfsd_mount_directory_fd(
            Some(&mut mountfsd_link),
            directory_fd.as_fd(),
            Some(userns_fd),
            DissectImageFlags::FOREIGN_UID,
        )
        .map_err(|e| log_error_errno!(e, "Failed mount directory via mountfsd"))
    }

    /// `root` is where `d` is placed, except in direct mode.
    fn make_directory(&self, d: &str, root: Option<&str>) -> Result<OwnedFd> {
        let r = if self.flags.contains(ImportFlags::BTRFS_SUBVOL) {
            btrfs_subvol_make_fallback(AT_FDCWD, d, 0o755)
        } else {
            nix::unistd::mkdir(d, Mode::from_bits_truncate(0o755)).map(|()| false)
        };
        let subvol = match r {
            // Otherwise somebody else has our temporary path.
            Err(Errno::EEXIST) if self.flags.contains(ImportFlags::DIRECT) => false,
            r => r.map_err(|e| log_error_errno!(e, "Failed to create directory/subvolume {d}"))?,
        };
        if subvol && self.flags.contains(ImportFlags::BTRFS_QUOTA) {
            if let Some(root) = root {
                let _ = import_assign_pool_quota_and_warn(root);
            }
            let _ = import_assign_pool_quota_and_warn(d);
        }

        let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        open(d, flags, Mode::empty()).map_err(|e| log_error_errno!(e, "Failed to open '{d}'"))
    }

    fn fork_tar(&mut self) -> Result {
        let (d, root) = if self.flags.contains(ImportFlags::DIRECT) {
            (self.local.clone(), None)
        } else {
            let final_path = path_join(&[&self.image_root, &self.local]);
            let temp_path = tempfn_random(&final_path, None)?;
            self.final_path = Some(final_path);
            self.temp_path = Some(temp_path.clone());
            (temp_path, Some(self.image_root.as_str()))
        };

        let _ = mkdir_parents_label(&d, 0o700);

        if self
            .flags
            .contains(ImportFlags::DIRECT | ImportFlags::FORCE)
        {
            let _ = rm_rf(
                &d,
                RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME,
            );
        }

        let tree_fd = if self.flags.contains(ImportFlags::FOREIGN_UID) {
            self.make_foreign_directory(&d)?
        } else {
            self.make_directory(&d, root)?
        };
        let tree_fd = self.tree_fd.insert(tree_fd);

        let userns_fd = self.userns_fd.as_ref().map(AsFd::as_fd);
        let (tar_fd, tar_pid) = import_fork_tar_x(tree_fd.as_fd(), userns_fd)?;
        self.tar_fd = Some(tar_fd);
        self.tar_pid = Some(tar_pid);
        Ok(())
    }

    /// Decodes what is in the buffer and passes it to tar.
    fn push(&mut self) -> Result {
        let (Some(compress), Some(tar_fd)) = (&mut self.compress, &self.tar_fd) else {
            return Err(Errno::EBADF);
        };
        let data = &self.buffer[..self.buffer_size];
        compress
            .push(data, &mut |p| loop_write(tar_fd.as_fd(), p))
            .map_err(|e| {
                log_error_errno!(e, "Failed to decode and write");
                // The exit status says more.
                if e == Errno::EPIPE {
                    self.wait_for_tar().err().unwrap_or(e)
                } else {
                    e
                }
            })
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
            self.fork_tar()?;
        }

        self.push()?;
        self.written_compressed += self.buffer_size as u64;
        self.buffer_size = 0;

        if l == 0 {
            self.finish()?;
            return Ok(true);
        }
        self.report_progress();
        Ok(false)
    }

    /// The handler of the event source. Returns the result once the import is over.
    pub fn process(&mut self) -> Option<Result> {
        let r = match self.step() {
            Ok(false) => return None,
            r => r.map(drop),
        };
        if r.is_ok() && isatty_safe(std::io::stderr().as_fd()) {
            clear_progress_bar(None);
        }
        Some(r)
    }

    /// `handler` has to call [`TarImport::process`].
    pub fn start<M: 'static>(
        &mut self,
        event: &mut EventLoop<M>,
        handler: Handler<M>,
        fd: OwnedFd,
        local: &str,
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
        let stat = fstat(&fd)?;
        event_add_io_or_defer(event, fd.as_raw_fd(), libc::EPOLLIN, handler)?;
        self.input = Some(Input { fd, stat });
        Ok(())
    }
}
