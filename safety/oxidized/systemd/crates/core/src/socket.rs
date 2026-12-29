//! `src/core/socket.c`

use std::ffi::{CString, OsString};
use std::fmt::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::rc::{Rc, Weak};

use nix::fcntl::{FcntlArg, OFlag, fcntl, open, openat};
use nix::sys::socket::{SockFlag, accept4, setsockopt, sockopt};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat};
use nix::unistd::{Gid, Uid, chown, fchown, getgid, getuid, mkfifo, unlink};
use sd_basic::copy::{CopyFlags, copy_file_fd};
use sd_basic::errno::{
    errno_is_accept_again, errno_is_disconnect, errno_is_not_supported, errno_is_privilege,
    errno_to_name, strerror,
};
use sd_basic::exit_status::{
    EXIT_CHOWN, EXIT_FAILURE, EXIT_GROUP, EXIT_NETWORK, EXIT_SUCCESS, EXIT_USER, ExitClean,
    is_clean_exit,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::borrow_fd;
use sd_basic::fdset::FdSet;
use sd_basic::fs_util::symlink_idempotent;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::in_addr_util::in_addr_to_string;
use sd_basic::io_util::flush_fd;
use sd_basic::ip_protocol_list::ip_protocol_to_name;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::namespace_util::{NamespaceType, namespace_type_supported};
use sd_basic::parse_util::{parse_boolean, parse_fd, safe_atoi, safe_atou};
use sd_basic::path_util::path_equal_or_inode_same;
use sd_basic::pidfd_util::pidfd_get_inode_id;
use sd_basic::pidref::{PidRef, pidref_is_set};
use sd_basic::process_util::{WaitFlags, pidref_is_unwaited, pidref_wait_for_terminate_and_check};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::selinux_util::{mac_selinux_create_file_clear, mac_selinux_create_file_prepare};
use sd_basic::serialize::{
    deserialize_pidref, deserialize_ratelimit, serialize_item, serialize_item_format,
    serialize_pidref, serialize_ratelimit,
};
use sd_basic::smack_util::{SmackAttr, mac_smack_apply_fd};
use sd_basic::socket_label::{
    SocketListenOptions, SocketXattrTarget, socket_address_listen, socket_set_xattrs,
};
use sd_basic::socket_netlink::{socket_address_is, socket_address_is_netlink};
use sd_basic::socket_util::{
    SOMAXCONN_DELUXE, Sockaddr, SocketAddress, SocketAddressBindIpv6Only, fd_set_rcvbuf,
    fd_set_sndbuf, flush_accept, flush_mqueue, getpeercred, getpeername, getpeerpidfd, getsockname,
    receive_one_fd, send_one_fd, setsockopt_int, sockaddr_pretty, socket_address_can_accept,
    socket_address_family, socket_address_get_path, socket_address_matches_fd,
    socket_address_print, socket_address_type_to_string, socket_address_unlink, socket_get_cookie,
    socket_set_recvpktinfo, socket_set_ttl, socketpair,
};
use sd_basic::special::{SPECIAL_SHUTDOWN_TARGET, SPECIAL_SOCKETS_TARGET, SPECIAL_SYSINIT_TARGET};
use sd_basic::string_util::{isempty, strna, strnull, yes_no};
use sd_basic::time::{
    DualTimestamp, RateLimit, USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, timestamp_is_set,
    usec_add,
};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::unit_def::{
    JobMode, ServiceState, SocketState, UnitActiveState, UnitDependency, UnitLoadState,
};
use sd_basic::unit_name::{unit_name_build, unit_name_to_prefix};
use sd_basic::user_util::{
    UserCredsFlags, get_group_creds, get_user_creds_ids, strerror_group, strerror_user,
};
use sd_basic::{Errno, Result, string_table};
use sd_event::{Enabled, Fired, SourceId};

use crate::bpf_program::bpf_program_supported;
use crate::cgroup::{NftSetSource, cgroup_context_dump};
use crate::dbus_socket::{bus_socket_commit_properties, bus_socket_set_property};
use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::execute::{
    ExecCleanMask, ExecCommand, ExecCommandFlags, ExecFlags, ExecParameters,
    exec_command_dump_list, exec_command_reset_status_list_array, exec_context_dump,
    exec_context_get_clean_directories, exec_context_get_clean_mask, exec_needs_network_namespace,
    exec_runtime_destroy, exec_spawn, exec_status_exit, exec_status_handoff,
};
use crate::job::{JobResult, JobType};
use crate::manager::{Manager, manager_add_job, manager_load_unit};
use crate::namespace::{open_shareable_ns_path, setup_shareable_ns};
use crate::service::{
    service_determine_exec_selinux_label, service_release_socket_fd, service_set_socket_fd,
};
use crate::unit::{
    KillOperation, RefField, Ucred, UnitDependencyMask, UnitIdx, UnitKind, UnitMountDependencyType,
    UnitStatusMessageFormats, UnitVTable, unit_acquire_invocation_id, unit_active_or_pending,
    unit_active_state, unit_add_dependency_by_name, unit_add_exec_dependencies,
    unit_add_mounts_for, unit_add_node_dependency, unit_add_to_dbus_queue,
    unit_add_to_stop_notify_queue, unit_add_two_dependencies, unit_add_two_dependencies_by_name,
    unit_arm_timer, unit_destroy_runtime_data, unit_fork_and_watch_rm_rf, unit_fork_helper_process,
    unit_kill_context, unit_load_fragment_and_dropin, unit_load_related_unit, unit_log_failure,
    unit_log_process_exit, unit_log_success, unit_notify, unit_patch_contexts, unit_prepare_exec,
    unit_ref_set, unit_ref_unset, unit_remove_from_stop_notify_queue, unit_set_default_slice,
    unit_set_exec_params, unit_setup_exec_runtime, unit_stop_pending, unit_test_start_limit,
    unit_unref_uid_gid, unit_unwatch_pidref_done, unit_warn_leftover_processes, unit_watch_pidref,
};
use crate::unit_dependency_atom::UnitDependencyAtom;

string_table! {
    pub enum SocketExecCommand {
        StartPre = "ExecStartPre",
        StartChown = "ExecStartChown",
        StartPost = "ExecStartPost",
        StopPre = "ExecStopPre",
        StopPost = "ExecStopPost",
    }
}

string_table! {
    /// Sockets are named by their address type instead, see
    /// `socket_port_type_to_string()`.
    pub enum SocketType {
        Socket = "Socket",
        Fifo = "FIFO",
        Special = "Special",
        Mqueue = "MessageQueue",
        UsbFunction = "USBFunction",
    }
}

string_table! {
    pub enum SocketResult {
        Success = "success",
        FailureResources = "resources",
        FailureTimeout = "timeout",
        FailureExitCode = "exit-code",
        FailureSignal = "signal",
        FailureCoreDump = "core-dump",
        FailureStartLimitHit = "start-limit-hit",
        FailureTriggerLimitHit = "trigger-limit-hit",
        FailureServiceStartLimitHit = "service-start-limit-hit",
    }
}

string_table! {
    pub enum SocketTimestamping {
        Off = "off",
        Us = "us",
        Ns = "ns",
    }
}

string_table! {
    pub enum SocketDeferTrigger {
        No = "no",
        Yes = "yes",
        Patient = "patient",
    }
}

pub struct SocketPort {
    pub kind: SocketType,
    pub fd: Option<OwnedFd>,
    /// The other endpoints of a USB function.
    pub auxiliary_fds: Vec<OwnedFd>,
    /// For `SocketType::Socket`.
    pub address: Option<SocketAddress>,
    /// For all other types.
    pub path: Option<String>,
    pub event_source: Option<SourceId>,
}

impl SocketPort {
    fn path(&self) -> &str {
        self.path.as_deref().unwrap_or_default()
    }

    /// The address family, `AF_UNSPEC` if this is not a socket.
    fn family(&self) -> i32 {
        self.address
            .as_ref()
            .map_or(libc::AF_UNSPEC, socket_address_family)
    }

    fn socket_path(&self) -> Option<&str> {
        self.address.as_ref().and_then(socket_address_get_path)
    }

    fn can_accept(&self) -> bool {
        self.address.as_ref().is_some_and(socket_address_can_accept)
    }
}

/// Counts the connections of one client, for MaxConnectionsPerSource=. The
/// socket unit has an entry for as long as anybody holds a reference.
pub struct SocketPeer {
    pub key: SocketPeerKey,
    /// Of the first connection.
    pub peer: Sockaddr,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SocketPeerKey {
    Inet([u8; 4]),
    Inet6([u8; 16]),
    /// By UID.
    Unix(u32),
    /// By CID.
    Vsock(u32),
}

pub struct Socket {
    pub ports: Vec<SocketPort>,

    pub peers_by_address: Vec<(SocketPeerKey, Weak<SocketPeer>)>,

    pub n_accepted: u32,
    pub n_connections: u32,
    pub n_refused: u32,
    pub max_connections: u32,
    pub max_connections_per_source: u32,

    pub backlog: u32,
    pub keep_alive_cnt: u32,
    pub timeout_usec: Usec,
    pub keep_alive_time: Usec,
    pub keep_alive_interval: Usec,
    pub defer_accept: Usec,

    pub exec_command: [Vec<ExecCommand>; SocketExecCommand::COUNT],

    /// For Accept=no the service that is started, for Accept=yes the instance
    /// for the next connection. Tracked, see [`crate::unit::unit_ref_set`].
    pub service: Option<UnitIdx>,

    pub state: SocketState,
    pub deserialized_state: SocketState,

    pub timer_event_source: Option<SourceId>,

    /// Position in the list of `control_command_id`.
    pub control_command: Option<usize>,
    pub control_command_id: Option<SocketExecCommand>,
    pub control_pid: PidRef,

    pub pass_fds_to_exec: bool,

    pub directory_mode: u32,
    pub socket_mode: u32,

    pub result: SocketResult,
    pub clean_result: SocketResult,

    pub symlinks: Vec<String>,

    pub xattr_entrypoint: Vec<String>,
    pub xattr_listen: Vec<String>,
    pub xattr_accept: Vec<String>,

    pub accept: bool,
    pub remove_on_stop: bool,
    pub writable: bool,
    pub flush_pending: bool,

    pub socket_protocol: i32,

    pub keep_alive: bool,
    pub no_delay: bool,
    pub free_bind: bool,
    pub transparent: bool,
    pub broadcast: bool,
    pub pass_cred: bool,
    pub pass_pidfd: bool,
    pub pass_sec: bool,
    pub pass_pktinfo: bool,
    pub pass_rights: bool,
    pub timestamping: SocketTimestamping,

    pub bind_ipv6_only: SocketAddressBindIpv6Only,

    /// -1 if not set, as for the following ones.
    pub priority: i32,
    pub mark: i32,
    pub receive_buffer: u64,
    pub send_buffer: u64,
    pub ip_tos: i32,
    pub ip_ttl: i32,
    pub pipe_size: u64,
    pub bind_to_device: Option<String>,
    pub tcp_congestion: Option<String>,
    pub reuse_port: bool,
    pub mq_maxmsg: i64,
    pub mq_msgsize: i64,

    pub smack: Option<String>,
    pub smack_ip_in: Option<String>,
    pub smack_ip_out: Option<String>,

    pub selinux_context_from_net: bool,

    pub user: Option<String>,
    pub group: Option<String>,

    pub fdname: Option<String>,

    pub trigger_limit: RateLimit,
    pub poll_limit: RateLimit,

    pub defer_trigger_max_usec: Usec,
    pub defer_trigger: SocketDeferTrigger,
}

impl Default for Socket {
    fn default() -> Self {
        Self {
            ports: Vec::new(),
            peers_by_address: Vec::new(),
            n_accepted: 0,
            n_connections: 0,
            n_refused: 0,
            max_connections: 64,
            max_connections_per_source: 0,
            backlog: SOMAXCONN_DELUXE as u32,
            keep_alive_cnt: 0,
            timeout_usec: 0,
            keep_alive_time: 0,
            keep_alive_interval: 0,
            defer_accept: 0,
            exec_command: Default::default(),
            service: None,
            state: SocketState::Dead,
            deserialized_state: SocketState::Dead,
            timer_event_source: None,
            control_command: None,
            control_command_id: None,
            control_pid: PidRef::NULL,
            pass_fds_to_exec: false,
            directory_mode: 0o755,
            socket_mode: 0o666,
            result: SocketResult::Success,
            clean_result: SocketResult::Success,
            symlinks: Vec::new(),
            xattr_entrypoint: Vec::new(),
            xattr_listen: Vec::new(),
            xattr_accept: Vec::new(),
            accept: false,
            remove_on_stop: false,
            writable: false,
            flush_pending: false,
            socket_protocol: 0,
            keep_alive: false,
            no_delay: false,
            free_bind: false,
            transparent: false,
            broadcast: false,
            pass_cred: false,
            pass_pidfd: false,
            pass_sec: false,
            pass_pktinfo: false,
            // As in the kernel.
            pass_rights: true,
            timestamping: SocketTimestamping::Off,
            bind_ipv6_only: SocketAddressBindIpv6Only::Default,
            priority: -1,
            mark: -1,
            receive_buffer: 0,
            send_buffer: 0,
            ip_tos: -1,
            ip_ttl: -1,
            pipe_size: 0,
            bind_to_device: None,
            tcp_congestion: None,
            reuse_port: false,
            mq_maxmsg: 0,
            mq_msgsize: 0,
            smack: None,
            smack_ip_in: None,
            smack_ip_out: None,
            selinux_context_from_net: false,
            user: None,
            group: None,
            fdname: None,
            trigger_limit: RateLimit::OFF,
            poll_limit: RateLimit::OFF,
            defer_trigger_max_usec: USEC_INFINITY,
            defer_trigger: SocketDeferTrigger::No,
        }
    }
}

impl Socket {
    fn current_command(&self) -> Option<&ExecCommand> {
        self.exec_command[self.control_command_id? as usize].get(self.control_command?)
    }

    fn current_command_mut(&mut self) -> Option<&mut ExecCommand> {
        self.exec_command[self.control_command_id? as usize].get_mut(self.control_command?)
    }

    /// Turns to the first command of a list. Returns false if there is none.
    fn set_control_command(&mut self, id: SocketExecCommand) -> bool {
        self.control_command_id = Some(id);
        self.control_command = (!self.exec_command[id as usize].is_empty()).then_some(0);
        self.control_command.is_some()
    }

    fn clear_control_command(&mut self) {
        self.control_command = None;
        self.control_command_id = None;
    }

    fn note_result(&mut self, f: SocketResult) {
        if self.result == SocketResult::Success {
            self.result = f;
        }
    }
}

fn state_translation(state: SocketState) -> UnitActiveState {
    use SocketState as S;
    match state {
        S::Dead => UnitActiveState::Inactive,
        S::StartPre | S::StartOpen | S::StartChown | S::StartPost => UnitActiveState::Activating,
        S::Listening | S::Deferred | S::Running => UnitActiveState::Active,
        S::StopPre
        | S::StopPreSigterm
        | S::StopPreSigkill
        | S::StopPost
        | S::FinalSigterm
        | S::FinalSigkill => UnitActiveState::Deactivating,
        S::Failed => UnitActiveState::Failed,
        S::Cleaning => UnitActiveState::Maintenance,
    }
}

fn state_with_process(state: SocketState) -> bool {
    use SocketState as S;
    matches!(
        state,
        S::StartPre
            | S::StartChown
            | S::StartPost
            | S::StopPre
            | S::StopPreSigterm
            | S::StopPreSigkill
            | S::StopPost
            | S::FinalSigterm
            | S::FinalSigkill
            | S::Cleaning
    )
}

/// A service that waits for its automatic restart does not count, as no start
/// job was enqueued or run for it yet.
fn service_is_active(m: &Manager, service: UnitIdx, allow_finalize: bool) -> bool {
    use ServiceState as S;
    let state = m[service].service().state;
    !unit_active_state(m, service).is_inactive_or_failed()
        && !matches!(state, S::AutoRestart | S::AutoRestartQueued)
        && !(allow_finalize && matches!(state, S::FinalSigterm | S::FinalSigkill | S::Cleaning))
}

/// For the end of a forked child, which must not run the exit handlers of its
/// parent.
fn exit_child(status: i32) -> ! {
    // SAFETY: takes no pointers and does not return.
    unsafe { libc::_exit(status) }
}

fn socket_init(m: &mut Manager, u: UnitIdx) {
    m[u].socket_mut().timeout_usec = m.defaults.timeout_start_usec;
    let (std_output, std_error) = (m.defaults.std_output, m.defaults.std_error);
    let c = m[u].exec_mut();
    c.std_output = std_output;
    c.std_error = std_error;
}

fn socket_unwatch_control_pid(m: &mut Manager, u: UnitIdx) {
    let pid = m[u].socket_mut().control_pid.take();
    unit_unwatch_pidref_done(m, u, &pid);
}

fn drop_timer(m: &mut Manager, u: UnitIdx) {
    let mut source = m[u].socket_mut().timer_event_source.take();
    m.event.drop_source(&mut source);
}

pub fn socket_free_ports(m: &mut Manager, u: UnitIdx) {
    for mut p in std::mem::take(&mut m[u].socket_mut().ports) {
        m.event.drop_source(&mut p.event_source);
    }
}

fn socket_done(m: &mut Manager, u: UnitIdx) {
    socket_free_ports(m, u);
    m[u].socket_mut().peers_by_address.clear();
    m[u].socket_mut().clear_control_command();
    socket_unwatch_control_pid(m, u);
    unit_ref_unset(m, u, RefField::SocketService);
    drop_timer(m, u);
}

fn socket_arm_timer(m: &mut Manager, u: UnitIdx, relative: bool, usec: Usec) -> Result {
    let source = m[u].socket().timer_event_source;
    let handler = Rc::new(move |m: &mut Manager, _, _| {
        socket_dispatch_timer(m, u);
        Ok(())
    });
    let source = unit_arm_timer(m, source, relative, usec, handler)?;
    m[u].socket_mut().timer_event_source = source;
    Ok(())
}

fn have_non_accept_socket(s: &Socket) -> bool {
    !s.accept || !s.ports.iter().all(SocketPort::can_accept)
}

fn socket_add_mount_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    let path_of = |p: &SocketPort| match p.kind {
        SocketType::Socket => p.socket_path().map(str::to_owned),
        SocketType::Fifo | SocketType::Special | SocketType::UsbFunction => p.path.clone(),
        SocketType::Mqueue => None,
    };
    let paths: Vec<String> = m[u].socket().ports.iter().filter_map(path_of).collect();
    for path in paths {
        unit_add_mounts_for(
            m,
            u,
            &path,
            UnitDependencyMask::FILE,
            UnitMountDependencyType::Requires,
        )?;
    }
    Ok(())
}

fn socket_add_device_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(device) = m[u]
        .socket()
        .bind_to_device
        .as_deref()
        .filter(|d| *d != "lo")
    else {
        return Ok(());
    };
    let path = format!("/sys/subsystem/net/devices/{device}");
    unit_add_node_dependency(
        m,
        u,
        &path,
        UnitDependency::BindsTo,
        UnitDependencyMask::FILE,
    )
}

fn socket_add_default_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if !m[u].default_dependencies {
        return Ok(());
    }

    let mask = UnitDependencyMask::DEFAULT;
    unit_add_dependency_by_name(
        m,
        u,
        UnitDependency::Before,
        SPECIAL_SOCKETS_TARGET,
        true,
        mask,
    )?;
    if m.is_system() {
        unit_add_two_dependencies_by_name(
            m,
            u,
            UnitDependency::After,
            UnitDependency::Requires,
            SPECIAL_SYSINIT_TARGET,
            true,
            mask,
        )?;
    }
    unit_add_two_dependencies_by_name(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Conflicts,
        SPECIAL_SHUTDOWN_TARGET,
        true,
        mask,
    )?;
    Ok(())
}

fn socket_has_exec(s: &Socket) -> bool {
    s.exec_command.iter().any(|list| !list.is_empty())
}

fn socket_add_extras(m: &mut Manager, u: UnitIdx) -> Result {
    // With Accept=yes every connection starts a service, and we take it off the
    // queue ourselves, which an Accept=no service may fail to do. The poll limit
    // is three quarters of the other one, as it is supposed to hit earlier.
    let s = m[u].socket_mut();
    let (trigger_burst, poll_burst) = if s.accept { (200, 150) } else { (20, 15) };
    for (limit, burst) in [
        (&mut s.trigger_limit, trigger_burst),
        (&mut s.poll_limit, poll_burst),
    ] {
        if limit.interval == USEC_INFINITY {
            limit.interval = 2 * USEC_PER_SEC;
        }
        if limit.burst == u32::MAX {
            limit.burst = burst;
        }
    }

    if have_non_accept_socket(s) {
        let service = match s.service {
            Some(service) => service,
            None => {
                let service = unit_load_related_unit(m, u, ".service")?;
                unit_ref_set(m, u, RefField::SocketService, service);
                service
            }
        };
        unit_add_two_dependencies(
            m,
            u,
            UnitDependency::Before,
            UnitDependency::Triggers,
            service,
            true,
            UnitDependencyMask::IMPLICIT,
        )?;
    }

    socket_add_mount_dependencies(m, u)?;
    socket_add_device_dependencies(m, u)?;
    unit_patch_contexts(m, u)?;
    if socket_has_exec(m[u].socket()) {
        unit_add_exec_dependencies(m, u)?;
    }
    unit_set_default_slice(m, u)?;
    socket_add_default_dependencies(m, u)
}

/// `None` as well if there are several candidates.
fn socket_find_symlink_target(s: &Socket) -> Option<&str> {
    let mut paths = s.ports.iter().filter_map(|p| match p.kind {
        SocketType::Fifo => p.path.as_deref(),
        SocketType::Socket => p.socket_path(),
        _ => None,
    });
    let found = paths.next()?;
    paths.next().is_none().then_some(found)
}

fn socket_verify(m: &Manager, u: UnitIdx) -> Result {
    let s = m[u].socket();
    let refuse = |why: &str| {
        log_unit_error!(m, u, "{why} Refusing.");
        Err(Errno::ENOEXEC)
    };

    if s.ports.is_empty() {
        return refuse(
            "Unit has no Listen setting (ListenStream=, ListenDatagram=, ListenFIFO=, ...).",
        );
    }
    if s.max_connections == 0 {
        return refuse("MaxConnection= setting too small.");
    }
    if s.accept && have_non_accept_socket(s) {
        return refuse("Unit configured for accepting sockets, but sockets are non-accepting.");
    }
    if s.accept && s.service.is_some() {
        return refuse("Explicit service configuration for accepting socket units not supported.");
    }
    if s.accept && s.defer_trigger != SocketDeferTrigger::No {
        return refuse("Socket unit is configured to be accepting with DeferTrigger= enabled.");
    }
    if !s.symlinks.is_empty() && socket_find_symlink_target(s).is_none() {
        return refuse("Unit has symlinks set but none or more than one node in the file system.");
    }
    Ok(())
}

fn socket_load(m: &mut Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Stub,
        "the socket is loaded already"
    );

    unit_load_fragment_and_dropin(m, u, true)?;
    if m[u].load_state != UnitLoadState::Loaded {
        return Ok(());
    }
    socket_add_extras(m, u)?;
    socket_verify(m, u)
}

/// `None` for clients without an address to tell them apart by.
pub fn socket_acquire_peer(
    m: &mut Manager,
    u: UnitIdx,
    fd: RawFd,
) -> Result<Option<Rc<SocketPeer>>> {
    // SAFETY: the caller keeps the connection open while this runs.
    let fd = unsafe { borrow_fd(fd) };
    let peer =
        getpeername(fd).map_err(|e| log_unit_error_errno!(m, u, e, "getpeername() failed"))?;
    let key = match &peer {
        Sockaddr::Inet(sa) => SocketPeerKey::Inet(sa.ip().octets()),
        Sockaddr::Inet6(sa) => SocketPeerKey::Inet6(sa.ip().octets()),
        Sockaddr::Vsock { cid, .. } => SocketPeerKey::Vsock(*cid),
        Sockaddr::Unix(_) => {
            let ucred = getpeercred(fd).map_err(|e| {
                log_unit_error_errno!(m, u, e, "Failed to get peer credentials of socket")
            })?;
            SocketPeerKey::Unix(ucred.uid)
        }
        Sockaddr::Netlink { .. } | Sockaddr::Other { .. } => return Ok(None),
    };

    let peers = &mut m[u].socket_mut().peers_by_address;
    peers.retain(|(_, p)| p.strong_count() > 0);
    if let Some(p) = peers
        .iter()
        .find(|(k, _)| *k == key)
        .and_then(|(_, p)| p.upgrade())
    {
        return Ok(Some(p));
    }
    let p = Rc::new(SocketPeer {
        key: key.clone(),
        peer,
    });
    peers.push((key, Rc::downgrade(&p)));
    Ok(Some(p))
}

fn listen_lookup(address: &SocketAddress) -> &'static str {
    if socket_address_family(address) == libc::AF_NETLINK {
        return "ListenNetlink";
    }
    match address.socket_type {
        libc::SOCK_STREAM => "ListenStream",
        libc::SOCK_DGRAM => "ListenDatagram",
        libc::SOCK_SEQPACKET => "ListenSequentialPacket",
        #[expect(
            clippy::unreachable,
            reason = "the parsers accept no other type, C has assert_not_reached() here"
        )]
        other => unreachable!("socket type {other} cannot be configured"),
    }
}

fn socket_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let s = m[u].socket();
    let timespan = |usec| format_timespan(usec, USEC_PER_SEC);
    let mut line = |name: &str, value: &dyn std::fmt::Display| {
        let _ = writeln!(f, "{prefix}{name}: {value}");
    };

    line("Socket State", &s.state);
    line("Result", &s.result);
    line("Clean Result", &s.clean_result);
    line("BindIPv6Only", &s.bind_ipv6_only);
    line("Backlog", &s.backlog);
    line("SocketMode", &format_args!("{:04o}", s.socket_mode));
    line("DirectoryMode", &format_args!("{:04o}", s.directory_mode));
    line("KeepAlive", &yes_no(s.keep_alive));
    line("NoDelay", &yes_no(s.no_delay));
    line("FreeBind", &yes_no(s.free_bind));
    line("Transparent", &yes_no(s.transparent));
    line("Broadcast", &yes_no(s.broadcast));
    line("PassCredentials", &yes_no(s.pass_cred));
    line("PassPIDFD", &yes_no(s.pass_pidfd));
    line("PassSecurity", &yes_no(s.pass_sec));
    line("PassPacketInfo", &yes_no(s.pass_pktinfo));
    line("AcceptFileDescriptors", &yes_no(s.pass_rights));
    line("TCPCongestion", &strna(s.tcp_congestion.as_deref()));
    line("RemoveOnStop", &yes_no(s.remove_on_stop));
    line("Writable", &yes_no(s.writable));
    line("FileDescriptorName", &socket_fdname(m, u));
    line("PassFileDescriptorsToExec", &yes_no(s.pass_fds_to_exec));
    line("SELinuxContextFromNet", &yes_no(s.selinux_context_from_net));
    if s.timestamping != SocketTimestamping::Off {
        line("Timestamping", &s.timestamping);
    }
    if pidref_is_set(&s.control_pid) {
        line("Control PID", &s.control_pid.pid);
    }
    if let Some(device) = &s.bind_to_device {
        line("BindToDevice", device);
    }
    if s.accept {
        line("Accepted", &s.n_accepted);
        line("NConnections", &s.n_connections);
        line("MaxConnections", &s.max_connections);
        line("MaxConnectionsPerSource", &s.max_connections_per_source);
    } else {
        line("FlushPending", &yes_no(s.flush_pending));
        line("DeferTrigger", &s.defer_trigger);
        line("DeferTriggerMaxSec", &timespan(s.defer_trigger_max_usec));
    }
    if s.priority >= 0 {
        line("Priority", &s.priority);
    }
    if s.receive_buffer > 0 {
        line("ReceiveBuffer", &s.receive_buffer);
    }
    if s.send_buffer > 0 {
        line("SendBuffer", &s.send_buffer);
    }
    if s.ip_tos >= 0 {
        line("IPTOS", &s.ip_tos);
    }
    if s.ip_ttl >= 0 {
        line("IPTTL", &s.ip_ttl);
    }
    if s.pipe_size > 0 {
        line("PipeSize", &s.pipe_size);
    }
    if s.mark >= 0 {
        line("Mark", &s.mark);
    }
    if s.mq_maxmsg > 0 {
        line("MessageQueueMaxMessages", &s.mq_maxmsg);
    }
    if s.mq_msgsize > 0 {
        line("MessageQueueMessageSize", &s.mq_msgsize);
    }
    if s.reuse_port {
        line("ReusePort", &yes_no(s.reuse_port));
    }
    for (name, label) in [
        ("SmackLabel", &s.smack),
        ("SmackLabelIPIn", &s.smack_ip_in),
        ("SmackLabelIPOut", &s.smack_ip_out),
    ] {
        if let Some(label) = label {
            line(name, label);
        }
    }
    if !isempty(s.user.as_deref()) || !isempty(s.group.as_deref()) {
        line("SocketUser", &strna(s.user.as_deref()));
        line("SocketGroup", &strna(s.group.as_deref()));
    }
    if timestamp_is_set(s.keep_alive_time) {
        line("KeepAliveTimeSec", &timespan(s.keep_alive_time));
    }
    if s.keep_alive_interval > 0 {
        line("KeepAliveIntervalSec", &timespan(s.keep_alive_interval));
    }
    if s.keep_alive_cnt > 0 {
        line("KeepAliveProbes", &s.keep_alive_cnt);
    }
    if s.defer_accept > 0 {
        line("DeferAcceptSec", &timespan(s.defer_accept));
    }
    for p in &s.ports {
        match (p.kind, &p.address) {
            (SocketType::Socket, Some(address)) => {
                line(
                    listen_lookup(address),
                    &socket_address_print(address).unwrap_or_else(strerror),
                );
            }
            (SocketType::Socket, None) => {}
            (kind, _) => line(&format!("Listen{kind}"), &p.path()),
        }
    }
    line(
        "TriggerLimitIntervalSec",
        &timespan(s.trigger_limit.interval),
    );
    line("TriggerLimitBurst", &s.trigger_limit.burst);
    line("PollLimitIntervalSec", &timespan(s.poll_limit.interval));
    line("PollLimitBurst", &s.poll_limit.burst);
    if let Some(name) = ip_protocol_to_name(s.socket_protocol) {
        line("SocketProtocol", &name);
    }
    if !s.symlinks.is_empty() {
        line("Symlinks", &s.symlinks.join(" "));
    }
    line("TimeoutSec", &timespan(s.timeout_usec));

    exec_context_dump(m[u].exec(), f, prefix);
    m[u].kill().dump(f, prefix);
    for id in SocketExecCommand::ALL {
        let list = &s.exec_command[*id as usize];
        if !list.is_empty() {
            let _ = writeln!(f, "{prefix}{} {id}:", glyph(Glyph::ArrowRight));
            exec_command_dump_list(list, f, &format!("{prefix}\t"));
        }
    }
    cgroup_context_dump(m, u, f, prefix);
}

/// The instance of the service for a connection: a counter, the cookie of the
/// socket, and who is connected.
fn instance_from_socket(fd: BorrowedFd, nr: u32) -> Result<String> {
    let local = getsockname(fd)?;
    let remote = getpeername(fd)?;
    let cookie = socket_get_cookie(fd)?;

    let peers = match (&local, &remote) {
        (Sockaddr::Inet(a), Sockaddr::Inet(b)) => format!("{a}-{b}"),
        (Sockaddr::Inet6(a), Sockaddr::Inet6(b)) => {
            match (a.ip().to_ipv4_mapped(), b.ip().to_ipv4_mapped()) {
                (Some(ip_a), Some(ip_b)) => format!("{ip_a}:{}-{ip_b}:{}", a.port(), b.port()),
                _ => format!(
                    "{}:{}-{}:{}",
                    in_addr_to_string((*a.ip()).into()),
                    a.port(),
                    in_addr_to_string((*b.ip()).into()),
                    b.port()
                ),
            }
        }
        (Sockaddr::Unix(_), _) => match getpeercred(fd) {
            Ok(ucred) => match getpeerpidfd(fd).and_then(|pidfd| pidfd_get_inode_id(pidfd.as_fd()))
            {
                Ok(id) => format!("{}_{id}-{}", ucred.pid, ucred.uid),
                Err(_) => format!("{}-{}", ucred.pid, ucred.uid),
            },
            // Somebody from another PID namespace, e.g. from outside of our
            // container.
            Err(Errno::ENODATA) => "unknown".to_owned(),
            Err(e) => return Err(e),
        },
        (
            Sockaddr::Vsock {
                cid: a,
                port: port_a,
            },
            Sockaddr::Vsock {
                cid: b,
                port: port_b,
            },
        ) => {
            format!("{a}:{port_a}-{b}:{port_b}")
        }
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    Ok(format!("{nr}-{cookie}-{peers}"))
}

fn mq_unlink(name: &str) -> Result {
    let Ok(name) = CString::new(name) else {
        return Err(Errno::EINVAL);
    };
    // SAFETY: the name outlives the call.
    Errno::result(unsafe { libc::mq_unlink(name.as_ptr()) }).map(drop)
}

/// Sockets in the file system normally stay, since a process may still use the
/// socket. They are replaced when the unit is started the next time.
fn socket_close_fds(m: &mut Manager, u: UnitIdx) {
    for i in 0..m[u].socket().ports.len() {
        let mut source = m[u].socket_mut().ports[i].event_source.take();
        m.event.drop_source(&mut source);

        let s = m[u].socket_mut();
        let p = &mut s.ports[i];
        p.auxiliary_fds.clear();
        if p.fd.take().is_none() || !s.remove_on_stop {
            continue;
        }
        let _ = match (p.kind, &p.address) {
            (SocketType::Fifo, _) => unlink(p.path()),
            (SocketType::Mqueue, _) => mq_unlink(p.path()),
            (SocketType::Socket, Some(address)) => socket_address_unlink(address).map(drop),
            _ => Ok(()),
        };
    }

    let s = m[u].socket();
    if s.remove_on_stop {
        for link in &s.symlinks {
            let _ = unlink(link.as_str());
        }
    }
}

const SO_PASSRIGHTS: i32 = 83;
const SOL_SCTP: i32 = 132;

/// For the listening socket as well as for every connection.
#[expect(
    clippy::too_many_lines,
    reason = "mirrors socket_apply_socket_options(), one option after the other"
)]
fn socket_apply_socket_options(m: &Manager, u: UnitIdx, family: i32, fd: BorrowedFd) {
    use libc::{SOL_SOCKET, SOL_TCP};
    let s = m[u].socket();
    let check = |r: Result, option: &str| {
        if let Err(e) = r {
            let level = if errno_is_not_supported(e) || errno_is_privilege(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_unit_full_errno!(
                m,
                u,
                level,
                e,
                "Failed to set {option} socket option, ignoring"
            );
        }
    };
    let set = |wanted: bool, level: i32, optname: i32, value: i32, option: &str| {
        if wanted {
            check(setsockopt_int(fd, level, optname, value), option);
        }
    };
    let seconds = |usec: Usec| (usec / USEC_PER_SEC) as i32;

    set(
        s.keep_alive,
        SOL_SOCKET,
        libc::SO_KEEPALIVE,
        1,
        "SO_KEEPALIVE",
    );
    let time = s.keep_alive_time;
    set(
        timestamp_is_set(time),
        SOL_TCP,
        libc::TCP_KEEPIDLE,
        seconds(time),
        "TCP_KEEPIDLE",
    );
    let interval = s.keep_alive_interval;
    set(
        interval > 0,
        SOL_TCP,
        libc::TCP_KEEPINTVL,
        seconds(interval),
        "TCP_KEEPINTVL",
    );
    set(
        s.keep_alive_cnt > 0,
        SOL_TCP,
        libc::TCP_KEEPCNT,
        s.keep_alive_cnt as i32,
        "TCP_KEEPCNT",
    );
    set(
        s.defer_accept > 0,
        SOL_TCP,
        libc::TCP_DEFER_ACCEPT,
        seconds(s.defer_accept),
        "TCP_DEFER_ACCEPT",
    );
    if s.socket_protocol == libc::IPPROTO_SCTP {
        set(s.no_delay, SOL_SCTP, libc::SCTP_NODELAY, 1, "SCTP_NODELAY");
    } else {
        set(s.no_delay, SOL_TCP, libc::TCP_NODELAY, 1, "TCP_NODELAY");
    }
    set(
        s.broadcast,
        SOL_SOCKET,
        libc::SO_BROADCAST,
        1,
        "SO_BROADCAST",
    );
    set(s.pass_cred, SOL_SOCKET, libc::SO_PASSCRED, 1, "SO_PASSCRED");
    set(
        s.pass_pidfd,
        SOL_SOCKET,
        libc::SO_PASSPIDFD,
        1,
        "SO_PASSPIDFD",
    );
    set(s.pass_sec, SOL_SOCKET, libc::SO_PASSSEC, 1, "SO_PASSSEC");
    if s.pass_pktinfo {
        check(socket_set_recvpktinfo(fd, family, true), "packet info");
    }
    set(
        !s.pass_rights,
        SOL_SOCKET,
        SO_PASSRIGHTS,
        0,
        "SO_PASSRIGHTS",
    );
    match s.timestamping {
        SocketTimestamping::Off => {}
        SocketTimestamping::Us => set(true, SOL_SOCKET, libc::SO_TIMESTAMP, 1, "timestamping"),
        SocketTimestamping::Ns => set(true, SOL_SOCKET, libc::SO_TIMESTAMPNS, 1, "timestamping"),
    }
    set(
        s.priority >= 0,
        SOL_SOCKET,
        libc::SO_PRIORITY,
        s.priority,
        "SO_PRIORITY",
    );
    if s.receive_buffer > 0 {
        check(
            fd_set_rcvbuf(fd, s.receive_buffer as usize, false).map(drop),
            "SO_RCVBUF/SO_RCVBUFFORCE",
        );
    }
    if s.send_buffer > 0 {
        check(
            fd_set_sndbuf(fd, s.send_buffer as usize, false).map(drop),
            "SO_SNDBUF/SO_SNDBUFFORCE",
        );
    }
    set(s.mark >= 0, SOL_SOCKET, libc::SO_MARK, s.mark, "SO_MARK");
    set(
        s.ip_tos >= 0,
        libc::IPPROTO_IP,
        libc::IP_TOS,
        s.ip_tos,
        "IP_TOS",
    );
    if s.ip_ttl >= 0 {
        check(
            socket_set_ttl(fd, family, s.ip_ttl),
            "IP_TTL/IPV6_UNICAST_HOPS",
        );
    }
    if let Some(name) = &s.tcp_congestion {
        check(
            setsockopt(&fd, sockopt::TcpCongestion, &OsString::from(name)),
            "TCP_CONGESTION",
        );
    }

    for (label, attr, direction) in [
        (&s.smack_ip_in, SmackAttr::Ipin, "input"),
        (&s.smack_ip_out, SmackAttr::Ipout, "output"),
    ] {
        if label.is_some()
            && let Err(e) = mac_smack_apply_fd(fd, attr, label.as_deref())
        {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to apply SMACK label for IP {direction}, ignoring"
            );
        }
    }
}

fn socket_apply_fifo_options(m: &Manager, u: UnitIdx, fd: BorrowedFd) {
    let s = m[u].socket();
    if s.pipe_size > 0
        && let Err(e) = fcntl(fd, FcntlArg::F_SETPIPE_SZ(s.pipe_size as i32))
    {
        log_unit_warning_errno!(m, u, e, "Setting pipe size failed, ignoring");
    }
    if s.smack.is_some()
        && let Err(e) = mac_smack_apply_fd(fd, SmackAttr::Access, s.smack.as_deref())
    {
        log_unit_error_errno!(m, u, e, "SMACK relabelling failed, ignoring");
    }
}

/// Runs `f` such that what it creates has exactly the given mode, minus the
/// umask we have. Returns what remains of the mode.
fn with_exact_mode<R>(mode: libc::mode_t, f: impl FnOnce() -> R) -> (R, libc::mode_t) {
    let guard = UmaskGuard::new(!mode & 0o777);
    let _strict = UmaskGuard::new((!mode | guard.saved()) & 0o777);
    (f(), mode & !guard.saved())
}

/// Whether what we opened is what we would have created.
fn is_like_created(st: &FileStat, mode: libc::mode_t) -> bool {
    st.st_mode & 0o777 == mode && st.st_uid == getuid().as_raw() && st.st_gid == getgid().as_raw()
}

fn is_type(st: &FileStat, types: &[SFlag]) -> bool {
    types.iter().any(|t| st.st_mode & libc::S_IFMT == t.bits())
}

const OPEN_FLAGS: OFlag = OFlag::O_CLOEXEC
    .union(OFlag::O_NOCTTY)
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_NOFOLLOW);

fn fifo_address_create(
    path: &str,
    directory_mode: libc::mode_t,
    socket_mode: libc::mode_t,
) -> Result<OwnedFd> {
    let _ = mkdir_parents_label(path, directory_mode);

    mac_selinux_create_file_prepare(path, libc::S_IFIFO, None)?;
    let (r, mode) = with_exact_mode(socket_mode, || {
        mkfifo(path, Mode::from_bits_truncate(socket_mode))
    });
    let fd = match r {
        Ok(()) | Err(Errno::EEXIST) => open(path, OPEN_FLAGS | OFlag::O_RDWR, Mode::empty()),
        Err(e) => Err(e),
    };
    mac_selinux_create_file_clear();
    let fd = fd?;
    let st = fstat(&fd)?;
    if !is_type(&st, &[SFlag::S_IFIFO]) || !is_like_created(&st, mode) {
        return Err(Errno::EEXIST);
    }
    Ok(fd)
}

/// For files in /proc and /sys, and character devices.
fn special_address_create(path: &str, writable: bool) -> Result<OwnedFd> {
    let access = if writable {
        OFlag::O_RDWR
    } else {
        OFlag::O_RDONLY
    };
    let fd = open(path, OPEN_FLAGS | access, Mode::empty())?;
    if !is_type(&fstat(&fd)?, &[SFlag::S_IFREG, SFlag::S_IFCHR]) {
        return Err(Errno::EEXIST);
    }
    Ok(fd)
}

fn usbffs_address_create_at(dfd: BorrowedFd, name: &std::ffi::CStr) -> Result<OwnedFd> {
    let fd = openat(dfd, name, OPEN_FLAGS | OFlag::O_RDWR, Mode::empty())?;
    if !is_type(&fstat(&fd)?, &[SFlag::S_IFREG]) {
        return Err(Errno::EEXIST);
    }
    Ok(fd)
}

fn mq_address_create(
    path: &str,
    mq_mode: libc::mode_t,
    maxmsg: i64,
    msgsize: i64,
) -> Result<OwnedFd> {
    let Ok(name) = CString::new(path) else {
        return Err(Errno::EINVAL);
    };
    let attr = (maxmsg > 0 && msgsize > 0).then(|| {
        // SAFETY: all zeroes is valid, and there are private members.
        let mut attr: libc::mq_attr = unsafe { std::mem::zeroed() };
        attr.mq_flags = libc::O_NONBLOCK as _;
        attr.mq_maxmsg = maxmsg as _;
        attr.mq_msgsize = msgsize as _;
        attr
    });
    let attr = attr.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);

    let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_CREAT;
    let (fd, mode) = with_exact_mode(mq_mode, || {
        // SAFETY: name and attributes outlive the call, and O_CREAT gets both of its arguments.
        let fd = Errno::result(unsafe { libc::mq_open(name.as_ptr(), flags, mq_mode, attr) });
        // SAFETY: the descriptor was opened just now, nobody else has it.
        fd.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
    });
    let fd = fd?;
    if !is_like_created(&fstat(&fd)?, mode) {
        return Err(Errno::EEXIST);
    }
    Ok(fd)
}

fn socket_symlink(m: &Manager, u: UnitIdx) {
    let s = m[u].socket();
    let Some(target) = socket_find_symlink_target(s) else {
        return;
    };
    for link in &s.symlinks {
        let _ = mkdir_parents_label(link, s.directory_mode);

        let mut r = symlink_idempotent(target, link, false);
        // RemoveOnStop= is destructive already, so replace what is there.
        if r == Err(Errno::EEXIST) && s.remove_on_stop && unlink(link.as_str()).is_ok() {
            r = symlink_idempotent(target, link, false);
        }
        if let Err(e) = r {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to create symlink {link} {} {target}, ignoring",
                glyph(Glyph::ArrowRight)
            );
        }
    }
}

fn usbffs_write_descs(m: &Manager, fd: BorrowedFd, service: UnitIdx) -> Result {
    let s = m[service].service();
    let (Some(descriptors), Some(strings)) = (&s.usb_function_descriptors, &s.usb_function_strings)
    else {
        return Err(Errno::EINVAL);
    };
    copy_file_fd(descriptors, fd, CopyFlags::empty())?;
    copy_file_fd(strings, fd, CopyFlags::empty())
}

/// Opens all endpoints except for the first one.
fn usbffs_dispatch_eps(dfd: BorrowedFd) -> Result<Vec<OwnedFd>> {
    readdir_all(dfd, RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT)?
        .iter()
        .filter(|de| de.name.as_c_str() != c"ep0")
        .map(|de| usbffs_address_create_at(dfd, &de.name))
        .collect()
}

/// The unit that handles connections. Without a connection to name it after,
/// an Accept=yes socket gets the instance `internal`.
pub fn socket_load_service_unit(
    m: &mut Manager,
    u: UnitIdx,
    cfd: Option<BorrowedFd>,
) -> Result<UnitIdx> {
    let s = m[u].socket();
    if let Some(service) = s.service {
        return Ok(service);
    }
    if !s.accept {
        return Err(Errno::ENODATA);
    }

    let prefix = unit_name_to_prefix(&m[u].id)?;
    let instance = match cfd {
        None => "internal".to_owned(),
        Some(cfd) => instance_from_socket(cfd, s.n_accepted).inspect_err(|e| {
            // E.g. ENOTCONN if we got a TCP RST. That is the end of this
            // connection, not of the socket unit.
            if errno_is_disconnect(*e) {
                log_unit_debug_errno_field!(
                    m, u, e,
                    "Got error {} on incoming socket, assuming aborted connection attempt, ignoring.",
                    strnull(errno_to_name(*e as i32))
                );
            }
        })?,
    };
    let name = unit_name_build(&prefix, Some(&instance), ".service")?;
    manager_load_unit(m, Some(&name), None).map_err(|e| e.errno())
}

fn socket_determine_selinux_label(m: &mut Manager, u: UnitIdx) -> Result<Option<String>> {
    let label = match socket_load_service_unit(m, u, None) {
        Ok(service) => service_determine_exec_selinux_label(m, service),
        Err(e) => Err(e),
    };
    match label {
        Ok(label) => Ok(Some(label)),
        Err(Errno::ENODATA) => Ok(None),
        Err(e) => Err(e),
    }
}

fn socket_address_listen_do(
    s: &Socket,
    address: &SocketAddress,
    selinux_label: Option<&str>,
) -> Result<OwnedFd> {
    socket_address_listen(
        address,
        &SocketListenOptions {
            flags: libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            backlog: s.backlog as i32,
            only: s.bind_ipv6_only,
            bind_to_device: s.bind_to_device.as_deref(),
            reuse_port: s.reuse_port,
            free_bind: s.free_bind,
            transparent: s.transparent,
            directory_mode: s.directory_mode,
            socket_mode: s.socket_mode,
            selinux_label,
            smack_label: s.smack.as_deref(),
            xattr_entrypoint: &s.xattr_entrypoint,
            xattr_listen: &s.xattr_listen,
        },
    )
}

/// Whether the socket has to be created by a process in the cgroup or network
/// namespace of the unit.
fn fork_needed(m: &Manager, u: UnitIdx, address: &SocketAddress) -> bool {
    m[u].cgroup()
        .nft_set_context
        .iter()
        .any(|set| set.source == NftSetSource::Cgroup)
        || (matches!(
            socket_address_family(address),
            libc::AF_INET | libc::AF_INET6
        ) && bpf_program_supported().is_ok())
        || exec_needs_network_namespace(m[u].exec())
}

/// Opens the namespaces that are configured by path, for whoever joins them
/// later.
fn open_namespace_paths(m: &Manager, u: UnitIdx) -> Result {
    let Some(shared) = m[u].exec_runtime.as_ref().and_then(|rt| rt.shared.as_ref()) else {
        return Ok(());
    };
    let c = m[u].exec();
    for (path, storage_socket, nsflag, name) in [
        (
            &c.user_namespace_path,
            &shared.userns_storage_socket,
            libc::CLONE_NEWUSER,
            "user",
        ),
        (
            &c.network_namespace_path,
            &shared.netns_storage_socket,
            libc::CLONE_NEWNET,
            "network",
        ),
        (
            &c.ipc_namespace_path,
            &shared.ipcns_storage_socket,
            libc::CLONE_NEWIPC,
            "IPC",
        ),
    ] {
        if let (Some(path), Some(storage_socket)) = (path, storage_socket) {
            open_shareable_ns_path(storage_socket, path, nsflag).map_err(|e| {
                log_unit_error_errno!(m, u, e, "Failed to open {name} namespace path {path}")
            })?;
        }
    }
    Ok(())
}

/// What the helper process does. Returns its exit status, failures are logged
/// here.
fn listen_in_child(
    m: &Manager,
    u: UnitIdx,
    address: &SocketAddress,
    label: Option<&str>,
    transport: BorrowedFd,
) -> i32 {
    let c = m[u].exec();
    if exec_needs_network_namespace(c)
        && let Some(shared) = m[u].exec_runtime.as_ref().and_then(|rt| rt.shared.as_ref())
        && let Some(storage_socket) = &shared.netns_storage_socket
    {
        if namespace_type_supported(NamespaceType::Net) {
            if let Err(e) = setup_shareable_ns(storage_socket, libc::CLONE_NEWNET) {
                log_unit_error_errno!(m, u, e, "Failed to join network namespace");
                return EXIT_NETWORK;
            }
        } else if c.network_namespace_path.is_some() {
            log_unit_error!(
                m,
                u,
                "Network namespace path configured but network namespaces not supported."
            );
            return EXIT_NETWORK;
        } else {
            log_unit_warning!(
                m,
                u,
                "PrivateNetwork=yes is configured, but the kernel does not support network namespaces, ignoring."
            );
        }
    }

    let printed = socket_address_print(address).ok();
    let printed = strna(printed.as_deref());
    let fd = match socket_address_listen_do(m[u].socket(), address, label) {
        Ok(fd) => fd,
        Err(e) => {
            log_unit_error_errno!(m, u, e, "Failed to create listening socket ({printed})");
            return EXIT_FAILURE;
        }
    };
    if let Err(e) = send_one_fd(transport, fd.as_fd(), 0) {
        log_unit_error_errno!(
            m,
            u,
            e,
            "Failed to send listening socket ({printed}) to parent"
        );
        return EXIT_FAILURE;
    }
    EXIT_SUCCESS
}

/// Creates the socket, with the help of a process in the cgroup and network
/// namespace of the unit if that matters. This way the kernel attributes it to
/// the unit, for BPF filters and the like.
fn socket_address_listen_in_cgroup(
    m: &mut Manager,
    u: UnitIdx,
    address: &SocketAddress,
    label: Option<&str>,
) -> Result<OwnedFd> {
    let printed = || strna(socket_address_print(address).ok().as_deref()).to_owned();

    if !fork_needed(m, u, address) {
        return socket_address_listen_do(m[u].socket(), address, label).map_err(|e| {
            log_unit_error_errno!(m, u, e, "Failed to create listening socket ({})", printed())
        });
    }

    unit_setup_exec_runtime(m, u)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to acquire runtime"))?;
    open_namespace_paths(m, u)?;

    let (receiver, sender) =
        socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0).map_err(|e| {
            log_unit_error_errno!(m, u, e, "Failed to create communication channel")
        })?;
    let Some(pid) = unit_fork_helper_process(m, u, "(sd-listen)", true)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to fork off listener stub process"))?
    else {
        drop(receiver);
        exit_child(listen_in_child(m, u, address, label, sender.as_fd()));
    };

    drop(sender);
    let fd = receive_one_fd(receiver.as_fd(), 0);
    // This does not take long, so we can as well block.
    pidref_wait_for_terminate_and_check(Some("(sd-listen)"), &pid, WaitFlags::LOG_ABNORMAL)?;
    fd.map_err(|e| {
        log_unit_error_errno!(
            m,
            u,
            e,
            "Failed to receive listening socket ({})",
            printed()
        )
    })
}

fn socket_open_fds(m: &mut Manager, u: UnitIdx) -> Result {
    // What was opened already is closed again after a failure.
    try_open_fds(m, u).inspect_err(|_| socket_close_fds(m, u))
}

fn try_open_fds(m: &mut Manager, u: UnitIdx) -> Result {
    let mut label = None;

    for i in 0..m[u].socket().ports.len() {
        let s = m[u].socket();
        let p = &s.ports[i];
        if p.fd.is_some() {
            continue;
        }
        let path = p.path().to_owned();

        let fd = match p.kind {
            SocketType::Socket => {
                if label.is_none() {
                    label = Some(socket_determine_selinux_label(m, u).map_err(|e| {
                        log_unit_error_errno!(m, u, e, "Failed to determine SELinux label")
                    })?);
                }

                let s = m[u].socket_mut();
                let protocol = s.socket_protocol;
                let address = s.ports[i].address.as_mut().ok_or(Errno::EINVAL)?;
                if matches!(
                    (address.socket_type, protocol),
                    (libc::SOCK_STREAM, libc::IPPROTO_SCTP | libc::IPPROTO_MPTCP)
                        | (libc::SOCK_SEQPACKET, libc::IPPROTO_SCTP)
                        | (libc::SOCK_DGRAM, libc::IPPROTO_UDPLITE)
                ) {
                    address.protocol = protocol;
                }

                let address = address.clone();
                let fd = socket_address_listen_in_cgroup(
                    m,
                    u,
                    &address,
                    label.as_ref().and_then(|l| l.as_deref()),
                )?;
                socket_apply_socket_options(m, u, socket_address_family(&address), fd.as_fd());
                socket_symlink(m, u);
                fd
            }
            SocketType::Special => special_address_create(&path, s.writable).map_err(|e| {
                log_unit_error_errno!(m, u, e, "Failed to open special file '{path}'")
            })?,
            SocketType::Fifo => {
                let fd = fifo_address_create(&path, s.directory_mode, s.socket_mode)
                    .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to open FIFO '{path}'"))?;
                socket_apply_fifo_options(m, u, fd.as_fd());
                socket_symlink(m, u);
                fd
            }
            SocketType::Mqueue => {
                mq_address_create(&path, s.socket_mode, s.mq_maxmsg, s.mq_msgsize).map_err(|e| {
                    log_unit_error_errno!(m, u, e, "Failed to open message queue '{path}'")
                })?
            }
            SocketType::UsbFunction => {
                let service = s.service.ok_or(Errno::ENOENT)?;
                let dfd = open(
                    path.as_str(),
                    OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| {
                    log_unit_error_errno!(m, u, e, "Failed to open USB FunctionFS dir '{path}'")
                })?;
                let fd = usbffs_address_create_at(dfd.as_fd(), c"ep0").map_err(|e| {
                    log_unit_error_errno!(m, u, e, "Failed to open USB FunctionFS ep0")
                })?;
                usbffs_write_descs(m, fd.as_fd(), service).map_err(|e| {
                    log_unit_error_errno!(m, u, e, "Failed to write to USB FunctionFS ep0")
                })?;
                let eps = usbffs_dispatch_eps(dfd.as_fd()).map_err(|e| {
                    log_unit_error_errno!(m, u, e, "Failed to dispatch USB FunctionFS eps")
                })?;
                m[u].socket_mut().ports[i].auxiliary_fds = eps;
                fd
            }
        };
        m[u].socket_mut().ports[i].fd = Some(fd);
    }
    Ok(())
}

fn socket_unwatch_fds(m: &mut Manager, u: UnitIdx) {
    for i in 0..m[u].socket().ports.len() {
        let p = &m[u].socket().ports[i];
        if p.fd.is_some()
            && let Some(source) = p.event_source
            && let Err(e) = m.event.set_enabled(source, Enabled::Off)
        {
            log_unit_debug_errno!(m, u, e, "Failed to disable event source");
        }
    }
}

fn socket_watch_fds(m: &mut Manager, u: UnitIdx) -> Result {
    for i in 0..m[u].socket().ports.len() {
        if let Err(e) = socket_watch_port(m, u, i) {
            log_unit_warning_errno!(m, u, e, "Failed to watch listening fds");
            socket_unwatch_fds(m, u);
            return Err(e);
        }
    }
    Ok(())
}

fn socket_watch_port(m: &mut Manager, u: UnitIdx, i: usize) -> Result {
    let s = m[u].socket();
    let (p, limit) = (&s.ports[i], s.poll_limit);
    let Some(fd) = &p.fd else { return Ok(()) };

    let source = if let Some(source) = p.event_source {
        m.event.set_enabled(source, Enabled::On)?;
        source
    } else {
        let fd = fd.as_raw_fd();
        let source = m.event.add_io(
            fd,
            libc::EPOLLIN as u32,
            Rc::new(move |m: &mut Manager, source, fired| {
                if let Fired::Io { fd, revents } = fired {
                    socket_dispatch_io(m, u, source, fd, revents);
                }
                Ok(())
            }),
        )?;
        m.event.set_description(source, "socket-port-io");
        m[u].socket_mut().ports[i].event_source = Some(source);
        source
    };

    if let Err(e) = m.event.set_ratelimit(source, limit.interval, limit.burst) {
        log_unit_debug_errno!(
            m,
            u,
            e,
            "Failed to set poll limit on I/O event source, ignoring"
        );
    }
    Ok(())
}

fn socket_set_state(m: &mut Manager, u: UnitIdx, state: SocketState) {
    use SocketState as S;
    let old_state = m[u].socket().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].socket_mut().state = state;

    if !state_with_process(state) && state != S::Deferred {
        drop_timer(m, u);
    }
    if !state_with_process(state) {
        socket_unwatch_control_pid(m, u);
        m[u].socket_mut().clear_control_command();
    }
    if state != S::Listening {
        socket_unwatch_fds(m, u);
    }
    if !matches!(
        state,
        S::StartOpen
            | S::StartChown
            | S::StartPost
            | S::Listening
            | S::Deferred
            | S::Running
            | S::StopPre
            | S::StopPreSigterm
            | S::StopPreSigkill
    ) {
        socket_close_fds(m, u);
    }
    if state != S::Deferred {
        unit_remove_from_stop_notify_queue(m, u);
    }

    if old_state != state {
        log_unit_debug!(m, u, "Changed {old_state} -> {state}");
    }
    unit_notify(
        m,
        u,
        state_translation(old_state),
        state_translation(state),
        true,
    );
}

fn socket_coldplug_timeout(m: &Manager, u: UnitIdx) -> Usec {
    let s = m[u].socket();
    let timeout = if s.deserialized_state == SocketState::Cleaning {
        m[u].exec().timeout_clean_usec
    } else {
        s.timeout_usec
    };
    usec_add(m[u].state_change_timestamp.monotonic, timeout)
}

fn socket_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    use SocketState as S;
    let s = m[u].socket_mut();
    debug_assert_eq!(
        s.state,
        S::Dead,
        "coldplug of a socket that has a state already"
    );
    if s.deserialized_state == s.state {
        return Ok(());
    }

    // socket_enter_running() figures out whether to defer. This way we do not
    // have to care about DeferTrigger= and Accept= having changed.
    if s.deserialized_state == S::Deferred {
        s.deserialized_state = S::Listening;
    }
    let state = s.deserialized_state;

    if state_with_process(state) {
        if pidref_is_set(&s.control_pid) && pidref_is_unwaited(&s.control_pid) == Ok(true) {
            let pid = s.control_pid.take();
            let r = unit_watch_pidref(m, u, &pid, false);
            m[u].socket_mut().control_pid = pid;
            r?;
        }
        socket_arm_timer(m, u, false, socket_coldplug_timeout(m, u))?;
    }

    if matches!(
        state,
        S::StartOpen | S::StartChown | S::StartPost | S::Listening | S::Running
    ) {
        // Opening what is missing would leave the sockets with the wrong
        // owner, as that takes going through StartChown. So only warn.
        let ports = &m[u].socket().ports;
        if ports.iter().all(|p| p.fd.is_none()) {
            log_unit_warning!(
                m,
                u,
                "Unit configuration changed while unit was running, \
                 and no socket file descriptors are open. \
                 Unit not functional until restarted."
            );
        } else if ports.iter().any(|p| p.fd.is_none()) {
            log_unit_warning!(
                m,
                u,
                "Unit configuration changed while unit was running, \
                 and some socket file descriptors have not been opened yet. \
                 Unit not fully functional until restarted."
            );
        }
    }

    if state == S::Listening {
        socket_watch_fds(m, u)?;
    }
    if !matches!(state, S::Dead | S::Failed | S::Cleaning) {
        let _ = unit_setup_exec_runtime(m, u);
    }
    socket_set_state(m, u, state);
    Ok(())
}

/// Runs `control_command` as `control_pid`.
fn socket_spawn(m: &mut Manager, u: UnitIdx) -> Result {
    unit_prepare_exec(m, u)?;
    socket_arm_timer(m, u, true, m[u].socket().timeout_usec)?;

    let mut params = ExecParameters {
        flags: ExecFlags::APPLY_SANDBOXING | ExecFlags::APPLY_CHROOT | ExecFlags::APPLY_TTY_STDIN,
        ..Default::default()
    };
    unit_set_exec_params(m, u, &mut params)?;

    let s = m[u].socket();
    // ExecStartPre= never gets any, as nothing is open at that time.
    if s.pass_fds_to_exec {
        params.fds = socket_collect_fds(s);
        params.n_socket_fds = params.fds.len();
        params.fd_names = vec![socket_fdname(m, u); params.n_socket_fds];
    }

    let mut command = s.current_command().ok_or(Errno::EINVAL)?.clone();
    let pid = exec_spawn(m, u, &mut command, &params)?;
    if let Some(c) = m[u].socket_mut().current_command_mut() {
        c.exec_status = command.exec_status;
    }
    unit_watch_pidref(m, u, &pid, true)?;
    m[u].socket_mut().control_pid = pid;
    Ok(())
}

/// Changes the owner of the inodes from a child process, as looking up user
/// names from PID 1 could deadlock.
fn socket_chown(m: &mut Manager, u: UnitIdx) -> Result {
    socket_arm_timer(m, u, true, m[u].socket().timeout_usec)?;
    let Some(pid) = unit_fork_helper_process(m, u, "(sd-chown)", true)? else {
        exit_child(chown_in_child(m, u));
    };
    unit_watch_pidref(m, u, &pid, true)?;
    m[u].socket_mut().control_pid = pid;
    Ok(())
}

/// Returns the exit status, failures are logged here.
fn chown_in_child(m: &Manager, u: UnitIdx) -> i32 {
    let s = m[u].socket();
    let (mut uid, mut gid) = (None, None);

    if let Some(user) = s.user.as_deref().filter(|n| !n.is_empty()) {
        match get_user_creds_ids(user, UserCredsFlags::empty()) {
            Ok((_, id, group)) => {
                (uid, gid) = (Some(Uid::from_raw(id)), Some(Gid::from_raw(group)))
            }
            Err(e) => {
                log_unit_error_errno_field!(
                    m,
                    u,
                    e,
                    "Failed to resolve user '{user}': {}",
                    strerror_user(e)
                );
                return EXIT_USER;
            }
        }
    }
    if let Some(group) = s.group.as_deref().filter(|n| !n.is_empty()) {
        match get_group_creds(group, UserCredsFlags::empty()) {
            Ok((_, id)) => gid = Some(Gid::from_raw(id)),
            Err(e) => {
                log_unit_error_errno_field!(
                    m,
                    u,
                    e,
                    "Failed to resolve group '{group}': {}",
                    strerror_group(e)
                );
                return EXIT_GROUP;
            }
        }
    }

    for p in &s.ports {
        let path = match (p.kind, &p.fd) {
            (SocketType::Socket, _) => p.socket_path(),
            (SocketType::Fifo, _) => p.path.as_deref(),
            // By descriptor, as /dev/mqueue may not be mounted.
            (SocketType::Mqueue, Some(fd)) => {
                if let Err(e) = fchown(fd, uid, gid) {
                    log_unit_error_errno!(m, u, e, "Failed to fchown()");
                    return EXIT_CHOWN;
                }
                None
            }
            _ => None,
        };
        if let Some(path) = path
            && let Err(e) = chown(path, uid, gid)
        {
            log_unit_error_errno!(m, u, e, "Failed to chown()");
            return EXIT_CHOWN;
        }
    }
    EXIT_SUCCESS
}

fn socket_enter_dead(m: &mut Manager, u: UnitIdx, f: SocketResult) {
    let s = m[u].socket_mut();
    if s.result == SocketResult::Success
        || matches!(
            f,
            SocketResult::FailureServiceStartLimitHit | SocketResult::FailureStartLimitHit
        )
    {
        s.result = f;
    }
    let result = s.result;

    let state = if result == SocketResult::Success {
        unit_log_success(m, u);
        SocketState::Dead
    } else {
        unit_log_failure(m, u, result.as_str());
        SocketState::Failed
    };
    let _ = unit_warn_leftover_processes(m, u, false);
    socket_set_state(m, u, state);

    let runtime = m[u].exec_runtime.take();
    exec_runtime_destroy(m, runtime);
    unit_destroy_runtime_data(m, u, true);
    unit_unref_uid_gid(m, u, true);
}

fn socket_enter_stop_post(m: &mut Manager, u: UnitIdx, f: SocketResult) {
    m[u].socket_mut().note_result(f);
    socket_unwatch_control_pid(m, u);

    if !m[u]
        .socket_mut()
        .set_control_command(SocketExecCommand::StopPost)
    {
        return socket_enter_signal(m, u, SocketState::FinalSigterm, SocketResult::Success);
    }
    if let Err(e) = socket_spawn(m, u) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'stop-post' task");
        return socket_enter_signal(
            m,
            u,
            SocketState::FinalSigterm,
            SocketResult::FailureResources,
        );
    }
    socket_set_state(m, u, SocketState::StopPost);
}

fn state_to_kill_operation(m: &Manager, u: UnitIdx, state: SocketState) -> KillOperation {
    match state {
        SocketState::StopPreSigterm
            if m[u]
                .job
                .is_some_and(|j| m[j].job_type() == JobType::Restart) =>
        {
            KillOperation::Restart
        }
        SocketState::StopPreSigterm | SocketState::FinalSigterm => KillOperation::Terminate,
        _ => KillOperation::Kill,
    }
}

fn socket_enter_signal(m: &mut Manager, u: UnitIdx, state: SocketState, f: SocketResult) {
    use SocketState as S;
    m[u].socket_mut().note_result(f);

    let r = match unit_kill_context(m, u, state_to_kill_operation(m, u, state)) {
        Err(e) => Err(log_unit_warning_errno!(m, u, e, "Failed to kill processes")),
        Ok(true) => socket_arm_timer(m, u, true, m[u].socket().timeout_usec)
            .map(|()| true)
            .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to install timer")),
        Ok(false) => Ok(false),
    };
    match (r, state) {
        (Ok(true), _) => socket_set_state(m, u, state),
        // There is nothing to wait for.
        (Ok(false), S::StopPreSigterm) => {
            socket_enter_signal(m, u, S::StopPreSigkill, SocketResult::Success)
        }
        (Ok(false), S::StopPreSigkill) => socket_enter_stop_post(m, u, SocketResult::Success),
        (Ok(false), S::FinalSigterm) => {
            socket_enter_signal(m, u, S::FinalSigkill, SocketResult::Success)
        }
        (Ok(false), _) => socket_enter_dead(m, u, SocketResult::Success),
        (Err(_), S::StopPreSigterm | S::StopPreSigkill) => {
            socket_enter_stop_post(m, u, SocketResult::FailureResources);
        }
        (Err(_), _) => socket_enter_dead(m, u, SocketResult::FailureResources),
    }
}

fn socket_enter_stop_pre(m: &mut Manager, u: UnitIdx, f: SocketResult) {
    m[u].socket_mut().note_result(f);
    socket_unwatch_control_pid(m, u);

    if !m[u]
        .socket_mut()
        .set_control_command(SocketExecCommand::StopPre)
    {
        return socket_enter_stop_post(m, u, SocketResult::Success);
    }
    if let Err(e) = socket_spawn(m, u) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'stop-pre' task");
        return socket_enter_stop_post(m, u, SocketResult::FailureResources);
    }
    socket_set_state(m, u, SocketState::StopPre);
}

/// Drops all incoming traffic, be it data or connections, so that the socket
/// is not busy anymore.
fn flush_ports(s: &Socket) {
    for p in &s.ports {
        let Some(fd) = &p.fd else { continue };
        if p.kind == SocketType::Mqueue {
            let _ = flush_mqueue(fd.as_fd());
        } else {
            let _ = flush_accept(fd.as_fd());
            let _ = flush_fd(fd.as_fd());
        }
    }
}

fn socket_enter_listening(m: &mut Manager, u: UnitIdx) {
    let s = m[u].socket();
    if !s.accept && s.flush_pending {
        log_unit_debug!(m, u, "Flushing socket before listening.");
        flush_ports(s);
    }

    if let Err(e) = socket_watch_fds(m, u) {
        log_unit_warning_errno!(m, u, e, "Failed to watch sockets");
        return socket_enter_stop_pre(m, u, SocketResult::FailureResources);
    }
    socket_set_state(m, u, SocketState::Listening);
}

fn socket_enter_start_post(m: &mut Manager, u: UnitIdx) {
    socket_unwatch_control_pid(m, u);

    if !m[u]
        .socket_mut()
        .set_control_command(SocketExecCommand::StartPost)
    {
        return socket_enter_listening(m, u);
    }
    if let Err(e) = socket_spawn(m, u) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'start-post' task");
        return socket_enter_stop_pre(m, u, SocketResult::FailureResources);
    }
    socket_set_state(m, u, SocketState::StartPost);
}

fn socket_enter_start_chown(m: &mut Manager, u: UnitIdx) {
    let s = m[u].socket();
    debug_assert_eq!(
        s.state,
        SocketState::StartOpen,
        "the sockets are not open yet"
    );
    if isempty(s.user.as_deref()) && isempty(s.group.as_deref()) {
        return socket_enter_start_post(m, u);
    }

    socket_unwatch_control_pid(m, u);
    let s = m[u].socket_mut();
    s.control_command_id = Some(SocketExecCommand::StartChown);
    s.control_command = None;
    if let Err(e) = socket_chown(m, u) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'start-chown' task");
        return socket_enter_stop_pre(m, u, SocketResult::FailureResources);
    }
    socket_set_state(m, u, SocketState::StartChown);
}

fn socket_enter_start_open(m: &mut Manager, u: UnitIdx) {
    debug_assert!(
        matches!(
            m[u].socket().state,
            SocketState::Dead | SocketState::Failed | SocketState::StartPre
        ),
        "opening a socket that is {}",
        m[u].socket().state
    );

    // Without this intermediate state a unit that failed before and fails to
    // open its sockets would not change its state, and not trigger OnFailure=.
    // https://github.com/systemd/systemd/issues/35635
    socket_set_state(m, u, SocketState::StartOpen);

    if let Err(e) = socket_open_fds(m, u) {
        log_unit_error_errno!(m, u, e, "Failed to listen on sockets");
        return socket_enter_stop_pre(m, u, SocketResult::FailureResources);
    }
    socket_enter_start_chown(m, u);
}

fn socket_enter_start_pre(m: &mut Manager, u: UnitIdx) {
    socket_unwatch_control_pid(m, u);
    let _ = unit_warn_leftover_processes(m, u, true);

    if !m[u]
        .socket_mut()
        .set_control_command(SocketExecCommand::StartPre)
    {
        return socket_enter_start_open(m, u);
    }
    if let Err(e) = socket_spawn(m, u) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'start-pre' task");
        return socket_enter_dead(m, u, SocketResult::FailureResources);
    }
    socket_set_state(m, u, SocketState::StartPre);
}

fn socket_may_defer(m: &Manager, u: UnitIdx) -> bool {
    match m[u].socket().defer_trigger {
        SocketDeferTrigger::No => false,
        SocketDeferTrigger::Yes => !m.jobs.is_empty(),
        SocketDeferTrigger::Patient => true,
    }
}

/// Another unit stopped, so try once more. Returns true if there is nothing
/// left to wait for.
fn socket_stop_notify(m: &mut Manager, u: UnitIdx) -> bool {
    debug_assert_eq!(
        m[u].socket().state,
        SocketState::Deferred,
        "only a deferred socket waits for units to stop"
    );

    match m[u]
        .socket()
        .service
        .map(|service| manager_add_job(m, JobType::Start, service, JobMode::Lenient))
    {
        Some(Ok(_)) => {
            socket_set_state(m, u, SocketState::Running);
            return true;
        }
        Some(Err(e)) if e.has_name(sd_bus::names::BUS_ERROR_TRANSACTION_IS_DESTRUCTIVE) => {
            // Not socket_may_defer(): a reload may have changed DeferTrigger= to no since.
            if m[u].socket().defer_trigger == SocketDeferTrigger::Patient || !m.jobs.is_empty() {
                return false;
            }
            log_unit_warning_errno_field!(
                m,
                u,
                e,
                "Service conflicts with active units even after all jobs have completed, giving up."
            );
        }
        Some(Err(e)) => {
            log_unit_warning_errno_field!(
                m,
                u,
                e,
                "Failed to queue service startup job: {}",
                e.bus_error_message()
            );
        }
        None => log_unit_warning!(m, u, "Service to activate vanished, refusing activation."),
    }
    socket_enter_stop_pre(m, u, SocketResult::FailureResources);
    true
}

/// Units that conflict with the service are still active, and there are jobs
/// that may change that. So wait for units to stop instead of for traffic,
/// until there are no jobs left or DeferTriggerMaxSec= is over.
fn socket_enter_deferred(m: &mut Manager, u: UnitIdx) {
    debug_assert!(socket_may_defer(m, u), "the socket has nothing to wait for");

    if let Err(e) = socket_arm_timer(m, u, true, m[u].socket().defer_trigger_max_usec) {
        log_unit_warning_errno!(m, u, e, "Failed to install timer");
        return socket_enter_stop_pre(m, u, SocketResult::FailureResources);
    }
    unit_add_to_stop_notify_queue(m, u);
    socket_set_state(m, u, SocketState::Deferred);
}

fn socket_enter_running(m: &mut Manager, u: UnitIdx, cfd: Option<OwnedFd>) {
    if unit_stop_pending(m, u) {
        log_unit_debug!(
            m,
            u,
            "Suppressing connection request since unit stop is scheduled."
        );
        if cfd.is_some() {
            m[u].socket_mut().n_refused += 1;
        } else {
            flush_ports(m[u].socket());
        }
        return;
    }

    if m[u].socket().state == SocketState::Deferred {
        debug_assert!(
            cfd.is_none(),
            "a connection for a socket that does not listen"
        );
        return;
    }

    if !m[u].socket_mut().trigger_limit.below() {
        log_unit_warning!(m, u, "Trigger limit hit, refusing further activation.");
        socket_enter_stop_pre(m, u, SocketResult::FailureTriggerLimitHit);
        m[u].socket_mut().n_refused += 1;
        return;
    }

    let r = match cfd {
        None => socket_start_service(m, u),
        Some(cfd) => socket_start_instance(m, u, cfd),
    };
    if r.is_err() {
        socket_enter_stop_pre(m, u, SocketResult::FailureResources);
    }
}

fn log_queue_error(m: &Manager, u: UnitIdx, e: &sd_bus::Error) -> Errno {
    log_unit_warning_errno_field!(
        m,
        u,
        e,
        "Failed to queue service startup job: {}",
        e.bus_error_message()
    );
    e.errno()
}

/// The Accept=no case. Failures are logged here.
fn socket_start_service(m: &mut Manager, u: UnitIdx) -> Result {
    let triggered = m.unit_dependencies(u, UnitDependencyAtom::TRIGGERS);
    if !triggered
        .into_iter()
        .any(|other| unit_active_or_pending(m, other))
    {
        let Some(service) = m[u].socket().service else {
            log_unit_warning!(m, u, "Service to activate vanished, refusing activation.");
            return Err(Errno::ENOENT);
        };

        let deferrable = m[u].socket().defer_trigger != SocketDeferTrigger::No;
        let mode = if deferrable {
            JobMode::Lenient
        } else {
            JobMode::Replace
        };
        if let Err(e) = manager_add_job(m, JobType::Start, service, mode) {
            // Other errors are about the transaction itself, most likely wrong
            // dependencies, for which waiting does not help.
            if deferrable
                && e.has_name(sd_bus::names::BUS_ERROR_TRANSACTION_IS_DESTRUCTIVE)
                && socket_may_defer(m, u)
            {
                socket_enter_deferred(m, u);
                return Ok(());
            }
            return Err(log_queue_error(m, u, &e));
        }
    }
    socket_set_state(m, u, SocketState::Running);
    Ok(())
}

/// The Accept=yes case. An error is the end of the socket unit, unlike a
/// connection that is refused or gone already. Failures are logged here.
fn socket_start_instance(m: &mut Manager, u: UnitIdx, cfd: OwnedFd) -> Result {
    let s = m[u].socket_mut();
    if s.n_connections >= s.max_connections {
        s.n_refused += 1;
        let n = s.n_connections;
        log_unit_warning!(
            m,
            u,
            "Too many incoming connections ({n}), dropping connection."
        );
        return Ok(());
    }

    let max_per_source = s.max_connections_per_source;
    let mut peer = None;
    if max_per_source > 0 {
        peer = match socket_acquire_peer(m, u, cfd.as_raw_fd()) {
            Err(e) if errno_is_disconnect(e) => return Ok(()),
            r => r?,
        };
        if let Some(p) = &peer
            && Rc::strong_count(p) > max_per_source as usize
        {
            let source = match p.key {
                SocketPeerKey::Unix(uid) => Some(format!("UID {uid}")),
                _ => sockaddr_pretty(&p.peer, true, false).ok(),
            };
            log_unit_warning!(
                m,
                u,
                "Too many incoming connections ({}) from source {}, dropping connection.",
                Rc::strong_count(p),
                strnull(source.as_deref())
            );
            m[u].socket_mut().n_refused += 1;
            return Ok(());
        }
    }

    let load_failed = |m: &Manager, e: Errno| {
        Err(log_unit_warning_errno!(
            m,
            u,
            e,
            "Failed to load connection service unit"
        ))
    };
    let service = match socket_load_service_unit(m, u, Some(cfd.as_fd())) {
        Ok(service) => service,
        Err(e) if errno_is_disconnect(e) => return Ok(()),
        Err(e) => return load_failed(m, e),
    };
    if m[service].load_state.is_error() {
        return load_failed(m, m[service].load_error.unwrap_or(Errno::EINVAL));
    }
    if m[service].load_state == UnitLoadState::Masked {
        log_unit_warning!(m, u, "Connection service unit is masked, refusing.");
        return Err(Errno::ERFKILL);
    }

    let s = m[u].socket_mut();
    s.n_accepted += 1;
    let from_net = s.selinux_context_from_net;
    match service_set_socket_fd(m, service, cfd, u, peer, from_net) {
        Ok(()) => {}
        Err(e) if errno_is_disconnect(e) => return Ok(()),
        Err(e) => {
            return Err(log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to set socket on service"
            ));
        }
    }
    m[u].socket_mut().n_connections += 1;

    if let Err(e) = manager_add_job(m, JobType::Start, service, JobMode::Replace) {
        // The service still exists, but shall not keep the connection.
        service_release_socket_fd(m, service);
        return Err(log_queue_error(m, u, &e));
    }

    // The counters changed.
    unit_add_to_dbus_queue(m, u);
    Ok(())
}

fn socket_run_next(m: &mut Manager, u: UnitIdx) {
    socket_unwatch_control_pid(m, u);
    let s = m[u].socket_mut();
    s.control_command = s.control_command.map(|i| i + 1);

    if let Err(e) = socket_spawn(m, u) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn next task");
        let f = SocketResult::FailureResources;
        match m[u].socket().state {
            SocketState::StartPost => socket_enter_stop_pre(m, u, f),
            SocketState::StopPost => socket_enter_dead(m, u, f),
            _ => socket_enter_signal(m, u, SocketState::FinalSigterm, f),
        }
    }
}

fn socket_start(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert!(
        matches!(m[u].socket().state, SocketState::Dead | SocketState::Failed),
        "start of a socket that is {}",
        m[u].socket().state
    );

    unit_acquire_invocation_id(m, u)?;
    let s = m[u].socket_mut();
    s.result = SocketResult::Success;
    exec_command_reset_status_list_array(&mut s.exec_command);
    if let Some(runtime) = &mut m[u].cgroup_runtime {
        runtime.reset_accounting = true;
    }
    socket_enter_start_pre(m, u);
    Ok(true)
}

fn socket_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    use SocketState as S;
    match m[u].socket().state {
        S::StopPre
        | S::StopPreSigterm
        | S::StopPreSigkill
        | S::StopPost
        | S::FinalSigterm
        | S::FinalSigkill => Ok(false),
        // Something may be running, go directly to killing it.
        S::StartPre | S::StartOpen | S::StartChown | S::StartPost => {
            socket_enter_signal(m, u, S::StopPreSigterm, SocketResult::Success);
            Err(Errno::EAGAIN)
        }
        S::Cleaning => {
            socket_enter_signal(m, u, S::FinalSigkill, SocketResult::Success);
            Ok(false)
        }
        S::Listening | S::Deferred | S::Running | S::Dead | S::Failed => {
            socket_enter_stop_pre(m, u, SocketResult::Success);
            Ok(true)
        }
    }
}

fn socket_serialize(m: &mut Manager, u: UnitIdx, f: &mut String, fds: &mut FdSet) -> Result {
    let s = m[u].socket();
    let _ = serialize_item(f, "state", s.state.as_str());
    let _ = serialize_item(f, "result", s.result.as_str());
    let _ = serialize_item_format(f, "n-accepted", s.n_accepted);
    let _ = serialize_item_format(f, "n-refused", s.n_refused);
    let _ = serialize_pidref(f, fds, "control-pid", &s.control_pid);
    if let Some(id) = s.control_command_id {
        let _ = serialize_item(f, "control-command", id.as_str());
    }

    for p in &s.ports {
        let Some(fd) = &p.fd else { continue };
        let copy = fds
            .put_dup(fd.as_fd())
            .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to serialize socket fd"))?;
        let _ = match (p.kind, &p.address) {
            (SocketType::Socket, None) => continue,
            (SocketType::Socket, Some(address)) => {
                let t = socket_address_print(address).map_err(|e| {
                    log_unit_error_errno!(m, u, e, "Failed to format socket address")
                })?;
                if socket_address_family(address) == libc::AF_NETLINK {
                    serialize_item_format(f, "netlink", format_args!("{copy} {t}"))
                } else {
                    serialize_item_format(
                        f,
                        "socket",
                        format_args!("{copy} {} {t}", address.socket_type),
                    )
                }
            }
            (kind, _) => {
                let key = path_port_keys()
                    .iter()
                    .find(|(_, k)| *k == kind)
                    .map_or("fifo", |(key, _)| key);
                serialize_item_format(f, key, format_args!("{copy} {}", p.path()))
            }
        };
    }

    let _ = serialize_ratelimit(f, "trigger-ratelimit", &s.trigger_limit);
    Ok(())
}

/// The keys under which descriptors of all but sockets are serialized.
const fn path_port_keys() -> &'static [(&'static str, SocketType)] {
    &[
        ("fifo", SocketType::Fifo),
        ("special", SocketType::Special),
        ("mqueue", SocketType::Mqueue),
        ("ffs", SocketType::UsbFunction),
    ]
}

/// Hands the descriptor to the first matching port that has none. Without one
/// it stays in the set, and is closed with that.
fn claim_fd(
    s: &mut Socket,
    fds: &mut FdSet,
    fd: RawFd,
    matches: impl Fn(&SocketPort) -> bool,
) -> bool {
    let Some(p) = s.ports.iter_mut().find(|p| p.fd.is_none() && matches(p)) else {
        return false;
    };
    p.fd = fds.remove(fd).ok();
    true
}

/// Splits off the first word. The rest is empty if there is nothing more.
fn split_word(value: &str) -> Option<(String, &str)> {
    let mut p = Some(value);
    let word = extract_first_word(&mut p, None, ExtractFlags::empty())
        .ok()
        .flatten()?;
    Some((word, p.unwrap_or_default()))
}

fn deserialize_port(m: &mut Manager, u: UnitIdx, key: &str, value: &str, fds: &mut FdSet) {
    // What the messages call it.
    let what = match key {
        "netlink" => "socket value",
        "socket" => "socket fd",
        _ => &format!("{key} value"),
    };
    let Some((fdv, rest)) = split_word(value) else {
        let from = if key == "socket" { " from value" } else { "" };
        log_unit_debug!(m, u, "Failed to parse {what}{from}: {value}");
        return;
    };
    let Some(fd) = parse_fd(&fdv).ok().filter(|fd| fds.contains(*fd)) else {
        log_unit_debug!(m, u, "Invalid {what}: {fdv}");
        return;
    };

    let s = m[u].socket_mut();
    let (found, name, value) = match key {
        "socket" => {
            let Some((typev, address)) = split_word(rest) else {
                log_unit_debug!(m, u, "Failed to parse socket type from value: {rest}");
                return;
            };
            let Some(socket_type) = safe_atoi(&typev).ok().filter(|t| *t >= 0) else {
                log_unit_debug!(m, u, "Invalid socket type: {typev}");
                return;
            };
            let is = |p: &SocketPort| {
                p.address
                    .as_ref()
                    .is_some_and(|a| socket_address_is(a, address, socket_type))
            };
            (
                claim_fd(s, fds, fd, is),
                strnull(socket_address_type_to_string(socket_type)),
                address,
            )
        }
        "netlink" => {
            let is = |p: &SocketPort| {
                p.address
                    .as_ref()
                    .is_some_and(|a| socket_address_is_netlink(a, rest))
            };
            (claim_fd(s, fds, fd, is), key, rest)
        }
        _ => {
            let kind = path_port_keys()
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, kind)| *kind);
            let is = |p: &SocketPort| {
                Some(p.kind) == kind
                    && match p.kind {
                        SocketType::Mqueue => p.path() == rest,
                        _ => path_equal_or_inode_same(p.path(), rest, 0),
                    }
            };
            (claim_fd(s, fds, fd, is), key, rest)
        }
    };
    if !found {
        log_unit_debug!(m, u, "No matching {name} socket found: {value}");
    }
}

fn socket_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    fds: &mut FdSet,
) -> Result {
    match key {
        "state" => match SocketState::from_string(value) {
            Some(state) => m[u].socket_mut().deserialized_state = state,
            None => log_unit_debug!(m, u, "Failed to parse state value: {value}"),
        },
        "result" => match SocketResult::from_string(value) {
            None => log_unit_debug!(m, u, "Failed to parse result value: {value}"),
            Some(SocketResult::Success) => {}
            Some(f) => m[u].socket_mut().result = f,
        },
        "n-accepted" => match safe_atou(value) {
            Ok(k) => m[u].socket_mut().n_accepted += k,
            Err(_) => log_unit_debug!(m, u, "Failed to parse n-accepted value: {value}"),
        },
        "n-refused" => match safe_atou(value) {
            Ok(k) => m[u].socket_mut().n_refused += k,
            Err(_) => log_unit_debug!(m, u, "Failed to parse n-refused value: {value}"),
        },
        "control-pid" => {
            // There can be a second line without the pidfd.
            if !pidref_is_set(&m[u].socket().control_pid)
                && let Ok(pid) = deserialize_pidref(fds, value)
            {
                m[u].socket_mut().control_pid = pid;
            }
        }
        "control-command" => match SocketExecCommand::from_string(value) {
            Some(id) => {
                m[u].socket_mut().set_control_command(id);
            }
            None => log_unit_debug!(m, u, "Failed to parse exec-command value: {value}"),
        },
        "fifo" | "special" | "mqueue" | "ffs" | "socket" | "netlink" => {
            deserialize_port(m, u, key, value, fds)
        }
        "trigger-ratelimit" => {
            deserialize_ratelimit(&mut m[u].socket_mut().trigger_limit, key, value)
        }
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}

fn socket_distribute_fds(m: &mut Manager, u: UnitIdx, fds: &mut FdSet) {
    let s = m[u].socket_mut();
    for p in s.ports.iter_mut().filter(|p| p.fd.is_none()) {
        let Some(address) = &p.address else { continue };
        let is_match = |fd: &RawFd| {
            fds.get(*fd)
                .is_some_and(|fd| socket_address_matches_fd(address, fd))
        };
        let found = fds.iter().find(is_match);
        if let Some(fd) = found {
            p.fd = fds.remove(fd).ok();
            s.deserialized_state = SocketState::Listening;
        }
    }
}

pub fn socket_port_to_address(p: &SocketPort) -> Result<String> {
    match &p.address {
        Some(address) => socket_address_print(address),
        None => Ok(p.path().to_owned()),
    }
}

pub fn socket_port_type_to_string(p: &SocketPort) -> Option<&'static str> {
    match (p.kind, &p.address) {
        (SocketType::Socket, Some(address)) => match address.socket_type {
            libc::SOCK_STREAM => Some("Stream"),
            libc::SOCK_DGRAM => Some("Datagram"),
            libc::SOCK_SEQPACKET => Some("SequentialPacket"),
            libc::SOCK_RAW if socket_address_family(address) == libc::AF_NETLINK => Some("Netlink"),
            _ => None,
        },
        (SocketType::Socket, None) => None,
        (kind, _) => Some(kind.as_str()),
    }
}

pub fn socket_port_type_from_string(s: &str) -> Option<SocketType> {
    match s {
        "Stream" | "Datagram" | "SequentialPacket" | "Netlink" => Some(SocketType::Socket),
        _ => SocketType::from_string(s).filter(|kind| *kind != SocketType::Socket),
    }
}

fn socket_may_gc(m: &mut Manager, u: UnitIdx) -> bool {
    m[u].socket().n_connections == 0
}

/// Errors of the network that are not about the listening socket are `EAGAIN`.
fn socket_accept_do(fd: BorrowedFd) -> Result<OwnedFd> {
    let flags = SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC;
    match accept4(fd.as_raw_fd(), flags) {
        // SAFETY: the descriptor was opened just now, nobody else has it.
        Ok(cfd) => Ok(unsafe { OwnedFd::from_raw_fd(cfd) }),
        Err(e) if errno_is_accept_again(e) => Err(Errno::EAGAIN),
        Err(e) => Err(e),
    }
}

/// Returns the exit status, failures are logged here.
fn accept_in_child(m: &Manager, u: UnitIdx, fd: BorrowedFd, transport: BorrowedFd) -> i32 {
    let cfd = match socket_accept_do(fd) {
        Ok(cfd) => cfd,
        Err(Errno::EAGAIN) => return EXIT_SUCCESS,
        Err(e) => {
            log_unit_error_errno!(m, u, e, "Failed to accept connection socket");
            return EXIT_FAILURE;
        }
    };
    if let Err(e) = send_one_fd(transport, cfd.as_fd(), 0) {
        log_unit_error_errno!(m, u, e, "Failed to send connection socket to parent");
        return EXIT_FAILURE;
    }
    EXIT_SUCCESS
}

/// Like [`socket_address_listen_in_cgroup`], since a connection belongs to the
/// cgroup of whoever accepted it. `EAGAIN` if there is none after all, without
/// a message.
fn socket_accept_in_cgroup(m: &mut Manager, u: UnitIdx, family: i32, fd: RawFd) -> Result<OwnedFd> {
    // SAFETY: this is the port's own descriptor, which stays open until the
    // caller is done with the event.
    let fd = unsafe { borrow_fd(fd) };

    if !matches!(family, libc::AF_INET | libc::AF_INET6) || bpf_program_supported().is_err() {
        return socket_accept_do(fd).inspect_err(|e| {
            if *e != Errno::EAGAIN {
                log_unit_error_errno!(m, u, *e, "Failed to accept connection socket");
            }
        });
    }

    let (receiver, sender) =
        socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0).map_err(|e| {
            log_unit_error_errno!(m, u, e, "Failed to create communication channel")
        })?;
    let Some(pid) = unit_fork_helper_process(m, u, "(sd-accept)", true)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to fork off accept stub process"))?
    else {
        drop(receiver);
        exit_child(accept_in_child(m, u, fd, sender.as_fd()));
    };

    drop(sender);
    let cfd = receive_one_fd(receiver.as_fd(), 0);
    // This does not take long, so we can as well block.
    let status =
        pidref_wait_for_terminate_and_check(Some("(sd-accept)"), &pid, WaitFlags::LOG_ABNORMAL)?;
    match cfd {
        // Nothing came and the child is fine with that.
        Err(Errno::EIO) if status == EXIT_SUCCESS => Err(Errno::EAGAIN),
        r => r.map_err(|e| log_unit_error_errno!(m, u, e, "Failed to receive connection socket")),
    }
}

fn socket_dispatch_io(m: &mut Manager, u: UnitIdx, source: SourceId, fd: RawFd, revents: u32) {
    let s = m[u].socket();
    if s.state != SocketState::Listening {
        return;
    }
    let Some(p) = s.ports.iter().find(|p| p.event_source == Some(source)) else {
        return;
    };
    let (accepts, family) = (s.accept && p.can_accept(), p.family());

    log_unit_debug!(m, u, "Incoming traffic");

    if revents != libc::EPOLLIN as u32 {
        if revents & libc::EPOLLHUP as u32 != 0 {
            log_unit_error!(
                m,
                u,
                "Got POLLHUP on a listening socket. The service probably invoked shutdown() on it, and should better not do that."
            );
        } else {
            log_unit_error!(m, u, "Got unexpected poll event (0x{revents:x}) on socket.");
        }
        return socket_enter_stop_pre(m, u, SocketResult::FailureResources);
    }

    let mut cfd = None;
    if accepts {
        let connection = match socket_accept_in_cgroup(m, u, family, fd) {
            Ok(connection) => connection,
            Err(Errno::EAGAIN) => return,
            Err(_) => return socket_enter_stop_pre(m, u, SocketResult::FailureResources),
        };
        let target = SocketXattrTarget::Socket(connection.as_fd());
        let _ = socket_set_xattrs(target, &m[u].socket().xattr_accept);
        socket_apply_socket_options(m, u, family, connection.as_fd());
        cfd = Some(connection);
    }
    socket_enter_running(m, u, cfd);
}

fn socket_sigchld_event(m: &mut Manager, u: UnitIdx, pid: i32, code: i32, status: i32) {
    use SocketState as S;
    if pid != m[u].socket().control_pid.pid {
        return;
    }
    m[u].socket_mut().control_pid = PidRef::NULL;

    let mut f = if is_clean_exit(code, status, ExitClean::Command, None) {
        SocketResult::Success
    } else {
        match code {
            libc::CLD_EXITED => SocketResult::FailureExitCode,
            libc::CLD_KILLED => SocketResult::FailureSignal,
            libc::CLD_DUMPED => SocketResult::FailureCoreDump,
            #[expect(
                clippy::unreachable,
                reason = "SIGCHLD is for processes that ended, C has assert_not_reached() here"
            )]
            _ => unreachable!("not the end of a process"),
        }
    };

    if let Some(c) = m[u].socket().current_command() {
        let mut exec_status = c.exec_status;
        if c.flags.contains(ExecCommandFlags::IGNORE_FAILURE) {
            f = SocketResult::Success;
        }
        exec_status_exit(
            &mut exec_status,
            m[u].exec_context.as_deref(),
            pid,
            code,
            status,
        );
        if let Some(c) = m[u].socket_mut().current_command_mut() {
            c.exec_status = exec_status;
        }
    }

    let command = m[u]
        .socket()
        .control_command_id
        .map(SocketExecCommand::as_str);
    unit_log_process_exit(
        m,
        u,
        "Control process",
        strna(command),
        f == SocketResult::Success,
        code,
        status,
    );

    let s = m[u].socket_mut();
    s.note_result(f);
    let state = s.state;
    let has_next = s
        .control_command_id
        .zip(s.control_command)
        .is_some_and(|(id, i)| i + 1 < s.exec_command[id as usize].len());

    if has_next && f == SocketResult::Success {
        log_unit_debug!(m, u, "Running next command for state {state}");
        socket_run_next(m, u);
    } else {
        s.clear_control_command();
        log_unit_debug!(m, u, "Got final SIGCHLD for state {state}");

        match (state, f) {
            (S::StartPre, SocketResult::Success) => socket_enter_start_open(m, u),
            (S::StartPre, _) => socket_enter_signal(m, u, S::FinalSigterm, f),
            (S::StartChown, SocketResult::Success) => socket_enter_start_post(m, u),
            (S::StartPost, SocketResult::Success) => socket_enter_listening(m, u),
            (S::StartChown | S::StartPost, _) => socket_enter_stop_pre(m, u, f),
            (S::StopPre | S::StopPreSigterm | S::StopPreSigkill, _) => {
                socket_enter_stop_post(m, u, f)
            }
            (S::StopPost | S::FinalSigterm | S::FinalSigkill, _) => socket_enter_dead(m, u, f),
            (S::Cleaning, _) => {
                let s = m[u].socket_mut();
                if s.clean_result == SocketResult::Success {
                    s.clean_result = f;
                }
                socket_enter_dead(m, u, SocketResult::Success);
            }
            #[expect(
                clippy::unreachable,
                reason = "no command runs in these states, C has assert_not_reached() here"
            )]
            (S::Dead | S::StartOpen | S::Listening | S::Deferred | S::Running | S::Failed, _) => {
                unreachable!("no process in state {state}")
            }
        }
    }

    // The exit status changed.
    unit_add_to_dbus_queue(m, u);
}

fn socket_dispatch_timer(m: &mut Manager, u: UnitIdx) {
    use SocketState as S;
    let timeout = SocketResult::FailureTimeout;
    let send_sigkill = m[u].kill().send_sigkill;

    match m[u].socket().state {
        S::StartPre => {
            log_unit_warning!(m, u, "Starting timed out. Terminating.");
            socket_enter_signal(m, u, S::FinalSigterm, timeout);
        }
        S::StartChown | S::StartPost => {
            log_unit_warning!(m, u, "Starting timed out. Stopping.");
            socket_enter_stop_pre(m, u, timeout);
        }
        S::Deferred => {
            log_unit_warning!(m, u, "DeferTriggerMaxSec= elapsed. Stopping.");
            socket_enter_stop_pre(m, u, timeout);
        }
        S::StopPre => {
            log_unit_warning!(m, u, "Stopping timed out. Terminating.");
            socket_enter_signal(m, u, S::StopPreSigterm, timeout);
        }
        S::StopPreSigterm if send_sigkill => {
            log_unit_warning!(m, u, "Stopping timed out. Killing.");
            socket_enter_signal(m, u, S::StopPreSigkill, timeout);
        }
        S::StopPreSigterm => {
            log_unit_warning!(m, u, "Stopping timed out. Skipping SIGKILL. Ignoring.");
            socket_enter_stop_post(m, u, timeout);
        }
        S::StopPreSigkill => {
            log_unit_warning!(m, u, "Processes still around after SIGKILL. Ignoring.");
            socket_enter_stop_post(m, u, timeout);
        }
        S::StopPost => {
            log_unit_warning!(m, u, "Stopping timed out (2). Terminating.");
            socket_enter_signal(m, u, S::FinalSigterm, timeout);
        }
        S::FinalSigterm if send_sigkill => {
            log_unit_warning!(m, u, "Stopping timed out (2). Killing.");
            socket_enter_signal(m, u, S::FinalSigkill, timeout);
        }
        S::FinalSigterm => {
            log_unit_warning!(m, u, "Stopping timed out (2). Skipping SIGKILL. Ignoring.");
            socket_enter_dead(m, u, timeout);
        }
        S::FinalSigkill => {
            log_unit_warning!(
                m,
                u,
                "Still around after SIGKILL (2). Entering failed mode."
            );
            socket_enter_dead(m, u, timeout);
        }
        S::Cleaning => {
            log_unit_warning!(m, u, "Cleaning timed out. killing.");
            let s = m[u].socket_mut();
            if s.clean_result == SocketResult::Success {
                s.clean_result = timeout;
            }
            socket_enter_signal(m, u, S::FinalSigkill, SocketResult::Success);
        }
        #[expect(
            clippy::unreachable,
            reason = "the timer is off in these states, C has assert_not_reached() here"
        )]
        state @ (S::Dead | S::StartOpen | S::Listening | S::Running | S::Failed) => {
            unreachable!("no timeout in state {state}")
        }
    }
}

/// What services get passed, in the order of the configuration.
pub fn socket_collect_fds(s: &Socket) -> Vec<RawFd> {
    s.ports
        .iter()
        .flat_map(|p| p.fd.iter().chain(&p.auxiliary_fds))
        .map(AsRawFd::as_raw_fd)
        .collect()
}

fn socket_reset_failed(m: &mut Manager, u: UnitIdx) {
    if m[u].socket().state == SocketState::Failed {
        socket_set_state(m, u, SocketState::Dead);
    }
    let s = m[u].socket_mut();
    s.result = SocketResult::Success;
    s.clean_result = SocketResult::Success;
}

/// The service for a connection of an Accept=yes socket is dead.
pub fn socket_connection_unref(m: &mut Manager, u: UnitIdx) {
    let s = m[u].socket_mut();
    debug_assert!(
        s.n_connections > 0,
        "more connections closed than there were"
    );
    s.n_connections -= 1;
    log_unit_debug!(
        m,
        u,
        "One connection closed, {} left.",
        m[u].socket().n_connections
    );
}

fn socket_trigger_notify(m: &mut Manager, u: UnitIdx, other: UnitIdx) {
    debug_assert!(
        m[other].load_state.is_complete(),
        "notified by a unit that is not loaded"
    );

    let s = m[u].socket();
    if !matches!(
        s.state,
        SocketState::Running | SocketState::Listening | SocketState::Deferred
    ) || s.accept
    {
        return;
    }
    if m[other].start_limit_hit {
        return socket_enter_stop_pre(m, u, SocketResult::FailureServiceStartLimitHit);
    }
    if m[other].job.is_some() {
        return;
    }

    if !service_is_active(m, other, true) {
        socket_enter_listening(m, u);
    }
    if m[other].service().state == ServiceState::Running {
        socket_set_state(m, u, SocketState::Running);
    }
}

fn socket_handoff_timestamp(m: &mut Manager, u: UnitIdx, ucred: &Ucred, ts: &DualTimestamp) {
    let s = m[u].socket_mut();
    if s.control_pid.pid == ucred.pid
        && let Some(c) = s.current_command_mut()
    {
        exec_status_handoff(&mut c.exec_status, ucred.pid, ts);
        unit_add_to_dbus_queue(m, u);
    }
}

fn socket_get_timeout(m: &Manager, u: UnitIdx) -> Result<Usec> {
    m[u].socket()
        .timer_event_source
        .map_or(Ok(USEC_INFINITY), |source| m.event.time(source))
}

/// For `$LISTEN_FDNAMES`.
pub fn socket_fdname(m: &Manager, u: UnitIdx) -> String {
    let s = m[u].socket();
    match &s.fdname {
        Some(name) => name.clone(),
        None if s.accept => "connection".to_owned(),
        None => m[u].id.clone(),
    }
}

fn socket_control_pid(m: &Manager, u: UnitIdx) -> Option<&PidRef> {
    Some(&m[u].socket().control_pid).filter(|pid| pidref_is_set(pid))
}

fn socket_clean(m: &mut Manager, u: UnitIdx, mask: ExecCleanMask) -> Result {
    debug_assert!(!mask.is_empty(), "asked to clean nothing");

    if m[u].socket().state != SocketState::Dead {
        return Err(Errno::EBUSY);
    }
    let paths = exec_context_get_clean_directories(m[u].exec(), &m.prefix, mask);
    if paths.is_empty() {
        return Err(Errno::EUNATCH);
    }

    socket_unwatch_control_pid(m, u);
    let s = m[u].socket_mut();
    s.clean_result = SocketResult::Success;
    s.clear_control_command();

    if let Err(e) = start_cleaning(m, u, paths) {
        m[u].socket_mut().clean_result = SocketResult::FailureResources;
        drop_timer(m, u);
        return Err(e);
    }
    socket_set_state(m, u, SocketState::Cleaning);
    Ok(())
}

fn start_cleaning(m: &mut Manager, u: UnitIdx, paths: Vec<String>) -> Result {
    socket_arm_timer(m, u, true, m[u].exec().timeout_clean_usec)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to install timer"))?;
    let pid = unit_fork_and_watch_rm_rf(m, u, paths)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to spawn cleaning task"))?;
    m[u].socket_mut().control_pid = pid;
    Ok(())
}

fn socket_can_clean(m: &mut Manager, u: UnitIdx) -> Result<ExecCleanMask> {
    Ok(exec_context_get_clean_mask(m[u].exec()))
}

fn socket_test_startable(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    use SocketState as S;
    if matches!(
        m[u].socket().state,
        S::StartPre | S::StartOpen | S::StartChown | S::StartPost
    ) {
        return Ok(false);
    }

    if let Some(service) = m[u].socket().service {
        if m[service].load_state != UnitLoadState::Loaded {
            log_unit_error!(
                m,
                u,
                "Socket service {} not loaded, refusing.",
                m[service].id
            );
            return Err(Errno::ENOENT);
        }
        if service_is_active(m, service, false) {
            log_unit_error!(
                m,
                u,
                "Socket service {} already active, refusing.",
                m[service].id
            );
            return Err(Errno::EBUSY);
        }
    }

    unit_test_start_limit(m, u)
        .inspect_err(|_| socket_enter_dead(m, u, SocketResult::FailureStartLimitHit))?;
    Ok(true)
}

/// Accepts booleans, too.
pub fn socket_defer_trigger_from_string(s: &str) -> Option<SocketDeferTrigger> {
    SocketDeferTrigger::from_string_with_boolean(s, SocketDeferTrigger::Yes)
}

/// Accepts the names parse_time() has for these units, and booleans.
pub fn socket_timestamping_from_string_harder(s: &str) -> Option<SocketTimestamping> {
    match s {
        "nsec" => Some(SocketTimestamping::Ns),
        // The micro sign, and the Greek letter.
        "usec" | "\u{b5}s" | "\u{3bc}s" => Some(SocketTimestamping::Us),
        _ => SocketTimestamping::from_string(s).or_else(|| match parse_boolean(s) {
            Ok(true) => Some(SocketTimestamping::Ns),
            Ok(false) => Some(SocketTimestamping::Off),
            Err(_) => None,
        }),
    }
}

pub static SOCKET_VTABLE: UnitVTable = UnitVTable {
    private_section: Some("Socket"),
    can_transient: true,
    can_trigger: true,
    can_fail: true,
    track_orphaned: true,
    init: Some(socket_init),
    done: Some(socket_done),
    coldplug: Some(socket_coldplug),
    dump: Some(socket_dump),
    start: Some(socket_start),
    stop: Some(socket_stop),
    clean: Some(socket_clean),
    can_clean: Some(socket_can_clean),
    get_timeout: Some(socket_get_timeout),
    serialize: Some(socket_serialize),
    deserialize_item: Some(socket_deserialize_item),
    distribute_fds: Some(socket_distribute_fds),
    may_gc: Some(socket_may_gc),
    sigchld_event: Some(socket_sigchld_event),
    trigger_notify: Some(socket_trigger_notify),
    stop_notify: Some(socket_stop_notify),
    reset_failed: Some(socket_reset_failed),
    notify_handoff_timestamp: Some(socket_handoff_timestamp),
    control_pid: Some(socket_control_pid),
    bus_set_property: Some(bus_socket_set_property),
    bus_commit_properties: Some(bus_socket_commit_properties),
    status_message_formats: UnitStatusMessageFormats {
        finished_start_job: &[
            (JobResult::Done, "Listening on {}."),
            (JobResult::Failed, "Failed to listen on {}."),
            (JobResult::Timeout, "Timed out starting {}."),
        ],
        finished_stop_job: &[
            (JobResult::Done, "Closed {}."),
            (JobResult::Failed, "Failed stopping {}."),
            (JobResult::Timeout, "Timed out stopping {}."),
        ],
        ..UnitStatusMessageFormats::DEFAULT
    },
    test_startable: Some(socket_test_startable),
    ..UnitVTable::base(
        &["Unit", "Socket", "Install"],
        || UnitKind::Socket(Box::default()),
        socket_load,
        |m, u| state_translation(m[u].socket().state),
        |m, u| m[u].socket().state.as_str(),
    )
};

#[cfg(test)]
mod tests {
    use super::*;

    fn port(kind: SocketType, path: &str) -> SocketPort {
        SocketPort {
            kind,
            fd: None,
            auxiliary_fds: Vec::new(),
            address: None,
            path: Some(path.to_owned()),
            event_source: None,
        }
    }

    #[test]
    fn timestamping_has_many_names() {
        let parse = socket_timestamping_from_string_harder;
        for s in ["us", "usec", "\u{b5}s", "\u{3bc}s"] {
            assert_eq!(parse(s), Some(SocketTimestamping::Us), "{s}");
        }
        for s in ["ns", "nsec", "yes", "1"] {
            assert_eq!(parse(s), Some(SocketTimestamping::Ns), "{s}");
        }
        assert_eq!(parse("no"), Some(SocketTimestamping::Off));
        assert_eq!(parse("ms"), None);
    }

    #[test]
    fn port_types_by_name() {
        for s in ["Stream", "Datagram", "SequentialPacket", "Netlink"] {
            assert_eq!(socket_port_type_from_string(s), Some(SocketType::Socket));
        }
        for kind in [
            SocketType::Fifo,
            SocketType::Special,
            SocketType::Mqueue,
            SocketType::UsbFunction,
        ] {
            assert_eq!(
                socket_port_type_to_string(&port(kind, "/x")),
                Some(kind.as_str())
            );
            assert_eq!(socket_port_type_from_string(kind.as_str()), Some(kind));
        }
        assert_eq!(socket_port_type_from_string("Socket"), None);
    }

    #[test]
    fn symlinks_need_a_single_target() {
        let mut s = Socket {
            ports: vec![port(SocketType::Special, "/dev/null")],
            ..Default::default()
        };
        assert_eq!(socket_find_symlink_target(&s), None);
        s.ports.push(port(SocketType::Fifo, "/run/a"));
        assert_eq!(socket_find_symlink_target(&s), Some("/run/a"));
        s.ports.push(port(SocketType::Fifo, "/run/b"));
        assert_eq!(socket_find_symlink_target(&s), None);
    }

    #[test]
    fn instances_are_named_after_the_peer() {
        let (a, _b) = socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0).unwrap();
        let name = instance_from_socket(a.as_fd(), 7).unwrap();
        let cookie = socket_get_cookie(a.as_fd()).unwrap();
        assert!(
            name.starts_with(&format!("7-{cookie}-{}", std::process::id())),
            "{name}"
        );
        assert!(name.ends_with(&format!("-{}", getuid())), "{name}");
    }
}
