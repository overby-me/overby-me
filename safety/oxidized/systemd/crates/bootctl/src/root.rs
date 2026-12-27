//! The root directory that is worked on, from the command line or a Varlink call.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::fd_util::{XAT_FDROOT, fd_get_path, fd_verify_safe_flags_full};
use sd_basic::path_util::{empty_or_root, path_startswith};
use sd_basic::stat_util::fd_verify_directory;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_boot_shared::find_esp::BootPartition;
use sd_shared::log_error_synthetic;
use sd_varlink::Link;

use crate::Args;

pub struct Root {
    /// `None` for the one of the host
    pub path: Option<String>,
    fd: Option<OwnedFd>,
}

impl Root {
    pub fn from_cmdline(args: &Args) -> Result<Self> {
        let fd = args
            .root
            .as_deref()
            .map(|root| {
                open(
                    root,
                    OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH,
                    Mode::empty(),
                )
                .map_err(|e| log_error_errno!(e, "Failed to open root directory '{root}'"))
            })
            .transpose()?;
        Ok(Self {
            path: args.root.clone(),
            fd,
        })
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_ref().map_or(XAT_FDROOT, AsFd::as_fd)
    }

    /// The path for messages, empty for the host.
    pub fn prefix(&self) -> &str {
        self.path.as_deref().unwrap_or_default()
    }

    /// `acquire_esp()` and `acquire_xbootldr()` return paths with the root.
    pub fn strip(&self, what: &str, mut p: BootPartition) -> Result<BootPartition> {
        let Some(root) = &self.path else { return Ok(p) };
        let Some(e) = path_startswith(&p.path, root) else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "{what} path '{}' not below specified root '{root}', refusing.",
                p.path
            ));
        };
        p.path = e.to_owned();
        Ok(p)
    }
}

/// `rootFileDescriptor` and `rootDirectory`: one of them, both, or none.
pub struct RootParameter {
    pub fd_index: u32,
    pub path: Option<String>,
}

impl Default for RootParameter {
    fn default() -> Self {
        Self {
            fd_index: u32::MAX,
            path: None,
        }
    }
}

impl RootParameter {
    /// An error of the caller has been sent already when this returns one.
    pub fn open(&mut self, link: &Link<()>) -> Result<Root> {
        let mut path = self.path.take();
        if self.fd_index != u32::MAX {
            let fd = link
                .peek_dup_fd(self.fd_index as usize)
                .map_err(|e| log_debug_errno!(e, "Failed to acquire root fd from Varlink"))?;
            if fd_verify_safe_flags_full(fd.as_fd(), OFlag::O_DIRECTORY).is_err() {
                link.error_invalid_parameter_name("rootFileDescriptor")?;
                return Err(Errno::EINVAL);
            }
            fd_verify_directory(fd.as_fd()).map_err(|e| {
                log_debug_errno!(e, "Specified file descriptor does not refer to a directory")
            })?;
            if path.is_none() {
                let p = fd_get_path(fd.as_fd())
                    .map_err(|e| log_debug_errno!(e, "Failed to get path of file descriptor"))?;
                path = Some(p).filter(|p| !empty_or_root(Some(p)));
            }
            return Ok(Root { path, fd: Some(fd) });
        }

        let fd = path
            .as_deref()
            .map(|p| {
                open(
                    p,
                    OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
                    Mode::empty(),
                )
                .map_err(|e| log_debug_errno!(e, "Failed to open '{p}'"))
            })
            .transpose()?;
        Ok(Root { path, fd })
    }
}
