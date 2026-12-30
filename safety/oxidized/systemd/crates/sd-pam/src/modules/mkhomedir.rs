//! `pam_mkhomedir.c` and `mkhomedir_helper.c`, which are under version 2 or later of the LGPL: makes the home directory from /etc/skel if there is
//! none. In C the second one is a program of its own. We are not in a program of others, and can do it here.

use std::ffi::{OsString, c_int};
use std::fmt::Display;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, open, openat, readlink};
use nix::sys::stat::{FchmodatFlags, Mode, fchmodat, mkdirat, stat};
use nix::unistd::{Gid, Uid, fchownat, symlinkat};
use sd_basic::Errno;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE};
use sd_basic::pam_util::*;
use sd_basic::user_util::Passwd;

use super::{Call, account, strtoul};
use crate::dispatch::Choice;
use crate::handle::log_without_handle;
use crate::modutil::search_key;

fn log(level: c_int, what: impl Display, e: Errno) {
    log_without_handle(level, &format!("{what}: {}", e.desc()));
}

struct Copy<'a> {
    user: &'a Passwd,
    umask: u32,
}

/// A directory that is being filled, and its path for messages.
struct Target {
    fd: OwnedFd,
    path: PathBuf,
}

impl Copy<'_> {
    fn owner(&self) -> (Option<Uid>, Option<Gid>) {
        (
            Some(Uid::from_raw(self.user.uid)),
            Some(Gid::from_raw(self.user.gid)),
        )
    }

    /// `create_homedir()`. A directory that is there already is left as it is.
    fn directory(
        &self,
        parent: &Target,
        name: &Path,
        mode: u32,
        source: &Path,
        vendor: Option<&Path>,
    ) -> Result<(), c_int> {
        let path = parent.path.join(name);
        match mkdirat(&parent.fd, name, Mode::S_IRWXU) {
            Ok(()) => {}
            Err(Errno::EEXIST) => return Ok(()),
            Err(e) => {
                let message = format!("unable to create directory {}", path.display());
                log(LOG_ERR, message, e);
                return Err(PAM_PERM_DENIED);
            }
        }
        let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let filled = openat(&parent.fd, name, flags, Mode::empty())
            .map_err(|_e| PAM_PERM_DENIED)
            .and_then(|fd| {
                let target = Target {
                    fd,
                    path: path.clone(),
                };
                self.fill(&target, mode, source, vendor)?;
                match vendor {
                    Some(v) => self.fill(&target, mode, v, None),
                    None => Ok(()),
                }
            });

        let (uid, gid) = self.owner();
        let done = fchmodat(
            &parent.fd,
            name,
            Mode::from_bits_truncate(mode),
            FchmodatFlags::NoFollowSymlink,
        )
        .and_then(|()| fchownat(&parent.fd, name, uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW));
        if let Err(e) = done {
            let message = format!("unable to change perms on directory {}", path.display());
            log(LOG_DEBUG, message, e);
            return Err(PAM_PERM_DENIED);
        }
        filled
    }

    fn fill(
        &self,
        target: &Target,
        mode: u32,
        source: &Path,
        vendor: Option<&Path>,
    ) -> Result<(), c_int> {
        if source.as_os_str().is_empty() {
            return Ok(());
        }
        let entries = std::fs::read_dir(source).map_err(|e| {
            let message = format!("unable to read directory {}", source.display());
            log(LOG_DEBUG, message, sd_basic::errno::errno_of(&e));
            PAM_PERM_DENIED
        })?;
        for entry in entries {
            let name = entry.map_err(|_e| PAM_PERM_DENIED)?.file_name();
            self.entry(target, &name, mode, source, vendor)?;
        }
        Ok(())
    }

    /// `copy_entry()`
    fn entry(
        &self,
        target: &Target,
        name: &OsString,
        mode: u32,
        source: &Path,
        vendor: Option<&Path>,
    ) -> Result<(), c_int> {
        let from = source.join(name);
        let to = target.path.join(name);
        let name = Path::new(name);
        let Ok(metadata) = std::fs::symlink_metadata(&from) else {
            return Ok(());
        };
        let denied = |what: &str, path: &Path, e: Errno| {
            log(LOG_DEBUG, format!("unable to {what} {}", path.display()), e);
            PAM_PERM_DENIED
        };
        let kind = metadata.file_type();
        if kind.is_dir() {
            let vendor = vendor.map(|v| v.join(name));
            let vendor = vendor.filter(|v| std::fs::symlink_metadata(v).is_ok());
            return self.directory(target, name, mode & !self.umask, &from, vendor.as_deref());
        }
        if kind.is_symlink() {
            let Ok(points_to) = readlink(&from) else {
                return Ok(());
            };
            match symlinkat(&*points_to, &target.fd, name) {
                Ok(()) => {}
                Err(Errno::EEXIST) => return Ok(()),
                Err(e) => return Err(denied("create link", &to, e)),
            }
            let (uid, gid) = self.owner();
            return fchownat(&target.fd, name, uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW)
                .map_err(|e| denied("change perms on link", &to, e));
        }
        if !kind.is_file() {
            return Ok(());
        }

        let source_error = |e: std::io::Error| {
            denied(
                "open or stat src file",
                &from,
                sd_basic::errno::errno_of(&e),
            )
        };
        let mut options = std::fs::OpenOptions::new();
        let options = options.read(true).custom_flags(libc::O_CLOEXEC);
        let mut file = options.open(&from).map_err(source_error)?;
        // Not of what was there a moment ago.
        let permissions = file.metadata().map_err(source_error)?.mode();
        let flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let copy = match openat(&target.fd, name, flags, Mode::S_IRUSR | Mode::S_IWUSR) {
            Ok(fd) => fd,
            Err(Errno::EEXIST) => return Ok(()),
            Err(e) => return Err(denied("open dest file", &to, e)),
        };
        let mut copy = File::from(copy);
        let permissions =
            std::fs::Permissions::from_mode((permissions | 0o222) & !self.umask & 0o7777);
        copy.set_permissions(permissions)
            .and_then(|()| {
                std::os::unix::fs::fchown(copy.as_fd(), Some(self.user.uid), Some(self.user.gid))
            })
            .map_err(|e| denied("change perms on copy", &to, sd_basic::errno::errno_of(&e)))?;

        let mut buffer = [0; 8192];
        loop {
            let step = match file.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(n) => copy.write_all(&buffer[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => Err(e),
            };
            if let Err(e) = step {
                log(
                    LOG_DEBUG,
                    "unable to perform IO",
                    sd_basic::errno::errno_of(&e),
                );
                return Err(PAM_PERM_DENIED);
            }
        }
    }
}

/// `make_parent_dirs()`
fn make_parents(dir: &str) -> Result<(), c_int> {
    // Not `parent()`, for which a slash at the end is nothing.
    let Some((parent, _)) = dir.rsplit_once('/').filter(|(p, _)| !p.is_empty()) else {
        return Ok(());
    };
    if stat(parent) != Err(Errno::ENOENT) {
        return Ok(());
    }
    make_parents(parent)?;
    match mkdirat(AT_FDCWD, parent, Mode::from_bits_truncate(0o755)) {
        Ok(()) | Err(Errno::EEXIST) => Ok(()),
        Err(e) => {
            let message = format!("unable to create directory {parent}");
            log(LOG_ERR, message, e);
            Err(PAM_PERM_DENIED)
        }
    }
}

struct Options {
    debug: bool,
    quiet: bool,
    umask: Option<String>,
    skeleton: Option<String>,
}

/// What `mkhomedir_helper` does, with the arguments that the module has for it.
fn make_home(
    user: &Passwd,
    o: &Options,
    home_mode: u32,
    vendor: Option<&Path>,
) -> Result<(), c_int> {
    let text = o.umask.as_deref().unwrap_or("0022");
    // Octal only with a 0 in front, unlike for the mode.
    let (umask, rest, fits) = strtoul(text, 0);
    if !fits || !rest.is_empty() {
        log_without_handle(LOG_ERR, &format!("Bogus umask value {text}"));
        return Err(PAM_SESSION_ERR);
    }
    let umask = umask as u32;
    let home_mode = if home_mode == 0 {
        0o777 & !umask
    } else {
        home_mode
    };
    if !user.dir.starts_with('/') {
        let message = format!("Relative user home directory {}", user.dir);
        log_without_handle(LOG_ERR, &message);
        return Err(PAM_SESSION_ERR);
    }
    make_parents(&user.dir)?;

    let Some((parent, name)) = user.dir.rsplit_once('/') else {
        return Err(PAM_SESSION_ERR);
    };
    let path = PathBuf::from(if parent.is_empty() { "/" } else { parent });
    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let fd = open(&path, flags, Mode::empty()).map_err(|e| {
        log(
            LOG_DEBUG,
            format!("unable to open parent of home directory {parent}"),
            e,
        );
        PAM_PERM_DENIED
    })?;
    let vendor = vendor
        .map(|v| v.join("skel"))
        .filter(|_| o.skeleton.is_none());
    let skeleton = o.skeleton.as_deref().unwrap_or("/etc/skel");
    let copy = Copy { user, umask };
    copy.directory(
        &Target { fd, path },
        Path::new(name),
        home_mode,
        Path::new(skeleton),
        vendor.as_deref(),
    )
}

pub(super) fn run(call: &Call) -> Result<(), c_int> {
    if call.choice == Choice::CloseSession {
        return Ok(());
    }
    let mut o = Options {
        debug: false,
        quiet: call.flags & PAM_SILENT != 0,
        umask: None,
        skeleton: None,
    };
    for arg in call.args() {
        if arg == "silent" {
            o.quiet = true;
        } else if arg == "debug" {
            o.debug = true;
        } else if let Some(v) = arg.strip_prefix("umask=") {
            o.umask = Some(v.to_owned());
        } else if let Some(v) = arg.strip_prefix("skel=") {
            o.skeleton = Some(v.to_owned());
        } else {
            call.log(LOG_ERR, &format!("unknown option: {arg}"));
        }
    }
    let Some(name) = call.handle.item_text(PAM_USER).filter(|n| !n.is_empty()) else {
        call.log(LOG_NOTICE, "Cannot obtain the user name.");
        return Err(PAM_USER_UNKNOWN);
    };
    let Some(user) = account(&name) else {
        call.log(LOG_NOTICE, "User unknown.");
        return Err(PAM_USER_UNKNOWN);
    };
    let debug = |message: &str| {
        if o.debug {
            call.log(LOG_DEBUG, message);
        }
    };
    if stat(Path::new(&user.dir)).is_ok() {
        debug(&format!("Home directory {} already exists.", user.dir));
        return Ok(());
    }
    if !o.quiet {
        call.say(
            PAM_TEXT_INFO,
            &format!("Creating directory '{}'.", user.dir),
        );
    }
    debug("Executing mkhomedir_helper.");

    let defined = |key: &[u8]| {
        let v = search_key(c"/etc/login.defs", key)?;
        Some(String::from_utf8_lossy(&v).into_owned())
    };
    let from_umask = |umask: &str| 0o777 & !(strtoul(umask, 8).0 as u32);
    let mode = if let Some(umask) = &o.umask {
        Ok(from_umask(umask))
    } else if let Some(mode) = defined(b"HOME_MODE") {
        let (n, rest, fits) = strtoul(&mode, 0);
        if fits && rest.is_empty() {
            Ok(n as u32)
        } else {
            log_without_handle(LOG_ERR, &format!("Bogus home_mode value {mode}"));
            Err(PAM_SESSION_ERR)
        }
    } else {
        Ok(from_umask(defined(b"UMASK").as_deref().unwrap_or("0022")))
    };
    let vendor = call.handle.directories.vendor.as_deref();
    let r = mode.and_then(|mode| make_home(&user, &o, mode, vendor));
    debug(&format!(
        "mkhomedir_helper returned {}",
        r.err().unwrap_or(PAM_SUCCESS)
    ));
    if r.is_err() && !o.quiet {
        let message = format!("Unable to create and initialize directory '{}'.", user.dir);
        call.say(PAM_ERROR_MSG, &message);
    }
    r
}
