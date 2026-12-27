//! What is known about a virtual machine or container.
use sd_shared::{log_error_synthetic, log_full_synthetic};

use std::fmt::Write as _;
use std::io::Write as _;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::rc::Rc;

use nix::fcntl::OFlag;
use nix::sched::CloneFlags;
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
use nix::sys::stat::Mode;
use sd_basic::cgroup_util::{cg_get_path, cg_is_empty, cg_pidref_get_path};
use sd_basic::copy::{CopyFlags, copy_tree_at};
use sd_basic::env_file::{env_file_format_assignment, parse_env_file};
use sd_basic::errno::errno_is_disconnect;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fs_util::open_parent;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::inotify_util::{INOTIFY_EVENT_MAX, inotify_add_watch, inotify_init1};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use sd_basic::mkdir::{MkdirFlags, mkdir_safe_label};
use sd_basic::namespace_util::{
    NamespaceFds, NamespaceSelection, NamespaceType, namespace_open_by_type, pidref_namespace_open,
    pidref_namespace_open_by_type,
};
use sd_basic::parse_util::{parse_ifindex, safe_atou, safe_atou64};
use sd_basic::path_util::{empty_or_root, path_extract_filename, path_join, path_startswith};
use sd_basic::pidref::{
    PidRef, pidref_acquire_pidfd_id, pidref_is_set, pidref_kill, pidref_set_pidstr, pidref_verify,
};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, namespace_fork, pidref_is_alive,
    pidref_wait_for_terminate_and_check, read_errno, report_errno_and_exit,
};
use sd_basic::sd_messages::{SD_MESSAGE_MACHINE_START, SD_MESSAGE_MACHINE_STOP};
use sd_basic::serialize::deserialize_usec;
use sd_basic::signal_util::signal_to_string;
use sd_basic::socket_util::{receive_one_fd, send_one_fd};
use sd_basic::special::SPECIAL_MACHINE_SLICE;
use sd_basic::terminal_util::{openpt_allocate, openpt_allocate_in_namespace, pty_open_peer};
use sd_basic::time::DualTimestamp;
use sd_basic::tmpfile_util::{LinkTmpfileFlags, link_tmpfile, open_tmpfile_linkable};
use sd_basic::uid_range::uid_map_parse;
use sd_basic::unit_name::unit_name_escape;
use sd_basic::user_util::{parse_uid, uid_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_struct,
};
use sd_bus::bus_type::SD_BUS_TYPE_ARRAY;
use sd_bus::names::{SD_BUS_ERROR_PROPERTY_READ_ONLY, SD_BUS_ERROR_UNKNOWN_PROPERTY};
use sd_bus::{Bus, BusResult, Error, Message, ObjectPath, Variant};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method, bus_message_new_method_call};
use sd_bus_shared::bus_unit_util::bus_append_scope_pidref;
use sd_event::{EventLoop, SourceId};

use crate::machine_dbus::machine_send_signal;
use crate::machined::Manager;
use crate::machined_core::{manager_enqueue_gc, manager_get_unit_by_pidref};
use crate::machined_dbus::{
    manager_job_is_active, manager_kill_unit, manager_stop_unit, manager_unit_is_active,
    manager_unref_unit,
};
use crate::machined_resolve_hook::manager_notify_hook_filters;
use crate::operation::{OperationId, operation_free, operation_new};

sd_basic::string_table! {
    pub enum MachineState { Opening = "opening", Running = "running", Closing = "closing" }
}

sd_basic::string_table! {
    pub enum MachineClass { Container = "container", Vm = "vm", Host = "host" }
}

impl MachineClass {
    /// `MACHINE_CLASS_CAN_REGISTER()`
    pub fn can_register(self) -> bool {
        matches!(self, Self::Container | Self::Vm)
    }
}

sd_basic::string_table! {
    pub enum KillWhom { Leader = "leader", Supervisor = "supervisor", All = "all" }
}

sd_basic::string_table! {
    pub enum AcquireMetadata { No = "no", Yes = "yes", Graceful = "graceful" }
}

pub fn should_acquire_metadata(am: AcquireMetadata) -> bool {
    matches!(am, AcquireMetadata::Yes | AcquireMetadata::Graceful)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MachineId(pub(crate) u64);

/// Machines registered with the system instance can come from unprivileged clients as well, so that name resolution
/// works for them. polkit decides about access to those: their owner may do basic things, anything more complex (copying
/// files, logging in) needs an administrator. For that users better use an instance of their own.
pub struct Machine {
    pub name: String,
    pub id: Id128,
    pub uid: libc::uid_t,
    /// `None` if it is not known (yet).
    pub class: Option<MachineClass>,
    state_file: Option<String>,
    pub service: Option<String>,
    /// As it came from the caller, who may be unprivileged: only for information.
    pub root_directory: Option<String>,

    pub unit: Option<String>,
    pub subgroup: Option<String>,
    pub scope_job: Option<String>,
    pub cgroup: Option<String>,

    /// The process that makes up the machine: PID 1 of a container, or the one that runs the VM.
    pub leader: PidRef,
    /// The process that looks after this machine and no other, if there is one. SIGTERM makes it end the machine.
    pub supervisor: PidRef,
    leader_pidfd_event_source: Option<SourceId>,
    supervisor_pidfd_event_source: Option<SourceId>,
    cgroup_empty_event_source: Option<SourceId>,

    pub timestamp: DualTimestamp,

    pub(crate) in_gc_queue: bool,
    pub started: bool,
    pub stopping: bool,
    referenced: bool,
    pub allocate_unit: bool,

    pub create_message: Option<Message>,

    pub netif: Vec<i32>,
    pub vsock_cid: u32,
    pub ssh_address: Option<String>,
    pub ssh_private_key_path: Option<String>,
    pub control_address: Option<String>,

    pub(crate) operations: Vec<OperationId>,
}

/// `class` can be left open until the state file is loaded.
pub fn machine_new(class: Option<MachineClass>, name: &str) -> Machine {
    Machine {
        name: name.into(),
        id: Id128::NULL,
        uid: 0,
        class,
        state_file: None,
        service: None,
        root_directory: None,
        unit: None,
        subgroup: None,
        scope_job: None,
        cgroup: None,
        leader: PidRef::NULL,
        supervisor: PidRef::NULL,
        leader_pidfd_event_source: None,
        supervisor_pidfd_event_source: None,
        cgroup_empty_event_source: None,
        timestamp: DualTimestamp::default(),
        in_gc_queue: false,
        started: false,
        stopping: false,
        referenced: false,
        allocate_unit: false,
        create_message: None,
        netif: Vec::new(),
        vsock_cid: libc::VMADDR_CID_ANY,
        ssh_address: None,
        ssh_private_key_path: None,
        control_address: None,
        operations: Vec::new(),
    }
}

/// `EEXIST` if there is a machine with this name.
pub fn machine_link(m: &mut Manager, mut machine: Machine) -> Result<MachineId> {
    if machine.class != Some(MachineClass::Host) {
        machine.state_file = Some(path_join(&[&m.state_dir, &machine.name]));
    }
    m.insert_machine(machine)
}

pub fn machine_free(m: &mut Manager, id: MachineId) {
    for o in m[id].operations.clone() {
        operation_free(m, o);
    }
    if m[id].in_gc_queue {
        m.machine_gc_queue.retain(|other| *other != id);
    }
    machine_release_unit(m, id);

    let Some(mut machine) = m.remove_machine(id) else {
        return;
    };
    for source in [
        &mut machine.leader_pidfd_event_source,
        &mut machine.supervisor_pidfd_event_source,
        &mut machine.cgroup_empty_event_source,
    ] {
        m.daemon.event.drop_source(source);
    }
}

fn unit_symlink(m: &Manager, machine: &Machine) -> Option<String> {
    let unit = machine
        .unit
        .as_ref()
        .filter(|_| machine.subgroup.is_none())?;
    Some(format!("{}/unit:{unit}", m.state_dir))
}

fn format_state(m: &Machine) -> String {
    let mut s = String::new();
    let _ = write!(
        s,
        "# This is private data. Do not parse.\nNAME={}\nUID={}\n",
        m.name, m.uid
    );

    // These are still called "SCOPE" for compatibility with old files.
    for (k, v) in [
        ("SCOPE=", &m.unit),
        ("SCOPE_JOB=", &m.scope_job),
        ("SERVICE=", &m.service),
        ("ROOT=", &m.root_directory),
    ] {
        s += &env_file_format_assignment(k, v.as_deref());
    }
    if m.id != Id128::NULL {
        let _ = writeln!(s, "ID={}", m.id);
    }
    for (k, pidref) in [("LEADER", &m.leader), ("SUPERVISOR", &m.supervisor)] {
        if !pidref_is_set(pidref) {
            continue;
        }
        let _ = writeln!(s, "{k}={}", pidref.pid);
        let _ = pidref_acquire_pidfd_id(pidref);
        if pidref.fd_id.get() != 0 {
            let _ = writeln!(s, "{k}_PIDFDID={}", pidref.fd_id.get());
        }
    }
    if let Some(class) = m.class {
        let _ = writeln!(s, "CLASS={class}");
    }
    if m.timestamp.is_set() {
        let _ = writeln!(
            s,
            "REALTIME={}\nMONOTONIC={}",
            m.timestamp.realtime, m.timestamp.monotonic
        );
    }
    if !m.netif.is_empty() {
        s += "NETIF=\"";
        for ifi in &m.netif {
            if *ifi != 0 {
                s.push(' ');
            }
            let _ = write!(s, "{ifi}");
        }
        s += "\"\n";
    }
    if m.vsock_cid != 0 {
        let _ = writeln!(s, "VSOCK_CID={}", m.vsock_cid);
    }
    for (k, v) in [
        ("SSH_ADDRESS=", &m.ssh_address),
        ("SSH_PRIVATE_KEY_PATH=", &m.ssh_private_key_path),
        ("CONTROL_ADDRESS=", &m.control_address),
    ] {
        s += &env_file_format_assignment(k, v.as_deref());
    }
    s
}

fn write_state_file(state_file: &str, contents: &str) -> Result {
    let (fd, temp_path) = open_tmpfile_linkable(state_file, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create state file '{state_file}'"))?;
    let mut f = std::fs::File::from(fd);
    let r = f
        .set_permissions(std::fs::Permissions::from_mode(0o644))
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to set access mode for state file '{state_file}' to 0644"
            )
        })
        .and_then(|()| {
            f.write_all(contents.as_bytes())
                .map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO)))
                .and_then(|()| {
                    link_tmpfile(
                        f.as_fd(),
                        temp_path.as_deref(),
                        state_file,
                        LinkTmpfileFlags::REPLACE,
                    )
                })
                .map_err(|e| log_error_errno!(e, "Failed to move '{state_file}' into place"))
        });
    if let (Err(_), Some(p)) = (r, temp_path) {
        let _ = std::fs::remove_file(p);
    }
    r
}

pub fn machine_save(m: &Manager, id: MachineId) -> Result {
    let machine = &m[id];
    let Some(state_file) = &machine.state_file else {
        return Ok(());
    };
    if !machine.started {
        return Ok(());
    }

    let sl = unit_symlink(m, machine);
    let r = mkdir_safe_label(
        &m.state_dir,
        0o755,
        libc::uid_t::MAX,
        libc::gid_t::MAX,
        MkdirFlags::WARN_MODE,
    )
    .map_err(|e| log_error_errno!(e, "Failed to create '{}'", m.state_dir))
    .and_then(|()| write_state_file(state_file, &format_state(machine)));

    // For finding the machine by its unit quickly.
    match (r, sl) {
        (Ok(()), Some(sl)) => drop(symlink(&machine.name, sl)),
        (Err(_), Some(sl)) => drop(std::fs::remove_file(sl)),
        _ => (),
    }
    r
}

fn machine_unlink(m: &Manager, id: MachineId) {
    let machine = &m[id];
    for p in [unit_symlink(m, machine), machine.state_file.clone()]
        .into_iter()
        .flatten()
    {
        let _ = std::fs::remove_file(p);
    }
}

fn parse_pid_and_pidfdid(pid: Option<&str>, pidfdid: Option<&str>, name: &str) -> PidRef {
    let Some(pid) = pid else { return PidRef::NULL };
    let pidref = match pidref_set_pidstr(pid) {
        Ok(pidref) => pidref,
        Err(e) => {
            log_debug_errno!(e, "Failed to set {name} PID to '{pid}', ignoring");
            return PidRef::NULL;
        }
    };
    let Some(pidfdid) = pidfdid else {
        return pidref;
    };
    let fd_id = match safe_atou64(pidfdid) {
        Ok(fd_id) => fd_id,
        Err(e) => {
            log_full_errno_field!(
                LOG_WARNING,
                e,
                "Failed to parse {name} pidfd ID, ignoring: {pidfdid}"
            );
            return pidref;
        }
    };
    let _ = pidref_acquire_pidfd_id(&pidref);
    if fd_id != pidref.fd_id.get() {
        log_debug!("PID of {name} got recycled, ignoring.");
        return PidRef::NULL;
    }
    pidref
}

fn parse_netif(netif: &str) -> Vec<i32> {
    let mut l = Vec::new();
    let mut p = Some(netif);
    loop {
        match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(None) => break,
            Ok(Some(word)) => l.extend(parse_ifindex(&word)),
            Err(e) => {
                log_full_errno_field!(LOG_WARNING, e, "Failed to parse NETIF: {netif}");
                break;
            }
        }
    }
    l
}

pub fn machine_load(m: &mut Machine) -> Result {
    let Some(state_file) = &m.state_file else {
        return Ok(());
    };
    let keys = [
        "NAME",
        "SCOPE",
        "SUBGROUP",
        "SCOPE_JOB",
        "SERVICE",
        "ROOT",
        "ID",
        "LEADER",
        "LEADER_PIDFDID",
        "SUPERVISOR",
        "SUPERVISOR_PIDFDID",
        "CLASS",
        "REALTIME",
        "MONOTONIC",
        "NETIF",
        "VSOCK_CID",
        "SSH_ADDRESS",
        "SSH_PRIVATE_KEY_PATH",
        "CONTROL_ADDRESS",
        "UID",
    ];
    let values = match parse_env_file(state_file, keys) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to read {state_file}"))?,
    };
    let [
        name,
        unit,
        subgroup,
        scope_job,
        service,
        root_directory,
        id,
        leader,
        leader_pidfdid,
        supervisor,
        supervisor_pidfdid,
        class,
        realtime,
        monotonic,
        netif,
        vsock_cid,
        ssh_address,
        ssh_private_key_path,
        control_address,
        uid,
    ] = values;

    if name.as_ref() != Some(&m.name) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "State file '{state_file}' for machine '{}' reports a different name '{}', refusing",
            m.name,
            name.as_deref().unwrap_or("(null)")
        ));
    }

    (m.unit, m.subgroup, m.scope_job, m.service) = (unit, subgroup, scope_job, service);
    (m.root_directory, m.ssh_address) = (root_directory, ssh_address);
    (m.ssh_private_key_path, m.control_address) = (ssh_private_key_path, control_address);
    if let Some(Ok(id)) = id.map(|id| sd_id128_from_string(&id)) {
        m.id = id;
    }
    m.leader = parse_pid_and_pidfdid(leader.as_deref(), leader_pidfdid.as_deref(), "leader");
    m.supervisor = parse_pid_and_pidfdid(
        supervisor.as_deref(),
        supervisor_pidfdid.as_deref(),
        "supervisor",
    );
    if let Some(class) = class.and_then(|c| MachineClass::from_string(&c)) {
        m.class = Some(class);
    }
    if let Some(Ok(t)) = realtime.map(|t| deserialize_usec(&t)) {
        m.timestamp.realtime = t;
    }
    if let Some(Ok(t)) = monotonic.map(|t| deserialize_usec(&t)) {
        m.timestamp.monotonic = t;
    }
    m.netif = netif.map(|n| parse_netif(&n)).unwrap_or_default();

    m.vsock_cid = 0;
    let mut r = Ok(());
    if let Some(cid) = vsock_cid {
        r = safe_atou(&cid).map(|cid| m.vsock_cid = cid);
        if let Err(e) = r {
            log_full_errno_field!(
                LOG_WARNING,
                e,
                "Failed to parse AF_VSOCK CID, ignoring: {cid}"
            );
        }
    }
    if let Some(uid) = uid {
        r = parse_uid(&uid).map(|uid| m.uid = uid);
        if let Err(e) = r {
            log_full_errno_field!(
                LOG_WARNING,
                e,
                "Failed to parse owning UID, ignoring: {uid}"
            );
        }
    }
    r
}

#[expect(clippy::panic_in_result_fn, reason = "an assertion in C, too")]
fn machine_start_scope(
    m: &mut Manager,
    id: MachineId,
    allow_pidfd: bool,
    more_properties: Option<&Message>,
) -> BusResult {
    let bus = m.api_bus();
    let machine = &m[id];
    assert!(
        pidref_is_set(&machine.leader) && machine.unit.is_none() && machine.subgroup.is_none(),
        "needs a leader and must not have a unit"
    );

    let unit = format!("machine-{}.scope", unit_name_escape(&machine.name));
    let mut call = bus_message_new_method_call(&bus, &BUS_SYSTEMD_MGR, "StartTransientUnit")?;
    call.append_args(&(unit.as_str(), "fail"))?;
    call.with_container(SD_BUS_TYPE_ARRAY, "(sv)", |call| -> Result {
        call.append(&("Slice", Variant(SPECIAL_MACHINE_SLICE)))?;
        let what = if machine.class == Some(MachineClass::Vm) {
            "Virtual Machine"
        } else {
            "Container"
        };
        call.append(&("Description", Variant(format!("{what} {}", machine.name))))?;
        bus_append_scope_pidref(call, &machine.leader, allow_pidfd)?;
        call.append(&("Delegate", Variant(true)))?;
        call.append(&("CollectMode", Variant("inactive-or-failed")))?;
        call.append(&("AddRef", Variant(true)))?;
        call.append(&("TasksMax", Variant(16384u64)))?;
        if machine.uid != 0 {
            call.append(&("User", Variant(machine.uid.to_string())))?;
        }
        if let Some(more) = more_properties {
            call.copy(more, true)?;
        }
        Ok(())
    })?;
    call.append(&[] as &[(&str, Vec<(&str, Variant<&str>)>); 0])?;

    let reply = match bus.call(call, 0) {
        // Properties that cannot be written are likely due to a manager that does not know pidfds yet.
        Err(e)
            if allow_pidfd
                && e.has_names(&[
                    SD_BUS_ERROR_UNKNOWN_PROPERTY,
                    SD_BUS_ERROR_PROPERTY_READ_ONLY,
                ]) =>
        {
            return machine_start_scope(m, id, false, more_properties);
        }
        r => r?,
    };

    m[id].unit = Some(unit);
    m[id].referenced = true;
    let job: ObjectPath = reply.read()?;
    m[id].scope_job = Some(job.to_string());
    Ok(())
}

#[expect(clippy::panic_in_result_fn, reason = "an assertion in C, too")]
fn machine_ensure_scope(m: &mut Manager, id: MachineId, properties: Option<&Message>) -> BusResult {
    assert!(
        m[id].class != Some(MachineClass::Host),
        "the host has no scope"
    );
    if m[id].unit.is_none() {
        machine_start_scope(m, id, true, properties).inspect_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e.errno(),
                "Failed to start machine scope: {}",
                e.bus_error_message()
            );
        })?;
    }
    if m[id].subgroup.is_none()
        && let Some(unit) = m[id].unit.clone()
    {
        m.put_machine_by_unit(unit, id)?;
    }
    Ok(())
}

/// If there is a pidfd the machine is collected as soon as the process is gone.
#[expect(clippy::panic_in_result_fn, reason = "an assertion in C, too")]
fn machine_watch_pidfd(
    m: &mut Manager,
    id: MachineId,
    which: fn(&mut Machine) -> (&PidRef, &mut Option<SourceId>),
) -> Result {
    let (pidref, source) = which(&mut m[id]);
    assert!(source.is_none(), "watched already");
    if !pidref_is_set(pidref) {
        return Ok(());
    }
    let Some(fd) = pidref.pidfd().map(|fd| fd.as_raw_fd()) else {
        return Ok(());
    };
    let source = m.daemon.event.add_io(
        fd,
        libc::EPOLLIN as u32,
        Rc::new(move |m: &mut Manager, _, _| {
            let mut source = which(&mut m[id]).1.take();
            m.daemon.event.drop_source(&mut source);
            machine_add_to_gc_queue(m, id);
            Ok(())
        }),
    )?;
    m.daemon.event.set_description(source, "machine-pidfd");
    *which(&mut m[id]).1 = Some(source);
    Ok(())
}

/// `sd_event_add_inotify()` for one path, as long as nobody cares which event it was.
fn add_inotify(
    event: &mut EventLoop<Manager>,
    path: &str,
    mask: u32,
    handler: impl Fn(&mut Manager) + 'static,
) -> Result<SourceId> {
    let fd = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)?;
    inotify_add_watch(fd.as_fd(), path, mask)?;
    event.add_io_owned(
        fd,
        libc::EPOLLIN as u32,
        Rc::new(move |m, _, fired| {
            let sd_event::Fired::Io { fd, .. } = fired else {
                return Ok(());
            };
            // SAFETY: the source owns the descriptor, and exists while its handler runs.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            let mut buffer = [0; INOTIFY_EVENT_MAX];
            match nix::unistd::read(fd, &mut buffer) {
                Ok(_) => handler(m),
                Err(Errno::EAGAIN | Errno::EINTR) => (),
                Err(e) => return Err(e),
            }
            Ok(())
        }),
    )
}

fn machine_dispatch_cgroup_empty(m: &mut Manager, id: MachineId) {
    let Some(cgroup) = &m[id].cgroup else { return };
    match cg_is_empty(cgroup) {
        Err(e) => drop(log_error_errno!(
            e,
            "Failed to determine if cgroup '{cgroup}' is empty"
        )),
        Ok(true) => machine_add_to_gc_queue(m, id),
        Ok(false) => (),
    }
}

#[expect(clippy::panic_in_result_fn, reason = "an assertion in C, too")]
fn machine_watch_cgroup(m: &mut Manager, id: MachineId) -> Result {
    assert!(m[id].cgroup_empty_event_source.is_none(), "watched already");
    let Some(cgroup) = &m[id].cgroup else {
        return Ok(());
    };
    let p = cg_get_path(cgroup, Some("cgroup.events"));
    let handler = move |m: &mut Manager| machine_dispatch_cgroup_empty(m, id);
    let source = add_inotify(&mut m.daemon.event, &p, libc::IN_MODIFY, handler)
        .map_err(|e| log_error_errno!(e, "Failed to watch {p} events"))?;
    m[id].cgroup_empty_event_source = Some(source);
    Ok(())
}

#[expect(clippy::panic_in_result_fn, reason = "an assertion in C, too")]
pub fn machine_determine_unit(m: &mut Manager, id: MachineId) -> Result {
    let machine = &m[id];
    assert!(
        machine.unit.is_none() && machine.subgroup.is_none() && machine.cgroup.is_none(),
        "determined already"
    );
    let pid = machine.leader.pid;
    let (unit, subgroup) = manager_get_unit_by_pidref(m, &machine.leader)
        .map_err(|e| log_debug_errno!(e, "Failed to determine unit of process {pid}"))?;
    // Without a unit of its own only the cgroup tells when the machine is gone.
    let mut cgroup = None;
    if !empty_or_root(subgroup.as_deref()) {
        let path = cg_pidref_get_path(&machine.leader);
        cgroup = Some(
            path.map_err(|e| log_debug_errno!(e, "Failed to determine cgroup of process {pid}"))?,
        );
    }
    let machine = &mut m[id];
    (machine.unit, machine.subgroup, machine.cgroup) = (Some(unit), subgroup, cgroup);
    Ok(())
}

pub fn machine_start(m: &mut Manager, id: MachineId, properties: Option<&Message>) -> BusResult {
    if !m[id].class.is_some_and(MachineClass::can_register) {
        return Err(Errno::EOPNOTSUPP.into());
    }
    if m[id].started {
        return Ok(());
    }

    m.put_machine_by_leader(id)?;
    machine_watch_pidfd(m, id, |m| (&m.leader, &mut m.leader_pidfd_event_source))?;
    machine_watch_pidfd(m, id, |m| {
        (&m.supervisor, &mut m.supervisor_pidfd_event_source)
    })?;
    machine_watch_cgroup(m, id)?;
    machine_ensure_scope(m, id, properties)?;

    let machine = &mut m[id];
    log_struct!(
        LOG_INFO,
        ["MESSAGE_ID" => SD_MESSAGE_MACHINE_START, "NAME" => machine.name, "LEADER" => machine.leader.pid],
        "New machine {}.",
        machine.name
    );
    if !machine.timestamp.is_set() {
        machine.timestamp = DualTimestamp::now();
    }
    machine.started = true;

    let _ = machine_save(m, id);
    let _ = machine_send_signal(m, id, "MachineNew");
    manager_notify_hook_filters(m);
    Ok(())
}

pub fn machine_stop(m: &mut Manager, id: MachineId) -> Result {
    let machine = &m[id];
    log_debug!("Stopping machine '{}'.", machine.name);
    if !machine.class.is_some_and(MachineClass::can_register) {
        return Err(Errno::EOPNOTSUPP);
    }

    if let (Some(unit), None) = (&machine.unit, &machine.subgroup) {
        let job = manager_stop_unit(m, unit).map_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e.errno(),
                "Failed to stop machine unit: {}",
                e.bus_error_message()
            );
            e.errno()
        })?;
        m[id].scope_job = job;
    } else if pidref_is_set(&machine.supervisor) {
        pidref_kill(&machine.supervisor, libc::SIGTERM).map_err(|e| {
            let (pid, name) = (machine.supervisor.pid, &machine.name);
            log_error_errno!(
                e,
                "Failed to kill supervisor process {pid} of machine '{name}'"
            )
        })?;
    } else {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Don't know how to terminate machine '{}'.",
            machine.name
        ));
    }

    m[id].stopping = true;
    let _ = machine_save(m, id);
    Ok(())
}

pub fn machine_finalize(m: &mut Manager, id: MachineId) {
    let machine = &mut m[id];
    if machine.started {
        log_struct!(
            LOG_INFO,
            ["MESSAGE_ID" => SD_MESSAGE_MACHINE_STOP, "NAME" => machine.name, "LEADER" => machine.leader.pid],
            "Machine {} terminated.",
            machine.name
        );
        // It is supposed to be going away, so do not try to kill it.
        machine.stopping = true;
    }

    machine_unlink(m, id);
    machine_add_to_gc_queue(m, id);

    if m[id].started {
        let _ = machine_send_signal(m, id, "MachineRemoved");
        m[id].started = false;
        manager_notify_hook_filters(m);
    }
}

pub fn machine_may_gc(m: &Manager, id: MachineId, drop_not_started: bool) -> bool {
    let machine = &m[id];
    if machine.class == Some(MachineClass::Host) {
        return false;
    }
    if drop_not_started && !machine.started {
        return true;
    }
    match pidref_is_alive(&machine.leader) {
        Err(Errno::ESRCH) => return true,
        Err(e) => {
            let pid = machine.leader.pid;
            log_debug_errno!(
                e,
                "Unable to determine if leader PID {pid} is still alive, assuming not"
            );
        }
        Ok(true) => return false,
        Ok(false) => (),
    }

    if let Some(job) = &machine.scope_job {
        match manager_job_is_active(m, job) {
            Err(e) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e.errno(),
                    "Failed to determine whether job '{job}' is active, assuming it is: {}",
                    e.bus_error_message()
                );
                return false;
            }
            Ok(true) => return false,
            Ok(false) => (),
        }
    }
    if let (Some(unit), None) = (&machine.unit, &machine.subgroup) {
        match manager_unit_is_active(m, unit) {
            Err(e) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e.errno(),
                    "Failed to determine whether unit '{unit}' is active, assuming it is: {}",
                    e.bus_error_message()
                );
                return false;
            }
            Ok(true) => return false,
            Ok(false) => (),
        }
    }
    if let Some(cgroup) = &machine.cgroup
        && let Err(e) = cg_is_empty(cgroup)
    {
        log_debug_errno!(
            e,
            "Failed to determine if cgroup '{cgroup}' is empty, ignoring"
        );
    }
    true
}

pub fn machine_add_to_gc_queue(m: &mut Manager, id: MachineId) {
    if m[id].in_gc_queue {
        return;
    }
    m.machine_gc_queue.push(id);
    m[id].in_gc_queue = true;
    manager_enqueue_gc(m);
}

pub fn machine_get_state(machine: &Machine) -> MachineState {
    if machine.class == Some(MachineClass::Host) {
        MachineState::Running
    } else if machine.stopping {
        MachineState::Closing
    } else if machine.scope_job.is_some() {
        MachineState::Opening
    } else {
        MachineState::Running
    }
}

pub fn machine_kill(m: &Manager, id: MachineId, whom: KillWhom, signo: i32) -> Result {
    let machine = &m[id];
    log_debug!(
        "Killing machine '{}' ({whom}) with signal {}.",
        machine.name,
        signal_to_string(signo)
    );
    if !machine.class.is_some_and(MachineClass::can_register) {
        return Err(Errno::EOPNOTSUPP);
    }
    match whom {
        KillWhom::Leader => pidref_kill(&machine.leader, signo),
        KillWhom::Supervisor => pidref_kill(&machine.supervisor, signo),
        KillWhom::All => {
            let unit = machine.unit.as_ref().ok_or(Errno::ESRCH)?;
            Ok(manager_kill_unit(
                m,
                unit,
                machine.subgroup.as_deref(),
                signo,
            )?)
        }
    }
}

pub fn machine_openpt(machine: &Machine, flags: OFlag) -> Result<(OwnedFd, String)> {
    match machine.class {
        Some(MachineClass::Host) => openpt_allocate(flags),
        Some(MachineClass::Container) if !pidref_is_set(&machine.leader) => Err(Errno::EINVAL),
        Some(MachineClass::Container) => openpt_allocate_in_namespace(&machine.leader, flags),
        _ => Err(Errno::EOPNOTSUPP),
    }
}

/// A connection that is flushed and closed when it is dropped, unless it is our own.
struct MachineBus {
    bus: Bus,
    allocated: bool,
}

impl Drop for MachineBus {
    fn drop(&mut self) {
        if self.allocated {
            self.bus.flush_close();
        }
    }
}

fn machine_bus_new(m: &Manager, machine: &Machine) -> BusResult<MachineBus> {
    match machine.class {
        Some(MachineClass::Host) => Ok(MachineBus {
            bus: m.system_bus.clone().ok_or(Errno::ENOTCONN)?,
            allocated: false,
        }),
        Some(MachineClass::Container) => {
            let bus = Bus::new();
            bus.set_address(format!("x-machine-unix:pid={}", machine.leader.pid))?;
            bus.set_bus_client(true)?;
            bus.set_trusted(false)?;
            bus.set_runtime_scope(sd_basic::runtime_scope::RuntimeScope::System)?;
            let bus = MachineBus {
                bus,
                allocated: true,
            };
            match bus.bus.start() {
                Err(e @ Errno::ENOENT) => Err(Error::from_errno(
                    e,
                    format!("There is no system bus in container {}.", machine.name),
                )),
                Err(e) => Err(e.into()),
                Ok(()) => Ok(bus),
            }
        }
        _ => Err(Errno::EOPNOTSUPP.into()),
    }
}

pub fn machine_start_getty(m: &Manager, machine: &Machine, ptmx_name: &str) -> BusResult {
    let p = path_startswith(ptmx_name, "/dev/pts/").ok_or_else(|| {
        log_full_synthetic!(
            LOG_DEBUG,
            Errno::EINVAL,
            "Path of pseudo TTY has unexpected prefix"
        )
    })?;
    let bus = machine_bus_new(m, machine).inspect_err(|e| {
        log_debug_errno!(e.errno(), "Failed to create DBus to machine");
    })?;
    let getty = format!("container-getty@{p}.service");
    bus_call_method(
        &bus.bus,
        &BUS_SYSTEMD_MGR,
        "StartUnit",
        &(getty.as_str(), "replace"),
    )
    .map(drop)
    .inspect_err(|e| {
        log_debug_errno!(
            e.errno(),
            "Failed to StartUnit '{getty}' in container '{}'",
            machine.name
        );
    })
}

#[allow(clippy::too_many_arguments)]
pub fn machine_start_shell(
    m: &Manager,
    machine: &Machine,
    ptmx_fd: BorrowedFd,
    ptmx_name: &str,
    user: &str,
    path: &str,
    args: &[String],
    env: &[String],
) -> BusResult {
    if user.is_empty() || path.is_empty() || args.is_empty() {
        return Err(Errno::EINVAL.into());
    }
    let (Some(p), Some(utmp_id)) = (
        path_startswith(ptmx_name, "/dev/pts/"),
        path_startswith(ptmx_name, "/dev/"),
    ) else {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EINVAL,
            "Path of pseudo TTY has unexpected prefix"
        )
        .into());
    };

    let pty = pty_open_peer(ptmx_fd, OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC)
        .map_err(|e| log_debug_errno!(e, "Failed to open terminal"))?;
    let bus = machine_bus_new(m, machine).inspect_err(|e| {
        log_debug_errno!(e.errno(), "Failed to create DBus to machine");
    })?;

    let mut tm = bus_message_new_method_call(&bus.bus, &BUS_SYSTEMD_MGR, "StartTransientUnit")?;
    tm.append_args(&(format!("container-shell@{p}.service"), "fail"))?;
    tm.with_container(SD_BUS_TYPE_ARRAY, "(sv)", |tm| -> Result {
        tm.append(&("Description", Variant(format!("Shell for User {user}"))))?;
        tm.append(&("StandardInputFileDescriptor", Variant(pty.as_fd())))?;
        tm.append(&("StandardOutputFileDescriptor", Variant(pty.as_fd())))?;
        tm.append(&("StandardErrorFileDescriptor", Variant(pty.as_fd())))?;
        tm.append(&("SendSIGHUP", Variant(true)))?;
        tm.append(&("IgnoreSIGPIPE", Variant(false)))?;
        tm.append(&("KillMode", Variant("mixed")))?;
        tm.append(&("TTYPath", Variant(ptmx_name)))?;
        tm.append(&("TTYReset", Variant(true)))?;
        tm.append(&("UtmpIdentifier", Variant(utmp_id)))?;
        tm.append(&("UtmpMode", Variant("user")))?;
        tm.append(&("PAMName", Variant("login")))?;
        tm.append(&("WorkingDirectory", Variant("-~")))?;
        tm.append(&("User", Variant(user)))?;
        if !env.is_empty() {
            tm.append(&("Environment", Variant(env.to_vec())))?;
        }
        tm.append(&("ExecStart", Variant([(path, args.to_vec(), true)])))
    })?;
    // No auxiliary units.
    tm.append(&[] as &[(&str, Vec<(&str, Variant<&str>)>); 0])?;
    bus.bus.call(tm, 0).map(drop)
}

pub const MACHINE_DEFAULT_SHELL_PATH: &str = "/bin/sh";

pub fn machine_default_shell_args(user: &str) -> Vec<String> {
    // The user is $1, "sh" is $0, and -l means --login.
    let script = "shell=$(getent passwd \"$1\" 2>/dev/null | { IFS=: read _ _ _ _ _ _ x; echo \"$x\"; })\n\
                  exec \"${shell:-/bin/sh}\" -l";
    ["sh", "-c", script, "sh", user].map(String::from).to_vec()
}

pub fn machine_copy_from_to_operation(
    m: &mut Manager,
    id: MachineId,
    host_path: &str,
    container_path: &str,
    copy_from_container: bool,
    copy_flags: CopyFlags,
) -> Result<OperationId> {
    if host_path.is_empty() || container_path.is_empty() {
        return Err(Errno::EINVAL);
    }
    let filename = |p: &str| {
        path_extract_filename(p)
            .map_err(|e| log_debug_errno!(e, "Failed to extract file name of '{p}' path"))
    };
    let host_basename = filename(host_path)?;
    let container_basename = filename(container_path)?;

    let host_fd = open_parent(host_path, OFlag::O_CLOEXEC, Mode::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to open host directory '{host_path}'"))?;

    let machine = &m[id];
    let name = &machine.name;
    let uid_shift = machine_get_uid_shift(machine)
        .map_err(|e| log_debug_errno!(e, "Failed to get UID shift of machine '{name}'"))?;
    let target_mntns_fd = pidref_namespace_open_by_type(&machine.leader, NamespaceType::Mount)
        .map_err(|e| log_debug_errno!(e, "Failed to open mount namespace of machine '{name}'"))?;
    let source_mntns_fd = namespace_open_by_type(NamespaceType::Mount)
        .map_err(|e| log_debug_errno!(e, "Failed to open our own mount namespace"))?;
    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_debug_errno!(e, "Failed to create pipe"))?;

    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL;
    let namespaces = NamespaceFds {
        mntns: Some(target_mntns_fd.as_fd()),
        ..NamespaceFds::default()
    };
    let child =
        match namespace_fork("(sd-copyns)", "(sd-copy)", flags, namespaces).map_err(|e| {
            log_debug_errno!(e, "Failed to fork into mount namespace of machine '{name}'")
        })? {
            ForkResult::Parent(child) => child,
            ForkResult::Child(_) => {
                drop(errno_read);
                let container_fd =
                    match open_parent(container_path, OFlag::O_CLOEXEC, Mode::empty()) {
                        Ok(fd) => fd,
                        Err(e) => {
                            log_debug_errno!(e, "Failed to open container directory");
                            report_errno_and_exit(errno_write.as_fd(), Err(e))
                        }
                    };

                // copy_tree_at() needs a /proc/self/fd/ that works, i.e. the one of the host.
                if let Err(e) = nix::sched::setns(&source_mntns_fd, CloneFlags::CLONE_NEWNS) {
                    log_debug_errno!(e, "Failed to rejoin namespace of host");
                    report_errno_and_exit(errno_write.as_fd(), Err(e));
                }

                // Without a shift the IDs are copied as they are.
                let (host, container) = (host_fd.as_fd(), container_fd.as_fd());
                let r = if copy_from_container {
                    let owner = (uid_shift != 0).then_some(0);
                    copy_tree_at(
                        container,
                        &container_basename,
                        host,
                        &host_basename,
                        owner,
                        owner,
                        copy_flags,
                    )
                } else {
                    let owner = Some(uid_shift).filter(|s| *s != 0);
                    copy_tree_at(
                        host,
                        &host_basename,
                        container,
                        &container_basename,
                        owner,
                        owner,
                        copy_flags,
                    )
                };
                if let Err(e) = r {
                    log_debug_errno!(e, "Failed to copy tree");
                }
                report_errno_and_exit(errno_write.as_fd(), r)
            }
        };
    drop(errno_write);
    operation_new(m, Some(id), child, errno_read)
}

pub fn machine_release_unit(m: &mut Manager, id: MachineId) {
    let Some(unit) = m[id].unit.clone() else {
        return;
    };

    if m[id].referenced {
        if let Err(e) = manager_unref_unit(m, &unit) {
            let level = if errno_is_disconnect(e.errno()) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            let message = e.bus_error_message();
            log_full_errno_field!(
                level,
                e.errno(),
                "Failed to drop reference to machine scope, ignoring: {message}"
            );
        }
        m[id].referenced = false;
    }
    if m[id].subgroup.is_none() {
        m.remove_machine_by_unit(&unit, id);
    }
    m[id].unit = None;
    // Only makes sense together with the unit.
    m[id].subgroup = None;
}

/// The offset of the IDs of a container, if it has a simple mapping. `ENXIO` for anything more complex.
pub fn machine_get_uid_shift(machine: &Machine) -> Result<libc::uid_t> {
    match machine.class {
        Some(MachineClass::Host) => return Ok(0),
        Some(MachineClass::Container) => (),
        _ => return Err(Errno::EOPNOTSUPP),
    }
    let read = |file: &str| {
        std::fs::read_to_string(format!("/proc/{}/{file}", machine.leader.pid))
            .map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO)))
    };

    let uid_map = match read("uid_map") {
        // The kernel has no user namespaces.
        Err(Errno::ENOENT) => return Ok(0),
        r => r?,
    };
    let (uid_base, uid_shift, uid_range) =
        uid_map_parse(&uid_map).next().ok_or(Errno::ENOMSG)??;
    if uid_base != 0 {
        return Err(Errno::ENXIO);
    }
    // At least the user nobody has to be mapped, everything else is weird.
    if uid_range < sd_basic::user_util::UID_NOBODY {
        return Err(Errno::ENXIO);
    }
    if uid_map.lines().count() > 1 {
        return Err(Errno::ENXIO);
    }

    let gid_map = read("gid_map")?;
    let gid = uid_map_parse(&gid_map).next().ok_or(Errno::ENOMSG)??;
    if gid_map.lines().count() > 1 || gid != (uid_base, uid_shift, uid_range) {
        return Err(Errno::ENXIO);
    }

    pidref_verify(&machine.leader)?;
    Ok(uid_shift)
}

/// The ID inside of the machine for one of the host, `None` if it does not belong to the machine.
fn machine_owns_uid_internal(
    machine: &Machine,
    map_file: &str,
    uid: libc::uid_t,
) -> Result<Option<libc::uid_t>> {
    if machine.class != Some(MachineClass::Container) {
        return Ok(None);
    }
    let p = format!("/proc/{}/{map_file}", machine.leader.pid);
    let map = match std::fs::read_to_string(&p) {
        Ok(map) => map,
        Err(e) => {
            log_full_errno_field!(LOG_DEBUG, e, "Failed to open {p}, ignoring.");
            return Ok(None);
        }
    };
    for line in uid_map_parse(&map) {
        let (uid_base, uid_shift, uid_range) = line?;
        // No user namespace of its own.
        if uid_shift == 0 {
            continue;
        }
        if uid < uid_shift || uid >= uid_shift.wrapping_add(uid_range) {
            continue;
        }
        let converted = (uid - uid_shift).wrapping_add(uid_base);
        if !uid_is_valid(converted) {
            return Err(Errno::EINVAL);
        }
        pidref_verify(&machine.leader)?;
        return Ok(Some(converted));
    }
    Ok(None)
}

pub fn machine_owns_uid(machine: &Machine, uid: libc::uid_t) -> Result<Option<libc::uid_t>> {
    machine_owns_uid_internal(machine, "uid_map", uid)
}

pub fn machine_owns_gid(machine: &Machine, gid: libc::gid_t) -> Result<Option<libc::gid_t>> {
    machine_owns_uid_internal(machine, "gid_map", gid)
}

/// The ID on the host for one of the machine. `ESRCH` if it is not mapped.
fn machine_translate_uid_internal(
    machine: &Machine,
    map_file: &str,
    uid: libc::uid_t,
) -> Result<libc::uid_t> {
    if machine.class != Some(MachineClass::Container) {
        return Err(Errno::ESRCH);
    }
    let map = std::fs::read_to_string(format!("/proc/{}/{map_file}", machine.leader.pid))
        .map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO)))?;
    for line in uid_map_parse(&map) {
        let (uid_base, uid_shift, uid_range) = line?;
        if uid < uid_base || uid >= uid_base.wrapping_add(uid_range) {
            continue;
        }
        let converted = (uid - uid_base).wrapping_add(uid_shift);
        if !uid_is_valid(converted) {
            return Err(Errno::EINVAL);
        }
        pidref_verify(&machine.leader)?;
        return Ok(converted);
    }
    Err(Errno::ESRCH)
}

pub fn machine_translate_uid(machine: &Machine, uid: libc::uid_t) -> Result<libc::uid_t> {
    machine_translate_uid_internal(machine, "uid_map", uid)
}

pub fn machine_translate_gid(machine: &Machine, gid: libc::gid_t) -> Result<libc::gid_t> {
    machine_translate_uid_internal(machine, "gid_map", gid)
}

pub fn machine_open_root_directory(machine: &Machine) -> Result<OwnedFd> {
    let open_root = || {
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
        nix::fcntl::open("/", flags, Mode::empty())
    };
    match machine.class {
        Some(MachineClass::Host) => {
            return open_root()
                .map_err(|e| log_debug_errno!(e, "Failed to open host root directory"));
        }
        Some(MachineClass::Container) => (),
        _ => return Err(Errno::EOPNOTSUPP),
    }

    let name = &machine.name;
    let ns = pidref_namespace_open(
        &machine.leader,
        NamespaceSelection::MNTNS | NamespaceSelection::ROOT,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open mount namespace of machine '{name}'"))?;
    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_debug_errno!(e, "Failed to open pipe"))?;
    let (receive, send) = socketpair(
        AddressFamily::Unix,
        SockType::Datagram,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to create socket pair"))?;

    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL;
    let child = match namespace_fork("(sd-openrootns)", "(sd-openroot)", flags, ns.borrow())
        .map_err(|e| {
            log_debug_errno!(e, "Failed to fork into mount namespace of machine '{name}'")
        })? {
        ForkResult::Parent(child) => child,
        ForkResult::Child(_) => {
            let r = open_root()
                .map_err(|e| {
                    log_debug_errno!(e, "Failed to open root directory of machine '{name}'")
                })
                .and_then(|fd| {
                    send_one_fd(send.as_fd(), fd.as_fd(), 0)
                        .map_err(|e| log_debug_errno!(e, "Failed to send FD over socket"))
                });
            report_errno_and_exit(errno_write.as_fd(), r)
        }
    };
    drop((errno_write, send));

    pidref_wait_for_terminate_and_check(Some("(sd-openrootns)"), &child, WaitFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to wait for child"))?;
    read_errno(errno_read.as_fd())?;
    receive_one_fd(receive.as_fd(), libc::MSG_DONTWAIT)
        .map_err(|e| log_debug_errno!(e, "Failed to receive FD from child"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // test-machine-tables.c
    #[test]
    fn tables() {
        fn check<T: Copy + PartialEq + std::fmt::Debug>(
            all: &[T],
            to: fn(T) -> &'static str,
            from: fn(&str) -> Option<T>,
        ) {
            for v in all {
                assert_eq!(from(to(*v)), Some(*v));
            }
            assert_eq!(from("no-such-thing"), None);
        }
        check(
            MachineClass::ALL,
            MachineClass::as_str,
            MachineClass::from_string,
        );
        check(
            MachineState::ALL,
            MachineState::as_str,
            MachineState::from_string,
        );
        check(KillWhom::ALL, KillWhom::as_str, KillWhom::from_string);
        check(
            AcquireMetadata::ALL,
            AcquireMetadata::as_str,
            AcquireMetadata::from_string,
        );
        let boolean = |s| AcquireMetadata::from_string_with_boolean(s, AcquireMetadata::Yes);
        assert_eq!(boolean("true"), Some(AcquireMetadata::Yes));
        assert_eq!(boolean("0"), Some(AcquireMetadata::No));
    }

    #[test]
    fn state_file() {
        let mut m = machine_new(Some(MachineClass::Container), "foo");
        m.unit = Some("machine-foo.scope".into());
        m.root_directory = Some("/a b".into());
        m.netif = vec![2, 3];
        m.timestamp = DualTimestamp {
            realtime: 7,
            monotonic: 8,
        };
        m.uid = 1000;
        let text = format_state(&m);
        assert_eq!(
            text,
            "# This is private data. Do not parse.\nNAME=foo\nUID=1000\nSCOPE=machine-foo.scope\nROOT=\"/a b\"\n\
             CLASS=container\nREALTIME=7\nMONOTONIC=8\nNETIF=\" 2 3\"\nVSOCK_CID=4294967295\n"
        );

        let dir =
            sd_basic::tmpfile_util::mkdtemp_malloc(Some("/tmp/test-machined-XXXXXX")).unwrap();
        let p = format!("{dir}/foo");
        write_state_file(&p, &text).unwrap();
        let mut n = machine_new(None, "foo");
        n.state_file = Some(p);
        machine_load(&mut n).unwrap();
        assert_eq!(format_state(&n), text);

        let mut other = machine_new(None, "bar");
        other.state_file = n.state_file.clone();
        assert_eq!(machine_load(&mut other), Err(Errno::EINVAL));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
