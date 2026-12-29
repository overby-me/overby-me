//! `src/cryptenroll/cryptenroll-password.c`

use sd_basic::ask_password_api::{AskPasswordFlags, AskPasswordRequest, ask_password_auto};
use sd_basic::env_util::getenv_steal_erase;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::escape::cescape;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::memory_util::Erased;
use sd_basic::password_quality_util::{check_password_quality, suggest_passwords};
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_error, log_error_errno, log_info, log_warning};
use sd_shared::cryptsetup_util::{CRYPT_ANY_SLOT, CryptDevice};
use sd_shared::log_error_synthetic;

use crate::context::EnrollContext;

const N_ATTEMPTS: u32 = 4;

/// The slot that the passphrase was for, and the volume key.
pub type Unlocked = (i32, Erased);

pub fn load_volume_key_empty(cd: &CryptDevice) -> Result<Unlocked> {
    cd.volume_key_get(CRYPT_ANY_SLOT, b"")
        .map_err(|e| log_error_errno!(e, "Provided empty password did not work"))
}

pub fn load_volume_key_keyfile(c: &EnrollContext, cd: &CryptDevice) -> Result<Unlocked> {
    let path = c.unlock_keyfile.as_deref().ok_or(Errno::EINVAL)?;
    let flags = ReadFullFileFlags::SECURE
        | ReadFullFileFlags::WARN_WORLD_READABLE
        | ReadFullFileFlags::CONNECT_SOCKET
        | ReadFullFileFlags::FAIL_WHEN_LARGER;
    let password = read_full_file_full(AT_FDCWD, path, None, Some(4 << 20), flags, None)
        .map(Erased::from)
        .map_err(|e| log_error_errno!(e, "Reading keyfile {path} failed"))?;
    cd.volume_key_get(CRYPT_ANY_SLOT, &password)
        .map_err(|e| log_error_errno!(e, "Unlocking via keyfile failed"))
}

pub fn load_volume_key_password(c: &EnrollContext, cd: &CryptDevice) -> Result<Unlocked> {
    if let Some(password) = &c.unlock_password {
        return cd
            .volume_key_get(CRYPT_ANY_SLOT, password)
            .map_err(|e| log_error_errno!(e, "Provided unlock password did not work"));
    }
    let password = getenv_steal_erase("PASSWORD")
        .map_err(|e| log_error_errno!(e, "Failed to acquire password from environment"))?;
    if let Some(password) = password {
        let password = Erased::from(password.into_bytes());
        return cd.volume_key_get(CRYPT_ANY_SLOT, &password).map_err(|e| {
            log_error_errno!(
                e,
                "Password from environment variable $PASSWORD did not work"
            )
        });
    }
    if !c.interactive {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "Password querying disabled via 'headless' option, but no password provided for disk {}.",
            c.node
        ));
    }

    let question = format!("Please enter current passphrase for disk {}:", c.node);
    let id = format!("cryptenroll:{}", cescape(&c.node));
    let request = AskPasswordRequest {
        message: Some(&question),
        icon: Some("drive-harddisk"),
        id: Some(&id),
        keyring: Some("cryptenroll"),
        credential: Some("cryptenroll.passphrase"),
        until: USEC_INFINITY,
        ..Default::default()
    };
    let mut flags = AskPasswordFlags::PUSH_CACHE | AskPasswordFlags::ACCEPT_CACHED;
    for _ in 0..N_ATTEMPTS {
        let passwords = ask_password_auto(&request, flags)
            .map_err(|e| log_error_errno!(e, "Failed to query password"))?;
        let mut r = Err(Errno::EPERM);
        for p in passwords.iter() {
            r = cd.volume_key_get(CRYPT_ANY_SLOT, p.as_bytes());
            if r.is_ok() {
                break;
            }
        }
        match r {
            Ok(k) => return Ok(k),
            Err(e) => log_error_errno!(e, "Password not correct, please try again"),
        };
        flags.remove(AskPasswordFlags::ACCEPT_CACHED);
    }
    Err(log_error_synthetic!(
        Errno::ENOKEY,
        "Too many attempts, giving up."
    ))
}

/// Asks for a new secret twice, until both answers are the same.
pub fn ask_twice(
    question: &str,
    request: AskPasswordRequest<'_>,
    n_attempts: u32,
    failed: &str,
    different: &str,
) -> Result<Erased> {
    let ask = |message: &str| {
        let request = AskPasswordRequest {
            message: Some(message),
            ..request
        };
        ask_password_auto(&request, AskPasswordFlags::empty())
            .map_err(|e| log_error_errno!(e, "{failed}"))
    };
    for _ in 0..n_attempts {
        let first = ask(&format!("{question}:"))?;
        let second = ask(&format!("{question} (repeat):"))?;
        if first == second {
            let answer = first.first().ok_or(Errno::ENODATA)?;
            return Ok(Erased::from(answer.clone().into_bytes()));
        }
        log_error!("{different}");
    }
    Err(log_error_synthetic!(
        Errno::ENOKEY,
        "Too many attempts, giving up."
    ))
}

fn new_password(c: &EnrollContext, node: &str) -> Result<Erased> {
    if let Some(password) = &c.passphrase {
        return Ok(password.clone());
    }
    let password = getenv_steal_erase("NEWPASSWORD")
        .map_err(|e| log_error_errno!(e, "Failed to acquire password from environment"))?;
    if let Some(password) = password {
        return Ok(Erased::from(password.into_bytes()));
    }
    if !c.interactive {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "Password querying disabled via 'headless' option, but no new password provided."
        ));
    }
    let _ = suggest_passwords();
    let id = format!("cryptenroll-new:{}", cescape(node));
    let request = AskPasswordRequest {
        icon: Some("drive-harddisk"),
        id: Some(&id),
        keyring: Some("cryptenroll"),
        credential: Some("cryptenroll.new-passphrase"),
        until: USEC_INFINITY,
        ..Default::default()
    };
    ask_twice(
        &format!("Please enter new passphrase for disk {node}"),
        request,
        N_ATTEMPTS,
        "Failed to query password",
        "Password didn't match, try again.",
    )
}

pub fn enroll_password(c: &EnrollContext, cd: &CryptDevice, volume_key: &[u8]) -> Result<i32> {
    let node = cd.device_name().unwrap_or_default();
    let password = new_password(c, &node)?;

    let text = std::str::from_utf8(&password).map_err(|_e| Errno::EINVAL);
    match text.and_then(|p| check_password_quality(p, None, None)) {
        Ok(None) => {}
        Ok(Some(error)) => log_warning!(
            "Specified password does not pass quality checks ({error}), proceeding anyway."
        ),
        Err(e) if errno_is_not_supported(e) => {
            log_warning!("Password quality check is not supported, proceeding anyway.");
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to check password quality")),
    }

    let keyslot = cd
        .keyslot_add_by_volume_key(CRYPT_ANY_SLOT, volume_key, &password)
        .map_err(|e| log_error_errno!(e, "Failed to add new password to {node}"))?;
    log_info!("New password enrolled as key slot {keyslot}.");
    Ok(keyslot)
}
