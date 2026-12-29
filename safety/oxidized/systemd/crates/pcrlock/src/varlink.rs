//! The service `io.systemd.PCRLock`

use sd_basic::{Errno, Result, log_error_errno, string_table};
use sd_varlink::interfaces::varlink_io_systemd_pcr_lock::VL_INTERFACE_IO_SYSTEMD_PCR_LOCK;
use sd_varlink::interfaces::varlink_io_systemd_sys_update_notify::VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE_NOTIFY;
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::varlink_util::{varlink_check_privileged_peer, varlink_server_new};
use sd_varlink::{Link, MethodFlags, Server, ServerFlags, dispatch_table};

use crate::event_log::{EventLog, event_log_load_and_process_components};
use crate::show::event_log_record_to_cel;
use crate::{Args, RecoveryPinMode, lock, policy};

fn vl_method_read_event_log(
    args: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    let mut el = EventLog::new();
    el.load(args, true)?;
    link.set_sentinel(None)?;
    for (record, recnum) in el.records.iter().zip(1..) {
        link.reply(Builder::new().pair("record", event_log_record_to_cel(record, recnum)))?;
    }
    Ok(())
}

fn vl_method_list_components(
    args: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    let el = event_log_load_and_process_components(args)?;
    link.set_sentinel(None)?;
    for c in &el.components {
        let variants: Vec<Value> = c
            .variants
            .iter()
            .map(|v| {
                Builder::new()
                    .string("id", v.id.as_str())
                    .string("path", v.path.as_str())
                    .build()
            })
            .collect();
        link.reply(
            Builder::new()
                .string("id", c.id.as_str())
                .pair("variants", variants),
        )?;
    }
    Ok(())
}

#[derive(Default)]
struct MethodMakePolicyParameters {
    force: bool,
}

fn vl_method_make_policy(
    args: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    static TABLE: &[DispatchField<MethodMakePolicyParameters>] = dispatch_table! { MethodMakePolicyParameters;
        "force", VariantType::Boolean, json::dispatch_bool, force, 0;
    };
    let mut p = MethodMakePolicyParameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    if !policy::make_policy(args, p.force, RecoveryPinMode::Hide)? {
        return link.error("io.systemd.PCRLock.NoChange", Value::NULL);
    }
    link.reply(Value::NULL)
}

fn vl_method_remove_policy(
    args: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    policy::remove_policy(args)?;
    link.reply(Value::NULL)
}

string_table! {
    enum LockCategory {
        FirmwareCode = "firmwareCode",
        FirmwareConfig = "firmwareConfig",
        SecurebootPolicy = "secureBootPolicy",
        SecurebootAuthority = "secureBootAuthority",
    }
}

struct MethodLockParameters {
    category: Option<LockCategory>,
    lock: bool,
}

fn dispatch_lock_category(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    category: &mut Option<LockCategory>,
) -> Result {
    json::dispatch_enum(name, v, flags, category, LockCategory::from_string)
}

fn vl_method_lock(args: &mut Args, link: &Link<()>, parameters: &Value, _: MethodFlags) -> Result {
    static TABLE: &[DispatchField<MethodLockParameters>] = dispatch_table! { MethodLockParameters;
        "category", VariantType::String,  dispatch_lock_category, category, json::MANDATORY;
        "lock",     VariantType::Boolean, json::dispatch_bool,    lock,     0;
    };
    let mut p = MethodLockParameters {
        category: None,
        lock: true,
    };
    link.dispatch(parameters, TABLE, &mut p)?;
    match (p.category.ok_or(Errno::EINVAL)?, p.lock) {
        (LockCategory::FirmwareCode, true) => lock::lock_firmware(args, true),
        (LockCategory::FirmwareCode, false) => lock::unlock_firmware(args, true),
        (LockCategory::FirmwareConfig, true) => lock::lock_firmware(args, false),
        (LockCategory::FirmwareConfig, false) => lock::unlock_firmware(args, false),
        (LockCategory::SecurebootPolicy, true) => lock::lock_secureboot_policy(args),
        (LockCategory::SecurebootPolicy, false) => lock::unlock_secureboot_policy(args),
        (LockCategory::SecurebootAuthority, true) => lock::lock_secureboot_authority(args),
        (LockCategory::SecurebootAuthority, false) => lock::unlock_secureboot_authority(args),
    }?;
    link.reply(Value::NULL)
}

/// systemd-sysupdate calls this after an update. What it says about that does not matter: whatever changed, there
/// might be a new policy.
fn vl_method_on_completed_update(
    args: &mut Args,
    link: &Link<()>,
    _: &Value,
    _: MethodFlags,
) -> Result {
    varlink_check_privileged_peer(link)?;
    policy::make_policy(args, false, RecoveryPinMode::Hide)?;
    link.reply(Value::NULL)
}

pub fn vl_server(args: &mut Args) -> Result {
    let server: Server<Args> =
        varlink_server_new(ServerFlags::ROOT_ONLY | ServerFlags::MYSELF_ONLY);
    server
        .add_interface_many(&[
            &VL_INTERFACE_IO_SYSTEMD_PCR_LOCK,
            &VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE_NOTIFY,
        ])
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interfaces"))?;
    server
        .bind_method_many(&[
            ("io.systemd.PCRLock.ReadEventLog", vl_method_read_event_log),
            (
                "io.systemd.PCRLock.ListComponents",
                vl_method_list_components,
            ),
            ("io.systemd.PCRLock.MakePolicy", vl_method_make_policy),
            ("io.systemd.PCRLock.RemovePolicy", vl_method_remove_policy),
            ("io.systemd.PCRLock.Lock", vl_method_lock),
            (
                "io.systemd.SysUpdate.Notify.OnCompletedUpdate",
                vl_method_on_completed_update,
            ),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    server
        .loop_auto(args)
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}
