//! `org.freedesktop.machine1.Machine`

use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::bus_label::{bus_label_escape, bus_label_unescape};
use sd_basic::copy::CopyFlags;
use sd_basic::env_util::{ENVIRONMENT_ASSIGNMENTS_MAX, strv_env_is_valid};
use sd_basic::errno::{errno_is_not_supported, strerror};
use sd_basic::mount_util::{MountInNamespaceFlags, bind_mount_in_namespace};
use sd_basic::namespace_util::{NamespaceType, pidref_in_same_namespace};
use sd_basic::path_util::{path_is_absolute, path_is_normalized};
use sd_basic::pidref::{PidRef, pidref_acquire_pidfd_id};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::signal_util::signal_valid;
use sd_basic::user_util::{ValidUserFlags, valid_user_group_name};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_bus::bus_objects::{
    ObjectContext, SD_BUS_VTABLE_HIDDEN, SD_BUS_VTABLE_PROPERTY_CONST as CONST,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED, VtableEntry,
};
use sd_bus::bus_polkit::PolkitFlags;
use sd_bus::bus_util::{bus_query_sender_pidref, bus_reply_pair_array};
use sd_bus::names::{
    BUS_ERROR_NO_PRIVATE_NETWORKING, SD_BUS_ERROR_ACCESS_DENIED, SD_BUS_ERROR_FAILED,
    SD_BUS_ERROR_INVALID_ARGS, SD_BUS_ERROR_LIMITS_EXCEEDED, SD_BUS_ERROR_NOT_SUPPORTED,
};
use sd_bus::{BusResult, Error, Message, ObjectPath, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async_full;

use crate::machine::{
    KillWhom, MACHINE_DEFAULT_SHELL_PATH, Machine, MachineClass, MachineId,
    machine_copy_from_to_operation, machine_default_shell_args, machine_finalize,
    machine_get_state, machine_get_uid_shift, machine_kill, machine_open_root_directory,
    machine_openpt, machine_save, machine_start_getty, machine_start_shell, machine_stop,
};
use crate::machined::{Manager, Object};
use crate::machined_core::{
    machine_get_addresses, machine_get_os_release, manager_get_machine_by_pidref, strv_pairs,
};
use crate::operation::{OPERATIONS_MAX, operation_attach_bus_reply};

/// Public API, do not change.
const MACHINE_COPY_REPLACE: u64 = 1 << 0;

const MANAGE_MACHINES: &str = "org.freedesktop.machine1.manage-machines";

pub fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

pub fn not_supported(message: &str) -> Error {
    Error::new(SD_BUS_ERROR_NOT_SUPPORTED, message)
}

/// `sd_bus_error_set_errnof()` with a `%m` at the end.
pub fn errnof(e: Errno, message: impl std::fmt::Display) -> Error {
    Error::from_errno(e, format!("{message}: {}", strerror(e)))
}

/// False if polkit is being asked. Then the handler has to return, and is called again. In the instance of a user
/// everything is allowed.
pub fn verify(
    m: &mut Manager,
    message: &Message,
    action: &str,
    details: &[(&str, &str)],
    good_user: Option<libc::uid_t>,
) -> BusResult<bool> {
    if m.runtime_scope == RuntimeScope::User {
        return Ok(true);
    }
    let r =
        bus_verify_polkit_async_full(m, message, action, details, good_user, PolkitFlags::empty())?;
    Ok(r.is_some())
}

fn machine_id(o: &Object) -> MachineId {
    match o {
        Object::Machine(id) => *id,
        #[expect(
            clippy::unreachable,
            reason = "the table of this interface is registered for these objects only"
        )]
        _ => unreachable!("not an object of a machine"),
    }
}

/// What the owner of the machine may do as well.
fn verify_verb(m: &mut Manager, id: MachineId, message: &Message, verb: &str) -> BusResult<bool> {
    let (name, uid) = (m[id].name.clone(), m[id].uid);
    verify(
        m,
        message,
        MANAGE_MACHINES,
        &[("machine", &name), ("verb", verb)],
        Some(uid),
    )
}

pub fn bus_machine_method_unregister(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let id = machine_id(o);
    if !verify_verb(m, id, message, "unregister")? {
        return Ok(());
    }
    machine_finalize(m, id);
    Ok(message.reply_method_return(&())?)
}

pub fn bus_machine_method_terminate(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let id = machine_id(o);
    if !verify_verb(m, id, message, "terminate")? {
        return Ok(());
    }
    machine_stop(m, id)?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_machine_method_kill(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let id = machine_id(o);
    let (swho, signo): (&str, i32) = message.read_args()?;
    let whom = if swho.is_empty() {
        KillWhom::All
    } else {
        KillWhom::from_string(swho)
            .ok_or_else(|| invalid_args(format!("Invalid kill parameter '{swho}'")))?
    };
    if !signal_valid(signo) {
        return Err(invalid_args(format!("Invalid signal {signo}")));
    }
    if !verify_verb(m, id, message, "kill")? {
        return Ok(());
    }
    machine_kill(m, id, whom, signo)?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_machine_method_get_addresses(
    m: &mut Manager,
    o: &Object,
    message: &Message,
) -> BusResult {
    let machine = &m[machine_id(o)];
    let addresses = machine_get_addresses(machine).map_err(|e| match e {
        Errno::ENONET => Error::new(
            BUS_ERROR_NO_PRIVATE_NETWORKING,
            format!("Machine {} does not use private networking", machine.name),
        ),
        e if errno_is_not_supported(e) => {
            not_supported("Requesting IP address data is only supported on container machines.")
        }
        e => errnof(e, "Failed to get addresses"),
    })?;
    let l: Vec<_> = addresses.iter().map(|a| (a.family(), a.bytes())).collect();
    Ok(message.reply_method_return(&(l,))?)
}

pub fn bus_machine_method_get_ssh_info(
    m: &mut Manager,
    o: &Object,
    message: &Message,
) -> BusResult {
    let machine = &m[machine_id(o)];
    let (Some(address), Some(key)) = (&machine.ssh_address, &machine.ssh_private_key_path) else {
        return Err(Errno::ENOENT.into());
    };
    Ok(message.reply_method_return(&(address, key))?)
}

pub fn bus_machine_method_get_os_release(
    m: &mut Manager,
    o: &Object,
    message: &Message,
) -> BusResult {
    let id = machine_id(o);
    let name = m[id].name.clone();
    let details = [("machine", name.as_str()), ("verb", "get_os_release")];
    if !verify(
        m,
        message,
        "org.freedesktop.machine1.inspect-machines",
        &details,
        None,
    )? {
        return Ok(());
    }
    let l = machine_get_os_release(&m[id]).map_err(|e| match e {
        Errno::ENONET => Error::new(
            SD_BUS_ERROR_FAILED,
            "Machine does not contain OS release information.",
        ),
        e if errno_is_not_supported(e) => {
            not_supported("Requesting OS release data is only supported on container machines.")
        }
        e => errnof(e, "Failed to get OS release"),
    })?;
    Ok(bus_reply_pair_array(message, &strv_pairs(&l))?)
}

fn host_or(m: &Manager, id: MachineId, host: &'static str, other: &'static str) -> &'static str {
    if m[id].class == Some(MachineClass::Host) {
        host
    } else {
        other
    }
}

pub const PTY_FLAGS: OFlag = OFlag::O_RDWR.union(OFlag::O_NOCTTY).union(OFlag::O_CLOEXEC);

pub fn bus_machine_method_open_pty(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let id = machine_id(o);
    let (name, uid) = (m[id].name.clone(), m[id].uid);
    let action = host_or(
        m,
        id,
        "org.freedesktop.machine1.host-open-pty",
        "org.freedesktop.machine1.open-pty",
    );
    if !verify(m, message, action, &[("machine", &name)], Some(uid))? {
        return Ok(());
    }
    let (master, pty_name) = machine_openpt(&m[id], PTY_FLAGS)?;
    Ok(message.reply_method_return(&(master.as_fd(), pty_name))?)
}

pub fn bus_machine_method_open_login(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let id = machine_id(o);
    let (name, uid) = (m[id].name.clone(), m[id].uid);
    let action = host_or(
        m,
        id,
        "org.freedesktop.machine1.host-login",
        "org.freedesktop.machine1.login",
    );
    if !verify(
        m,
        message,
        action,
        &[("machine", &name), ("verb", "login")],
        Some(uid),
    )? {
        return Ok(());
    }
    let (master, pty_name) = machine_openpt(&m[id], PTY_FLAGS)?;
    machine_start_getty(m, &m[id], &pty_name)?;
    Ok(message.reply_method_return(&(master.as_fd(), pty_name))?)
}

/// Only root may shell into the user namespace of the host: somebody could register a process of his own that runs
/// there. This matters only where the caller owns the machine and hence is not asked to authenticate.
pub fn machine_is_in_root_userns(m: &Manager, id: MachineId) -> Result<bool> {
    let machine = &m[id];
    if m.runtime_scope == RuntimeScope::User || machine.uid == 0 {
        return Ok(false);
    }
    pidref_in_same_namespace(
        Some(&PidRef::from_pid(1)),
        Some(&machine.leader),
        NamespaceType::User,
    )
    .map_err(|e| {
        let name = &machine.name;
        log_debug_errno!(
            e,
            "Failed to check if machine '{name}' is running in the root user namespace"
        )
    })
}

pub fn bus_machine_method_open_shell(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let id = machine_id(o);
    let (user, path): (&str, &str) = message.read_args()?;
    let user = if user.is_empty() { "root" } else { user };
    if !valid_user_group_name(user, ValidUserFlags::RELAX | ValidUserFlags::ALLOW_NUMERIC) {
        return Err(invalid_args(format!("Invalid user name '{user}'")));
    }
    if machine_is_in_root_userns(m, id)? {
        return Err(Error::new(
            SD_BUS_ERROR_ACCESS_DENIED,
            "Only root may shell into the root user namespace",
        ));
    }

    let args_wire: Vec<String> = message.read()?;
    let (path, args) = if path.is_empty() {
        (MACHINE_DEFAULT_SHELL_PATH, machine_default_shell_args(user))
    } else if !path_is_absolute(path) {
        return Err(invalid_args(format!(
            "Specified path '{path}' is not absolute"
        )));
    } else if args_wire.is_empty() {
        (path, vec![path.to_owned()])
    } else {
        (path, args_wire)
    };

    let env: Vec<String> = message.read()?;
    if env.len() > ENVIRONMENT_ASSIGNMENTS_MAX {
        return Err(Error::new(
            SD_BUS_ERROR_LIMITS_EXCEEDED,
            "Too many environment assignments in a single query.",
        ));
    }
    if !strv_env_is_valid(&env) {
        return Err(invalid_args("Invalid environment assignments"));
    }

    let (name, uid) = (m[id].name.clone(), m[id].uid);
    let action = host_or(
        m,
        id,
        "org.freedesktop.machine1.host-shell",
        "org.freedesktop.machine1.shell",
    );
    let command_line = args.join(" ");
    let details = [
        ("machine", name.as_str()),
        ("user", user),
        ("program", path),
        ("command_line", &command_line),
    ];
    if !verify(m, message, action, &details, Some(uid))? {
        return Ok(());
    }

    let (master, pty_name) = machine_openpt(&m[id], PTY_FLAGS)?;
    machine_start_shell(
        m,
        &m[id],
        master.as_fd(),
        &pty_name,
        user,
        path,
        &args,
        &env,
    )?;
    Ok(message.reply_method_return(&(master.as_fd(), pty_name))?)
}

fn check_paths<'a>(src: &'a str, dest: &'a str) -> BusResult<&'a str> {
    let valid = |p: &str| path_is_absolute(p) && path_is_normalized(p);
    if !valid(src) {
        return Err(invalid_args("Source path must be absolute and normalized."));
    }
    if dest.is_empty() {
        return Ok(src);
    }
    if !valid(dest) {
        return Err(invalid_args(
            "Destination path must be absolute and normalized.",
        ));
    }
    Ok(dest)
}

pub fn bus_machine_method_bind_mount(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let id = machine_id(o);
    if m[id].class != Some(MachineClass::Container) {
        return Err(not_supported(
            "Bind mounting is only supported on container machines.",
        ));
    }
    let (src, dest, read_only, make_file_or_directory): (&str, &str, bool, bool) =
        message.read_args()?;
    let dest = check_paths(src, dest)?;

    // Not for the owner of the machine without authentication, for now.
    let name = m[id].name.clone();
    let details = [
        ("machine", name.as_str()),
        ("verb", "bind"),
        ("src", src),
        ("dest", dest),
    ];
    if !verify(m, message, MANAGE_MACHINES, &details, None)? {
        return Ok(());
    }

    if machine_get_uid_shift(&m[id])? != 0 {
        return Err(not_supported(
            "Can't bind mount on container with user namespacing applied.",
        ));
    }
    let mut flags = MountInNamespaceFlags::empty();
    flags.set(MountInNamespaceFlags::READ_ONLY, read_only);
    flags.set(
        MountInNamespaceFlags::MAKE_FILE_OR_DIRECTORY,
        make_file_or_directory,
    );
    bind_mount_in_namespace(&m[id].leader, src, dest, flags).map_err(|e| {
        errnof(
            e,
            format_args!("Failed to mount {src} on {dest} in machine's namespace"),
        )
    })?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_machine_method_copy(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let id = machine_id(o);
    if m.operations.len() >= OPERATIONS_MAX {
        return Err(Error::new(
            SD_BUS_ERROR_LIMITS_EXCEEDED,
            "Too many ongoing copies.",
        ));
    }
    if m[id].class != Some(MachineClass::Container) {
        return Err(not_supported(
            "Copying files is only supported on container machines.",
        ));
    }

    let (src, dest): (&str, &str) = message.read_args()?;
    let member = message.member().unwrap_or("");
    let mut copy_flags = CopyFlags::MERGE | CopyFlags::HARDLINKS;
    if member.ends_with("WithFlags") {
        let raw_flags: u64 = message.read()?;
        if raw_flags & !MACHINE_COPY_REPLACE != 0 {
            return Err(Errno::EINVAL.into());
        }
        copy_flags.set(CopyFlags::REPLACE, raw_flags & MACHINE_COPY_REPLACE != 0);
    }
    let dest = check_paths(src, dest)?;

    // Not for the owner of the machine without authentication, for now.
    let name = m[id].name.clone();
    let details = [
        ("machine", name.as_str()),
        ("verb", "copy"),
        ("src", src),
        ("dest", dest),
    ];
    if !verify(m, message, MANAGE_MACHINES, &details, None)? {
        return Ok(());
    }

    let copy_from = member.contains("CopyFrom");
    let (container_path, host_path) = if copy_from { (src, dest) } else { (dest, src) };
    let op =
        machine_copy_from_to_operation(m, id, host_path, container_path, copy_from, copy_flags)
            .map_err(|e| errnof(e, format_args!("Failed to copy from/to machine '{name}'")))?;
    operation_attach_bus_reply(m, op, message);
    Ok(())
}

pub fn bus_machine_method_open_root_directory(
    m: &mut Manager,
    o: &Object,
    message: &Message,
) -> BusResult {
    let id = machine_id(o);
    // Not for the owner of the machine without authentication, for now.
    let name = m[id].name.clone();
    let details = [("machine", name.as_str()), ("verb", "open_root_directory")];
    if !verify(m, message, MANAGE_MACHINES, &details, None)? {
        return Ok(());
    }
    let fd = machine_open_root_directory(&m[id]).map_err(|e| {
        if errno_is_not_supported(e) {
            not_supported("Opening the root directory is only supported on container machines.")
        } else {
            errnof(
                e,
                format_args!("Failed to open root directory of machine '{name}'"),
            )
        }
    })?;
    Ok(message.reply_method_return(&(fd.as_fd(),))?)
}

/// A method, because properties are not supposed to fail.
pub fn bus_machine_method_get_uid_shift(
    m: &mut Manager,
    o: &Object,
    message: &Message,
) -> BusResult {
    let machine = &m[machine_id(o)];
    if !matches!(
        machine.class,
        Some(MachineClass::Host | MachineClass::Container)
    ) {
        return Err(not_supported(
            "UID/GID shift may only be determined for container machines.",
        ));
    }
    let shift = machine_get_uid_shift(machine).map_err(|e| match e {
        Errno::ENXIO => not_supported(&format!(
            "Machine {} uses a complex UID/GID mapping, cannot determine shift",
            machine.name
        )),
        e => e.into(),
    })?;
    Ok(message.reply_method_return(&(shift,))?)
}

const MACHINE_PREFIX: &str = "/org/freedesktop/machine1/machine/";

fn machine_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<Object>> {
    let Some(p) = c.path.strip_prefix(MACHINE_PREFIX) else {
        return Ok(None);
    };
    let id = if p == "self" {
        let Some(message) = c.message else {
            return Ok(None);
        };
        let pidref = bus_query_sender_pidref(message)?;
        manager_get_machine_by_pidref(m, &pidref)
    } else {
        m.machine_by_name(&bus_label_unescape(p))
    };
    Ok(id.map(Object::Machine))
}

pub fn machine_bus_path(machine: &Machine) -> String {
    format!("{MACHINE_PREFIX}{}", bus_label_escape(&machine.name))
}

fn machine_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    Ok(m.machines()
        .map(|(_, machine)| machine_bus_path(machine))
        .collect())
}

macro_rules! property {
    ($name:literal, $signature:literal, $flags:expr, |$machine:ident| $value:expr) => {
        Vtable::property(
            $name,
            $signature,
            |m, o, reply| {
                let $machine = &m[machine_id(o)];
                Ok(reply.append(&$value)?)
            },
            $flags,
        )
    };
}

fn pidfd_id(pidref: &PidRef) -> u64 {
    let _ = pidref_acquire_pidfd_id(pidref);
    pidref.fd_id.get()
}

const PTY_RESULT: &[(&str, &str)] = &[("h", "pty"), ("s", "pty_path")];
const SRC_DEST: &[(&str, &str)] = &[("s", "source"), ("s", "destination")];
const SRC_DEST_FLAGS: &[(&str, &str)] = &[("s", "source"), ("s", "destination"), ("t", "flags")];

const MACHINE_ENTRIES: &[VtableEntry<Manager, Object>] = &[
    property!("Name", "s", CONST, |m| m.name),
    property!("Id", "ay", CONST, |m| m.id.bytes),
    property!("Timestamp", "t", CONST, |m| m.timestamp.realtime),
    property!("TimestampMonotonic", "t", CONST, |m| m.timestamp.monotonic),
    property!("Service", "s", CONST, |m| m.service),
    property!("Unit", "s", CONST, |m| m.unit),
    property!("Scope", "s", CONST | SD_BUS_VTABLE_HIDDEN, |m| m.unit),
    property!("Subgroup", "s", CONST, |m| m.subgroup),
    property!("Leader", "u", CONST, |m| m.leader.pid as u32),
    property!("LeaderPIDFDId", "t", CONST, |m| pidfd_id(&m.leader)),
    property!("Supervisor", "u", CONST, |m| m.supervisor.pid as u32),
    property!("SupervisorPIDFDId", "t", CONST, |m| pidfd_id(&m.supervisor)),
    property!("Class", "s", CONST, |m| m.class.map(MachineClass::as_str)),
    property!("RootDirectory", "s", CONST, |m| m.root_directory),
    property!("NetworkInterfaces", "ai", CONST, |m| m.netif),
    property!("VSockCID", "u", CONST, |m| m.vsock_cid),
    property!("SSHAddress", "s", CONST, |m| m.ssh_address),
    property!("SSHPrivateKeyPath", "s", CONST, |m| m.ssh_private_key_path),
    property!("State", "s", 0, |m| *machine_get_state(m).as_str()),
    property!("UID", "u", CONST, |m| m.uid),
    Vtable::method(
        "Terminate",
        &[],
        &[],
        bus_machine_method_terminate,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "Kill",
        &[("s", "whom"), ("i", "signal")],
        &[],
        bus_machine_method_kill,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetAddresses",
        &[],
        &[("a(iay)", "addresses")],
        bus_machine_method_get_addresses,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetSSHInfo",
        &[],
        &[("s", "ssh_address"), ("s", "ssh_private_key_path")],
        bus_machine_method_get_ssh_info,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetOSRelease",
        &[],
        &[("a{ss}", "fields")],
        bus_machine_method_get_os_release,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetUIDShift",
        &[],
        &[("u", "shift")],
        bus_machine_method_get_uid_shift,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "OpenPTY",
        &[],
        PTY_RESULT,
        bus_machine_method_open_pty,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "OpenLogin",
        &[],
        PTY_RESULT,
        bus_machine_method_open_login,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "OpenShell",
        &[
            ("s", "user"),
            ("s", "path"),
            ("as", "args"),
            ("as", "environment"),
        ],
        PTY_RESULT,
        bus_machine_method_open_shell,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "BindMount",
        &[
            ("s", "source"),
            ("s", "destination"),
            ("b", "read_only"),
            ("b", "mkdir"),
        ],
        &[],
        bus_machine_method_bind_mount,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "CopyFrom",
        SRC_DEST,
        &[],
        bus_machine_method_copy,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "CopyTo",
        SRC_DEST,
        &[],
        bus_machine_method_copy,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "CopyFromWithFlags",
        SRC_DEST_FLAGS,
        &[],
        bus_machine_method_copy,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "CopyToWithFlags",
        SRC_DEST_FLAGS,
        &[],
        bus_machine_method_copy,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "OpenRootDirectory",
        &[],
        &[("h", "fd")],
        bus_machine_method_open_root_directory,
        UNPRIVILEGED,
    ),
];

static MACHINE_VTABLE: Vtable<Manager, Object> = Vtable::new(0, MACHINE_ENTRIES);

pub const MACHINE_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    fallback_vtables: &[(&MACHINE_VTABLE, machine_object_find)],
    node_enumerator: Some(machine_node_enumerator),
    ..BusObjectImplementation::new(
        "/org/freedesktop/machine1/machine",
        "org.freedesktop.machine1.Machine",
    )
};

pub fn machine_send_signal(m: &Manager, id: MachineId, signal_name: &str) -> Result {
    let machine = &m[id];
    m.api_bus().emit_signal(
        "/org/freedesktop/machine1",
        "org.freedesktop.machine1.Manager",
        signal_name,
        &(
            machine.name.as_str(),
            ObjectPath::new(machine_bus_path(machine)),
        ),
    )
}

/// Answers whoever asked for the machine to be created, now that its unit is there or `error` happened.
pub fn machine_send_create_reply(m: &mut Manager, id: MachineId, error: Option<&Error>) -> Result {
    let Some(c) = m[id].create_message.take() else {
        return Ok(());
    };
    if let Some(error) = error {
        return c.reply_method_error(error);
    }
    // The state file has to be there when the client looks for it.
    let _ = machine_save(m, id);
    c.reply_method_return(&(ObjectPath::new(machine_bus_path(&m[id])),))
}
