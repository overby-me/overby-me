//! `src/shared/factory-reset.c`: whether this boot is meant to erase the state of the system.

use nix::unistd::{AccessFlags, access};
use sd_basic::efivars::{efi_get_variable_string, efi_systemd_variable, is_efi_boot};
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::id128::{Id128, sd_id128_from_string, sd_id128_get_boot};
use sd_basic::os_util::parse_os_release;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, string_table};
use sd_varlink::json::{Kind, ParseFlags, Value};

string_table! {
    pub enum FactoryResetMode {
        Unsupported = "unsupported",
        /// Nobody said anything about it.
        Unspecified = "unspecified",
        Off = "off",
        On = "on",
        /// Done already in this boot.
        Complete = "complete",
        /// Asked for, to be done in the next boot.
        Pending = "pending",
    }
}

fn factory_reset_supported() -> bool {
    secure_getenv_bool("SYSTEMD_FACTORY_RESET_SUPPORTED").unwrap_or_else(|e| {
        if e != Errno::ENXIO {
            log_debug_errno!(
                e,
                "Unable to parse $SYSTEMD_FACTORY_RESET_SUPPORTED, ignoring"
            );
        }
        true
    })
}

/// ID and image ID of the system that is to be reset, and the boot in which that was asked for.
fn parse_request(v: &Value) -> Result<(String, Option<String>, Id128)> {
    let field = |name: &str| match v.get(name).map(Value::kind) {
        None | Some(Kind::Null) => Ok(None),
        Some(Kind::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(Errno::EINVAL),
    };
    let id = field("osReleaseId")?.ok_or(Errno::ENXIO)?;
    let boot_id = sd_id128_from_string(&field("bootId")?.ok_or(Errno::ENXIO)?)?;
    Ok((id, field("osReleaseImageId")?, boot_id))
}

fn factory_reset_mode_efi_variable() -> Result<FactoryResetMode> {
    if !is_efi_boot() {
        log_debug!("Not booted in EFI mode, not checking FactoryResetRequest variable.");
        return Ok(FactoryResetMode::Unspecified);
    }
    let text = match efi_get_variable_string(&efi_systemd_variable("FactoryResetRequest")) {
        Err(Errno::ENOENT) => {
            log_debug_errno_field!(
                Errno::ENOENT,
                "EFI variable FactoryResetRequest is not set, skipping."
            );
            return Ok(FactoryResetMode::Unspecified);
        }
        r => {
            r.map_err(|e| log_debug_errno!(e, "Failed to get EFI variable FactoryResetRequest"))?
        }
    };
    let v = match sd_varlink::json::parse(&text, ParseFlags::empty()) {
        Ok(v) => v,
        Err(e) => {
            log_debug_errno!(
                Errno::from(e),
                "EFI variable FactoryResetRequest set to invalid JSON, ignoring"
            );
            return Ok(FactoryResetMode::Unspecified);
        }
    };
    let (request_id, request_image_id, request_boot_id) = match parse_request(&v) {
        Ok(request) => request,
        Err(e) => {
            log_debug_errno!(
                e,
                "Unable to dispatch EFI variable FactoryResetRequest, ignoring"
            );
            return Ok(FactoryResetMode::Unspecified);
        }
    };

    let [id, image_id] = parse_os_release(None, ["ID", "IMAGE_ID"])
        .map_err(|e| log_debug_errno!(e, "Failed to parse os-release"))?;
    if Some(request_id) != id || request_image_id != image_id {
        log_debug!("FactoryResetRequest EFI variable set, but not for us, ignoring.");
        return Ok(FactoryResetMode::Unspecified);
    }

    let boot_id =
        sd_id128_get_boot().map_err(|e| log_debug_errno!(e, "Failed to query boot ID"))?;
    if request_boot_id == boot_id {
        log_debug!("EFI variable FactoryResetRequest set for next boot.");
        return Ok(FactoryResetMode::Pending);
    }
    Ok(FactoryResetMode::On)
}

pub fn factory_reset_mode() -> Result<FactoryResetMode> {
    if !factory_reset_supported() {
        return Ok(FactoryResetMode::Unsupported);
    }
    match access("/run/systemd/factory-reset-complete", AccessFlags::F_OK) {
        Ok(()) => return Ok(FactoryResetMode::Complete),
        Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Can't determine if /run/systemd/factory-reset-complete exists"
            ));
        }
    }
    let b =
        proc_cmdline_get_bool("systemd.factory_reset", ProcCmdlineFlags::empty()).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to parse systemd.factory_reset kernel command line argument"
            )
        })?;
    match b {
        Some(true) => Ok(FactoryResetMode::On),
        Some(false) => Ok(FactoryResetMode::Off),
        None => factory_reset_mode_efi_variable(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests() {
        let id = "a3ef9bd6e31d4eca86b1a5b9d6e8ee9b";
        let parse =
            |s: &str| parse_request(&sd_varlink::json::parse(s, ParseFlags::empty()).unwrap());
        assert_eq!(
            parse(&format!(
                r#"{{"osReleaseId":"a","osReleaseVersionId":"1","bootId":"{id}"}}"#
            )),
            Ok(("a".into(), None, sd_id128_from_string(id).unwrap()))
        );
        assert_eq!(
            parse(&format!(
                r#"{{"osReleaseId":"a","osReleaseImageId":"b","bootId":"{id}"}}"#
            )),
            Ok((
                "a".into(),
                Some("b".into()),
                sd_id128_from_string(id).unwrap()
            ))
        );
        assert_eq!(parse(r#"{"osReleaseId":"a"}"#), Err(Errno::ENXIO));
        assert_eq!(parse(&format!(r#"{{"bootId":"{id}"}}"#)), Err(Errno::ENXIO));
        assert_eq!(
            parse(&format!(r#"{{"osReleaseId":1,"bootId":"{id}"}}"#)),
            Err(Errno::EINVAL)
        );
    }
}
