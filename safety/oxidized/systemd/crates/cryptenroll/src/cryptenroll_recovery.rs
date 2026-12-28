//! `src/cryptenroll/cryptenroll-recovery.c`
use sd_basic::stdio::stdout;
use std::io::{Write, stderr};

use sd_basic::ansi_color::{ansi_highlight, ansi_normal};
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::memory_util::Erased;
use sd_basic::qrcode_util::print_qrcode;
use sd_basic::recovery_key::make_recovery_key;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_info};
use sd_shared::cryptsetup_util::{CRYPT_ANY_SLOT, CryptDevice, cryptsetup_add_token_json};
use sd_varlink::json::Builder;

use crate::context::EnrollContext;

/// The key goes to the standard output, everything around it to the standard error output.
fn show(password: &str) -> std::io::Result<()> {
    let (mut out, mut err) = (stdout(), stderr());
    let lock = if emoji_enabled() {
        format!("{} ", glyph(Glyph::LockAndKey))
    } else {
        String::new()
    };
    out.flush()?;
    write!(
        err,
        "A secret recovery key has been generated for this volume:\n\n    {lock}{}",
        ansi_highlight()
    )?;
    err.flush()?;
    out.write_all(password.as_bytes())?;
    out.flush()?;
    write!(err, "{}", ansi_normal())?;
    err.flush()?;
    writeln!(out)?;
    out.flush()?;
    writeln!(
        err,
        "\nPlease save this secret recovery key at a secure location. It may be used to\n\
         regain access to the volume if the other configured access credentials have\n\
         been lost or forgotten. The recovery key may be entered in place of a password\n\
         whenever authentication is requested."
    )?;
    err.flush()?;
    let _ = print_qrcode(
        &mut err,
        Some("Optionally scan the recovery key for safekeeping"),
        password,
    );
    Ok(())
}

/// The slot, and the key.
pub fn enroll_recovery(
    c: &EnrollContext,
    cd: &CryptDevice,
    volume_key: &[u8],
) -> Result<(i32, Erased)> {
    let node = cd.device_name().unwrap_or_default();
    let password = make_recovery_key()
        .map(|p| Erased::from(p.into_bytes()))
        .map_err(|e| log_error_errno!(e, "Failed to generate recovery key"))?;
    cd.set_minimal_pbkdf()
        .map_err(|e| log_error_errno!(e, "Failed to set minimal PBKDF"))?;
    let keyslot = cd
        .keyslot_add_by_volume_key(CRYPT_ANY_SLOT, volume_key, &password)
        .map_err(|e| log_error_errno!(e, "Failed to add new recovery key to {node}"))?;

    if c.interactive {
        let _ = show(std::str::from_utf8(&password).map_err(|_e| Errno::EINVAL)?);
    }

    let v = Builder::new()
        .string("type", "systemd-recovery")
        .strv("keyslots", [keyslot.to_string()])
        .build();
    if let Err(e) = cryptsetup_add_token_json(cd, &v) {
        log_error_errno!(e, "Failed to add recovery JSON token to LUKS2 header");
        if let Err(e) = cd.keyslot_destroy(keyslot) {
            log_debug_errno!(
                e,
                "Unable to remove key slot we just added again, can't rollback, sorry"
            );
        }
        return Err(e);
    }
    if c.interactive {
        log_info!("New recovery key enrolled as key slot {keyslot}.");
    }
    Ok((keyslot, password))
}
