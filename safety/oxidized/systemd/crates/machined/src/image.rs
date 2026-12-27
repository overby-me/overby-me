//! Cleaning up the pool of images.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, OwnedFd};

use nix::fcntl::OFlag;
use sd_basic::errno::errno_of;
use sd_basic::fileio::{LONG_LINE_MAX, read_nul_string};
use sd_basic::log::LOG_DEBUG;
use sd_basic::os_util::ImageClass;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork, report_errno_and_exit};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::tmpfile_util::open_tmpfile_unlinkable;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_bus::BusResult;
use sd_machine_shared::discover_image::{
    image_discover, image_is_hidden, image_is_host, image_is_vendor, image_remove,
};
use sd_shared::log_full_synthetic;

use crate::machine_dbus::errnof;
use crate::machined::Manager;
use crate::operation::{OperationId, operation_new};

sd_basic::string_table! {
    pub enum ImageCleanPoolMode { RemoveAll = "all", RemoveHidden = "hidden" }
}

/// Checks the first entry of what [`image_clean_pool_operation`] writes: whether it was successful, and if not the name
/// of the image it failed at.
pub fn clean_pool_read_first_entry(file: &mut BufReader<File>, child_error: Result) -> BusResult {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| log_debug_errno!(e, "Failed to seek to the beginning of tmp file"))?;

    let mut success = [0; 1];
    if let Err(e) = file.read_exact(&mut success) {
        let e = if e.raw_os_error().is_some() {
            errno_of(&e)
        } else {
            Errno::EIO
        };
        log_debug_errno!(e, "Received unexpected amount of 0 bytes");
        child_error?;
        return Err(e.into());
    }
    let success = success[0] != 0;

    if let Err(e) = child_error {
        if success {
            log_debug!(
                "Child process exited with an error. We expected a name of the image which caused the failure \
                 in the tmp file, but it failed as well."
            );
            return Err(e.into());
        }
        let name = match read_nul_string(file, LONG_LINE_MAX) {
            Ok(Some(name)) => String::from_utf8_lossy(&name).into_owned(),
            r => {
                log_debug_errno!(
                    r.err().unwrap_or(Errno::EIO),
                    "Failed to read nul-terminated string from tmp file"
                );
                return Err(e.into());
            }
        };
        log_debug_errno!(e, "Failed to remove image '{name}'");
        return Err(errnof(e, format_args!("Failed to remove image '{name}'")));
    }
    if !success {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::ESTALE,
            "Inconsistent state of the temporary file."
        )
        .into());
    }
    Ok(())
}

/// The name of the next image that was removed and its size, `None` at the end.
pub fn clean_pool_read_next_entry(file: &mut BufReader<File>) -> Result<Option<(String, u64)>> {
    let Some(name) = read_nul_string(file, LONG_LINE_MAX)
        .map_err(|e| log_debug_errno!(e, "Failed to read nul-terminated string"))?
    else {
        return Ok(None);
    };
    let mut usage = [0; 8];
    file.read_exact(&mut usage).map_err(|e| {
        let e = if e.raw_os_error().is_some() {
            errno_of(&e)
        } else {
            Errno::EIO
        };
        log_debug_errno!(e, "Received unexpected amount of bytes")
    })?;
    Ok(Some((
        String::from_utf8_lossy(&name).into_owned(),
        u64::from_ne_bytes(usage),
    )))
}

fn clean_pool(scope: RuntimeScope, mode: ImageCleanPoolMode, result_fd: OwnedFd) -> Result {
    let images = image_discover(Some(scope), ImageClass::Machine, None)
        .map_err(|e| log_debug_errno!(e, "Failed to discover images"))?;
    let mut f = File::from(result_fd);
    f.write_all(&[1])
        .map_err(|e| log_debug_errno!(e, "Failed to write to tmp file"))?;

    for image in images.values() {
        if image_is_vendor(image)
            || image_is_host(image)
            || (mode == ImageCleanPoolMode::RemoveHidden && !image_is_hidden(image))
        {
            continue;
        }
        let name = [image.name.as_bytes(), &[0]].concat();
        match image_remove(image, scope) {
            Err(Errno::EBUSY) => {
                log_debug!(
                    "Keeping image '{}' because it's currently used.",
                    image.name
                );
                continue;
            }
            Err(e) => {
                log_debug_errno!(e, "Failed to remove image '{}'", image.name);
                // Instead of what was removed, at which image it failed.
                let r = f
                    .set_len(0)
                    .and_then(|()| f.seek(SeekFrom::Start(0)))
                    .and_then(|_| f.write_all(&[0]))
                    .and_then(|()| f.write_all(&name));
                if let Err(e) = r {
                    log_debug_errno!(
                        e,
                        "Failed to truncate, rewind, or write to tmp file, ignoring"
                    );
                }
                return Err(e);
            }
            Ok(()) => (),
        }
        f.write_all(&name)
            .map_err(|e| log_debug_errno!(e, "Failed to write image name to tmp file"))?;
        f.write_all(&image.usage_exclusive.to_ne_bytes())
            .map_err(|e| log_debug_errno!(e, "Failed to write image's usage to tmp file"))?;
    }
    Ok(())
}

/// What was removed is in `extra_fd` of the operation: a file and not a pipe, because it can get large.
pub fn image_clean_pool_operation(
    m: &mut Manager,
    mode: ImageCleanPoolMode,
) -> Result<OperationId> {
    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_debug_errno!(e, "Failed to create pipe"))?;
    let result_fd = open_tmpfile_unlinkable(None, OFlag::O_RDWR | OFlag::O_CLOEXEC)
        .map_err(|e| log_debug_errno!(e, "Failed to open tmpfile"))?;

    let child = match pidref_safe_fork("(sd-clean)", ForkFlags::RESET_SIGNALS)
        .map_err(|e| log_debug_errno!(e, "Failed to fork()"))?
    {
        ForkResult::Parent(child) => child,
        ForkResult::Child(_) => {
            drop(errno_read);
            let r = clean_pool(m.runtime_scope, mode, result_fd);
            report_errno_and_exit(errno_write.as_fd(), r)
        }
    };
    drop(errno_write);

    let id = operation_new(m, None, child, errno_read)?;
    m.operations[&id].extra_fd = Some(result_fd);
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(contents: &[u8]) -> BufReader<File> {
        let fd = open_tmpfile_unlinkable(Some("/tmp"), OFlag::O_RDWR | OFlag::O_CLOEXEC).unwrap();
        let mut f = File::from(fd);
        f.write_all(contents).unwrap();
        BufReader::new(f)
    }

    #[test]
    fn results_of_the_child() {
        let mut f = file(b"\x01foo\0\x02\0\0\0\0\0\0\0.bar\0\xff\xff\xff\xff\xff\xff\xff\xff");
        clean_pool_read_first_entry(&mut f, Ok(())).unwrap();
        assert_eq!(
            clean_pool_read_next_entry(&mut f),
            Ok(Some(("foo".into(), 2)))
        );
        assert_eq!(
            clean_pool_read_next_entry(&mut f),
            Ok(Some((".bar".into(), u64::MAX)))
        );
        assert_eq!(clean_pool_read_next_entry(&mut f), Ok(None));

        let e = clean_pool_read_first_entry(&mut file(b"\0foo\0"), Err(Errno::EPERM)).unwrap_err();
        assert_eq!(
            e.message,
            "Failed to remove image 'foo': Operation not permitted"
        );
        let e = clean_pool_read_first_entry(&mut file(b""), Err(Errno::EPERM)).unwrap_err();
        assert_eq!(e.errno(), Errno::EPERM);
        let e = clean_pool_read_first_entry(&mut file(b"\0"), Ok(())).unwrap_err();
        assert_eq!(e.errno(), Errno::ESTALE);
    }
}
