//! `src/import/export-tar.c`

use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::btrfs_util::{
    BtrfsRemoveFlags, BtrfsSnapshotFlags, btrfs_might_be_subvol, btrfs_subvol_get_subtree_quota_fd,
    btrfs_subvol_remove, btrfs_subvol_snapshot_at,
};
use sd_basic::fd_util::{fd_nonblock, fd_reopen};
use sd_basic::pidref::{KillOnDrop, PidRef};
use sd_basic::process_util::{WaitFlags, pidref_wait_for_terminate_and_check};
use sd_basic::terminal_util::isatty_safe;
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_dissect::dissect_image::{DissectImageFlags, mountfsd_mount_directory_fd};
use sd_event::{EventLoop, Handler};
use sd_shared::compressor::{COMPRESS_PIPE_BUFFER_SIZE, Compression, Compressor, compressor_new};
use sd_shared::pretty_print::clear_progress_bar;
use systemd_import::import_common::{
    ImportFlags, Progress, event_add_io_or_defer, import_fork_tar_c, import_make_foreign_userns,
};

pub struct TarExport {
    flags: ImportFlags,

    /// A snapshot, if there can be one.
    temp_path: Option<String>,

    /// The compressed archive.
    output_fd: Option<OwnedFd>,
    /// The archive as it comes from the child process.
    tar_fd: Option<OwnedFd>,
    tree_fd: Option<OwnedFd>,
    userns_fd: Option<OwnedFd>,

    compress: Option<Compressor>,

    buffer: Vec<u8>,
    /// How much of the buffer is written already.
    buffer_offset: usize,

    written_uncompressed: u64,

    tar_pid: Option<PidRef>,

    /// Without quota nothing is known about the progress.
    quota_referenced: Option<u64>,
    progress: Progress,

    eof: bool,
}

impl Drop for TarExport {
    fn drop(&mut self) {
        if let Some(pidref) = self.tar_pid.take() {
            drop(KillOnDrop {
                pidref,
                signal: libc::SIGKILL,
            });
        }
        if let Some(temp_path) = self.temp_path.take() {
            let _ = btrfs_subvol_remove(&temp_path, BtrfsRemoveFlags::QUOTA);
        }
    }
}

impl TarExport {
    pub fn new() -> Self {
        Self {
            flags: ImportFlags::empty(),
            temp_path: None,
            output_fd: None,
            tar_fd: None,
            tree_fd: None,
            userns_fd: None,
            compress: None,
            buffer: Vec::new(),
            buffer_offset: 0,
            written_uncompressed: 0,
            tar_pid: None,
            quota_referenced: None,
            progress: Progress::new("Exported"),
            eof: false,
        }
    }

    fn finish(&mut self) -> Result {
        if let Some(pid) = &self.tar_pid {
            let status = pidref_wait_for_terminate_and_check(Some("tar"), pid, WaitFlags::LOG)?;
            self.tar_pid = None;
            if status != libc::EXIT_SUCCESS {
                return Err(Errno::EPROTO);
            }
        }
        self.tar_fd = None;
        Ok(())
    }

    /// Processes the next piece. False as long as there is more to come.
    fn step(&mut self) -> Result<bool> {
        while self.buffer_offset >= self.buffer.len() {
            if self.eof {
                self.finish()?;
                return Ok(true);
            }
            let (Some(tar_fd), Some(compress)) = (&self.tar_fd, &mut self.compress) else {
                return Err(Errno::EBADF);
            };
            let mut input = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
            let l = nix::unistd::read(tar_fd, &mut input)
                .map_err(|e| log_error_errno!(e, "Failed to read tar file"))?;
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

        let output_fd = self.output_fd.as_ref().ok_or(Errno::EBADF)?;
        match nix::unistd::write(output_fd, &self.buffer[self.buffer_offset..]) {
            Err(Errno::EAGAIN) => return Ok(false),
            r => {
                self.buffer_offset +=
                    r.map_err(|e| log_error_errno!(e, "Failed to write output file"))?;
            }
        }
        if let Some(total) = self.quota_referenced {
            self.progress.report(self.written_uncompressed, total);
        }
        Ok(false)
    }

    /// The handler of the event source. Returns the result once the export is over.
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

    fn open_tree(&mut self, p: &str) -> Result<OwnedFd> {
        let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        if !self.flags.contains(ImportFlags::FOREIGN_UID) {
            return open(p, flags, Mode::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open '{p}'"));
        }
        let userns_fd = import_make_foreign_userns(&mut self.userns_fd)?;
        let directory_fd = open(p, flags | OFlag::O_PATH, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open '{p}'"))?;
        let mapped_fd = mountfsd_mount_directory_fd(
            None,
            directory_fd.as_fd(),
            Some(userns_fd),
            DissectImageFlags::FOREIGN_UID,
        )
        .map_err(|e| log_error_errno!(e, "Failed to mount directory via mountfsd"))?;
        // Without O_PATH.
        fd_reopen(mapped_fd.as_fd(), flags)
            .map_err(|e| log_error_errno!(e, "Failed to re-open mapped '{p}'"))
    }

    /// `handler` has to call [`TarExport::process`].
    pub fn start<M: 'static>(
        &mut self,
        event: &mut EventLoop<M>,
        handler: Handler<M>,
        path: &str,
        fd: OwnedFd,
        compress: Compression,
        flags: ImportFlags,
    ) -> Result {
        if self.output_fd.is_some() {
            return Err(Errno::EBUSY);
        }
        let open_flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
        let sfd = open(path, open_flags, Mode::empty())?;
        let st = fstat(&sfd)?;
        fd_nonblock(fd.as_fd(), true)?;
        self.flags = flags;

        if btrfs_might_be_subvol(&st) {
            self.quota_referenced = btrfs_subvol_get_subtree_quota_fd(sfd.as_fd(), 0)
                .ok()
                .map(|q| q.referenced)
                .filter(|referenced| *referenced != u64::MAX);

            // So that the export is atomic.
            let t = tempfn_random(path, None)?;
            let snapshot_flags = BtrfsSnapshotFlags::READ_ONLY | BtrfsSnapshotFlags::RECURSIVE;
            match btrfs_subvol_snapshot_at(sfd.as_fd(), "", AT_FDCWD, &t, snapshot_flags) {
                Ok(_) => self.temp_path = Some(t),
                Err(e) => {
                    log_debug_errno!(
                        e,
                        "Couldn't create snapshot {t} of {path}, not exporting atomically"
                    );
                }
            }
        }

        self.compress = Some(compressor_new(compress)?);

        let source = event_add_io_or_defer(event, fd.as_raw_fd(), libc::EPOLLOUT, handler)?;

        let p = self.temp_path.clone().unwrap_or_else(|| path.to_owned());
        let tree_fd = self.open_tree(&p)?;
        let tree_fd = self.tree_fd.insert(tree_fd);
        let userns_fd = self.userns_fd.as_ref().map(AsFd::as_fd);
        let (tar_fd, tar_pid) =
            import_fork_tar_c(tree_fd.as_fd(), userns_fd).inspect_err(|_| event.remove(source))?;
        self.tar_fd = Some(tar_fd);
        self.tar_pid = Some(tar_pid);
        self.output_fd = Some(fd);
        Ok(())
    }
}
