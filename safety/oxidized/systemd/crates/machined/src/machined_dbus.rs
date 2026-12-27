//! `org.freedesktop.machine1.Manager`, and what we want from the service manager.

use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::id128::Id128;
use sd_basic::namespace_util::process_is_owned_by_uid;
use sd_basic::path_util::{empty_or_root, path_is_absolute, path_is_valid};
use sd_basic::pidref::{
    PidRef, pidref_acquire_pidfd_id, pidref_equal, pidref_is_set, pidref_set_pid,
    pidref_set_pid_and_pidfd_id, pidref_set_pidfd,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::socket_address::vsock_cid_is_regular;
use sd_basic::unit_def::{unit_dbus_path_from_name, unit_name_from_dbus_path};
use sd_basic::user_util::uid_is_valid;
use sd_basic::{Errno, log_debug};
use sd_bus::bus_creds::SD_BUS_CREDS_EUID;
use sd_bus::bus_message_util::bus_message_read_id128;
use sd_bus::bus_objects::{SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED, VtableEntry};
use sd_bus::bus_polkit::PolkitFlags;
use sd_bus::bus_type::{SD_BUS_TYPE_ARRAY, SD_BUS_TYPE_STRUCT, SD_BUS_TYPE_VARIANT};
use sd_bus::bus_util::{bus_error_is_connection, bus_log_parse_error, bus_query_sender_pidref};
use sd_bus::names::{
    BUS_ERROR_JOB_FAILED, BUS_ERROR_LOAD_FAILED, BUS_ERROR_MACHINE_EXISTS,
    BUS_ERROR_NO_MACHINE_FOR_PID, BUS_ERROR_NO_SUCH_GROUP_MAPPING, BUS_ERROR_NO_SUCH_MACHINE,
    BUS_ERROR_NO_SUCH_UNIT, BUS_ERROR_NO_SUCH_USER_MAPPING, SD_BUS_ERROR_ACCESS_DENIED,
    SD_BUS_ERROR_UNKNOWN_OBJECT,
};
use sd_bus::{BusResult, Error, Message, ObjectPath, Vtable};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async_full;

use crate::image_dbus::*;
use crate::machine::{
    MachineClass, MachineId, machine_add_to_gc_queue, machine_determine_unit, machine_save,
    machine_start, machine_translate_gid, machine_translate_uid,
};
use crate::machine_dbus::*;
use crate::machined::{Manager, Object};
use crate::machined_core::{
    manager_add_machine, manager_find_machine_for_gid, manager_find_machine_for_uid,
    manager_get_machine_by_pidref,
};

fn no_such_machine(name: &str) -> Error {
    Error::new(
        BUS_ERROR_NO_SUCH_MACHINE,
        format!("No machine '{name}' known"),
    )
}

fn reply_path(message: &Message, path: String) -> BusResult {
    Ok(message.reply_method_return(&(ObjectPath::new(path),))?)
}

fn method_get_machine(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let name: &str = message.read()?;
    let id = m
        .machine_by_name(name)
        .ok_or_else(|| no_such_machine(name))?;
    reply_path(message, machine_bus_path(&m[id]))
}

fn method_get_machine_by_pid(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let pid = message.read::<u32>()? as libc::pid_t;
    if pid < 0 {
        return Err(Errno::EINVAL.into());
    }
    let pidref = if pid == 0 {
        bus_query_sender_pidref(message)?
    } else {
        PidRef::from_pid(pid)
    };
    let id = manager_get_machine_by_pidref(m, &pidref).ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_MACHINE_FOR_PID,
            format!("PID {pid} does not belong to any known machine"),
        )
    })?;
    reply_path(message, machine_bus_path(&m[id]))
}

fn method_list_machines(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let mut reply = message.new_method_return()?;
    reply.with_container(SD_BUS_TYPE_ARRAY, "(ssso)", |reply| {
        m.machines().try_for_each(|(_, machine)| {
            reply.append(&(
                machine.name.as_str(),
                machine.class.map(MachineClass::as_str),
                machine.service.as_deref(),
                ObjectPath::new(machine_bus_path(machine)),
            ))
        })
    })?;
    Ok(reply.send()?)
}

struct NewMachine<'a> {
    name: &'a str,
    class: Option<MachineClass>,
    id: Id128,
    service: &'a str,
    leader: PidRef,
    supervisor: PidRef,
    root_directory: &'a str,
    netif: Vec<i32>,
    vsock_cid: u32,
    ssh_address: &'a str,
    ssh_private_key_path: &'a str,
}

/// `None` if polkit is being asked.
fn machine_add_from_params(
    m: &mut Manager,
    message: &Message,
    polkit_action: &str,
    p: NewMachine<'_>,
) -> BusResult<Option<MachineId>> {
    if p.leader.pid == 1 {
        return Err(invalid_args("Invalid leader PID"));
    }
    if p.supervisor.pid == 1 {
        return Err(invalid_args("Invalid supervisor PID"));
    }
    let uid = message.query_sender_creds(SD_BUS_CREDS_EUID)?.euid()?;

    // Nobody without privileges may claim processes he has no control of.
    let denied = |text| Err(Error::new(SD_BUS_ERROR_ACCESS_DENIED, text));
    if m.runtime_scope == RuntimeScope::System {
        // C ends the list of details at the class if there is none.
        let details = [
            ("name", p.name),
            ("class", p.class.map_or("", MachineClass::as_str)),
        ];
        let details = if p.class.is_some() {
            &details[..]
        } else {
            &details[..1]
        };
        let flags = PolkitFlags::empty();
        let admin =
            match bus_verify_polkit_async_full(m, message, polkit_action, details, None, flags)? {
                None => return Ok(None),
                Some(admin) => admin,
            };
        if uid != 0 && !admin && !process_is_owned_by_uid(&p.leader, uid)? {
            return denied("Only privileged users may register machines for other users");
        }
    // SAFETY: cannot fail.
    } else if uid != unsafe { libc::getuid() } {
        return denied("Other users may not register machines with us, sorry.");
    }

    let id = manager_add_machine(m, p.name)?;
    let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_owned());
    let machine = &mut m[id];
    machine.leader = p.leader;
    machine.supervisor = p.supervisor;
    machine.class = p.class;
    machine.id = p.id;
    machine.uid = uid;
    machine.vsock_cid = p.vsock_cid;
    machine.service = non_empty(p.service);
    machine.root_directory = non_empty(p.root_directory);
    machine.netif = p.netif;
    machine.ssh_address = non_empty(p.ssh_address);
    machine.ssh_private_key_path = non_empty(p.ssh_private_key_path);
    Ok(Some(id))
}

fn read_name(message: &Message) -> BusResult<&str> {
    let name: &str = message.read()?;
    if !hostname_is_valid(name, ValidHostnameFlags::empty()) {
        return Err(invalid_args("Invalid machine name"));
    }
    Ok(name)
}

fn read_id(message: &Message) -> BusResult<Id128> {
    bus_message_read_id128(message)
        .map_err(|_not_an_id| invalid_args("Invalid machine ID parameter"))
}

fn read_netif(message: &Message) -> BusResult<Vec<i32>> {
    let netif: Vec<i32> = message.read()?;
    if let Some(i) = netif.iter().find(|i| **i <= 0) {
        return Err(invalid_args(format!("Invalid network interface index {i}")));
    }
    Ok(netif)
}

fn parse_class(class: &str) -> BusResult<Option<MachineClass>> {
    if class.is_empty() {
        return Ok(None);
    }
    match MachineClass::from_string(class).filter(|c| c.can_register()) {
        Some(c) => Ok(Some(c)),
        None => Err(invalid_args("Invalid machine class parameter")),
    }
}

fn check_root_directory(p: &str) -> BusResult {
    if !p.is_empty() && (!path_is_absolute(p) || !path_is_valid(p)) {
        return Err(invalid_args(
            "Root directory must be empty or an absolute path",
        ));
    }
    Ok(())
}

fn check_exists(m: &Manager, name: &str) -> BusResult {
    if m.machine_by_name(name).is_some() {
        return Err(Error::new(
            BUS_ERROR_MACHINE_EXISTS,
            format!("Machine '{name}' already exists"),
        ));
    }
    Ok(())
}

fn query_client(message: &Message) -> BusResult<PidRef> {
    bus_query_sender_pidref(message).map_err(|e| errnof(e.errno(), "Failed to pin client process"))
}

/// Whoever registers a machine that he does not lead is the supervisor.
fn query_supervisor(message: &Message, leader: &PidRef) -> BusResult<PidRef> {
    let client = query_client(message)?;
    Ok(if pidref_equal(&client, leader) {
        PidRef::NULL
    } else {
        client
    })
}

fn method_create_or_register_machine(
    m: &mut Manager,
    message: &Message,
    polkit_action: &str,
) -> BusResult<Option<MachineId>> {
    let name = read_name(message)?;
    let id = read_id(message)?;
    let (service, class, leader, root_directory): (&str, &str, u32, &str) = message.read_args()?;
    let with_network = message.member().is_some_and(|m| m.ends_with("WithNetwork"));
    let netif = if with_network {
        read_netif(message)?
    } else {
        Vec::new()
    };
    let class = parse_class(class)?;
    if leader == 1 {
        return Err(invalid_args("Invalid leader PID"));
    }
    check_root_directory(root_directory)?;

    let (leader, supervisor) = if leader == 0 {
        (query_client(message)?, PidRef::NULL)
    } else {
        let pid = leader as libc::pid_t;
        let leader = pidref_set_pid(pid)
            .map_err(|e| errnof(e, format_args!("Failed to pin process {pid}")))?;
        let supervisor = query_supervisor(message, &leader)?;
        (leader, supervisor)
    };
    check_exists(m, name)?;

    let p = NewMachine {
        name,
        class,
        id,
        service,
        leader,
        supervisor,
        root_directory,
        netif,
        vsock_cid: libc::VMADDR_CID_ANY,
        ssh_address: "",
        ssh_private_key_path: "",
    };
    machine_add_from_params(m, message, polkit_action, p)
}

fn method_create_or_register_machine_ex(
    m: &mut Manager,
    message: &Message,
    polkit_action: &str,
) -> BusResult<Option<MachineId>> {
    let name = read_name(message)?;

    let (mut id, mut netif, mut cid) = (Id128::NULL, Vec::new(), 0);
    let (mut service, mut class, mut root_directory) = ("", "", "");
    let (mut ssh_address, mut ssh_private_key_path) = ("", "");
    let (mut leader_pid, mut leader_pidfd, mut leader_pidfdid) = (0u32, None, 0u64);

    message.enter_container(SD_BUS_TYPE_ARRAY, Some("(sv)"))?;
    while message.enter_container(SD_BUS_TYPE_STRUCT, Some("sv"))? {
        let key: &str = message.read()?;
        message.enter_container(SD_BUS_TYPE_VARIANT, None)?;
        match key {
            "Id" => id = read_id(message)?,
            "Service" => service = message.read()?,
            "Class" => class = message.read()?,
            "LeaderPID" => leader_pid = message.read()?,
            "LeaderPIDFD" => leader_pidfd = Some(message.read::<std::os::fd::BorrowedFd>()?),
            "LeaderPIDFDID" => leader_pidfdid = message.read()?,
            "RootDirectory" => root_directory = message.read()?,
            "NetworkInterfaces" => netif = read_netif(message)?,
            "VSockCID" => {
                cid = message.read()?;
                if !vsock_cid_is_regular(cid) {
                    return Err(invalid_args(
                        "JSON field 'vSockCid' is not a regular VSOCK CID.",
                    ));
                }
            }
            "SSHAddress" => ssh_address = message.read()?,
            "SSHPrivateKeyPath" => ssh_private_key_path = message.read()?,
            _ => return Err(invalid_args(format!("Unknown property '{key}'"))),
        }
        message.exit_container()?;
        message.exit_container()?;
    }
    message.exit_container()?;

    let class = parse_class(class)?;
    check_root_directory(root_directory)?;
    check_exists(m, name)?;

    let pid = leader_pid as libc::pid_t;
    let leader = if let Some(fd) = leader_pidfd {
        use std::os::fd::AsRawFd;
        let pidref = pidref_set_pidfd(fd)
            .map_err(|e| errnof(e, format_args!("Failed to parse PIDFD {}", fd.as_raw_fd())))?;
        if pid > 0 && pidref.pid != pid {
            return Err(invalid_args(
                "LeaderPID and LeaderPIDFD refer to different processes",
            ));
        }
        if leader_pidfdid > 0
            && pidref_acquire_pidfd_id(&pidref).is_ok()
            && pidref.fd_id.get() != leader_pidfdid
        {
            return Err(invalid_args(
                "LeaderPIDFDID does not match the inode number of LeaderPIDFD",
            ));
        }
        pidref
    } else if leader_pid > 0 && leader_pidfdid > 0 {
        pidref_set_pid_and_pidfd_id(pid, leader_pidfdid).map_err(|e| {
            errnof(
                e,
                format_args!("Failed to pin process {pid} by PIDFDID {leader_pidfdid}"),
            )
        })?
    } else if leader_pid > 0 || leader_pidfdid > 0 {
        return Err(invalid_args(
            "Both LeaderPID and LeaderPIDFDID must be specified to identify the leader process by PIDFDID",
        ));
    } else {
        PidRef::NULL
    };
    let (leader, supervisor) = if pidref_is_set(&leader) {
        let supervisor = query_supervisor(message, &leader)?;
        (leader, supervisor)
    } else {
        (query_client(message)?, PidRef::NULL)
    };

    let p = NewMachine {
        name,
        class,
        id,
        service,
        leader,
        supervisor,
        root_directory,
        netif,
        vsock_cid: cid,
        ssh_address,
        ssh_private_key_path,
    };
    machine_add_from_params(m, message, polkit_action, p)
}

fn create_or_register(
    m: &mut Manager,
    message: &Message,
    action: &str,
) -> BusResult<Option<MachineId>> {
    if message.member().is_some_and(|m| m.ends_with("Ex")) {
        method_create_or_register_machine_ex(m, message, action)
    } else {
        method_create_or_register_machine(m, message, action)
    }
}

fn method_create_machine(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let Some(id) = create_or_register(m, message, "org.freedesktop.machine1.create-machine")?
    else {
        return Ok(());
    };
    let r = message
        .enter_container(SD_BUS_TYPE_ARRAY, Some("(sv)"))
        .map_err(Error::from)
        .and_then(|_| machine_start(m, id, Some(message)));
    match r {
        Ok(()) => m[id].create_message = Some(message.clone()),
        Err(_) => machine_add_to_gc_queue(m, id),
    }
    r
}

fn method_register_machine(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let Some(id) = create_or_register(m, message, "org.freedesktop.machine1.register-machine")?
    else {
        return Ok(());
    };
    let r = machine_determine_unit(m, id)
        .map_err(|e| {
            let pid = m[id].leader.pid;
            errnof(
                e,
                format_args!("Failed to determine unit or cgroup of process {pid}"),
            )
        })
        .and_then(|()| machine_start(m, id, None));
    if r.is_err() {
        machine_add_to_gc_queue(m, id);
        return r;
    }
    reply_path(message, machine_bus_path(&m[id]))
}

type MachineMethod = fn(&mut Manager, &Object, &Message) -> BusResult;

fn redirect_method_to_machine(
    m: &mut Manager,
    message: &Message,
    method: MachineMethod,
) -> BusResult {
    let name: &str = message.read()?;
    let id = m
        .machine_by_name(name)
        .ok_or_else(|| no_such_machine(name))?;
    method(m, &Object::Machine(id), message)
}

macro_rules! to_machine {
    ($method:expr) => {
        |m: &mut Manager, _: &Object, message: &Message| {
            redirect_method_to_machine(m, message, $method)
        }
    };
}

fn read_name_and_uid<'a>(
    m: &Manager,
    message: &'a Message,
    kind: &str,
) -> BusResult<(MachineId, &'a str, u32)> {
    let (name, uid): (&str, u32) = message.read_args()?;
    if !uid_is_valid(uid) {
        return Err(invalid_args(format!("Invalid {kind} ID {uid}")));
    }
    let id = m
        .machine_by_name(name)
        .ok_or_else(|| no_such_machine(name))?;
    if m[id].class != Some(MachineClass::Container) {
        return Err(invalid_args("Not supported for non-container machines."));
    }
    Ok((id, name, uid))
}

fn method_map_from_machine_user(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let (id, name, uid) = read_name_and_uid(m, message, "user")?;
    let converted = machine_translate_uid(&m[id], uid).map_err(|e| match e {
        Errno::ESRCH => Error::new(
            BUS_ERROR_NO_SUCH_USER_MAPPING,
            format!("Machine '{name}' has no matching user mappings."),
        ),
        e => e.into(),
    })?;
    Ok(message.reply_method_return(&(converted,))?)
}

fn method_map_from_machine_group(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let (id, name, gid) = read_name_and_uid(m, message, "group")?;
    let converted = machine_translate_gid(&m[id], gid).map_err(|e| match e {
        Errno::ESRCH => Error::new(
            BUS_ERROR_NO_SUCH_USER_MAPPING,
            format!("Machine '{name}' has no matching group mappings."),
        ),
        e => e.into(),
    })?;
    Ok(message.reply_method_return(&(converted,))?)
}

fn reply_mapping(m: &Manager, message: &Message, id: MachineId, converted: u32) -> BusResult {
    let machine = &m[id];
    let path = ObjectPath::new(machine_bus_path(machine));
    Ok(message.reply_method_return(&(machine.name.as_str(), path, converted))?)
}

fn method_map_to_machine_user(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let uid: u32 = message.read()?;
    if !uid_is_valid(uid) {
        return Err(invalid_args(format!("Invalid user ID {uid}")));
    }
    let none = |text| Err(Error::new(BUS_ERROR_NO_SUCH_USER_MAPPING, text));
    if uid < 0x10000 {
        return none(format!("User {uid} belongs to host UID range"));
    }
    match manager_find_machine_for_uid(m, uid)? {
        None => none(format!("No matching user mapping for {uid}.")),
        Some((id, converted)) => reply_mapping(m, message, id, converted),
    }
}

fn method_map_to_machine_group(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let gid: u32 = message.read()?;
    if !uid_is_valid(gid) {
        return Err(invalid_args(format!("Invalid group ID {gid}")));
    }
    let none = |text| Err(Error::new(BUS_ERROR_NO_SUCH_GROUP_MAPPING, text));
    if gid < 0x10000 {
        return none(format!("Group {gid} belongs to host GID range"));
    }
    match manager_find_machine_for_gid(m, gid)? {
        None => none(format!("No matching group mapping for {gid}.")),
        Some((id, converted)) => reply_mapping(m, message, id, converted),
    }
}

type Args = &'static [(&'static str, &'static str)];

const NAME: Args = &[("s", "name")];
const PTY_RESULT: Args = &[("h", "pty"), ("s", "pty_path")];
const MACHINE_RESULT: Args = &[("o", "machine")];
const PATH_RESULT: Args = &[("o", "path")];
const SRC_DEST: Args = &[("s", "name"), ("s", "source"), ("s", "destination")];
const SRC_DEST_FLAGS: Args = &[
    ("s", "name"),
    ("s", "source"),
    ("s", "destination"),
    ("t", "flags"),
];
const SIGNAL_ARGS: Args = &[("s", "machine"), ("o", "path")];

const fn method(
    member: &'static str,
    args: Args,
    result: Args,
    f: MachineMethod,
) -> VtableEntry<Manager, Object> {
    Vtable::method(member, args, result, f, UNPRIVILEGED)
}

const MANAGER_ENTRIES: &[VtableEntry<Manager, Object>] = &[
    Vtable::property("PoolPath", "s", property_get_pool_path, 0),
    Vtable::property("PoolUsage", "t", property_get_pool_usage, 0),
    Vtable::property("PoolLimit", "t", property_get_pool_limit, 0),
    method("GetMachine", NAME, MACHINE_RESULT, method_get_machine),
    method("GetImage", NAME, &[("o", "image")], method_get_image),
    method(
        "GetMachineByPID",
        &[("u", "pid")],
        MACHINE_RESULT,
        method_get_machine_by_pid,
    ),
    method(
        "ListMachines",
        &[],
        &[("a(ssso)", "machines")],
        method_list_machines,
    ),
    method(
        "ListImages",
        &[],
        &[("a(ssbttto)", "images")],
        method_list_images,
    ),
    method(
        "CreateMachine",
        &[
            ("s", "name"),
            ("ay", "id"),
            ("s", "service"),
            ("s", "class"),
            ("u", "leader"),
            ("s", "root_directory"),
            ("a(sv)", "scope_properties"),
        ],
        PATH_RESULT,
        method_create_machine,
    ),
    method(
        "CreateMachineWithNetwork",
        &[
            ("s", "name"),
            ("ay", "id"),
            ("s", "service"),
            ("s", "class"),
            ("u", "leader"),
            ("s", "root_directory"),
            ("ai", "ifindices"),
            ("a(sv)", "scope_properties"),
        ],
        PATH_RESULT,
        method_create_machine,
    ),
    method(
        "CreateMachineEx",
        &[
            ("s", "name"),
            ("a(sv)", "properties"),
            ("a(sv)", "scope_properties"),
        ],
        PATH_RESULT,
        method_create_machine,
    ),
    method(
        "RegisterMachine",
        &[
            ("s", "name"),
            ("ay", "id"),
            ("s", "service"),
            ("s", "class"),
            ("u", "leader"),
            ("s", "root_directory"),
        ],
        PATH_RESULT,
        method_register_machine,
    ),
    method(
        "RegisterMachineWithNetwork",
        &[
            ("s", "name"),
            ("ay", "id"),
            ("s", "service"),
            ("s", "class"),
            ("u", "leader"),
            ("s", "root_directory"),
            ("ai", "ifindices"),
        ],
        PATH_RESULT,
        method_register_machine,
    ),
    method(
        "RegisterMachineEx",
        &[("s", "name"), ("a(sv)", "properties")],
        PATH_RESULT,
        method_register_machine,
    ),
    method(
        "UnregisterMachine",
        NAME,
        &[],
        to_machine!(bus_machine_method_unregister),
    ),
    method(
        "TerminateMachine",
        &[("s", "id")],
        &[],
        to_machine!(bus_machine_method_terminate),
    ),
    method(
        "KillMachine",
        &[("s", "name"), ("s", "whom"), ("i", "signal")],
        &[],
        to_machine!(bus_machine_method_kill),
    ),
    method(
        "GetMachineAddresses",
        NAME,
        &[("a(iay)", "addresses")],
        to_machine!(bus_machine_method_get_addresses),
    ),
    method(
        "GetMachineSSHInfo",
        NAME,
        &[("s", "ssh_address"), ("s", "ssh_private_key_path")],
        to_machine!(bus_machine_method_get_ssh_info),
    ),
    method(
        "GetMachineOSRelease",
        NAME,
        &[("a{ss}", "fields")],
        to_machine!(bus_machine_method_get_os_release),
    ),
    method(
        "OpenMachinePTY",
        NAME,
        PTY_RESULT,
        to_machine!(bus_machine_method_open_pty),
    ),
    method(
        "OpenMachineLogin",
        NAME,
        PTY_RESULT,
        to_machine!(bus_machine_method_open_login),
    ),
    method(
        "OpenMachineShell",
        &[
            ("s", "name"),
            ("s", "user"),
            ("s", "path"),
            ("as", "args"),
            ("as", "environment"),
        ],
        PTY_RESULT,
        to_machine!(bus_machine_method_open_shell),
    ),
    method(
        "BindMountMachine",
        &[
            ("s", "name"),
            ("s", "source"),
            ("s", "destination"),
            ("b", "read_only"),
            ("b", "mkdir"),
        ],
        &[],
        to_machine!(bus_machine_method_bind_mount),
    ),
    method(
        "CopyFromMachine",
        SRC_DEST,
        &[],
        to_machine!(bus_machine_method_copy),
    ),
    method(
        "CopyToMachine",
        SRC_DEST,
        &[],
        to_machine!(bus_machine_method_copy),
    ),
    method(
        "CopyFromMachineWithFlags",
        SRC_DEST_FLAGS,
        &[],
        to_machine!(bus_machine_method_copy),
    ),
    method(
        "CopyToMachineWithFlags",
        SRC_DEST_FLAGS,
        &[],
        to_machine!(bus_machine_method_copy),
    ),
    method(
        "OpenMachineRootDirectory",
        NAME,
        &[("h", "fd")],
        to_machine!(bus_machine_method_open_root_directory),
    ),
    method(
        "GetMachineUIDShift",
        NAME,
        &[("u", "shift")],
        to_machine!(bus_machine_method_get_uid_shift),
    ),
    method("RemoveImage", NAME, &[], method_remove_image),
    method(
        "RenameImage",
        &[("s", "name"), ("s", "new_name")],
        &[],
        method_rename_image,
    ),
    method(
        "CloneImage",
        &[("s", "name"), ("s", "new_name"), ("b", "read_only")],
        &[],
        method_clone_image,
    ),
    method(
        "MarkImageReadOnly",
        &[("s", "name"), ("b", "read_only")],
        &[],
        method_mark_image_read_only,
    ),
    method(
        "GetImageHostname",
        NAME,
        &[("s", "hostname")],
        method_get_image_hostname,
    ),
    method(
        "GetImageMachineID",
        NAME,
        &[("ay", "id")],
        method_get_image_machine_id,
    ),
    method(
        "GetImageMachineInfo",
        NAME,
        &[("a{ss}", "machine_info")],
        method_get_image_machine_info,
    ),
    method(
        "GetImageOSRelease",
        NAME,
        &[("a{ss}", "os_release")],
        method_get_image_os_release,
    ),
    method("SetPoolLimit", &[("t", "size")], &[], method_set_pool_limit),
    method(
        "SetImageLimit",
        &[("s", "name"), ("t", "size")],
        &[],
        method_set_image_limit,
    ),
    method(
        "CleanPool",
        &[("s", "mode")],
        &[("a(st)", "images")],
        method_clean_pool,
    ),
    method(
        "MapFromMachineUser",
        &[("s", "name"), ("u", "uid_inner")],
        &[("u", "uid_outer")],
        method_map_from_machine_user,
    ),
    method(
        "MapToMachineUser",
        &[("u", "uid_outer")],
        &[
            ("s", "machine_name"),
            ("o", "machine_path"),
            ("u", "uid_inner"),
        ],
        method_map_to_machine_user,
    ),
    method(
        "MapFromMachineGroup",
        &[("s", "name"), ("u", "gid_inner")],
        &[("u", "gid_outer")],
        method_map_from_machine_group,
    ),
    method(
        "MapToMachineGroup",
        &[("u", "gid_outer")],
        &[
            ("s", "machine_name"),
            ("o", "machine_path"),
            ("u", "gid_inner"),
        ],
        method_map_to_machine_group,
    ),
    Vtable::signal("MachineNew", SIGNAL_ARGS, 0),
    Vtable::signal("MachineRemoved", SIGNAL_ARGS, 0),
];

static MANAGER_VTABLE: Vtable<Manager, Object> = Vtable::new(0, MANAGER_ENTRIES);

pub const MANAGER_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    vtables: &[&MANAGER_VTABLE],
    children: &[MACHINE_OBJECT, IMAGE_OBJECT],
    ..BusObjectImplementation::new(
        "/org/freedesktop/machine1",
        "org.freedesktop.machine1.Manager",
    )
};

pub fn match_job_removed(m: &mut Manager, message: &Message) -> bool {
    let (_, path, unit, result): (u32, ObjectPath, &str, &str) = match message.read_args() {
        Ok(args) => args,
        Err(e) => {
            bus_log_parse_error(e);
            return false;
        }
    };
    let Some(id) = m.machine_by_unit(unit) else {
        return false;
    };

    if m[id].scope_job.as_deref() == Some(&*path) {
        m[id].scope_job = None;
        if m[id].started {
            let e = (result != "done").then(|| {
                Error::new(
                    BUS_ERROR_JOB_FAILED,
                    format!("Start job for unit {unit} failed with '{result}'"),
                )
            });
            let _ = machine_send_create_reply(m, id, e.as_ref());
        }
        let _ = machine_save(m, id);
    }
    machine_add_to_gc_queue(m, id);
    false
}

pub fn match_properties_changed(m: &mut Manager, message: &Message) -> bool {
    if let Some(Ok(unit)) = message.path().map(unit_name_from_dbus_path)
        && let Some(id) = m.machine_by_unit(&unit)
    {
        machine_add_to_gc_queue(m, id);
    }
    false
}

pub fn match_unit_removed(m: &mut Manager, message: &Message) -> bool {
    match message.read_args::<(&str, ObjectPath)>() {
        Err(e) => drop(bus_log_parse_error(e)),
        Ok((unit, _)) => {
            if let Some(id) = m.machine_by_unit(unit) {
                machine_add_to_gc_queue(m, id);
            }
        }
    }
    false
}

pub fn match_reloading(m: &mut Manager, message: &Message) -> bool {
    match message.read::<bool>() {
        Err(e) => drop(bus_log_parse_error(e)),
        Ok(true) => (),
        Ok(false) => {
            log_debug!("System manager has been reloaded, rechecking machines...");
            for id in m.machine_ids() {
                machine_add_to_gc_queue(m, id);
            }
        }
    }
    false
}

pub fn manager_unref_unit(m: &Manager, unit: &str) -> BusResult {
    bus_call_method(&m.api_bus(), &BUS_SYSTEMD_MGR, "UnrefUnit", &(unit,)).map(drop)
}

/// Returns the job, `None` if there is no such unit.
pub fn manager_stop_unit(m: &Manager, unit: &str) -> BusResult<Option<String>> {
    match bus_call_method(&m.api_bus(), &BUS_SYSTEMD_MGR, "StopUnit", &(unit, "fail")) {
        Err(e) if e.has_names(&[BUS_ERROR_NO_SUCH_UNIT, BUS_ERROR_LOAD_FAILED]) => Ok(None),
        r => Ok(Some(r?.read::<ObjectPath>()?.to_string())),
    }
}

pub fn manager_kill_unit(m: &Manager, unit: &str, subgroup: Option<&str>, signo: i32) -> BusResult {
    let bus = m.api_bus();
    match subgroup.filter(|s| !empty_or_root(Some(s))) {
        None => bus_call_method(&bus, &BUS_SYSTEMD_MGR, "KillUnit", &(unit, "all", signo)),
        Some(s) => bus_call_method(
            &bus,
            &BUS_SYSTEMD_MGR,
            "KillUnitSubgroup",
            &(unit, "cgroup", s, signo),
        ),
    }
    .map(drop)
}

/// A property of something that may be gone. `None` if one of the `gone` errors says so.
fn get_property(
    m: &Manager,
    path: &str,
    interface: &str,
    member: &str,
    gone: &[&str],
) -> BusResult<Option<Message>> {
    let bus = m.api_bus();
    if !bus.is_ready() {
        return Err(Errno::ENOTCONN.into());
    }
    match bus.get_property(
        Some("org.freedesktop.systemd1"),
        path,
        Some(interface),
        member,
    ) {
        Err(e) if e.has_names(gone) => Ok(None),
        r => r.map(Some),
    }
}

/// True as well if nobody can tell because the connection to the service manager is broken.
pub fn manager_unit_is_active(m: &Manager, unit: &str) -> BusResult<bool> {
    let gone = [BUS_ERROR_NO_SUCH_UNIT, BUS_ERROR_LOAD_FAILED];
    let path = unit_dbus_path_from_name(unit);
    match get_property(
        m,
        &path,
        "org.freedesktop.systemd1.Unit",
        "ActiveState",
        &gone,
    ) {
        Err(e) if bus_error_is_connection(&e) => Ok(true),
        Err(e) => Err(e),
        Ok(None) => Ok(false),
        Ok(Some(reply)) => {
            let sd_bus::Variant(state) = reply
                .read::<sd_bus::Variant<&str>>()
                .map_err(|_not_a_string| Errno::EINVAL)?;
            Ok(!matches!(state, "inactive" | "failed"))
        }
    }
}

pub fn manager_job_is_active(m: &Manager, path: &str) -> BusResult<bool> {
    let gone = [SD_BUS_ERROR_UNKNOWN_OBJECT];
    match get_property(m, path, "org.freedesktop.systemd1.Job", "State", &gone) {
        Err(e) if bus_error_is_connection(&e) => Ok(true),
        Err(e) => Err(e),
        // In which state does not matter.
        Ok(reply) => Ok(reply.is_some()),
    }
}
