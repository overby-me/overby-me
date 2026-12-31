//! The file that takes the place of another one. The ports of gzip and xz have the same copy of this file.

use std::ffi::CString;
use std::fs::{File, FileTimes, Metadata, OpenOptions, Permissions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

/// The name of the file that is not finished, for `remove_unfinished`.
static UNFINISHED: AtomicPtr<libc::c_char> = AtomicPtr::new(ptr::null_mut());

/// Only calls what a signal handler may call.
extern "C" fn remove_unfinished(signal: libc::c_int) {
    let name = UNFINISHED.swap(ptr::null_mut(), Ordering::SeqCst);
    unsafe {
        if !name.is_null() {
            libc::unlink(name);
        }
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

fn set_unfinished(path: Option<&Path>) {
    let name = path.and_then(|path| CString::new(path.as_os_str().as_bytes()).ok());
    let name = name.map_or(ptr::null_mut(), CString::into_raw);
    // The old name is never freed, since the handler may be at it.
    UNFINISHED.store(name, Ordering::SeqCst);
}

fn catch_signals() {
    let handler = remove_unfinished as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGXCPU,
        libc::SIGXFSZ,
    ] {
        unsafe {
            // Who started us can have it ignored, as `nohup` does.
            if libc::signal(signal, handler) == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
    }
}

/// Nobody else may read it before `finish`, and it is gone again without that.
pub struct Replacement {
    pub file: File,
    path: PathBuf,
    is_finished: bool,
}

impl Replacement {
    /// With `force` it can take the place of an older one.
    pub fn create(path: &Path, force: bool) -> io::Result<Self> {
        if force {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        catch_signals();
        let mut options = OpenOptions::new();
        let file = options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        set_unfinished(Some(path));
        Ok(Self {
            file,
            path: path.to_path_buf(),
            is_finished: false,
        })
    }

    /// Gives it the owner, the permissions and the times of the original, as far as we are allowed to.
    pub fn finish(mut self, original: &Metadata) -> io::Result<()> {
        let mode = original.mode();
        let _ = fchown(&self.file, Some(original.uid()), None);
        let has_group = self.file.metadata()?.gid() == original.gid()
            || fchown(&self.file, None, Some(original.gid())).is_ok();
        // In another group nobody may do more than before: what the group may, others have to be allowed as well.
        let others = mode & 0o007 & (mode >> 3);
        let mode = if has_group {
            mode & 0o777
        } else {
            (mode & 0o700) | (others << 3) | others
        };
        self.file.set_permissions(Permissions::from_mode(mode))?;
        let times = FileTimes::new()
            .set_accessed(original.accessed()?)
            .set_modified(original.modified()?);
        let _ = self.file.set_times(times);
        self.is_finished = true;
        set_unfinished(None);
        Ok(())
    }
}

impl Drop for Replacement {
    fn drop(&mut self) {
        if !self.is_finished {
            let _ = std::fs::remove_file(&self.path);
            set_unfinished(None);
        }
    }
}
