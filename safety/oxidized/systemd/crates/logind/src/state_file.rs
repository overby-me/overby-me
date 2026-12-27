//! What is kept in `/run/systemd/` for sd-login, and for the next start of the daemon.

use std::fmt::{Arguments, Display, Write};
use std::os::fd::{AsFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fchmod};
use sd_basic::env_file::env_file_format_assignment;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::io_util::loop_write;
use sd_basic::mkdir::{MkdirFlags, mkdir_safe_label};
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile, open_tmpfile_linkable,
};
use sd_basic::{Result, log_error_errno};

pub fn make_state_directory(path: &str) -> Result {
    mkdir_safe_label(path, 0o755, 0, 0, MkdirFlags::WARN_MODE)
        .map_err(|e| log_error_errno!(e, "Failed to create {path}/"))
}

/// A file that takes the place of the previous one once it is complete.
pub struct StateFile<'a> {
    path: &'a str,
    fd: OwnedFd,
    temp: TmpfileCleanup<'a>,
    text: String,
}

impl<'a> StateFile<'a> {
    pub fn new(path: &'a str) -> Result<Self> {
        let (fd, temp) = open_tmpfile_linkable(path, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
            .map_err(|e| log_error_errno!(e, "Failed to create state file '{path}'"))?;
        let temp = TmpfileCleanup::new(AT_FDCWD, temp);
        fchmod(&fd, Mode::from_bits_truncate(0o644)).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to set access mode for state file '{path}' to 0644"
            )
        })?;
        Ok(Self {
            path,
            fd,
            temp,
            text: "# This is private data. Do not parse.\n".into(),
        })
    }

    pub fn line(&mut self, line: Arguments<'_>) {
        let _ = writeln!(self.text, "{line}");
    }

    /// Quoted if need be, nothing if there is no value. `key` ends with an equals sign.
    pub fn assignment(&mut self, key: &str, value: Option<&str>) {
        self.text += &env_file_format_assignment(key, value);
    }

    pub fn words<T: Display>(&mut self, key: &str, words: impl Iterator<Item = T>) {
        self.text += key;
        for (i, word) in words.enumerate() {
            let _ = write!(self.text, "{}{word}", if i > 0 { " " } else { "" });
        }
        self.text.push('\n');
    }

    pub fn finish(mut self) -> Result {
        let path = self.path;
        loop_write(self.fd.as_fd(), self.text.as_bytes())
            .and_then(|()| {
                link_tmpfile(
                    self.fd.as_fd(),
                    self.temp.path(),
                    path,
                    LinkTmpfileFlags::REPLACE,
                )
            })
            .map_err(|e| log_error_errno!(e, "Failed to move '{path}' into place"))?;
        self.temp.disarm();
        Ok(())
    }
}
