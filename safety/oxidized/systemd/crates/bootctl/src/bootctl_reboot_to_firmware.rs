//! `src/bootctl/bootctl-reboot-to-firmware.c`

use sd_basic::efi_api::{efi_get_reboot_to_firmware, efi_set_reboot_to_firmware};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::parse_util::parse_boolean;
use sd_basic::{Result, log_error_errno, log_error_errno_field};
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::varlink_check_privileged_peer;
use sd_varlink::{Link, MethodFlags};

use crate::Args;
use crate::bootctl_util::verify_touch_variables_allowed;

const NOT_SUPPORTED: &str = "io.systemd.BootControl.RebootToFirmwareNotSupported";

/// Without an argument the exit status tells the state as well.
pub fn verb_reboot_to_firmware(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    verify_touch_variables_allowed(args, &argv[0])?;
    if let Some(arg) = argv.get(1) {
        let b = parse_boolean(arg)
            .map_err(|e| log_error_errno_field!(e, "Failed to parse argument: {arg}"))?;
        efi_set_reboot_to_firmware(b)
            .map_err(|e| log_error_errno!(e, "Failed to set reboot-to-firmware option"))?;
        return Ok(0);
    }
    Ok(match efi_get_reboot_to_firmware() {
        Ok(true) => {
            println!("active");
            0
        }
        Ok(false) => {
            println!("supported");
            1
        }
        Err(e) if errno_is_not_supported(e) => {
            println!("not supported");
            2
        }
        Err(e) => {
            log_error_errno!(e, "Failed to query reboot-to-firmware state");
            3
        }
    })
}

struct SetParameters {
    state: bool,
}

static SET_DISPATCH_TABLE: &[DispatchField<SetParameters>] = sd_varlink::dispatch_table! {
    SetParameters;
    "state", VariantType::Boolean, json::dispatch_bool, state, 0;
};

pub fn vl_method_set_reboot_to_firmware(
    _: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = SetParameters { state: false };
    link.dispatch(parameters, SET_DISPATCH_TABLE, &mut p)?;
    varlink_check_privileged_peer(link)?;
    match efi_set_reboot_to_firmware(p.state) {
        Err(e) if errno_is_not_supported(e) => link.error(NOT_SUPPORTED, Value::NULL),
        Err(e) => Err(e),
        Ok(()) => link.reply(Value::NULL),
    }
}

pub fn vl_method_get_reboot_to_firmware(
    _: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    match efi_get_reboot_to_firmware() {
        Err(e) if errno_is_not_supported(e) => link.error(NOT_SUPPORTED, Value::NULL),
        r => link.reply(Builder::new().boolean("state", r?).build()),
    }
}
