//! `src/shared/password-quality-util-pwquality.c`

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use nix::unistd::{AccessFlags, access};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error, println};

use crate::settings::Settings;

const N_SUGGESTIONS: usize = 6;

/// `pwq_maybe_disable_dictionary()`: upstream looks for a file that is called exactly like the path of the dictionary,
/// but its files have endings. So nobody has the check who does not make such a file on purpose.
fn maybe_disable_dictionary(settings: &mut Settings) {
    let path = OsStr::from_bytes(settings.dict_path());
    match access(path, AccessFlags::F_OK) {
        Ok(()) => {}
        Err(Errno::ENOENT) => settings.disable_dict_check(),
        Err(e) => {
            let path = path.display();
            log_debug_errno!(
                e,
                "Failed to check if dictionary file {path} exists, ignoring"
            );
        }
    }
}

fn system_settings() -> Settings {
    let mut settings = Settings::default();
    if let Err(e) = settings.read_config(None) {
        log_debug!("Failed to read libpwquality configuration, ignoring: {e}");
    }
    maybe_disable_dictionary(&mut settings);
    settings
}

/// Prints some.
pub fn suggest_passwords() -> Result {
    let settings = system_settings();
    let mut line = Vec::from(b"Password suggestions:");
    for _ in 0..N_SUGGESTIONS {
        let password = settings.generate(64).map_err(|e| {
            log_error!("Failed to generate password, ignoring: {e}");
            Errno::EIO
        })?;
        let password = Erased::from(password.into_bytes());
        line.push(b' ');
        line.extend_from_slice(&password);
    }
    let line = Erased::from(line);
    println!("{}", String::from_utf8_lossy(&line));
    Ok(())
}

/// What is wrong with a password, if anything is.
pub fn check_password_quality(
    password: impl AsRef<[u8]>,
    old: Option<&str>,
    username: Option<&str>,
) -> Option<String> {
    system_settings()
        .check(password.as_ref(), old.map(str::as_bytes), username)
        .err()
        .map(|e| e.to_string())
}
