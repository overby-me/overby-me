//! The [Socket], [Timer] and [Path] sections.

use sd_basic::calendarspec::{calendar_spec_from_string, calendar_spec_weekday_conflicts};
use sd_basic::conf_parser::{
    ParseContext, config_parse_bool, config_parse_enum, config_parse_enum_with_default,
    config_parse_value, config_parse_warn_compat,
};
use sd_basic::config::HAVE_SELINUX;
use sd_basic::fd_util::fdname_is_valid;
use sd_basic::ip_protocol_list::parse_ip_protocol;
use sd_basic::log::LOG_WARNING;
use sd_basic::parse_helpers::{PathSimplifyWarnFlags, path_simplify_and_warn};
use sd_basic::path_util::path_is_absolute;
use sd_basic::socket_address::{
    SocketAddressBindIpv6Only, socket_address_bind_ipv6_only_or_bool_from_string,
    socket_address_family,
};
use sd_basic::socket_netlink::{socket_address_parse_and_warn, socket_address_parse_netlink};
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full, ip_tos_from_string};
use sd_basic::string_util::split_pair;
use sd_basic::time::parse_sec;
use sd_basic::unit_def::UnitDependency;
use sd_basic::unit_name::unit_name_to_type;
use sd_basic::{Errno, Result, conf_log, conf_log_errno, conf_log_errno_field};

use super::generic::patch_var_run;
use super::util::{Field, expanded, expanded_unquoted};
use crate::manager::{Manager, manager_load_unit};
use crate::path::{PathSpec, PathType, path_spec_unwatch};
use crate::socket::{
    SocketDeferTrigger, SocketPort, SocketTimestamping, SocketType, socket_free_ports,
    socket_timestamping_from_string_harder,
};
use crate::timer::{TimerBase, TimerValue};
use crate::unit::{
    RefField, UnitDependencyMask, UnitIdx, unit_add_two_dependencies_by_name, unit_ref_set,
};
use crate::unit_printf::{unit_fd_printf, unit_full_printf, unit_name_printf, unit_path_printf};

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

pub fn config_parse_socket_protocol(c: &ParseContext<'_>, data: &mut i32) -> Result<bool> {
    config_parse_value(c, data, |s| match parse_ip_protocol(s)? {
        p @ (libc::IPPROTO_UDPLITE | libc::IPPROTO_SCTP | libc::IPPROTO_MPTCP) => Ok(p),
        _ => Err(Errno::EPROTONOSUPPORT),
    })
}

pub fn config_parse_socket_selinux_context_from_net(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if HAVE_SELINUX {
        config_parse_bool(c, &mut m[u].socket_mut().selinux_context_from_net)
    } else {
        config_parse_warn_compat(c, &mut ())
    }
}

pub fn config_parse_socket_bind(
    c: &ParseContext<'_>,
    data: &mut SocketAddressBindIpv6Only,
) -> Result<bool> {
    config_parse_enum(c, data, socket_address_bind_ipv6_only_or_bool_from_string)
}

pub fn config_parse_socket_timestamping(
    c: &ParseContext<'_>,
    data: &mut SocketTimestamping,
) -> Result<bool> {
    config_parse_enum(c, data, socket_timestamping_from_string_harder)
}

pub fn config_parse_socket_defer_trigger(
    c: &ParseContext<'_>,
    data: &mut SocketDeferTrigger,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        SocketDeferTrigger::from_string_with_boolean(s, SocketDeferTrigger::Yes)
    })
}

pub fn config_parse_ip_tos(c: &ParseContext<'_>, data: &mut i32) -> Result<bool> {
    config_parse_enum_with_default(c, data, |s| ip_tos_from_string(s).ok(), -1)
}

/// `ltype` is the type of the socket.
pub fn config_parse_socket_listen(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        socket_free_ports(m, u);
        return Ok(false);
    }
    let kind = SocketType::ALL[c.ltype as usize];
    let Some(k) = expanded(c, unit_path_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };

    let mut address = None;
    let mut path = None;
    if kind != SocketType::Socket {
        let mut flags = PathSimplifyWarnFlags::CHECK_ABSOLUTE;
        flags.set(
            PathSimplifyWarnFlags::CHECK_NON_API_VFS,
            kind != SocketType::Special,
        );
        let Ok(k) = path_simplify_and_warn(&k, flags, c, c.lvalue) else {
            return Ok(false);
        };
        path = Some(if kind == SocketType::Fifo {
            patch_var_run(c, k)
        } else {
            k
        });
    } else if c.lvalue == "ListenNetlink" {
        match socket_address_parse_netlink(&k) {
            Ok(a) => address = Some(a),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse address value in '{k}', ignoring"
                );
                return Ok(false);
            }
        }
    } else {
        // Only AF_UNIX sockets in the file system.
        let k = if path_is_absolute(&k) {
            patch_var_run(c, k)
        } else {
            k
        };
        let mut a = match socket_address_parse_and_warn(&k) {
            Ok(a) => a,
            Err(Errno::EAFNOSUPPORT) => return Ok(false),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse address value in '{k}', ignoring"
                );
                return Ok(false);
            }
        };
        a.socket_type = match c.lvalue {
            "ListenStream" => libc::SOCK_STREAM,
            "ListenDatagram" => libc::SOCK_DGRAM,
            _ => libc::SOCK_SEQPACKET,
        };
        if socket_address_family(&a) != libc::AF_UNIX && a.socket_type == libc::SOCK_SEQPACKET {
            conf_log!(
                c,
                LOG_WARNING,
                "Address family not supported, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
        address = Some(a);
    }

    let port = SocketPort {
        kind,
        fd: None,
        auxiliary_fds: Vec::new(),
        address,
        path,
        event_source: None,
    };
    m[u].socket_mut().ports.push(port);
    Ok(false)
}

pub fn config_parse_socket_bindtodevice(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() || c.rvalue == "*" {
        m[u].socket_mut().bind_to_device = None;
        return Ok(false);
    }
    let Some(p) = expanded_unquoted(c, unit_full_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    if !ifname_valid_full(&p, IfnameValidFlags::empty()) {
        conf_log!(c, LOG_WARNING, "Invalid interface name, ignoring: {p}");
        return Ok(false);
    }
    m[u].socket_mut().bind_to_device = Some(p);
    Ok(false)
}

pub fn config_parse_socket_service(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let Some(p) = expanded_unquoted(c, unit_name_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    if !p.ends_with(".service") {
        conf_log!(
            c,
            LOG_WARNING,
            "Unit must be of type service, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    match manager_load_unit(m, Some(&p), None) {
        Ok(x) => unit_ref_set(m, u, RefField::SocketService, x),
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to load unit {}, ignoring: {}",
                c.rvalue,
                e.bus_error_message()
            );
        }
    }
    Ok(false)
}

/// The names and values take turns in the list.
pub fn config_parse_xattr(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<String>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }
    let (name, value) = match split_pair(c.rvalue, "=") {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse extended attribute expression, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let expand = |text| {
        unit_full_printf(m, u, text)
            .inspect_err(|e| {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to expand specifiers in extended attribute expression, ignoring: {text}"
                );
            })
            .ok()
    };
    let Some(name) = expand(name) else {
        return Ok(false);
    };
    if !name.starts_with("user.") {
        conf_log!(
            c,
            LOG_WARNING,
            "Extended attribute name does not begin with 'user.', ignoring: {name}"
        );
        return Ok(false);
    }
    let Some(value) = expand(value) else {
        return Ok(false);
    };
    field(&mut m[u]).extend([name, value]);
    Ok(false)
}

pub fn config_parse_fdname(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].socket_mut().fdname = None;
        return Ok(false);
    }
    let Some(p) = expanded(c, unit_fd_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    if !fdname_is_valid(&p) {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid file descriptor name, ignoring: {p}"
        );
        return Ok(false);
    }
    m[u].socket_mut().fdname = Some(p);
    Ok(false)
}

/// The settings are named after the bases.
pub fn config_parse_timer(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let base = TimerBase::from_string(c.lvalue).ok_or(Errno::EINVAL)?;
    if c.rvalue.is_empty() {
        m[u].timer_mut().values.clear();
        return Ok(false);
    }
    let Some(k) = expanded(c, unit_full_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };

    let mut value = TimerValue {
        base,
        disabled: false,
        value: 0,
        calendar_spec: None,
        next_elapse: 0,
    };
    if base == TimerBase::Calendar {
        let spec = match calendar_spec_from_string(&k) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse calendar specification, ignoring: {k}"
                );
                return Ok(false);
            }
        };
        if let Some(weekday) = calendar_spec_weekday_conflicts(&spec) {
            conf_log!(
                c,
                LOG_WARNING,
                "Weekday constraint does not match the fixed date {:04}-{:02}-{:02} (which is a {}), so this timer will never elapse.",
                spec.year[0].start,
                spec.month[0].start,
                spec.day[0].start,
                WEEKDAYS[weekday]
            );
        }
        value.calendar_spec = Some(spec);
    } else {
        let usec = match parse_sec(&k) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse timer value, ignoring: {k}"
                );
                return Ok(false);
            }
        };
        value.value = usec;
    }
    m[u].timer_mut().values.insert(0, value);
    Ok(false)
}

pub fn config_parse_trigger_unit(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if m[u].trigger().is_some() {
        conf_log!(
            c,
            LOG_WARNING,
            "Multiple units to trigger specified, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    let Some(p) = expanded_unquoted(c, unit_name_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    if unit_name_to_type(&p).is_none() {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            Errno::EINVAL,
            "Unit type not valid, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    if m[u].has_name(&p) {
        conf_log!(
            c,
            LOG_WARNING,
            "Units cannot trigger themselves, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    if let Err(e) = unit_add_two_dependencies_by_name(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Triggers,
        &p,
        true,
        UnitDependencyMask::FILE,
    ) {
        conf_log_errno!(c, LOG_WARNING, e, "Failed to add trigger on {p}, ignoring");
    }
    Ok(false)
}

pub fn config_parse_path_spec(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    if c.rvalue.is_empty() {
        for mut s in std::mem::take(&mut m[u].path_mut().specs) {
            path_spec_unwatch(m, &mut s);
        }
        return Ok(false);
    }
    let Some(kind) = PathType::from_string(c.lvalue) else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            Errno::EINVAL,
            "Failed to parse path type, ignoring: {}",
            c.lvalue
        );
        return Ok(false);
    };
    let Some(k) = expanded_unquoted(c, unit_path_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    let Ok(k) = path_simplify_and_warn(&k, PathSimplifyWarnFlags::CHECK_ABSOLUTE, c, c.lvalue)
    else {
        return Ok(false);
    };
    m[u].path_mut().specs.insert(0, PathSpec::new(kind, k));
    Ok(false)
}
