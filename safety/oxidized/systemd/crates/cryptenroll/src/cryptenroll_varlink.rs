//! `src/cryptenroll/cryptenroll-varlink.c`: the service `io.systemd.CryptEnroll`.

use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;

use sd_basic::memory_util::Erased;
use sd_basic::path_util::{path_is_absolute, path_is_normalized};
use sd_basic::{Errno, Result, log_error_errno};
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async;
use sd_daemon_shared::varlink_event::varlink_server_loop_auto;
use sd_daemon_shared::{Daemon, VarlinkLink, VarlinkServer, application};
use sd_varlink::interfaces::varlink_io_systemd_crypt_enroll::VL_INTERFACE_IO_SYSTEMD_CRYPT_ENROLL;
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{ERROR_EXPECTED_MORE, MethodFlags, ServerFlags, dispatch_table};

use crate::context::{EnrollContext, EnrollType, Fido2LockWith, Progress, UnlockType};
use crate::cryptenroll_fido2::fido2_find_device_auto;
use crate::cryptenroll_list::collect_enrolled_slots;
use crate::cryptenroll_wipe::wipe_slots;
use crate::{enroll_now, prepare_luks, unlock_luks};

struct Service {
    daemon: Daemon<Self>,
}

application!(Service, daemon);

#[derive(Default)]
struct MethodEnrollParameters {
    node: Option<String>,
    mechanism: Option<EnrollType>,
    unlock_password: Option<String>,
    unlock_keyfile: Option<String>,
    unlock_keyfile_fd_idx: Option<i64>,
    unlock_fido2_device: Option<String>,
    unlock_tpm2_device: Option<String>,
    password: Option<String>,
    fido2_device: Option<String>,
    fido2_pin: Option<String>,
    fido2_with_client_pin: Option<bool>,
    fido2_with_user_presence: Option<bool>,
    fido2_with_user_verification: Option<bool>,
    wipe_slots: Value,
    wipe_types: Value,
}

fn erase(s: &mut Option<String>) -> Option<Erased> {
    s.take().map(|s| Erased::from(s.into_bytes()))
}

impl Drop for MethodEnrollParameters {
    fn drop(&mut self) {
        for s in [
            &mut self.unlock_password,
            &mut self.password,
            &mut self.fido2_pin,
        ] {
            erase(s);
        }
    }
}

fn dispatch_enroll_type(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    t: &mut Option<EnrollType>,
) -> Result {
    json::dispatch_enum(name, v, flags, t, EnrollType::from_string)
}

/// Negative numbers are the same as none.
fn dispatch_index(name: &str, v: &Value, flags: DispatchFlags, i: &mut Option<i64>) -> Result {
    let mut n = -1;
    if !v.is_null() {
        json::dispatch_int64(name, v, flags, &mut n)?;
    }
    *i = Some(n).filter(|n| *n >= 0);
    Ok(())
}

fn parse_wipe_slots(v: &Value) -> Result<Vec<i32>> {
    let slot = |e| {
        json::unsigned(e)
            .ok_or(Errno::EINVAL)
            .and_then(|u| i32::try_from(u).map_err(|_e| Errno::ERANGE))
    };
    v.as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(slot)
        .collect()
}

fn parse_wipe_types(v: &Value) -> Result<u32> {
    v.as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .try_fold(0, |mask, e| {
            let t = e
                .as_str()
                .and_then(|s| EnrollType::from_string(&json::json_dashify(s)));
            Ok(mask | t.ok_or(Errno::EINVAL)?.bit())
        })
}

/// The error of the interface for what a function returned.
fn varlink_error_for_enroll(link: &VarlinkLink<Service>, e: Errno) -> Result {
    let name = match e {
        Errno::EHOSTDOWN => "VolumeUnderForeignManagement",
        Errno::ENOPKG => "PasswordRequired",
        Errno::EPERM | Errno::ENOKEY => "PasswordIncorrect",
        Errno::ENODEV | Errno::ENOTUNIQ => "FidoDeviceNotFound",
        Errno::ENOSTR => "FidoActionTimeout",
        e => return link.error_errno(e),
    };
    link.error(&format!("io.systemd.CryptEnroll.{name}"), Value::Null)
}

/// A device by its path, `None` for "auto".
fn device(link: &VarlinkLink<Service>, name: &str, s: Option<&String>) -> Result<Option<String>> {
    match s.map(String::as_str) {
        None | Some("auto") => Ok(None),
        Some(s) if path_is_normalized(s) && path_is_absolute(s) => Ok(Some(s.to_owned())),
        Some(_) => link.error_invalid_parameter_name(name).map(|()| None),
    }
}

/// Fills in how to unlock, for which there has to be exactly one way. Returns the descriptor that has to stay open.
fn unlock_parameters(
    link: &VarlinkLink<Service>,
    p: &mut MethodEnrollParameters,
    c: &mut EnrollContext,
) -> Result<Option<OwnedFd>> {
    let mut keyfile_fd = None;
    let mut unlock_type = None;
    let mut settle = |t, name| match unlock_type.replace(t) {
        None => Ok(()),
        Some(_) => link.error_invalid_parameter_name(name),
    };
    if p.unlock_password.is_some() {
        settle(UnlockType::Password, "unlockPassword")?;
        c.unlock_password = erase(&mut p.unlock_password);
    }
    if p.unlock_keyfile.is_some() || p.unlock_keyfile_fd_idx.is_some() {
        let name = if p.unlock_keyfile.is_some() {
            "unlockKeyFile"
        } else {
            "unlockKeyFileDescriptor"
        };
        settle(UnlockType::Keyfile, name)?;
        c.unlock_keyfile = p.unlock_keyfile.take();
        if let Some(i) = p.unlock_keyfile_fd_idx {
            let fd = usize::try_from(i)
                .map_err(|_e| Errno::EINVAL)
                .and_then(|i| link.peek_dup_fd(i));
            let (None, Ok(fd)) = (&c.unlock_keyfile, fd) else {
                return link
                    .error_invalid_parameter_name("unlockKeyFileDescriptor")
                    .map(|()| None);
            };
            c.unlock_keyfile = Some(format!("/proc/self/fd/{}", fd.as_raw_fd()));
            keyfile_fd = Some(fd);
        }
    }
    if p.unlock_fido2_device.is_some() {
        settle(UnlockType::Fido2, "unlockFido2Device")?;
        c.unlock_fido2_device = device(link, "unlockFido2Device", p.unlock_fido2_device.as_ref())?;
    }
    if p.unlock_tpm2_device.is_some() {
        settle(UnlockType::Tpm2, "unlockTpm2Device")?;
        c.unlock_tpm2_device = device(link, "unlockTpm2Device", p.unlock_tpm2_device.as_ref())?;
    }
    match unlock_type {
        Some(t) => c.unlock_type = t,
        // The best known of them.
        None => link.error_invalid_parameter_name("unlockPassword")?,
    }
    Ok(keyfile_fd)
}

fn vl_method_enroll(
    s: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<MethodEnrollParameters>] = dispatch_table! { MethodEnrollParameters;
        "node", VariantType::String, json::dispatch_path, node, json::MANDATORY | json::STRICT;
        "mechanism", VariantType::String, dispatch_enroll_type, mechanism, json::MANDATORY;
        "unlockPassword", VariantType::String, json::dispatch_string, unlock_password, json::NULLABLE;
        "unlockKeyFile", VariantType::String, json::dispatch_path, unlock_keyfile, json::NULLABLE | json::STRICT;
        "unlockKeyFileDescriptor", _, dispatch_index, unlock_keyfile_fd_idx, json::NULLABLE;
        "unlockFido2Device", VariantType::String, json::dispatch_string, unlock_fido2_device, json::NULLABLE;
        "unlockTpm2Device", VariantType::String, json::dispatch_string, unlock_tpm2_device, json::NULLABLE;
        "password", VariantType::String, json::dispatch_string, password, json::NULLABLE;
        "fido2Device", VariantType::String, json::dispatch_string, fido2_device, json::NULLABLE;
        "fido2Pin", VariantType::String, json::dispatch_string, fido2_pin, json::NULLABLE;
        "fido2WithClientPin", VariantType::Boolean, json::dispatch_tristate, fido2_with_client_pin, json::NULLABLE;
        "fido2WithUserPresence", VariantType::Boolean, json::dispatch_tristate, fido2_with_user_presence, json::NULLABLE;
        "fido2WithUserVerification", VariantType::Boolean, json::dispatch_tristate, fido2_with_user_verification,
            json::NULLABLE;
        "wipeSlots", VariantType::Array, json::dispatch_variant, wipe_slots, json::NULLABLE;
        "wipeTypes", VariantType::Array, json::dispatch_variant, wipe_types, json::NULLABLE;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = MethodEnrollParameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let Some(mechanism) = p.mechanism else {
        return link.error_invalid_parameter_name("mechanism");
    };
    if !varlink_verify_polkit_async(s, link, None, "io.systemd.cryptenroll.enroll", &[])? {
        return Ok(());
    }

    let mut c = EnrollContext {
        interactive: false,
        progress: flags.contains(MethodFlags::MORE).then(|| {
            let link = link.clone();
            Progress(Rc::new(move |state| {
                link.notify(Builder::new().string("state", state))?;
                link.flush()
            }))
        }),
        enroll_type: Some(mechanism),
        node: p.node.clone().unwrap_or_default(),
        ..Default::default()
    };
    let _keyfile_fd = unlock_parameters(link, &mut p, &mut c)?;
    match mechanism {
        EnrollType::Password => c.passphrase = erase(&mut p.password),
        EnrollType::Recovery => {}
        EnrollType::Fido2 => {
            c.fido2_device = match device(link, "fido2Device", p.fido2_device.as_ref())? {
                Some(d) => Some(d),
                None => match fido2_find_device_auto() {
                    Ok(d) => Some(d),
                    Err(e) => return varlink_error_for_enroll(link, e),
                },
            };
            let default = Fido2LockWith::default();
            c.fido2_lock_with = Fido2LockWith {
                client_pin: p.fido2_with_client_pin.unwrap_or(default.client_pin),
                user_presence: p.fido2_with_user_presence.unwrap_or(default.user_presence),
                user_verification: p
                    .fido2_with_user_verification
                    .unwrap_or(default.user_verification),
            };
            c.fido2_pin = erase(&mut p.fido2_pin);
        }
        EnrollType::Pkcs11 | EnrollType::Tpm2 => {
            return link.error_invalid_parameter_name("mechanism");
        }
    }
    let Ok(slots) = parse_wipe_slots(&p.wipe_slots) else {
        return link.error_invalid_parameter_name("wipeSlots");
    };
    let Ok(mask) = parse_wipe_types(&p.wipe_types) else {
        return link.error_invalid_parameter_name("wipeTypes");
    };
    (c.wipe_slots, c.wipe_slots_mask) = (slots, mask);

    let r = unlock_luks(&c).and_then(|(cd, volume_key)| {
        let (slot, recovery_key) = enroll_now(&c, &cd, &volume_key)?;
        c.wipe_except_slot = Some(slot);
        let wiped = wipe_slots(&c, &cd)?;
        Ok((slot, recovery_key, wiped))
    });
    let (slot, recovery_key, wiped) = match r {
        Ok(r) => r,
        Err(e) => return varlink_error_for_enroll(link, e),
    };

    let mut reply = Builder::new().integer("slot", slot);
    if !wiped.is_empty() {
        reply = reply.pair(
            "wipedSlots",
            Value::Array(wiped.into_iter().map(Value::from).collect()),
        );
    }
    if let Some(key) = &recovery_key {
        link.set_output_sensitive();
        reply = reply.string(
            "recoveryKey",
            std::str::from_utf8(key).map_err(|_e| Errno::EINVAL)?,
        );
    }
    link.reply(reply)
}

fn vl_method_list_slots(
    _: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    if !flags.contains(MethodFlags::MORE) {
        return link.error(ERROR_EXPECTED_MORE, Value::Null);
    }
    const TABLE: &[DispatchField<Option<String>>] = &[DispatchField {
        name: "node",
        field_type: Some(VariantType::String),
        callback: Some(json::dispatch_path),
        flags: DispatchFlags::from_bits_truncate(json::MANDATORY | json::STRICT),
    }];
    let mut node = None;
    link.dispatch(parameters, TABLE, &mut node)?;

    // No polkit: this only reads.
    let c = EnrollContext {
        interactive: false,
        node: node.unwrap_or_default(),
        ..Default::default()
    };
    let cd = match prepare_luks(&c) {
        Ok(cd) => cd,
        Err(e) => return varlink_error_for_enroll(link, e),
    };
    for s in collect_enrolled_slots(&cd) {
        let kind = s
            .kind
            .filter(|_| !s.conflict)
            .map(|t| json::json_underscorify(t.as_str()));
        link.notify(
            Builder::new()
                .integer("slot", s.slot)
                .string_non_empty("type", kind.as_deref()),
        )?;
    }
    link.reply(Value::Null)
}

pub fn cryptenroll_varlink_server() -> Result {
    let flags = ServerFlags::ROOT_ONLY
        | ServerFlags::MYSELF_ONLY
        | ServerFlags::INPUT_SENSITIVE
        | ServerFlags::INHERIT_USERDATA
        | ServerFlags::ALLOW_FD_PASSING_INPUT
        | ServerFlags::HANDLE_SIGINT
        | ServerFlags::HANDLE_SIGTERM;
    let server: VarlinkServer<Service> = varlink_server_new(flags);
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_CRYPT_ENROLL)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[
            ("io.systemd.CryptEnroll.Enroll", vl_method_enroll),
            ("io.systemd.CryptEnroll.ListSlots", vl_method_list_slots),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    Daemon::new()
        .and_then(|daemon| varlink_server_loop_auto(&mut Service { daemon }, server))
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}
