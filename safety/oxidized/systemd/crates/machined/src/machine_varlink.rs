//! `io.systemd.Machine`, the methods for a single machine.

use std::os::fd::AsFd;

use sd_basic::copy::CopyFlags;
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege};
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::mount_util::{MountInNamespaceFlags, bind_mount_in_namespace};
use sd_basic::namespace_util::process_is_owned_by_uid;
use sd_basic::pidref::{PidRef, pidref_equal, pidref_is_automatic, pidref_is_set};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::socket_address::vsock_cid_is_regular;
use sd_basic::user_util::{UID_INVALID, uid_is_valid};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_bus::BusResult;
use sd_bus::bus_polkit::PolkitFlags;
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async_full;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, MANDATORY, RELAX, STRICT, Value, VariantType,
};
use sd_varlink::varlink_util::varlink_get_peer_pidref;
use sd_varlink::{ERROR_PERMISSION_DENIED, dispatch_table};

use crate::machine::{
    KillWhom, MACHINE_DEFAULT_SHELL_PATH, Machine, MachineClass, MachineId,
    machine_copy_from_to_operation, machine_default_shell_args, machine_determine_unit,
    machine_finalize, machine_free, machine_get_uid_shift, machine_kill, machine_link, machine_new,
    machine_open_root_directory, machine_openpt, machine_start, machine_start_getty,
    machine_start_shell, machine_stop, machine_translate_gid, machine_translate_uid,
};
use crate::machine_dbus::{PTY_FLAGS, machine_is_in_root_userns};
use crate::machined::{Link, Manager};
use crate::machined_core::{
    manager_find_machine_for_gid, manager_find_machine_for_uid, manager_get_machine_by_pidref,
};
use crate::operation::{OPERATIONS_MAX, Operation, OperationReply, operation_attach_varlink_reply};

pub const NO_SUCH_MACHINE: &str = "io.systemd.Machine.NoSuchMachine";
const EXISTS: &str = "io.systemd.Machine.MachineExists";
pub const NO_PRIVATE_NETWORKING: &str = "io.systemd.Machine.NoPrivateNetworking";
pub const NO_OS_RELEASE_INFORMATION: &str = "io.systemd.Machine.NoOSReleaseInformation";
pub const NO_UID_SHIFT: &str = "io.systemd.Machine.NoUIDShift";
pub const NOT_AVAILABLE: &str = "io.systemd.Machine.NotAvailable";
const NOT_SUPPORTED: &str = "io.systemd.Machine.NotSupported";
const TOO_MANY_OPERATIONS: &str = "io.systemd.Machine.TooManyOperations";
const NO_IPC: &str = "io.systemd.Machine.NoIPC";
const NO_SUCH_USER: &str = "io.systemd.Machine.NoSuchUser";
const NO_SUCH_GROUP: &str = "io.systemd.Machine.NoSuchGroup";
const USER_IN_HOST_RANGE: &str = "io.systemd.Machine.UserInHostRange";
const GROUP_IN_HOST_RANGE: &str = "io.systemd.Machine.GroupInHostRange";

const MANAGE_MACHINES: &str = "org.freedesktop.machine1.manage-machines";

/// False if polkit is being asked. Then the method has to return without a reply, and is called again. In the instance
/// of a user everything is allowed.
pub fn vl_verify(
    m: &mut Manager,
    link: &Link,
    action: &str,
    details: &[(&str, &str)],
    good_user: Option<libc::uid_t>,
) -> Result<bool> {
    if m.runtime_scope == RuntimeScope::User {
        return Ok(true);
    }
    let bus = m.system_bus.clone();
    let flags = PolkitFlags::empty();
    let r =
        varlink_verify_polkit_async_full(m, link, bus.as_ref(), action, details, good_user, flags)?;
    Ok(r.is_some())
}

fn machine_name(_: &str, v: &Value, flags: DispatchFlags, name: &mut String) -> Result {
    let Some(s) = v
        .as_str()
        .filter(|s| hostname_is_valid(s, ValidHostnameFlags::empty()))
    else {
        json::json_log(flags, format_args!("Invalid machine name"));
        return Err(Errno::EINVAL);
    };
    *name = s.to_owned();
    Ok(())
}

fn machine_class(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    class: &mut Option<MachineClass>,
) -> Result {
    json::dispatch_enum(name, v, flags, class, MachineClass::from_string)
}

fn machine_pidref(name: &str, v: &Value, flags: DispatchFlags, pidref: &mut PidRef) -> Result {
    let mut temp = PidRef::NULL;
    json::dispatch_pidref(name, v, flags, &mut temp)?;
    if temp.pid == 1 {
        json::json_log(
            flags,
            format_args!("JSON field '{name}' is not a valid PID."),
        );
        return Err(Errno::EINVAL);
    }
    // There are two fields for the leader.
    if pidref_is_set(pidref) && !pidref_equal(pidref, &temp) {
        json::json_log(
            flags,
            format_args!("JSON field '{name}' conflicts with already dispatched PID."),
        );
        return Err(Errno::EINVAL);
    }
    *pidref = temp;
    Ok(())
}

fn machine_ifindices(name: &str, v: &Value, flags: DispatchFlags, netif: &mut Vec<i32>) -> Result {
    let refuse = |message: std::fmt::Arguments| {
        json::json_log(flags, message);
        Err(Errno::EINVAL)
    };
    let Some(elements) = v.as_array() else {
        return refuse(format_args!("JSON field '{name}' is not an array."));
    };
    let mut l = Vec::with_capacity(elements.len());
    for (k, i) in elements.iter().enumerate() {
        let Some(b) = json::unsigned(i) else {
            return refuse(format_args!(
                "Element {k} of JSON field '{name}' is not an unsigned integer."
            ));
        };
        match i32::try_from(b) {
            Ok(b) if b > 0 => l.push(b),
            _ => return refuse(format_args!("Invalid network interface index {b}")),
        }
    }
    *netif = l;
    Ok(())
}

fn machine_cid(name: &str, v: &Value, flags: DispatchFlags, c: &mut u32) -> Result {
    let mut cid = 0;
    json::dispatch_uint32(name, v, flags, &mut cid)?;
    if !vsock_cid_is_regular(cid) {
        json::json_log(
            flags,
            format_args!("JSON field '{name}' is not a regular VSOCK CID."),
        );
        return Err(Errno::EINVAL);
    }
    *c = cid;
    Ok(())
}

const REGISTER_TABLE: &[DispatchField<Machine>] = dispatch_table! { Machine;
    "name", VariantType::String, machine_name, name, MANDATORY;
    "id", VariantType::String, json::dispatch_id128, id, 0;
    "service", VariantType::String, json::dispatch_string, service, 0;
    "class", VariantType::String, machine_class, class, MANDATORY;
    "leader", _, machine_pidref, leader, STRICT;
    "leaderProcessId", VariantType::Object, machine_pidref, leader, STRICT;
    "rootDirectory", VariantType::String, json::dispatch_path, root_directory, STRICT;
    "ifIndices", VariantType::Array, machine_ifindices, netif, 0;
    "vSockCid", _, machine_cid, vsock_cid, 0;
    "sshAddress", VariantType::String, json::dispatch_string, ssh_address, STRICT;
    "sshPrivateKeyPath", VariantType::String, json::dispatch_path, ssh_private_key_path, 0;
    "controlAddress", VariantType::String, json::dispatch_path, control_address, STRICT;
    "allocateUnit", VariantType::Boolean, json::dispatch_bool, allocate_unit, 0;
    "allowInteractiveAuthentication", VariantType::Boolean;
};

pub type MethodFlags = sd_varlink::MethodFlags;

pub fn vl_method_register(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut machine = machine_new(None, "");
    let flags = DispatchFlags::ALLOW_EXTENSIONS;
    if let Err(e) = json::dispatch_full(parameters, REGISTER_TABLE, None, flags, &mut machine) {
        return match &e.bad_field {
            Some(name) => link.error_invalid_parameter_name(name),
            None => Err(e.errno),
        };
    }
    let Some(class) = machine.class.filter(|c| c.can_register()) else {
        return link.error_invalid_parameter_name("class");
    };

    let mut sender_is_admin = false;
    if m.runtime_scope != RuntimeScope::User {
        let action = if machine.allocate_unit {
            "org.freedesktop.machine1.create-machine"
        } else {
            "org.freedesktop.machine1.register-machine"
        };
        let details = [("name", machine.name.as_str()), ("class", class.as_str())];
        let bus = m.system_bus.clone();
        let flags = PolkitFlags::empty();
        match varlink_verify_polkit_async_full(
            m,
            link,
            bus.as_ref(),
            action,
            &details,
            None,
            flags,
        )? {
            None => return Ok(()),
            Some(admin) => sender_is_admin = admin,
        }
    }

    let (client, _) = varlink_get_peer_pidref(link)?;
    if !pidref_is_set(&machine.leader) {
        machine.leader = client;
    } else if !pidref_equal(&client, &machine.leader) {
        machine.supervisor = client;
    }
    machine.uid = link.peer_uid()?;

    // Nobody without privileges may claim processes he has no control of. In user scope the socket is protected.
    if m.runtime_scope != RuntimeScope::User
        && machine.uid != 0
        && !sender_is_admin
        && !process_is_owned_by_uid(&machine.leader, machine.uid)?
    {
        return link.error(ERROR_PERMISSION_DENIED, Value::Null);
    }

    let allocate_unit = machine.allocate_unit;
    let id = match machine_link(m, machine) {
        Err(Errno::EEXIST) => return link.error(EXISTS, Value::Null),
        r => r?,
    };
    let r = if allocate_unit {
        Ok(())
    } else {
        machine_determine_unit(m, id)
    };
    if let Err(e) = r.and_then(|()| Ok(machine_start(m, id, None)?)) {
        machine_free(m, id);
        return Err(e);
    }
    link.reply(())
}

fn lookup_machine_by_name(m: &Manager, name: &str) -> Result<MachineId> {
    if !hostname_is_valid(name, ValidHostnameFlags::DOT_HOST) {
        return Err(Errno::EINVAL);
    }
    m.machine_by_name(name).ok_or(Errno::ESRCH)
}

fn lookup_machine_by_pidref(m: &Manager, link: &Link, pidref: &PidRef) -> Result<MachineId> {
    if pidref_is_automatic(pidref) {
        let (peer, _) = varlink_get_peer_pidref(link)
            .map_err(|e| log_debug_errno!(e, "Failed to get peer pidref"))?;
        return manager_get_machine_by_pidref(m, &peer).ok_or(Errno::ESRCH);
    }
    manager_get_machine_by_pidref(m, pidref).ok_or(Errno::ESRCH)
}

/// Which machine a call is about, together with [`MACHINE_LOOKUP_FIELDS`](machine_lookup_table).
#[derive(Debug, Default)]
pub struct MachineLookup {
    pub name: Option<String>,
    pub pidref: PidRef,
}

impl MachineLookup {
    pub fn is_set(&self) -> bool {
        self.name.is_some() || pidref_is_set(&self.pidref) || pidref_is_automatic(&self.pidref)
    }

    /// `ESRCH` if there is no such machine, or not a single one. For other errors the client was told, if it is to blame.
    pub fn find(&self, m: &Manager, link: &Link) -> Result<MachineId> {
        let mut machine = None;
        if let Some(name) = &self.name {
            match lookup_machine_by_name(m, name) {
                Err(Errno::EINVAL) => return Err(invalid_parameter(link, "name")),
                r => machine = Some(r?),
            }
        }
        if pidref_is_set(&self.pidref) || pidref_is_automatic(&self.pidref) {
            let by_pid = match lookup_machine_by_pidref(m, link, &self.pidref) {
                Err(Errno::EINVAL) => return Err(invalid_parameter(link, "pid")),
                r => r?,
            };
            if machine.is_some_and(|other| other != by_pid) {
                log_debug!(
                    "Search by machine name '{}' and pid {} resulted in two different machines",
                    self.name.as_deref().unwrap_or("n/a"),
                    self.pidref.pid
                );
                return Err(Errno::ESRCH);
            }
            machine = Some(by_pid);
        }
        machine.ok_or(Errno::ESRCH)
    }

    /// The same with a reply for `ESRCH`.
    pub fn find_or_reply(&self, m: &Manager, link: &Link) -> Result<MachineId> {
        match self.find(m, link) {
            Err(Errno::ESRCH) => Err(error(link, NO_SUCH_MACHINE)),
            r => r,
        }
    }
}

/// Replies with an error, and returns what is closest to it.
pub fn error(link: &Link, id: &str) -> Errno {
    link.error(id, Value::Null).err().unwrap_or(Errno::EINVAL)
}

pub fn invalid_parameter(link: &Link, name: &str) -> Errno {
    link.error_invalid_parameter_name(name)
        .err()
        .unwrap_or(Errno::EINVAL)
}

/// `VARLINK_DISPATCH_MACHINE_LOOKUP_FIELDS()` for a struct with a [`MachineLookup`] in its member `machine`, and the field
/// that every method with polkit has.
macro_rules! machine_table {
    ($target:ty; $($rest:tt)*) => {
        sd_varlink::dispatch_table! { $target;
            "name", sd_varlink::json::VariantType::String, sd_varlink::json::dispatch_string, machine.name, 0;
            "pid", _, sd_varlink::json::dispatch_pidref, machine.pidref, sd_varlink::json::RELAX;
            "allowInteractiveAuthentication", sd_varlink::json::VariantType::Boolean;
            $($rest)*
        }
    };
}
pub(crate) use machine_table;

#[derive(Default)]
struct LookupParameters {
    machine: MachineLookup,
}

/// `lookup_machine_and_call_method()`
pub fn lookup_machine(m: &Manager, link: &Link, parameters: &Value) -> Result<MachineId> {
    let mut p = LookupParameters::default();
    link.dispatch(parameters, machine_table! { LookupParameters; }, &mut p)?;
    p.machine.find_or_reply(m, link)
}

/// What the owner of the machine may do as well.
fn verify_verb(m: &mut Manager, link: &Link, id: MachineId, verb: &str) -> Result<bool> {
    let (name, uid) = (m[id].name.clone(), m[id].uid);
    vl_verify(
        m,
        link,
        MANAGE_MACHINES,
        &[("name", &name), ("verb", verb)],
        Some(uid),
    )
}

pub fn vl_method_unregister(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let id = lookup_machine(m, link, parameters)?;
    if !verify_verb(m, link, id, "unregister")? {
        return Ok(());
    }
    machine_finalize(m, id);
    link.reply(())
}

pub fn vl_method_terminate(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let id = lookup_machine(m, link, parameters)?;
    if !verify_verb(m, link, id, "terminate")? {
        return Ok(());
    }
    machine_stop(m, id).map_err(|e| log_debug_errno!(e, "Failed to stop machine"))?;
    link.reply(())
}

fn dispatch_kill_whom(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    whom: &mut Option<KillWhom>,
) -> Result {
    json::dispatch_enum(name, v, flags, whom, KillWhom::from_string)
}

pub fn vl_method_kill(m: &mut Manager, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    #[derive(Default)]
    struct Parameters {
        machine: MachineLookup,
        whom: Option<KillWhom>,
        signo: i32,
    }
    const TABLE: &[DispatchField<Parameters>] = machine_table! { Parameters;
        "whom", VariantType::String, dispatch_kill_whom, whom, 0;
        "signal", _, json::dispatch_signal, signo, MANDATORY;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let id = p.machine.find_or_reply(m, link)?;
    if !verify_verb(m, link, id, "kill")? {
        return Ok(());
    }
    machine_kill(m, id, p.whom.unwrap_or(KillWhom::All), p.signo)
        .map_err(|e| log_debug_errno!(e, "Failed to send signal to machine"))?;
    link.reply(())
}

sd_basic::string_table! {
    enum MachineOpenMode { Tty = "tty", Login = "login", Shell = "shell" }
}

fn dispatch_open_mode(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    mode: &mut Option<MachineOpenMode>,
) -> Result {
    json::dispatch_enum(name, v, flags, mode, MachineOpenMode::from_string)
}

fn machine_open_polkit_action(mode: MachineOpenMode, is_host: bool) -> &'static str {
    match (mode, is_host) {
        (MachineOpenMode::Tty, true) => "org.freedesktop.machine1.host-open-pty",
        (MachineOpenMode::Tty, false) => "org.freedesktop.machine1.open-pty",
        (MachineOpenMode::Login, true) => "org.freedesktop.machine1.host-login",
        (MachineOpenMode::Login, false) => "org.freedesktop.machine1.login",
        (MachineOpenMode::Shell, true) => "org.freedesktop.machine1.host-shell",
        (MachineOpenMode::Shell, false) => "org.freedesktop.machine1.shell",
    }
}

pub fn vl_method_open(m: &mut Manager, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    #[derive(Default)]
    struct Parameters {
        machine: MachineLookup,
        mode: Option<MachineOpenMode>,
        user: Option<String>,
        path: Option<String>,
        args: Vec<String>,
        env: Vec<String>,
    }
    const TABLE: &[DispatchField<Parameters>] = machine_table! { Parameters;
        "mode", VariantType::String, dispatch_open_mode, mode, MANDATORY;
        "user", VariantType::String, json::dispatch_user_group_name, user, RELAX;
        "path", VariantType::String, json::dispatch_path, path, 0;
        "args", VariantType::Array, json::dispatch_strv, args, 0;
        "environment", VariantType::Array, json::dispatch_strv_environment, env, 0;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let mode = p.mode.ok_or(Errno::EINVAL)?;

    // Only used for a shell.
    let user = p.user.as_deref().unwrap_or("root");
    let path = p.path.as_deref().unwrap_or(MACHINE_DEFAULT_SHELL_PATH);
    let args = match p.path {
        None => machine_default_shell_args(user),
        Some(_) if p.args.is_empty() => vec![path.to_owned()],
        Some(_) => std::mem::take(&mut p.args),
    };
    let command_line = args.join(" ");

    let id = p.machine.find_or_reply(m, link)?;
    let (name, uid) = (m[id].name.clone(), m[id].uid);
    if m.runtime_scope != RuntimeScope::User {
        if machine_is_in_root_userns(m, id)? {
            return link.error(ERROR_PERMISSION_DENIED, Value::Null);
        }
        let mut details = vec![("machine", name.as_str())];
        match mode {
            MachineOpenMode::Tty => (),
            MachineOpenMode::Login => details.push(("verb", "login")),
            MachineOpenMode::Shell => details.extend([
                ("verb", "shell"),
                ("user", user),
                ("program", path),
                ("command_line", command_line.as_str()),
            ]),
        }
        let action = machine_open_polkit_action(mode, m[id].class == Some(MachineClass::Host));
        if !vl_verify(m, link, action, &details, Some(uid))? {
            return Ok(());
        }
    }

    let (ptmx_fd, ptmx_name) = match machine_openpt(&m[id], PTY_FLAGS) {
        Err(e) if errno_is_not_supported(e) => return link.error(NOT_SUPPORTED, Value::Null),
        r => r.map_err(|e| log_debug_errno!(e, "Failed to open pseudo terminal"))?,
    };
    let (what, r) = match mode {
        MachineOpenMode::Tty => ("", Ok(())),
        MachineOpenMode::Login => ("getty", machine_start_getty(m, &m[id], &ptmx_name)),
        MachineOpenMode::Shell => {
            let fd = ptmx_fd.as_fd();
            (
                "shell",
                machine_start_shell(m, &m[id], fd, &ptmx_name, user, path, &args, &p.env),
            )
        }
    };
    match r.map_err(|e| e.errno()) {
        Err(Errno::ENOENT) => return link.error(NO_IPC, Value::Null),
        Err(e) if errno_is_not_supported(e) => return link.error(NOT_SUPPORTED, Value::Null),
        r => r.map_err(|e| log_debug_errno!(e, "Failed to start {what} for machine '{name}'"))?,
    }

    let idx = push_fd(link, ptmx_fd)?;
    link.reply(
        Builder::new()
            .unsigned("ptyFileDescriptor", idx)
            .string_non_empty("ptyPath", ptmx_name.as_str()),
    )
}

fn push_fd(link: &Link, fd: std::os::fd::OwnedFd) -> Result<u64> {
    match link.push_fd(fd) {
        Err(e) if errno_is_privilege(e) => Err(error(link, ERROR_PERMISSION_DENIED)),
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to push file descriptor over varlink"
        )),
        Ok(idx) => Ok(idx as u64),
    }
}

struct MapParameters {
    machine: MachineLookup,
    uid: libc::uid_t,
    gid: libc::gid_t,
}

impl MapParameters {
    fn new() -> Self {
        Self {
            machine: MachineLookup::default(),
            uid: UID_INVALID,
            gid: UID_INVALID,
        }
    }

    /// `u32::MAX` stands for a field that is not there.
    fn check(&self, link: &Link) -> Result {
        for (name, id) in [("uid", self.uid), ("gid", self.gid)] {
            if id != UID_INVALID && !uid_is_valid(id) {
                return link.error_invalid_parameter_name(name);
            }
        }
        Ok(())
    }
}

pub fn vl_method_map_from(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<MapParameters>] = dispatch_table! { MapParameters;
        "name", VariantType::String, json::dispatch_string, machine.name, 0;
        "pid", _, json::dispatch_pidref, machine.pidref, RELAX;
        "uid", VariantType::Unsigned, json::dispatch_uid_gid, uid, 0;
        "gid", VariantType::Unsigned, json::dispatch_uid_gid, gid, 0;
    };
    let mut p = MapParameters::new();
    link.dispatch(parameters, TABLE, &mut p)?;
    p.check(link)?;

    let id = p.machine.find_or_reply(m, link)?;
    let machine = &m[id];
    if machine.class != Some(MachineClass::Container) {
        return link.error(NOT_SUPPORTED, Value::Null);
    }

    let mut reply = Builder::new();
    if p.uid != UID_INVALID {
        match machine_translate_uid(machine, p.uid) {
            Err(Errno::ESRCH) => return link.error(NO_SUCH_USER, Value::Null),
            Err(e) => {
                let name = &machine.name;
                return Err(log_debug_errno!(
                    e,
                    "Failed to map uid={} for machine '{name}'",
                    p.uid
                ));
            }
            Ok(uid) => reply = reply.unsigned("uid", uid),
        }
    }
    if p.gid != UID_INVALID {
        match machine_translate_gid(machine, p.gid) {
            Err(Errno::ESRCH) => return link.error(NO_SUCH_GROUP, Value::Null),
            Err(e) => {
                let name = &machine.name;
                return Err(log_debug_errno!(
                    e,
                    "Failed to map gid={} for machine '{name}'",
                    p.gid
                ));
            }
            Ok(gid) => reply = reply.unsigned("gid", gid),
        }
    }
    link.reply(reply)
}

pub fn vl_method_map_to(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<MapParameters>] = dispatch_table! { MapParameters;
        "uid", VariantType::Unsigned, json::dispatch_uid_gid, uid, 0;
        "gid", VariantType::Unsigned, json::dispatch_uid_gid, gid, 0;
    };
    let mut p = MapParameters::new();
    link.dispatch(parameters, TABLE, &mut p)?;

    for (name, id, in_host_range) in [
        ("uid", p.uid, USER_IN_HOST_RANGE),
        ("gid", p.gid, GROUP_IN_HOST_RANGE),
    ] {
        if id != UID_INVALID && !uid_is_valid(id) {
            return link.error_invalid_parameter_name(name);
        }
        if id < 0x10000 {
            return link.error(in_host_range, Value::Null);
        }
    }

    let (mut by_uid, mut by_gid) = (None, None);
    if p.uid != UID_INVALID {
        by_uid = manager_find_machine_for_uid(m, p.uid)
            .map_err(|e| log_debug_errno!(e, "Failed to find machine for uid={}", p.uid))?;
        if by_uid.is_none() {
            return link.error(NO_SUCH_USER, Value::Null);
        }
    }
    if p.gid != UID_INVALID {
        by_gid = manager_find_machine_for_gid(m, p.gid)
            .map_err(|e| log_debug_errno!(e, "Failed to find machine for gid={}", p.gid))?;
        if by_gid.is_none() {
            return link.error(NO_SUCH_GROUP, Value::Null);
        }
    }

    let id = match (by_uid, by_gid) {
        (Some((a, _)), Some((b, _))) if a != b => {
            let (uid, gid) = (p.uid, p.gid);
            log_debug!("Mapping of UID {uid} and GID {gid} resulted in two different machines");
            return link.error(NO_SUCH_MACHINE, Value::Null);
        }
        (Some((id, _)), _) | (None, Some((id, _))) => id,
        (None, None) => return link.error(NO_SUCH_MACHINE, Value::Null),
    };
    let mut reply = Builder::new();
    if let Some((_, uid)) = by_uid {
        reply = reply.unsigned("uid", uid);
    }
    if let Some((_, gid)) = by_gid {
        reply = reply.unsigned("gid", gid);
    }
    link.reply(reply.string_non_empty("machineName", m[id].name.as_str()))
}

pub fn vl_method_bind_mount(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        machine: MachineLookup,
        src: Option<String>,
        dest: Option<String>,
        read_only: bool,
        mkdir: bool,
    }
    const TABLE: &[DispatchField<Parameters>] = machine_table! { Parameters;
        "source", VariantType::String, json::dispatch_path, src, MANDATORY | STRICT;
        "destination", VariantType::String, json::dispatch_path, dest, STRICT;
        "readOnly", VariantType::Boolean, json::dispatch_bool, read_only, 0;
        "mkdir", VariantType::Boolean, json::dispatch_bool, mkdir, 0;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let src = p.src.as_deref().ok_or(Errno::EINVAL)?;
    let dest = p.dest.as_deref().unwrap_or(src);

    let id = p.machine.find_or_reply(m, link)?;
    if m[id].class != Some(MachineClass::Container) {
        return link.error(NOT_SUPPORTED, Value::Null);
    }
    // Not for the owner of the machine without authentication, for now.
    let name = m[id].name.clone();
    let details = [
        ("name", name.as_str()),
        ("verb", "bind"),
        ("src", src),
        ("dest", dest),
    ];
    if !vl_verify(m, link, MANAGE_MACHINES, &details, None)? {
        return Ok(());
    }

    let uid_shift = machine_get_uid_shift(&m[id])
        .map_err(|e| log_debug_errno!(e, "Failed to get machine UID shift"))?;
    if uid_shift != 0 {
        log_debug!("Can't bind mount on container '{name}' with user namespacing applied");
        return link.error(NOT_SUPPORTED, Value::Null);
    }
    let mut flags = MountInNamespaceFlags::empty();
    flags.set(MountInNamespaceFlags::READ_ONLY, p.read_only);
    flags.set(MountInNamespaceFlags::MAKE_FILE_OR_DIRECTORY, p.mkdir);
    bind_mount_in_namespace(&m[id].leader, src, dest, flags).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to mount {src} on {dest} in the namespace of machine '{name}'"
        )
    })?;
    link.reply(())
}

fn copy_done(_: &mut Manager, operation: &mut Operation, r: Result) -> BusResult {
    let Some(OperationReply::Varlink(link)) = &operation.reply else {
        return Ok(());
    };
    let _ = match r {
        Err(e) if errno_is_privilege(e) => link.error(ERROR_PERMISSION_DENIED, Value::Null),
        Err(e) if errno_is_not_supported(e) => link.error(NOT_SUPPORTED, Value::Null),
        Err(e) => link.error_errno(e),
        Ok(()) => link.reply(()),
    };
    Ok(())
}

fn vl_method_copy_internal(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    copy_from: bool,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        machine: MachineLookup,
        src: Option<String>,
        dest: Option<String>,
        replace: bool,
    }
    const TABLE: &[DispatchField<Parameters>] = machine_table! { Parameters;
        "source", VariantType::String, json::dispatch_path, src, MANDATORY | STRICT;
        "destination", VariantType::String, json::dispatch_path, dest, STRICT;
        "replace", VariantType::Boolean, json::dispatch_bool, replace, 0;
    };
    if m.operations.len() >= OPERATIONS_MAX {
        return link.error(TOO_MANY_OPERATIONS, Value::Null);
    }
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let src = p.src.as_deref().ok_or(Errno::EINVAL)?;
    let dest = p.dest.as_deref().unwrap_or(src);
    let (container_path, host_path) = if copy_from { (src, dest) } else { (dest, src) };
    let mut copy_flags = CopyFlags::MERGE | CopyFlags::HARDLINKS;
    copy_flags.set(CopyFlags::REPLACE, p.replace);

    let id = p.machine.find_or_reply(m, link)?;
    if m[id].class != Some(MachineClass::Container) {
        return link.error(NOT_SUPPORTED, Value::Null);
    }
    // Not for the owner of the machine without authentication, for now.
    let name = m[id].name.clone();
    let details = [
        ("name", name.as_str()),
        ("verb", "copy"),
        ("src", src),
        ("dest", dest),
    ];
    if !vl_verify(m, link, MANAGE_MACHINES, &details, None)? {
        return Ok(());
    }

    let op =
        machine_copy_from_to_operation(m, id, host_path, container_path, copy_from, copy_flags)?;
    operation_attach_varlink_reply(m, op, link);
    m.operations[&op].done = Some(copy_done);
    Ok(())
}

pub fn vl_method_copy_from(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_method_copy_internal(m, link, parameters, true)
}

pub fn vl_method_copy_to(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_method_copy_internal(m, link, parameters, false)
}

pub fn vl_method_open_root_directory(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let id = lookup_machine(m, link, parameters)?;
    // Not for the owner of the machine without authentication, for now.
    let name = m[id].name.clone();
    if !vl_verify(
        m,
        link,
        MANAGE_MACHINES,
        &[("name", &name), ("verb", "open_root_directory")],
        None,
    )? {
        return Ok(());
    }
    let fd = match machine_open_root_directory(&m[id]) {
        Err(e) if errno_is_not_supported(e) => return link.error(NOT_SUPPORTED, Value::Null),
        r => {
            r.map_err(|e| log_debug_errno!(e, "Failed to open root directory of machine '{name}'"))?
        }
    };
    let idx = push_fd(link, fd)?;
    link.reply(Builder::new().unsigned("fileDescriptor", idx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_fields() {
        let parse = |s: &str| {
            let v: Value = serde_json::from_str(s).unwrap();
            let mut m = machine_new(None, "");
            json::dispatch_full(
                &v,
                REGISTER_TABLE,
                None,
                DispatchFlags::ALLOW_EXTENSIONS,
                &mut m,
            )
            .map(|_| m)
            .map_err(|e| e.bad_field.unwrap_or_default())
        };
        let m = parse(
            r#"{"name":"foo","class":"container","ifIndices":[1,2],"vSockCid":3,"allocateUnit":true,"x":1}"#,
        )
        .unwrap();
        assert_eq!(
            (m.name.as_str(), m.class, m.vsock_cid),
            ("foo", Some(MachineClass::Container), 3)
        );
        assert!(m.netif == [1, 2] && m.allocate_unit);
        for (bad, field) in [
            (r#"{"class":"vm"}"#, "name"),
            (r#"{"name":"foo"}"#, "class"),
            (r#"{"name":"foo.","class":"vm"}"#, "name"),
            (r#"{"name":"foo","class":"nope"}"#, "class"),
            (r#"{"name":"foo","class":"vm","leader":1}"#, "leader"),
            (r#"{"name":"foo","class":"vm","leader":0}"#, "leader"),
            (
                r#"{"name":"foo","class":"vm","ifIndices":[0]}"#,
                "ifIndices",
            ),
            (r#"{"name":"foo","class":"vm","vSockCid":2}"#, "vSockCid"),
            (
                r#"{"name":"foo","class":"vm","rootDirectory":"a/b"}"#,
                "rootDirectory",
            ),
        ] {
            assert_eq!(parse(bad).err().as_deref(), Some(field), "{bad}");
        }
    }
}
