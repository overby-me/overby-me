//! `src/core/varlink-socket.c`

use sd_basic::ip_protocol_list::ip_protocol_to_name;
use sd_basic::{Result, log_debug_errno};
use sd_varlink::json::{self, Builder, Value};

use crate::manager::Manager;
use crate::socket::{
    Socket, SocketExecCommand, socket_fdname, socket_port_to_address, socket_port_type_to_string,
};
use crate::unit::UnitIdx;
use crate::varlink_common::exec_command_list_build_json;

fn socket_listen_build_json(s: &Socket) -> Result<Value> {
    let mut v = Vec::new();
    for p in &s.ports {
        let address = socket_port_to_address(p)
            .map_err(|e| log_debug_errno!(e, "Failed to call socket_port_to_address()"))?;
        v.push(
            Builder::new()
                .string("type", socket_port_type_to_string(p))
                .pair("address", address)
                .build(),
        );
    }
    Ok(if v.is_empty() {
        Value::Null
    } else {
        Value::Array(v)
    })
}

pub fn socket_context_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let s = m[u].socket();
    let exec_command =
        |c: SocketExecCommand| exec_command_list_build_json(&s.exec_command[c as usize]);
    Ok(Builder::new()
        .non_null("Listen", socket_listen_build_json(s)?)
        .string_non_empty("SocketProtocol", ip_protocol_to_name(s.socket_protocol))
        .enumeration("BindIPv6Only", s.bind_ipv6_only.as_str())
        .unsigned("Backlog", s.backlog)
        .string_non_empty("BindToDevice", s.bind_to_device.as_deref())
        .string_non_empty("SocketUser", s.user.as_deref())
        .string_non_empty("SocketGroup", s.group.as_deref())
        .unsigned("SocketMode", s.socket_mode)
        .unsigned("DirectoryMode", s.directory_mode)
        .boolean("Accept", s.accept)
        .boolean("Writable", s.writable)
        .boolean("FlushPending", s.flush_pending)
        .unsigned("MaxConnections", s.max_connections)
        .unsigned("MaxConnectionsPerSource", s.max_connections_per_source)
        .boolean("KeepAlive", s.keep_alive)
        .finite_usec_non_zero("KeepAliveTimeUSec", s.keep_alive_time)
        .finite_usec_non_zero("KeepAliveIntervalUSec", s.keep_alive_interval)
        .unsigned_non_zero("KeepAliveProbes", s.keep_alive_cnt)
        .boolean("NoDelay", s.no_delay)
        .integer_non_negative("Priority", s.priority)
        .finite_usec_non_zero("DeferAcceptUSec", s.defer_accept)
        .unsigned_non_zero("ReceiveBuffer", s.receive_buffer)
        .unsigned_non_zero("SendBuffer", s.send_buffer)
        .integer_non_negative("IPTOS", s.ip_tos)
        .integer_non_negative("IPTTL", s.ip_ttl)
        .integer_non_negative("Mark", s.mark)
        .boolean("ReusePort", s.reuse_port)
        .string_non_empty("SmackLabel", s.smack.as_deref())
        .string_non_empty("SmackLabelIPIn", s.smack_ip_in.as_deref())
        .string_non_empty("SmackLabelIPOut", s.smack_ip_out.as_deref())
        .boolean("SELinuxContextFromNet", s.selinux_context_from_net)
        .unsigned_non_zero("PipeSize", s.pipe_size)
        .integer_non_zero("MessageQueueMaxMessages", s.mq_maxmsg)
        .integer_non_zero("MessageQueueMessageSize", s.mq_msgsize)
        .boolean("FreeBind", s.free_bind)
        .boolean("Transparent", s.transparent)
        .boolean("Broadcast", s.broadcast)
        .boolean("PassCredentials", s.pass_cred)
        .boolean("PassPIDFD", s.pass_pidfd)
        .boolean("PassSecurity", s.pass_sec)
        .boolean("PassPacketInfo", s.pass_pktinfo)
        .boolean("AcceptFileDescriptors", s.pass_rights)
        .enumeration("Timestamping", s.timestamping.as_str())
        .string_non_empty("TCPCongestion", s.tcp_congestion.as_deref())
        .non_null("ExecStartPre", exec_command(SocketExecCommand::StartPre))
        .non_null("ExecStartPost", exec_command(SocketExecCommand::StartPost))
        .non_null("ExecStopPre", exec_command(SocketExecCommand::StopPre))
        .non_null("ExecStopPost", exec_command(SocketExecCommand::StopPost))
        .finite_usec("TimeoutUSec", s.timeout_usec)
        .boolean("RemoveOnStop", s.remove_on_stop)
        .strv_non_empty("Symlinks", &s.symlinks)
        .pair("FileDescriptorName", socket_fdname(m, u))
        .pair("TriggerLimit", json::ratelimit(&s.trigger_limit))
        .pair("PollLimit", json::ratelimit(&s.poll_limit))
        .enumeration("DeferTrigger", s.defer_trigger.as_str())
        .finite_usec_non_zero("DeferTriggerMaxUSec", s.defer_trigger_max_usec)
        .boolean("PassFileDescriptorsToExec", s.pass_fds_to_exec)
        .build())
}

pub fn socket_runtime_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let s = m[u].socket();
    Ok(Builder::new()
        .pidref_non_null("ControlPID", &s.control_pid)?
        .enumeration("Result", s.result.as_str())
        .enumeration("CleanResult", s.clean_result.as_str())
        .unsigned_non_zero("NConnections", s.n_connections)
        .unsigned_non_zero("NAccepted", s.n_accepted)
        .unsigned_non_zero("NRefused", s.n_refused)
        .non_null("UID", m[u].ref_uid)
        .non_null("GID", m[u].ref_gid)
        .build())
}
