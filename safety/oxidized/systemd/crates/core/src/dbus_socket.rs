//! `src/core/dbus-socket.c`

use sd_basic::fd_util::fdname_is_valid;
use sd_basic::ip_protocol_list::ip_protocol_to_name;
use sd_basic::path_util::{path_is_absolute, path_is_valid, path_simplify};
use sd_basic::socket_address::{
    socket_address_bind_ipv6_only_or_bool_from_string, socket_address_family,
    socket_address_type_from_string,
};
use sd_basic::socket_netlink::{socket_address_parse, socket_address_parse_netlink};
use sd_basic::socket_util::{ifname_valid, ip_tos_to_string_alloc};
use sd_basic::strv::{strv_extend_strv, strv_join};
use sd_basic::unit_def::UnitLoadState;
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION as EMITS_INVALIDATION,
};
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_bus::{BusResult, Error, Message};

use crate::cgroup::unit_realize_cgroup;
use crate::dbus_cgroup::bus_cgroup_set_property;
use crate::dbus_execute::{
    bus_exec_context_set_transient_property, bus_property_get_exec_command_list,
    bus_set_transient_exec_command,
};
use crate::dbus_kill::bus_kill_context_set_transient_property;
use crate::dbus_util::{
    BusVtable, bus_set_transient, bus_set_transient_bool, bus_set_transient_mode_t,
    bus_set_transient_parse, bus_set_transient_string, bus_set_transient_string_with_check,
    bus_set_transient_to_string, bus_set_transient_to_string_alloc, bus_set_transient_unsigned,
    bus_set_transient_usec, bus_set_transient_usec_fix_0, bus_set_transient_user_relaxed,
    unit_property,
};
use crate::manager::Manager;
use crate::socket::{
    Socket, SocketExecCommand, SocketPort, SocketType, socket_defer_trigger_from_string,
    socket_fdname, socket_free_ports, socket_port_to_address, socket_port_type_from_string,
    socket_port_type_to_string, socket_timestamping_from_string_harder,
};
use crate::unit::{UnitIdx, UnitWriteFlags, unit_write_setting};

fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

fn property_get_listen(m: &mut Manager, u: UnitIdx, reply: &mut Message) -> BusResult {
    let ports = m[u].socket().ports.iter();
    let listen: Vec<_> = ports
        .map(|p| Ok((socket_port_type_to_string(p), socket_port_to_address(p)?)))
        .collect::<sd_basic::Result<_>>()?;
    Ok(reply.append(&listen)?)
}

/// Signature `a(ss)`. The list has names and values in turn.
fn property_get_xattr(xattr: &[String]) -> Vec<(&String, &String)> {
    xattr
        .as_chunks()
        .0
        .iter()
        .map(|[name, value]| (name, value))
        .collect()
}

macro_rules! socket_property {
    ($name:literal, $signature:literal, |$s:ident| $value:expr, $flags:expr) => {
        unit_property!(
            $name,
            $signature,
            |m, u| {
                let $s: &Socket = m[u].socket();
                $value
            },
            $flags
        )
    };
    ($name:literal, $signature:literal, |$s:ident| $value:expr) => {
        socket_property!($name, $signature, |$s| $value, CONST)
    };
}

macro_rules! exec_command_list {
    ($name:literal, $command:ident) => {
        unit_property!(
            $name,
            "a(sasbttttuii)",
            |m, u, reply| bus_property_get_exec_command_list(
                reply,
                &m[u].socket().exec_command[SocketExecCommand::$command as usize]
            ),
            EMITS_INVALIDATION
        )
    };
}

pub static BUS_SOCKET_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        socket_property!("BindIPv6Only", "s", |s| s.bind_ipv6_only.as_str()),
        socket_property!("Backlog", "u", |s| s.backlog),
        socket_property!("TimeoutUSec", "t", |s| s.timeout_usec),
        socket_property!("BindToDevice", "s", |s| &s.bind_to_device),
        socket_property!("SocketUser", "s", |s| &s.user),
        socket_property!("SocketGroup", "s", |s| &s.group),
        socket_property!("SocketMode", "u", |s| s.socket_mode),
        socket_property!("DirectoryMode", "u", |s| s.directory_mode),
        socket_property!("Accept", "b", |s| s.accept),
        socket_property!("FlushPending", "b", |s| s.flush_pending),
        socket_property!("Writable", "b", |s| s.writable),
        socket_property!("KeepAlive", "b", |s| s.keep_alive),
        socket_property!("KeepAliveTimeUSec", "t", |s| s.keep_alive_time),
        socket_property!("KeepAliveIntervalUSec", "t", |s| s.keep_alive_interval),
        socket_property!("KeepAliveProbes", "u", |s| s.keep_alive_cnt),
        socket_property!("DeferAcceptUSec", "t", |s| s.defer_accept),
        socket_property!("NoDelay", "b", |s| s.no_delay),
        socket_property!("Priority", "i", |s| s.priority),
        socket_property!("ReceiveBuffer", "t", |s| s.receive_buffer),
        socket_property!("SendBuffer", "t", |s| s.send_buffer),
        socket_property!("IPTOS", "i", |s| s.ip_tos),
        socket_property!("IPTTL", "i", |s| s.ip_ttl),
        socket_property!("PipeSize", "t", |s| s.pipe_size),
        socket_property!("FreeBind", "b", |s| s.free_bind),
        socket_property!("Transparent", "b", |s| s.transparent),
        socket_property!("Broadcast", "b", |s| s.broadcast),
        socket_property!("PassCredentials", "b", |s| s.pass_cred),
        socket_property!("PassPIDFD", "b", |s| s.pass_pidfd),
        socket_property!("PassSecurity", "b", |s| s.pass_sec),
        socket_property!("PassPacketInfo", "b", |s| s.pass_pktinfo),
        socket_property!("AcceptFileDescriptors", "b", |s| s.pass_rights),
        socket_property!("Timestamping", "s", |s| s.timestamping.as_str()),
        socket_property!("RemoveOnStop", "b", |s| s.remove_on_stop),
        unit_property!("Listen", "a(ss)", property_get_listen, CONST),
        socket_property!("Symlinks", "as", |s| &s.symlinks),
        socket_property!("XAttrEntryPoint", "a(ss)", |s| property_get_xattr(
            &s.xattr_entrypoint
        )),
        socket_property!("XAttrListen", "a(ss)", |s| property_get_xattr(
            &s.xattr_listen
        )),
        socket_property!("XAttrAccept", "a(ss)", |s| property_get_xattr(
            &s.xattr_accept
        )),
        socket_property!("Mark", "i", |s| s.mark),
        socket_property!("MaxConnections", "u", |s| s.max_connections),
        socket_property!("MaxConnectionsPerSource", "u", |s| s
            .max_connections_per_source),
        socket_property!("MessageQueueMaxMessages", "x", |s| s.mq_maxmsg),
        socket_property!("MessageQueueMessageSize", "x", |s| s.mq_msgsize),
        socket_property!("TCPCongestion", "s", |s| &s.tcp_congestion),
        socket_property!("ReusePort", "b", |s| s.reuse_port),
        socket_property!("SmackLabel", "s", |s| &s.smack),
        socket_property!("SmackLabelIPIn", "s", |s| &s.smack_ip_in),
        socket_property!("SmackLabelIPOut", "s", |s| &s.smack_ip_out),
        socket_property!(
            "ControlPID",
            "u",
            |s| s.control_pid.pid as u32,
            EMITS_CHANGE
        ),
        socket_property!("Result", "s", |s| s.result.as_str(), EMITS_CHANGE),
        socket_property!("NConnections", "u", |s| s.n_connections, 0),
        socket_property!("NAccepted", "u", |s| s.n_accepted, 0),
        socket_property!("NRefused", "u", |s| s.n_refused, 0),
        unit_property!("FileDescriptorName", "s", |m, u| socket_fdname(m, u), 0),
        socket_property!("SocketProtocol", "i", |s| s.socket_protocol),
        socket_property!("TriggerLimitIntervalUSec", "t", |s| s
            .trigger_limit
            .interval),
        socket_property!("TriggerLimitBurst", "u", |s| s.trigger_limit.burst),
        socket_property!("PollLimitIntervalUSec", "t", |s| s.poll_limit.interval),
        socket_property!("PollLimitBurst", "u", |s| s.poll_limit.burst),
        socket_property!("DeferTrigger", "s", |s| s.defer_trigger.as_str()),
        socket_property!("DeferTriggerMaxUSec", "t", |s| s.defer_trigger_max_usec),
        unit_property!(
            "UID",
            "u",
            |m, u| m[u].ref_uid.unwrap_or(u32::MAX),
            EMITS_CHANGE
        ),
        unit_property!(
            "GID",
            "u",
            |m, u| m[u].ref_gid.unwrap_or(u32::MAX),
            EMITS_CHANGE
        ),
        socket_property!("PassFileDescriptorsToExec", "b", |s| s.pass_fds_to_exec),
        exec_command_list!("ExecStartPre", StartPre),
        exec_command_list!("ExecStartPost", StartPost),
        exec_command_list!("ExecStopPre", StopPre),
        exec_command_list!("ExecStopPost", StopPost),
    ],
);

fn socket_protocol_to_string(i: &i32) -> Option<&'static str> {
    match *i {
        libc::IPPROTO_IP => Some(""),
        libc::IPPROTO_UDPLITE | libc::IPPROTO_SCTP | libc::IPPROTO_MPTCP => ip_protocol_to_name(*i),
        _ => None,
    }
}

fn bus_socket_set_transient_xattr(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut Socket) -> &mut Vec<String>,
) -> BusResult<bool> {
    let pairs: Vec<(&str, &str)> = message.read()?;
    if let Some((xname, _)) = pairs.iter().find(|(xname, _)| !xname.starts_with("user.")) {
        return Err(invalid_args(format!(
            "Extended attribute name does not begin with 'user.': {xname}"
        )));
    }

    if !flags.is_noop() {
        let flags = flags | UnitWriteFlags::ESCAPE_SPECIFIERS;
        let xattr = field(m[u].socket_mut());
        if pairs.is_empty() {
            xattr.clear();
            let _ = unit_write_setting(m, u, flags, name, &format!("{name}="));
        } else {
            xattr.extend(
                pairs
                    .iter()
                    .flat_map(|(n, v)| [(*n).to_owned(), (*v).to_owned()]),
            );
            for (n, v) in pairs {
                let _ = unit_write_setting(m, u, flags, name, &format!("{name}={n}={v}"));
            }
        }
    }
    Ok(true)
}

fn bus_set_transient_symlinks(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let l = message.read_strv()?;
    if let Some(p) = l.iter().find(|p| !path_is_absolute(p)) {
        return Err(invalid_args(format!("Symlink path is not absolute: {p}")));
    }

    if !flags.is_noop() {
        let symlinks = &mut m[u].socket_mut().symlinks;
        if l.is_empty() {
            symlinks.clear();
        } else {
            strv_extend_strv(symlinks, &l, true);
        }
        let setting = format!("{name}={}", strv_join(&l, " "));
        let _ = unit_write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            &setting,
        );
    }
    Ok(true)
}

fn bus_set_transient_listen(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let ports: Vec<(&str, &str)> = message.read()?;
    for (t, a) in &ports {
        let kind = socket_port_type_from_string(t)
            .ok_or_else(|| invalid_args(format!("Unknown Socket type: {t}")))?;
        let mut p = SocketPort {
            kind,
            fd: None,
            auxiliary_fds: Vec::new(),
            address: None,
            path: None,
            event_source: None,
        };

        if kind != SocketType::Socket {
            if !path_is_absolute(a) || !path_is_valid(a) {
                return Err(invalid_args(format!("Invalid socket path: {a}")));
            }
            p.path = Some(path_simplify(a));
        } else if *t == "Netlink" {
            let Ok(address) = socket_address_parse_netlink(a) else {
                return Err(invalid_args(format!("Invalid netlink address: {a}")));
            };
            p.address = Some(address);
        } else {
            let Ok(mut address) = socket_address_parse(a) else {
                return Err(invalid_args(format!("Invalid address: {a}")));
            };
            address.socket_type = socket_address_type_from_string(t)
                .ok_or_else(|| invalid_args(format!("Invalid address type: {t}")))?;
            if socket_address_family(&address) != libc::AF_UNIX
                && address.socket_type == libc::SOCK_SEQPACKET
            {
                return Err(invalid_args(format!("Address family not supported: {a}")));
            }
            p.address = Some(address);
        }

        if !flags.is_noop() {
            m[u].socket_mut().ports.push(p);
            let setting = format!("Listen{t}={a}");
            let _ = unit_write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                name,
                &setting,
            );
        }
    }

    if ports.is_empty() && !flags.is_noop() {
        socket_free_ports(m, u);
        let _ = unit_write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            "ListenStream=",
        );
    }
    Ok(true)
}

fn bus_socket_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;

    macro_rules! set {
        ($set:ident, $($field:tt)+) => {
            $set(m, u, name, message, flags, |u, v| u.socket_mut().$($field)+ = v)
        };
    }
    macro_rules! set_number {
        ($type:ty, $field:ident) => {
            bus_set_transient::<$type>(m, u, name, message, flags, ToString::to_string, |u, v| {
                u.socket_mut().$field = v
            })
        };
    }

    match name {
        "Accept" => set!(bus_set_transient_bool, accept),
        "FlushPending" => set!(bus_set_transient_bool, flush_pending),
        "Writable" => set!(bus_set_transient_bool, writable),
        "KeepAlive" => set!(bus_set_transient_bool, keep_alive),
        "NoDelay" => set!(bus_set_transient_bool, no_delay),
        "FreeBind" => set!(bus_set_transient_bool, free_bind),
        "Transparent" => set!(bus_set_transient_bool, transparent),
        "Broadcast" => set!(bus_set_transient_bool, broadcast),
        "PassCredentials" => set!(bus_set_transient_bool, pass_cred),
        "PassPIDFD" => set!(bus_set_transient_bool, pass_pidfd),
        "PassSecurity" => set!(bus_set_transient_bool, pass_sec),
        "PassPacketInfo" => set!(bus_set_transient_bool, pass_pktinfo),
        "AcceptFileDescriptors" => set!(bus_set_transient_bool, pass_rights),
        "Timestamping" => bus_set_transient_parse(
            m,
            u,
            name,
            message,
            flags,
            socket_timestamping_from_string_harder,
            |u, v| u.socket_mut().timestamping = v,
        ),
        "ReusePort" => set!(bus_set_transient_bool, reuse_port),
        "RemoveOnStop" => set!(bus_set_transient_bool, remove_on_stop),
        "SELinuxContextFromNet" => set!(bus_set_transient_bool, selinux_context_from_net),
        "Priority" => set_number!(i32, priority),
        "IPTTL" => set_number!(i32, ip_ttl),
        "Mark" => set_number!(i32, mark),
        "Backlog" => set!(bus_set_transient_unsigned, backlog),
        "MaxConnections" => set!(bus_set_transient_unsigned, max_connections),
        "MaxConnectionsPerSource" => set!(bus_set_transient_unsigned, max_connections_per_source),
        "KeepAliveProbes" => set!(bus_set_transient_unsigned, keep_alive_cnt),
        "TriggerLimitBurst" => set!(bus_set_transient_unsigned, trigger_limit.burst),
        "PollLimitBurst" => set!(bus_set_transient_unsigned, poll_limit.burst),
        "SocketMode" => set!(bus_set_transient_mode_t, socket_mode),
        "DirectoryMode" => set!(bus_set_transient_mode_t, directory_mode),
        "MessageQueueMaxMessages" => set_number!(i64, mq_maxmsg),
        "MessageQueueMessageSize" => set_number!(i64, mq_msgsize),
        "TimeoutUSec" => set!(bus_set_transient_usec_fix_0, timeout_usec),
        "KeepAliveTimeUSec" => set!(bus_set_transient_usec, keep_alive_time),
        "KeepAliveIntervalUSec" => set!(bus_set_transient_usec, keep_alive_interval),
        "DeferAcceptUSec" => set!(bus_set_transient_usec, defer_accept),
        "TriggerLimitIntervalUSec" => set!(bus_set_transient_usec, trigger_limit.interval),
        "PollLimitIntervalUSec" => set!(bus_set_transient_usec, poll_limit.interval),
        "DeferTrigger" => bus_set_transient_parse(
            m,
            u,
            name,
            message,
            flags,
            socket_defer_trigger_from_string,
            |u, v| u.socket_mut().defer_trigger = v,
        ),
        "DeferTriggerMaxUSec" => set!(bus_set_transient_usec_fix_0, defer_trigger_max_usec),
        "SmackLabel" => set!(bus_set_transient_string, smack),
        // Not a typo of ours, unlike the property the setter has a lower case "in".
        "SmackLabelIPin" => set!(bus_set_transient_string, smack_ip_in),
        "SmackLabelIPOut" => set!(bus_set_transient_string, smack_ip_out),
        "TCPCongestion" => set!(bus_set_transient_string, tcp_congestion),
        "FileDescriptorName" => bus_set_transient_string_with_check(
            m,
            u,
            name,
            message,
            flags,
            fdname_is_valid,
            |u, v| u.socket_mut().fdname = v,
        ),
        "SocketUser" => set!(bus_set_transient_user_relaxed, user),
        "SocketGroup" => set!(bus_set_transient_user_relaxed, group),
        "BindIPv6Only" => bus_set_transient_parse(
            m,
            u,
            name,
            message,
            flags,
            socket_address_bind_ipv6_only_or_bool_from_string,
            |u, v| u.socket_mut().bind_ipv6_only = v,
        ),
        "ReceiveBuffer" => set_number!(u64, receive_buffer),
        "SendBuffer" => set_number!(u64, send_buffer),
        "PipeSize" => set_number!(u64, pipe_size),
        "BindToDevice" => {
            bus_set_transient_string_with_check(m, u, name, message, flags, ifname_valid, |u, v| {
                u.socket_mut().bind_to_device = v
            })
        }
        "IPTOS" => bus_set_transient_to_string_alloc(
            m,
            u,
            name,
            message,
            flags,
            |v| ip_tos_to_string_alloc(*v),
            |u, v| u.socket_mut().ip_tos = v,
        ),
        "SocketProtocol" => bus_set_transient_to_string(
            m,
            u,
            name,
            message,
            flags,
            socket_protocol_to_string,
            |u, v| u.socket_mut().socket_protocol = v,
        ),
        "PassFileDescriptorsToExec" => set!(bus_set_transient_bool, pass_fds_to_exec),
        "XAttrEntryPoint" => {
            bus_socket_set_transient_xattr(m, u, name, message, flags, |s| &mut s.xattr_entrypoint)
        }
        "XAttrListen" => {
            bus_socket_set_transient_xattr(m, u, name, message, flags, |s| &mut s.xattr_listen)
        }
        "XAttrAccept" => {
            bus_socket_set_transient_xattr(m, u, name, message, flags, |s| &mut s.xattr_accept)
        }
        "Symlinks" => bus_set_transient_symlinks(m, u, name, message, flags),
        "Listen" => bus_set_transient_listen(m, u, name, message, flags),

        _ => match SocketExecCommand::from_string(name) {
            Some(c) => bus_set_transient_exec_command(m, u, name, message, flags, |u| {
                &mut u.socket_mut().exec_command[c as usize]
            }),
            None => Ok(false),
        },
    }
}

pub fn bus_socket_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    if bus_cgroup_set_property(m, u, name, message, flags)? {
        return Ok(true);
    }
    if m[u].transient && m[u].load_state == UnitLoadState::Stub {
        return Ok(
            bus_socket_set_transient_property(m, u, name, message, flags)?
                || bus_exec_context_set_transient_property(m, u, name, message, flags)?
                || bus_kill_context_set_transient_property(m, u, name, message, flags)?,
        );
    }
    Ok(false)
}

pub fn bus_socket_commit_properties(m: &mut Manager, u: UnitIdx) -> sd_basic::Result {
    let _ = unit_realize_cgroup(m, u);
    Ok(())
}
