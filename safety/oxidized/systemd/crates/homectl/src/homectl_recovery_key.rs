//! `src/home/homectl-recovery-key.c`

use std::io::Write;
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fchmod};
use sd_basic::ansi_color::{ansi_highlight, ansi_normal};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::io_util::loop_write;
use sd_basic::libcrypt_util::hash_password;
use sd_basic::path_util::filename_is_valid;
use sd_basic::qrcode_util::print_qrcode;
use sd_basic::recovery_key::make_recovery_key;
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile_at, open_tmpfile_linkable_at,
};
use sd_basic::{Errno, Result, log_error_errno};
use sd_varlink::json::{self, Builder, Value};

fn add_privileged(v: &mut Value, hashed: &str) -> Result {
    let e = Builder::new()
        .string("type", "modhex64")
        .string("hashedPassword", hashed)
        .build();
    let mut w = v.get("privileged").cloned().unwrap_or(Value::NULL);
    let mut l = w.get("recoveryKey").cloned().unwrap_or(Value::NULL);
    json::append_array(&mut l, e)
        .map_err(|e| log_error_errno!(e, "Failed to append recovery key"))?;
    json::set_field(&mut w, "recoveryKey", l)
        .map_err(|e| log_error_errno!(e, "Failed to set recovery key array"))?;
    json::set_field(v, "privileged", w)
        .map_err(|e| log_error_errno!(e, "Failed to update privileged field"))
}

fn add_public(v: &mut Value) -> Result {
    let mut types = json::variant_strv(v.get("recoveryKeyType").unwrap_or(&Value::NULL))
        .map_err(|e| log_error_errno!(e, "Failed to parse recovery key type list"))?;
    types.push("modhex64".into());
    json::set_field(v, "recoveryKeyType", json::strv(&types))
        .map_err(|e| log_error_errno!(e, "Failed to update recovery key types"))
}

fn add_secret(v: &mut Value, password: &str) -> Result {
    let mut w = v.get("secret").cloned().unwrap_or(Value::NULL);
    let mut passwords = json::variant_strv(w.get("password").unwrap_or(&Value::NULL))
        .map_err(|e| log_error_errno!(e, "Failed to convert password array"))?;
    passwords.push(password.into());
    json::set_field(&mut w, "password", json::strv(&passwords))
        .map_err(|e| log_error_errno!(e, "Failed to update password field"))?;
    json::set_field(v, "secret", w)
        .map_err(|e| log_error_errno!(e, "Failed to update secret object"))
}

/// Makes a recovery key, adds it to all sections of the record it belongs to, and returns it.
pub fn identity_add_recovery_key(v: &mut Value) -> Result<String> {
    let password =
        make_recovery_key().map_err(|e| log_error_errno!(e, "Failed to generate recovery key"))?;
    let hashed = hash_password(&password)
        .map_err(|e| log_error_errno!(e, "Failed to UNIX hash secret key"))?;
    add_privileged(v, &hashed)?;
    add_public(v)?;
    add_secret(v, &password)?;
    Ok(password)
}

/// Only the key goes to standard output, so that it can be redirected. Everything around it goes to
/// standard error.
pub fn show_recovery_key(recovery_key: &str) {
    let mut stdout = sd_basic::stdio::stdout();
    let mut stderr = std::io::stderr();
    let emoji = if emoji_enabled() {
        format!("{} ", glyph(Glyph::LockAndKey))
    } else {
        String::new()
    };

    let _ = stdout.flush();
    let _ = write!(
        stderr,
        "A secret recovery key has been generated for this account:\n\n    {emoji}{}",
        ansi_highlight()
    );
    let _ = write!(stdout, "{recovery_key}").and_then(|()| stdout.flush());
    let _ = write!(stderr, "{}", ansi_normal());
    let _ = writeln!(stdout).and_then(|()| stdout.flush());
    let _ = write!(
        stderr,
        "\nPlease save this secret recovery key at a secure location. It may be used to\n\
         regain access to the account if the other configured access credentials have\n\
         been lost or forgotten. The recovery key may be entered in place of a password\n\
         whenever authentication is requested.\n"
    );
    let _ = print_qrcode(
        &mut stderr,
        Some("Optionally scan the recovery key for safekeeping"),
        recovery_key,
    );
}

/// `EEXIST` if there is such a file already.
pub fn recovery_key_file_write(path: &str, recovery_key: &str) -> Result {
    let flags = ChaseFlags::PARENT | ChaseFlags::EXTRACT_FILENAME | ChaseFlags::PROHIBIT_SYMLINKS;
    let chased = chase(path, None, flags)?;
    let filename = chased.path.clone();
    if !filename_is_valid(&filename) {
        return Err(Errno::EINVAL);
    }
    let dir_fd = chased.into_fd()?;

    let flags = OFlag::O_WRONLY | OFlag::O_CLOEXEC;
    let (fd, tmp) = open_tmpfile_linkable_at(dir_fd.as_fd(), &filename, flags)?;
    let mut cleanup = TmpfileCleanup::new(dir_fd.as_fd(), tmp);
    fchmod(&fd, Mode::from_bits_truncate(0o600))?;
    loop_write(fd.as_fd(), recovery_key)?;
    loop_write(fd.as_fd(), "\n")?;
    link_tmpfile_at(
        fd.as_fd(),
        dir_fd.as_fd(),
        cleanup.path(),
        &filename,
        LinkTmpfileFlags::SYNC,
    )?;
    cleanup.disarm();
    Ok(())
}
