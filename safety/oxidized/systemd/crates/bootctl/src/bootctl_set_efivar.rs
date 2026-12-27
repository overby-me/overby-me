//! `src/bootctl/bootctl-set-efivar.c`

use sd_basic::efi_loader::{EfiLoaderFeatures, efi_loader_get_features};
use sd_basic::efivars::{efi_get_variable, efi_loader_variable, efi_set_variable};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, parse_time};
use sd_basic::utf8::utf8_to_utf16;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning};
use sd_shared::log_error_synthetic;

use crate::bootctl_util::verify_touch_variables_allowed;
use crate::{Args, GracefulMode, arg_graceful};

/// As the boot loader wants it: UTF-16 with a trailing NUL.
fn encode(s: &str) -> Vec<u8> {
    utf8_to_utf16(s)
        .into_iter()
        .chain([0])
        .flat_map(u16::to_ne_bytes)
        .collect()
}

fn parse_timeout(args: &mut Args, arg1: &str) -> Result<Vec<u8>> {
    // Boot loaders without support for the words take a number that is close.
    let menu_disable = || {
        efi_loader_get_features()
            .unwrap_or(EfiLoaderFeatures::empty())
            .contains(EfiLoaderFeatures::MENU_DISABLE)
    };
    let timeout = match arg1 {
        "menu-force" | "menu-hidden" | "menu-disabled" if menu_disable() => {
            return Ok(encode(arg1));
        }
        "menu-force" => {
            log_debug!("Using maximum timeout instead of '{arg1}'.");
            USEC_INFINITY
        }
        "menu-hidden" => {
            log_debug!("Using zero timeout instead of '{arg1}'.");
            0
        }
        "menu-disabled" => {
            if arg_graceful(args) == GracefulMode::No {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "Loader does not support '{arg1}'."
                ));
            }
            log_warning!("Using zero timeout instead of '{arg1}'.");
            0
        }
        _ => {
            let timeout = parse_time(arg1, USEC_PER_SEC)
                .map_err(|e| log_error_errno!(e, "Failed to parse timeout '{arg1}'"))?;
            if timeout > u64::from(u32::MAX) * USEC_PER_SEC && timeout != USEC_INFINITY {
                log_debug!("Timeout is too long and will be clamped to maximum timeout.");
            }
            timeout
        }
    };
    Ok(encode(
        &timeout
            .div_ceil(USEC_PER_SEC)
            .min(u32::MAX.into())
            .to_string(),
    ))
}

fn parse_loader_entry_target_arg(_: &mut Args, arg1: &str) -> Result<Vec<u8>> {
    let variable = match arg1 {
        "@current" => "LoaderEntrySelected",
        "@oneshot" => "LoaderEntryOneShot",
        "@default" => "LoaderEntryDefault",
        "@sysfail" => "LoaderEntrySysFail",
        _ if arg1.starts_with('@') && arg1 != "@saved" => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unsupported special entry identifier: {arg1}"
            ));
        }
        _ => return Ok(encode(arg1)),
    };
    efi_get_variable(&efi_loader_variable(variable))
        .map(|(_, value)| value)
        .map_err(|e| log_error_errno!(e, "Failed to get EFI variable '{variable}'"))
}

/// An empty argument removes the variable.
pub fn verb_set_efivar(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    verify_touch_variables_allowed(args, &argv[0])?;

    let entry: fn(&mut Args, &str) -> Result<Vec<u8>> = parse_loader_entry_target_arg;
    let (name, arg_parser) = match argv[0].as_str() {
        "set-default" => ("LoaderEntryDefault", entry),
        "set-preferred" => ("LoaderEntryPreferred", entry),
        "set-sysfail" => ("LoaderEntrySysFail", entry),
        "set-oneshot" => ("LoaderEntryOneShot", entry),
        "set-timeout" => ("LoaderConfigTimeout", parse_timeout as _),
        "set-timeout-oneshot" => ("LoaderConfigTimeoutOneShot", parse_timeout as _),
        #[expect(
            clippy::unreachable,
            reason = "the table of verbs has no others, an assertion in C, too"
        )]
        verb => unreachable!("no variable for {verb}"),
    };
    let variable = efi_loader_variable(name);

    if argv[1].is_empty() {
        match efi_set_variable(&variable, &[]) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to remove EFI variable '{variable}'"
                ));
            }
        }
    } else {
        let value = arg_parser(args, &argv[1])?;
        efi_set_variable(&variable, &value)
            .map_err(|e| log_error_errno!(e, "Failed to update EFI variable '{variable}'"))?;
    }
    Ok(0)
}
