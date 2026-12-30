//! `crypt_keyfile_device_read()` of `lib/utils.c`.

use std::fs::File;
use std::io::{IsTerminal, Read, Seek, SeekFrom};
use std::mem::ManuallyDrop;
use std::os::fd::{AsFd, FromRawFd};

use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_error};

const SIZE_MAX: usize = 8192 * 1024;

/// `None` for the standard input. Without a size the whole file, which has a limit.
pub fn read(path: Option<&str>, offset: u64, size: usize, stop_at_newline: bool) -> Result<Erased> {
    let bad = |message: &str, e: Errno| {
        log_error!("{message}");
        Err(e)
    };
    let opened;
    // SAFETY: the descriptor is that of the standard input, and is not closed here.
    let stdin = ManuallyDrop::new(unsafe { File::from_raw_fd(0) });
    let mut file: &File = match path {
        None => &stdin,
        Some(path) => match File::open(path) {
            Ok(f) => {
                opened = f;
                &opened
            }
            Err(_e) => return bad("Failed to open key file.", Errno::EINVAL),
        },
    };
    if file.as_fd().is_terminal() {
        return bad("Cannot read keyfile from a terminal.", Errno::EINVAL);
    }
    let regular = path.is_some() && file.metadata().is_ok_and(|m| m.is_file());
    let too_far = regular && file.metadata().is_ok_and(|m| offset > m.len());
    let skipped = match file.seek(SeekFrom::Start(offset)) {
        _ if too_far => 0,
        Ok(at) if path.is_some() => at,
        _ => std::io::copy(&mut file.take(offset), &mut std::io::sink()).unwrap_or(0),
    };
    if skipped != offset {
        return bad("Cannot seek to requested keyfile offset.", Errno::EINVAL);
    }
    let limit = if size == 0 { SIZE_MAX + 1 } else { size };
    let mut key = Vec::new();
    let mut newline = false;
    let r = if stop_at_newline {
        // Nothing behind the newline may be taken from whoever reads next.
        let mut byte = [0];
        loop {
            match file.read(&mut byte) {
                Ok(1) if byte[0] == b'\n' => {
                    newline = true;
                    break Ok(0);
                }
                Ok(1) if key.len() < limit => key.push(byte[0]),
                Ok(_) => break Ok(0),
                Err(e) => break Err(e),
            }
            if key.len() == limit {
                break Ok(0);
            }
        }
    } else {
        file.take(limit as u64).read_to_end(&mut key)
    };
    if path.is_none() {
        crate::again::remember_input(&key);
        if newline {
            crate::again::remember_input(b"\n");
        }
    }
    let key = Erased::from(key);
    if r.is_err() {
        return bad("Error reading passphrase.", Errno::EPIPE);
    }
    if key.is_empty() && !regular && !newline {
        return bad("Nothing to read on input.", Errno::EPIPE);
    }
    if size == 0 && key.len() == limit {
        return bad("Maximum keyfile size exceeded.", Errno::EINVAL);
    }
    if size != 0 && key.len() != size {
        return bad("Cannot read requested amount of data.", Errno::EINVAL);
    }
    Ok(key)
}
