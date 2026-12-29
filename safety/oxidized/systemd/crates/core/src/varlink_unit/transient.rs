//! io.systemd.Unit.StartTransient.

use std::os::fd::OwnedFd;

use nix::fcntl::OFlag;
use sd_basic::async_util::asynchronous_close;
use sd_basic::fd_util::fd_vet_accmode;
use sd_basic::parse_util::{nice_is_valid, oom_score_adjust_is_valid};
use sd_basic::path_util::{
    filename_or_absolute_path_is_valid, path_is_absolute, path_is_normalized, path_simplify,
};
use sd_basic::string_util::yes_no;
use sd_basic::unit_def::{JobMode, UnitLoadState};
use sd_basic::unit_name::unit_name_to_type;
use sd_basic::user_util::{ValidUserFlags, valid_user_group_name};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::{MethodFlags, dispatch_table};

use super::{
    VARLINK_ERROR_UNIT_NO_SUCH_UNIT, VARLINK_ERROR_UNIT_PROPERTY_NOT_SUPPORTED,
    VARLINK_ERROR_UNIT_TYPE_NOT_SUPPORTED, unit_build_json, varlink_unit_queue_job_one,
};
use crate::bus_polkit::varlink_verify_polkit_async;
use crate::execute::{
    ExecCommand, ExecContext, exec_context_apply_environment, exec_context_apply_set_credential,
};
use crate::job::JobType;
use crate::manager::{Manager, manager_dispatch_load_queue};
use crate::selinux_access::mac_selinux_access_check_varlink;
use crate::service::{ServiceExecCommand, ServiceType};
use crate::unit::{
    CollectMode, UnitIdx, UnitWriteFlags, manager_setup_transient_unit, unit_add_to_load_queue,
    unit_concat_strv, unit_escape_setting, unit_set_description, unit_type_vtable,
    unit_write_setting,
};
use crate::varlink::VarlinkLink;
use crate::varlink_common::varlink_reply_bus_error;
use crate::varlink_job::job_build_json;

#[derive(Default)]
struct TransientExecCommandItem {
    path: Option<String>,
    arguments: Vec<String>,
}

#[derive(Default)]
struct TransientWorkingDirectory {
    path: Option<String>,
    home: bool,
    missing_ok: bool,
}

#[derive(Default)]
struct TransientSetCredential {
    id: Option<String>,
    value: Vec<u8>,
}

/// What is `None` was not part of the request.
#[derive(Default)]
struct TransientExecContextParameters {
    present: bool,
    /// The first unknown property.
    bad_field: Option<String>,

    working_directory: Option<TransientWorkingDirectory>,
    environment: Option<Vec<String>>,
    set_credentials: Option<Vec<TransientSetCredential>>,
    set_credentials_encrypted: Option<Vec<TransientSetCredential>>,
    user: Option<String>,
    group: Option<String>,
    supplementary_groups: Vec<String>,
    ipc_namespace_path: Option<String>,
    network_namespace_path: Option<String>,
    root_directory: Option<String>,
    root_hash_path: Option<String>,
    root_hash_sig_path: Option<String>,
    root_image: Option<String>,
    root_mstack: Option<String>,
    root_verity: Option<String>,
    user_namespace_path: Option<String>,
    nice: Option<i32>,
    oom_score_adjust: Option<i32>,
    umask: Option<u32>,
    dynamic_user: Option<bool>,
    ignore_sigpipe: Option<bool>,
    lock_personality: Option<bool>,
    memory_deny_write_execute: Option<bool>,
    no_new_privileges: Option<bool>,
    remove_ipc: Option<bool>,
    restrict_realtime: Option<bool>,
    restrict_suid_sgid: Option<bool>,
    root_ephemeral: Option<bool>,
}

/// The indices are those of descriptors that came with the method call.
#[derive(Default)]
struct TransientServiceParameters {
    present: bool,
    bad_field: Option<String>,

    kind: Option<ServiceType>,
    exec_start: Vec<TransientExecCommandItem>,
    remain_after_exit: Option<bool>,
    stdin_fd_index: Option<u32>,
    stdout_fd_index: Option<u32>,
    stderr_fd_index: Option<u32>,
}

#[derive(Default)]
struct StartTransientContextParameters {
    id: Option<String>,
    description: Option<String>,
    collect_mode: Option<CollectMode>,
    exec: TransientExecContextParameters,
    service: TransientServiceParameters,
    /// A property that exists, but cannot be set here.
    unsupported_property: Option<String>,
}

#[derive(Default)]
struct StartTransientParameters {
    context: StartTransientContextParameters,
    mode: Option<JobMode>,
    notify_job_changes: Option<bool>,
    notify_unit_changes: Option<bool>,
}

type Dispatch<T> = fn(&str, &Value, DispatchFlags, &mut T) -> Result;

/// Also tells that the field was there.
fn settable<T: Default>(
    f: Dispatch<T>,
) -> impl Fn(&str, &Value, DispatchFlags, &mut Option<T>) -> Result {
    move |name, v, flags, target| f(name, v, flags, target.insert(T::default()))
}

fn dispatch_transient_exec_command(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    exec_start: &mut Vec<TransientExecCommandItem>,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<TransientExecCommandItem>] = dispatch_table! { TransientExecCommandItem;
        "path",      VariantType::String, json::dispatch_string, path,      json::MANDATORY;
        "arguments", VariantType::Array,  json::dispatch_strv,   arguments, 0;
    };
    let Some(elements) = v.as_array() else {
        json::json_log(flags, format_args!("Expected JSON array for ExecStart."));
        return Err(Errno::EINVAL);
    };
    for element in elements {
        let mut item = TransientExecCommandItem::default();
        json::dispatch(element, DISPATCH_TABLE, DispatchFlags::empty(), &mut item)?;
        exec_start.push(item);
    }
    Ok(())
}

fn dispatch_string_empty_as_null(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<String>,
) -> Result {
    json::dispatch_string(name, v, flags, s)?;
    if s.as_deref() == Some("") {
        *s = None;
    }
    Ok(())
}

fn dispatch_transient_working_directory(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    wd: &mut TransientWorkingDirectory,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<TransientWorkingDirectory>] = dispatch_table! { TransientWorkingDirectory;
        "path",      VariantType::String,  dispatch_string_empty_as_null, path,       0;
        "home",      VariantType::Boolean, json::dispatch_bool,           home,       0;
        "missingOK", VariantType::Boolean, json::dispatch_bool,           missing_ok, 0;
    };
    json::dispatch_nested(v, DISPATCH_TABLE, flags, wd)
}

fn dispatch_transient_set_credential(
    _name: &str,
    v: &Value,
    _flags: DispatchFlags,
    items: &mut Vec<TransientSetCredential>,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<TransientSetCredential>] = dispatch_table! { TransientSetCredential;
        "id",    VariantType::String, json::dispatch_string,   id,    json::MANDATORY;
        "value", VariantType::String, json::dispatch_unbase64, value, json::MANDATORY;
    };
    for element in v.as_array().into_iter().flatten() {
        let mut item = TransientSetCredential::default();
        json::dispatch(element, DISPATCH_TABLE, DispatchFlags::empty(), &mut item)?;
        items.push(item);
    }
    Ok(())
}

// The flags of the outer field are not passed on in the following ones, since not every property is
// mandatory because the object they are in is.

fn dispatch_transient_exec_context(
    _name: &str,
    v: &Value,
    _flags: DispatchFlags,
    p: &mut TransientExecContextParameters,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<TransientExecContextParameters>] = dispatch_table! {
        TransientExecContextParameters;
        "WorkingDirectory", VariantType::Object,
            settable(dispatch_transient_working_directory), working_directory, 0;
        "RootDirectory",          VariantType::String,  json::dispatch_string,   root_directory,       0;
        "RootImage",              VariantType::String,  json::dispatch_string,   root_image,           0;
        "RootMStack",             VariantType::String,  json::dispatch_string,   root_mstack,          0;
        "RootEphemeral",          VariantType::Boolean, json::dispatch_tristate, root_ephemeral,       0;
        "RootHashPath",           VariantType::String,  json::dispatch_string,   root_hash_path,       0;
        "RootHashSignaturePath",  VariantType::String,  json::dispatch_string,   root_hash_sig_path,   0;
        "RootVerity",             VariantType::String,  json::dispatch_string,   root_verity,          0;
        "User",  VariantType::String, json::dispatch_user_group_name, user,  json::RELAX;
        "Group", VariantType::String, json::dispatch_user_group_name, group, json::RELAX;
        "DynamicUser",            VariantType::Boolean, json::dispatch_tristate, dynamic_user,         0;
        "SupplementaryGroups",    VariantType::Array,   json::dispatch_strv,     supplementary_groups, 0;
        "NoNewPrivileges",        VariantType::Boolean, json::dispatch_tristate, no_new_privileges,    0;
        "UMask",          VariantType::Integer, settable(json::dispatch_uint32), umask,            0;
        "OOMScoreAdjust", VariantType::Integer, settable(json::dispatch_int32),  oom_score_adjust, 0;
        "IgnoreSIGPIPE",          VariantType::Boolean, json::dispatch_tristate, ignore_sigpipe,       0;
        "Nice",           VariantType::Integer, settable(json::dispatch_int32),  nice,             0;
        "NetworkNamespacePath", VariantType::String, json::dispatch_string, network_namespace_path, 0;
        "IPCNamespacePath",       VariantType::String,  json::dispatch_string,   ipc_namespace_path,   0;
        "UserNamespacePath",      VariantType::String,  json::dispatch_string,   user_namespace_path,  0;
        "LockPersonality",        VariantType::Boolean, json::dispatch_tristate, lock_personality,     0;
        "MemoryDenyWriteExecute", VariantType::Boolean, json::dispatch_tristate, memory_deny_write_execute, 0;
        "RestrictRealtime",       VariantType::Boolean, json::dispatch_tristate, restrict_realtime,    0;
        "RestrictSUIDSGID",       VariantType::Boolean, json::dispatch_tristate, restrict_suid_sgid,   0;
        "RemoveIPC",              VariantType::Boolean, json::dispatch_tristate, remove_ipc,           0;
        "Environment", _, settable(json::dispatch_strv), environment, 0;
        "SetCredential", VariantType::Array,
            settable(dispatch_transient_set_credential), set_credentials, 0;
        "SetCredentialEncrypted", VariantType::Array,
            settable(dispatch_transient_set_credential), set_credentials_encrypted, 0;
    };
    p.present = true;
    json::dispatch(v, DISPATCH_TABLE, DispatchFlags::empty(), p).map_err(|e| {
        p.bad_field = e.bad_field;
        e.errno
    })?;
    Ok(())
}

fn dispatch_transient_service(
    _name: &str,
    v: &Value,
    _flags: DispatchFlags,
    p: &mut TransientServiceParameters,
) -> Result {
    fn dispatch_service_type(
        name: &str,
        v: &Value,
        flags: DispatchFlags,
        t: &mut Option<ServiceType>,
    ) -> Result {
        json::dispatch_enum(name, v, flags, t, ServiceType::from_string)
    }
    static DISPATCH_TABLE: &[DispatchField<TransientServiceParameters>] = dispatch_table! { TransientServiceParameters;
        "Type",            VariantType::String,  dispatch_service_type,           kind,              0;
        "ExecStart",       VariantType::Array,   dispatch_transient_exec_command, exec_start,        0;
        "RemainAfterExit", VariantType::Boolean, json::dispatch_tristate,         remain_after_exit, 0;
        "StandardInputFileDescriptor",  _, json::dispatch_optional(json::dispatch_uint32), stdin_fd_index,  0;
        "StandardOutputFileDescriptor", _, json::dispatch_optional(json::dispatch_uint32), stdout_fd_index, 0;
        "StandardErrorFileDescriptor",  _, json::dispatch_optional(json::dispatch_uint32), stderr_fd_index, 0;
    };
    p.present = true;
    json::dispatch(v, DISPATCH_TABLE, DispatchFlags::empty(), p).map_err(|e| {
        p.bad_field = e.bad_field;
        e.errno
    })?;
    Ok(())
}

fn dispatch_transient_context(
    _name: &str,
    v: &Value,
    _flags: DispatchFlags,
    p: &mut StartTransientContextParameters,
) -> Result {
    fn dispatch_collect_mode(
        name: &str,
        v: &Value,
        flags: DispatchFlags,
        t: &mut Option<CollectMode>,
    ) -> Result {
        json::dispatch_enum(name, v, flags, t, CollectMode::from_string)
    }
    static DISPATCH_TABLE: &[DispatchField<StartTransientContextParameters>] = dispatch_table! {
        StartTransientContextParameters;
        "ID",          VariantType::String, json::dispatch_unit_name,        id,           json::MANDATORY;
        "Description", VariantType::String, json::dispatch_string,           description,  0;
        "CollectMode", VariantType::String, dispatch_collect_mode,           collect_mode, 0;
        "Exec",        VariantType::Object, dispatch_transient_exec_context, exec,         0;
        "Service",     VariantType::Object, dispatch_transient_service,      service,      0;
    };
    json::dispatch(v, DISPATCH_TABLE, DispatchFlags::empty(), p).map_err(|e| {
        if e.errno == Errno::EADDRNOTAVAIL
            && let Some(bad_field) = e.bad_field
        {
            let inner = match bad_field.as_str() {
                "Exec" => p.exec.bad_field.as_deref(),
                "Service" => p.service.bad_field.as_deref(),
                _ => None,
            };
            p.unsupported_property = Some(match inner.filter(|f| !f.is_empty()) {
                Some(inner) => format!("{bad_field}.{inner}"),
                None => bad_field,
            });
        }
        e.errno
    })?;
    Ok(())
}

const RUNTIME: UnitWriteFlags = UnitWriteFlags::RUNTIME;
const PRIVATE: UnitWriteFlags = UnitWriteFlags::RUNTIME.union(UnitWriteFlags::PRIVATE);
const ESCAPED: UnitWriteFlags = PRIVATE.union(UnitWriteFlags::ESCAPE_SPECIFIERS);

fn write_setting(m: &mut Manager, u: UnitIdx, flags: UnitWriteFlags, name: &str, setting: &str) {
    // Failures have been logged, and the unit works without its file.
    let _ = unit_write_setting(m, u, flags, name, setting);
}

fn transient_unit_apply_properties(
    m: &mut Manager,
    u: UnitIdx,
    p: &StartTransientContextParameters,
) {
    if let Some(description) = &p.description {
        unit_set_description(m, u, description);
        let flags = RUNTIME | UnitWriteFlags::ESCAPE_SPECIFIERS;
        write_setting(
            m,
            u,
            flags,
            "Description",
            &format!("Description={description}"),
        );
    }
    if let Some(collect_mode) = p.collect_mode {
        m[u].collect_mode = collect_mode;
        write_setting(
            m,
            u,
            RUNTIME,
            "CollectMode",
            &format!("CollectMode={collect_mode}"),
        );
    }
}

fn refuse(message: std::fmt::Arguments<'_>) -> Result {
    log_debug!("{message}");
    Err(Errno::EINVAL)
}

fn apply_exec_working_directory(
    m: &mut Manager,
    u: UnitIdx,
    p: &TransientExecContextParameters,
) -> Result {
    let Some(wd) = &p.working_directory else {
        return Ok(());
    };
    let path = match (wd.home, &wd.path) {
        (true, Some(_)) => {
            return refuse(format_args!(
                "WorkingDirectory: 'home' and 'path' are mutually exclusive"
            ));
        }
        (false, None) => {
            return refuse(format_args!(
                "WorkingDirectory: must specify either 'home' or 'path'"
            ));
        }
        (true, None) => None,
        (false, Some(path)) => {
            if !path_is_absolute(path) {
                return refuse(format_args!("WorkingDirectory: expects an absolute path"));
            }
            let path = path_simplify(path);
            if !path_is_normalized(&path) {
                return refuse(format_args!("WorkingDirectory: expects a normalized path"));
            }
            Some(path)
        }
    };

    let setting = format!(
        "WorkingDirectory={}{}",
        if wd.missing_ok { "-" } else { "" },
        if wd.home {
            "~"
        } else {
            path.as_deref().unwrap_or_default()
        }
    );
    let c = m[u].exec_mut();
    c.working_directory = path;
    c.working_directory_home = wd.home;
    c.working_directory_missing_ok = wd.missing_ok;
    write_setting(m, u, ESCAPED, "WorkingDirectory", &setting);
    Ok(())
}

fn apply_exec_absolute_path(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    value: &Option<String>,
    set: fn(&mut ExecContext, String),
) -> Result {
    let Some(path) = value else { return Ok(()) };
    if !path_is_absolute(path) {
        return refuse(format_args!("{name}: expects an absolute path"));
    }
    set(m[u].exec_mut(), path.clone());
    // The paths of these two share a setting with the literal values.
    let setting = match name {
        "RootHashPath" => "RootHash",
        "RootHashSignaturePath" => "RootHashSignature",
        name => name,
    };
    write_setting(m, u, ESCAPED, setting, &format!("{setting}={path}"));
    Ok(())
}

fn apply_exec_string(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    value: &Option<String>,
    set: fn(&mut ExecContext, String),
) -> Result {
    if let Some(s) = value {
        set(m[u].exec_mut(), s.clone());
        write_setting(m, u, ESCAPED, name, &format!("{name}={s}"));
    }
    Ok(())
}

fn apply_exec_bool(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    value: Option<bool>,
    set: fn(&mut ExecContext, bool),
) -> Result {
    if let Some(b) = value {
        set(m[u].exec_mut(), b);
        write_setting(m, u, PRIVATE, name, &format!("{name}={}", yes_no(b)));
    }
    Ok(())
}

fn apply_exec_supplementary_groups(
    m: &mut Manager,
    u: UnitIdx,
    p: &TransientExecContextParameters,
) -> Result {
    if p.supplementary_groups.is_empty() {
        return Ok(());
    }
    for g in &p.supplementary_groups {
        if !valid_user_group_name(g, ValidUserFlags::ALLOW_NUMERIC | ValidUserFlags::RELAX) {
            return refuse(format_args!("Invalid supplementary group name: {g}"));
        }
    }
    let groups = &mut m[u].exec_mut().supplementary_groups;
    for g in &p.supplementary_groups {
        if !groups.contains(g) {
            groups.push(g.clone());
        }
    }
    let setting = format!("SupplementaryGroups={}", p.supplementary_groups.join(" "));
    write_setting(m, u, ESCAPED, "SupplementaryGroups", &setting);
    Ok(())
}

fn apply_exec_umask(m: &mut Manager, u: UnitIdx, p: &TransientExecContextParameters) -> Result {
    let Some(umask) = p.umask else { return Ok(()) };
    // The kernel would silently drop the other bits.
    if umask > 0o7777 {
        return refuse(format_args!("Invalid UMask= value: {umask:#o}"));
    }
    m[u].exec_mut().umask = umask;
    write_setting(m, u, PRIVATE, "UMask", &format!("UMask={umask:04o}"));
    Ok(())
}

fn apply_exec_oom_score_adjust(
    m: &mut Manager,
    u: UnitIdx,
    p: &TransientExecContextParameters,
) -> Result {
    let Some(v) = p.oom_score_adjust else {
        return Ok(());
    };
    if !oom_score_adjust_is_valid(v) {
        return refuse(format_args!("Invalid OOMScoreAdjust= value: {v}"));
    }
    let c = m[u].exec_mut();
    (c.oom_score_adjust, c.oom_score_adjust_set) = (v, true);
    write_setting(
        m,
        u,
        PRIVATE,
        "OOMScoreAdjust",
        &format!("OOMScoreAdjust={v}"),
    );
    Ok(())
}

fn apply_exec_nice(m: &mut Manager, u: UnitIdx, p: &TransientExecContextParameters) -> Result {
    let Some(nice) = p.nice else { return Ok(()) };
    if !nice_is_valid(nice) {
        return refuse(format_args!("Invalid Nice= value: {nice}"));
    }
    let c = m[u].exec_mut();
    (c.nice, c.nice_set) = (nice, true);
    write_setting(m, u, PRIVATE, "Nice", &format!("Nice={nice}"));
    Ok(())
}

fn apply_exec_environment(
    m: &mut Manager,
    u: UnitIdx,
    p: &TransientExecContextParameters,
) -> Result {
    let Some(environment) = &p.environment else {
        return Ok(());
    };
    match exec_context_apply_environment(m, u, environment, PRIVATE) {
        Err(Errno::E2BIG) => refuse(format_args!("Too many environment assignments.")),
        Err(Errno::EINVAL) => refuse(format_args!("Invalid Environment list.")),
        r => r,
    }
}

fn apply_set_credentials(
    m: &mut Manager,
    u: UnitIdx,
    items: &Option<Vec<TransientSetCredential>>,
    encrypted: bool,
) -> Result {
    for item in items.iter().flatten() {
        let id = item.id.as_deref().unwrap_or_default();
        if let Err((e, message)) =
            exec_context_apply_set_credential(m, u, id, &item.value, encrypted, PRIVATE)
        {
            if e == Errno::EINVAL {
                log_debug_errno!(e, "{}: {id}", message.unwrap_or("(null)"));
            }
            return Err(e);
        }
    }
    Ok(())
}

/// In case of an error with the property that is at fault, if it is one.
fn transient_exec_context_apply_properties(
    m: &mut Manager,
    u: UnitIdx,
    p: &TransientExecContextParameters,
) -> std::result::Result<(), (Errno, Option<&'static str>)> {
    macro_rules! apply {
        ($($name:literal: $r:expr;)*) => {
            $($r.map_err(|e| (e, (e == Errno::EINVAL).then_some(concat!("Exec.", $name))))?;)*
        };
    }
    // The order is visible in the unit file, and which error comes first.
    apply! {
        "WorkingDirectory": apply_exec_working_directory(m, u, p);
        "RootDirectory": apply_exec_absolute_path(m, u, "RootDirectory", &p.root_directory, |c, s| c.root_directory = Some(s));
        "RootImage": apply_exec_absolute_path(m, u, "RootImage", &p.root_image, |c, s| c.root_image = Some(s));
        "RootMStack": apply_exec_absolute_path(m, u, "RootMStack", &p.root_mstack, |c, s| c.root_mstack = Some(s));
        "RootEphemeral": apply_exec_bool(m, u, "RootEphemeral", p.root_ephemeral, |c, b| c.root_ephemeral = b);
        "RootHashPath": apply_exec_absolute_path(m, u, "RootHashPath", &p.root_hash_path, |c, s| {
            c.root_hash_path = Some(s);
            c.root_hash.clear();
        });
        "RootHashSignaturePath": apply_exec_absolute_path(m, u, "RootHashSignaturePath", &p.root_hash_sig_path, |c, s| {
            c.root_hash_sig_path = Some(s);
            c.root_hash_sig.clear();
        });
        "RootVerity": apply_exec_absolute_path(m, u, "RootVerity", &p.root_verity, |c, s| c.root_verity = Some(s));
        "User": apply_exec_string(m, u, "User", &p.user, |c, s| c.user = Some(s));
        "Group": apply_exec_string(m, u, "Group", &p.group, |c, s| c.group = Some(s));
        "DynamicUser": apply_exec_bool(m, u, "DynamicUser", p.dynamic_user, |c, b| c.dynamic_user = b);
        "SupplementaryGroups": apply_exec_supplementary_groups(m, u, p);
        "NoNewPrivileges": apply_exec_bool(m, u, "NoNewPrivileges", p.no_new_privileges, |c, b| c.no_new_privileges = b);
        "UMask": apply_exec_umask(m, u, p);
        "OOMScoreAdjust": apply_exec_oom_score_adjust(m, u, p);
        "IgnoreSIGPIPE": apply_exec_bool(m, u, "IgnoreSIGPIPE", p.ignore_sigpipe, |c, b| c.ignore_sigpipe = b);
        "Nice": apply_exec_nice(m, u, p);
        "NetworkNamespacePath": apply_exec_absolute_path(m, u, "NetworkNamespacePath", &p.network_namespace_path, |c, s| {
            c.network_namespace_path = Some(s);
        });
        "IPCNamespacePath": apply_exec_absolute_path(m, u, "IPCNamespacePath", &p.ipc_namespace_path, |c, s| {
            c.ipc_namespace_path = Some(s);
        });
        "UserNamespacePath": apply_exec_absolute_path(m, u, "UserNamespacePath", &p.user_namespace_path, |c, s| {
            c.user_namespace_path = Some(s);
        });
        "LockPersonality": apply_exec_bool(m, u, "LockPersonality", p.lock_personality, |c, b| c.lock_personality = b);
        "MemoryDenyWriteExecute": apply_exec_bool(m, u, "MemoryDenyWriteExecute", p.memory_deny_write_execute, |c, b| {
            c.memory_deny_write_execute = b;
        });
        "RestrictRealtime": apply_exec_bool(m, u, "RestrictRealtime", p.restrict_realtime, |c, b| c.restrict_realtime = b);
        "RestrictSUIDSGID": apply_exec_bool(m, u, "RestrictSUIDSGID", p.restrict_suid_sgid, |c, b| c.restrict_suid_sgid = b);
        "RemoveIPC": apply_exec_bool(m, u, "RemoveIPC", p.remove_ipc, |c, b| c.remove_ipc = b);
        "Environment": apply_exec_environment(m, u, p);
        "SetCredential": apply_set_credentials(m, u, &p.set_credentials, false);
        "SetCredentialEncrypted": apply_set_credentials(m, u, &p.set_credentials_encrypted, true);
    }
    Ok(())
}

/// Standard input, output and error of the service, as far as they came with the method call.
#[derive(Default)]
struct StdioFds([Option<OwnedFd>; 3]);

fn transient_service_resolve_stdio_fds(
    link: &VarlinkLink,
    sp: &TransientServiceParameters,
) -> std::result::Result<StdioFds, (Errno, &'static str)> {
    let resolve = |index: Option<u32>, accmode: OFlag, field| {
        // As null, this is not specified.
        let Some(i) = index.filter(|i| *i != u32::MAX) else {
            return Ok(None);
        };
        // A copy, as the method may be dispatched again after the authorization.
        link.peek_dup_fd(i as usize)
            .and_then(|fd| fd_vet_accmode(std::os::fd::AsFd::as_fd(&fd), accmode).map(|_| Some(fd)))
            .map_err(|e| (e, field))
    };
    Ok(StdioFds([
        resolve(
            sp.stdin_fd_index,
            OFlag::O_RDONLY,
            "Service.StandardInputFileDescriptor",
        )?,
        resolve(
            sp.stdout_fd_index,
            OFlag::O_WRONLY,
            "Service.StandardOutputFileDescriptor",
        )?,
        resolve(
            sp.stderr_fd_index,
            OFlag::O_WRONLY,
            "Service.StandardErrorFileDescriptor",
        )?,
    ]))
}

fn transient_service_apply_properties(
    m: &mut Manager,
    u: UnitIdx,
    sp: &TransientServiceParameters,
    fds: StdioFds,
) -> std::result::Result<(), (Errno, &'static str)> {
    if let Some(kind) = sp.kind {
        m[u].service_mut().kind = Some(kind);
        write_setting(m, u, PRIVATE, "Type", &format!("Type={kind}"));
    }

    // Not in the unit file, but part of the serialization of the service.
    let s = m[u].service_mut();
    let targets = [&mut s.stdin_fd, &mut s.stdout_fd, &mut s.stderr_fd];
    let mut stdio_as_fds = false;
    for (target, fd) in targets.into_iter().zip(fds.0) {
        if fd.is_some() {
            if let Some(old) = std::mem::replace(target, fd) {
                asynchronous_close(old);
            }
            stdio_as_fds = true;
        }
    }
    m[u].exec_mut().stdio_as_fds |= stdio_as_fds;

    if let Some(b) = sp.remain_after_exit {
        m[u].service_mut().remain_after_exit = b;
        write_setting(
            m,
            u,
            PRIVATE,
            "RemainAfterExit",
            &format!("RemainAfterExit={}", yes_no(b)),
        );
    }

    for item in &sp.exec_start {
        let path = item.path.as_deref().unwrap_or_default();
        if !filename_or_absolute_path_is_valid(path) {
            log_debug!("Invalid ExecStart path: {path}");
            return Err((Errno::EINVAL, "Service.ExecStart"));
        }
        let path = path_simplify(path);
        // Arguments include the zeroth one, if there are any.
        let argv = if item.arguments.is_empty() {
            vec![path.clone()]
        } else {
            item.arguments.clone()
        };
        m[u].service_mut().exec_command[ServiceExecCommand::Start as usize].push(ExecCommand {
            path,
            argv,
            ..Default::default()
        });
    }
    if !sp.exec_start.is_empty() {
        let esc_flags = UnitWriteFlags::ESCAPE_SPECIFIERS | UnitWriteFlags::ESCAPE_EXEC_SYNTAX_ENV;
        let settings: Vec<String> = m[u].service().exec_command[ServiceExecCommand::Start as usize]
            .iter()
            .map(|c| {
                let a = unit_concat_strv(&c.argv, esc_flags);
                if c.argv.first() == Some(&c.path) {
                    format!("ExecStart={a}")
                } else {
                    format!("ExecStart=@{} {a}", unit_escape_setting(&c.path, esc_flags))
                }
            })
            .collect();
        for setting in settings {
            write_setting(m, u, PRIVATE, "ExecStart", &setting);
        }
    }
    Ok(())
}

fn reply_apply_error(link: &VarlinkLink, e: Errno, field: &str) -> Result {
    if e == Errno::EINVAL {
        link.error_invalid_parameter_name(field)
    } else {
        link.error_errno(e)
    }
}

pub fn vl_method_start_transient_unit(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    fn dispatch_job_mode(
        name: &str,
        v: &Value,
        flags: DispatchFlags,
        t: &mut Option<JobMode>,
    ) -> Result {
        json::dispatch_enum(name, v, flags, t, JobMode::from_string)
    }
    static DISPATCH_TABLE: &[DispatchField<StartTransientParameters>] = dispatch_table! { StartTransientParameters;
        "context",           VariantType::Object,  dispatch_transient_context, context,             json::MANDATORY;
        "mode",              VariantType::String,  dispatch_job_mode,          mode,                0;
        "notifyJobChanges",  VariantType::Boolean, json::dispatch_tristate,    notify_job_changes,  0;
        "notifyUnitChanges", VariantType::Boolean, json::dispatch_tristate,    notify_unit_changes, 0;
    };

    mac_selinux_access_check_varlink!(m, link, "start")?;

    let mut p = StartTransientParameters::default();
    if let Err(e) = json::dispatch(parameters, DISPATCH_TABLE, DispatchFlags::empty(), &mut p) {
        if e.bad_field.as_deref() == Some("context")
            && e.errno == Errno::EADDRNOTAVAIL
            && let Some(property) = p.context.unsupported_property
        {
            return link.error(
                VARLINK_ERROR_UNIT_PROPERTY_NOT_SUPPORTED,
                Builder::new().pair("property", property),
            );
        }
        return match &e.bad_field {
            Some(bad_field) => link.error_invalid_parameter_name(bad_field),
            None => Err(e.errno),
        };
    }
    let id = p.context.id.as_deref().unwrap_or_default();

    // manager_setup_transient_unit() would be less specific about it.
    let Some(t) = unit_name_to_type(id) else {
        return link.error_invalid_parameter_name("context");
    };
    if !unit_type_vtable(t).can_transient {
        return link.error(VARLINK_ERROR_UNIT_TYPE_NOT_SUPPORTED, Value::Null);
    }

    let details = [
        ("unit", id),
        ("verb", "start"),
        (
            "polkit.message",
            "Authentication is required to start transient unit '$(unit)'.",
        ),
        ("polkit.gettext_domain", "systemd"),
    ];
    if !varlink_verify_polkit_async(m, link, "org.freedesktop.systemd1.manage-units", &details)? {
        return Ok(());
    }

    // Before the unit exists, so that a failure does not leave half of one behind.
    let fds = match transient_service_resolve_stdio_fds(link, &p.context.service) {
        Ok(fds) => fds,
        // A bad index, or an unsuitable descriptor.
        Err((Errno::ENXIO | Errno::EPROTOTYPE | Errno::EBADFD | Errno::EISDIR, field)) => {
            return link.error_invalid_parameter_name(field);
        }
        Err((e, _)) => return link.error_errno(e),
    };

    let u = match manager_setup_transient_unit(m, id) {
        Ok(u) => u,
        Err(e) => return varlink_reply_bus_error(link, &e),
    };
    transient_unit_apply_properties(m, u, &p.context);

    if p.context.exec.present {
        if m[u].exec_context.is_none() {
            return link.error(VARLINK_ERROR_UNIT_TYPE_NOT_SUPPORTED, Value::Null);
        }
        if let Err((e, field)) = transient_exec_context_apply_properties(m, u, &p.context.exec) {
            return reply_apply_error(link, e, field.unwrap_or("Exec"));
        }
    }

    if t == sd_basic::unit_def::UnitType::Service {
        if let Err((e, field)) = transient_service_apply_properties(m, u, &p.context.service, fds) {
            return reply_apply_error(link, e, field);
        }
    } else if p.context.service.present {
        return link.error(VARLINK_ERROR_UNIT_TYPE_NOT_SUPPORTED, Value::Null);
    }

    unit_add_to_load_queue(m, u);
    manager_dispatch_load_queue(m);
    if m[u].load_state == UnitLoadState::BadSetting {
        return link.error_invalid_parameter_name("context");
    }
    if !m[u].load_state.is_complete() {
        return link.error(VARLINK_ERROR_UNIT_NO_SUCH_UNIT, Value::Null);
    }

    let mode = p.mode.unwrap_or(JobMode::Replace);
    let j = match varlink_unit_queue_job_one(m, u, JobType::Start, mode, false) {
        Ok(j) => j,
        Err(e) => return varlink_reply_bus_error(link, &e),
    };

    let notify_job = p.notify_job_changes == Some(true);
    let notify_unit = p.notify_unit_changes == Some(true);
    if !flags.contains(MethodFlags::MORE) || (!notify_job && !notify_unit) {
        return link.reply(unit_build_json(m, u)?.pair("job", job_build_json(m, j)));
    }

    // The final reply always is that of the job. The unit does not send its state right away, but
    // when it changes, as on D-Bus.
    m[j].varlink = Some(link.clone());
    m[j].varlink_notify_job_changes = notify_job;
    if notify_unit {
        m[u].varlink_unit_change = Some(link.clone());
    }
    if notify_job {
        return link.notify(Builder::new().pair("job", job_build_json(m, j)));
    }
    Ok(())
}
