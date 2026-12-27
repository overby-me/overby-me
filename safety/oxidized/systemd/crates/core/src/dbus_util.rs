//! `src/core/dbus-util.c`, with the parts of `src/shared/bus-get-properties.c` that need more than
//! an append.

use sd_basic::escape::shell_escape;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::id128::Id128;
use sd_basic::mount_options::MountOptions;
use sd_basic::path_util::path_is_absolute;
use sd_basic::pidref::{PidRef, pidref_acquire_pidfd_id};
use sd_basic::reboot_util::reboot_parameter_is_valid;
use sd_basic::rlimit_util::getrlimit;
use sd_basic::string_util::{chars_intersect, empty_to_null, strextend_with_separator, yes_no};
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, Usec, format_timespan};
use sd_basic::user_util::{ValidUserFlags, valid_user_group_name};
use sd_basic::{Errno, Result};
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_bus::{BusResult, Decode, Error, Message};
use std::fmt::Display;

use crate::bus_polkit::bus_verify_polkit_async;
use crate::job::JobIdx;
use crate::manager::Manager;
use crate::unit::{
    ActivationDetails, Unit, UnitIdx, UnitWriteFlags, activation_details_append_pair,
    unit_write_setting,
};

/// What a method or property is called for, upstream's `userdata`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusObject {
    Manager,
    Unit(UnitIdx),
    Job(JobIdx),
}

impl BusObject {
    /// # Panics
    ///
    /// If the vtable was registered for something else.
    #[expect(
        clippy::panic,
        reason = "a vtable in the wrong place, upstream would cast the pointer all the same"
    )]
    pub fn unit(self) -> UnitIdx {
        match self {
            Self::Unit(u) => u,
            _ => panic!("not a unit: {self:?}"),
        }
    }

    /// # Panics
    ///
    /// If the vtable was registered for something else.
    #[expect(
        clippy::panic,
        reason = "a vtable in the wrong place, upstream would cast the pointer all the same"
    )]
    pub fn job(self) -> JobIdx {
        match self {
            Self::Job(j) => j,
            _ => panic!("not a job: {self:?}"),
        }
    }
}

pub type BusVtable = sd_bus::Vtable<Manager, BusObject>;
pub type BusVtableEntry = sd_bus::VtableEntry<Manager, BusObject>;

/// A property of a unit, in the array given to `BusVtable::new()`:
///
/// ```ignore
/// // The value, of any type with that signature. An `Option<String>` is sent as "" if it is `None`.
/// unit_property!("Controller", "s", |m, u| m[u].scope().controller, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE),
/// // For more than one append, evaluates to a `BusResult`.
/// unit_property!("Foo", "a(ss)", |m, u, reply| property_get_foo(m, reply, &m[u].foo), 0),
/// // `fn(&mut Manager, UnitIdx, &mut Message) -> BusResult`
/// unit_property!("Bar", "a(ss)", property_get_bar, 0),
/// ```
macro_rules! unit_property {
    ($name:expr, $signature:expr, |$m:ident, $u:ident| $value:expr, $flags:expr) => {
        $crate::dbus_util::BusVtable::property(
            $name,
            $signature,
            |$m, o, reply| {
                #[allow(unused_variables)]
                let ($m, $u) = (&mut *$m, o.unit());
                Ok(reply.append(&$value)?)
            },
            $flags,
        )
    };
    ($name:expr, $signature:expr, |$m:ident, $u:ident, $reply:ident| $body:expr, $flags:expr) => {
        $crate::dbus_util::BusVtable::property(
            $name,
            $signature,
            |$m, o, $reply| {
                #[allow(unused_variables)]
                let ($m, $u) = (&mut *$m, o.unit());
                $body
            },
            $flags,
        )
    };
    ($name:expr, $signature:expr, $getter:expr, $flags:expr) => {
        $crate::dbus_util::BusVtable::property(
            $name,
            $signature,
            |m, o, reply| $getter(m, o.unit(), reply),
            $flags,
        )
    };
}
pub(crate) use unit_property;

/// A method of a unit, the handler is a `fn(&mut Manager, UnitIdx, &Message) -> BusResult`. Arguments
/// are pairs of signature and name:
///
/// ```ignore
/// unit_method!("Kill", [("s", "whom"), ("i", "signal")], [], bus_unit_method_kill, SD_BUS_VTABLE_UNPRIVILEGED),
/// ```
macro_rules! unit_method {
    ($name:expr, [$($arg:expr),* $(,)?], [$($result:expr),* $(,)?], $handler:expr, $flags:expr) => {
        $crate::dbus_util::BusVtable::method(
            $name,
            &[$($arg),*],
            &[$($result),*],
            |m, o, message| $handler(m, o.unit(), message),
            $flags,
        )
    };
}
pub(crate) use unit_method;

// Property getters

/// `bus_property_get_triggered_unit()`
pub fn bus_property_get_triggered_unit(
    m: &mut Manager,
    u: UnitIdx,
    reply: &mut Message,
) -> BusResult {
    Ok(reply.append(&m[u].trigger().map(|t| &m[t].id))?)
}

/// `bus_property_get_id128()`: signature `ay`, empty if there is no ID.
pub fn bus_property_get_id128(reply: &mut Message, id: Id128) -> BusResult {
    let bytes: &[u8] = if id.is_null() { &[] } else { &id.bytes };
    Ok(reply.append(bytes)?)
}

/// `bus_property_get_rlimit()`: signature `t`. If the limit is not configured the one of the manager
/// is reported, as that is what applies.
pub fn bus_property_get_rlimit(
    reply: &mut Message,
    rlimit: Option<&libc::rlimit>,
    resource: u32,
    is_soft: bool,
) -> BusResult {
    let rl = match rlimit {
        Some(rl) => *rl,
        None => getrlimit(resource).unwrap_or(libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        }),
    };
    let x = if is_soft { rl.rlim_cur } else { rl.rlim_max };
    Ok(reply.append(&if x == libc::RLIM_INFINITY {
        u64::MAX
    } else {
        x
    })?)
}

/// `bus_property_get_pidfdid()`: signature `t`.
pub fn bus_property_get_pidfdid(reply: &mut Message, pidref: Option<&PidRef>) -> BusResult {
    let id = pidref.map_or(0, |p| {
        let _ = pidref_acquire_pidfd_id(p);
        p.fd_id.get()
    });
    Ok(reply.append(&id)?)
}

/// `bus_property_get_activation_details()`: signature `a(ss)`.
pub fn bus_property_get_activation_details(
    reply: &mut Message,
    details: Option<&ActivationDetails>,
) -> BusResult {
    Ok(reply.append(&details.map_or_else(Vec::new, activation_details_append_pair))?)
}

// Properties of transient units. Each reads the value from the message, checks it and, unless that
// was all that was asked for, stores it with `set` and writes the setting. All return true, for "this
// was the property".

fn invalid_setting(name: &str, value: impl Display) -> Error {
    Error::new(
        SD_BUS_ERROR_INVALID_ARGS,
        format!("Invalid {name} setting: {value}"),
    )
}

/// `BUS_DEFINE_SET_TRANSIENT()`
pub fn bus_set_transient<'a, T: Decode<'a>>(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &'a Message,
    flags: UnitWriteFlags,
    format: impl FnOnce(&T) -> String,
    set: impl FnOnce(&mut Unit, T),
) -> BusResult<bool> {
    let v: T = message.read()?;
    if !flags.is_noop() {
        let s = format(&v);
        set(&mut m[u], v);
        let _ = unit_write_setting(m, u, flags, name, &format!("{name}={s}"));
    }
    Ok(true)
}

/// `BUS_DEFINE_SET_TRANSIENT_IS_VALID()`
pub fn bus_set_transient_is_valid<'a, T: Decode<'a> + Display>(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &'a Message,
    flags: UnitWriteFlags,
    check: impl FnOnce(&T) -> bool,
    set: impl FnOnce(&mut Unit, T),
) -> BusResult<bool> {
    let v: T = message.read()?;
    if !check(&v) {
        return Err(invalid_setting(name, v));
    }
    if !flags.is_noop() {
        let s = v.to_string();
        set(&mut m[u], v);
        let _ = unit_write_setting(m, u, flags, name, &format!("{name}={s}"));
    }
    Ok(true)
}

/// `BUS_DEFINE_SET_TRANSIENT_TO_STRING()`
pub fn bus_set_transient_to_string<'a, T: Decode<'a> + Display, S: AsRef<str>>(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &'a Message,
    flags: UnitWriteFlags,
    to_string: impl FnOnce(&T) -> Option<S>,
    set: impl FnOnce(&mut Unit, T),
) -> BusResult<bool> {
    bus_set_transient_to_string_alloc(
        m,
        u,
        name,
        message,
        flags,
        |v| to_string(v).ok_or(Errno::EINVAL),
        set,
    )
}

/// `BUS_DEFINE_SET_TRANSIENT_TO_STRING_ALLOC()`: EINVAL is for an invalid value, other errors are
/// returned as they are.
pub fn bus_set_transient_to_string_alloc<'a, T: Decode<'a> + Display, S: AsRef<str>>(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &'a Message,
    flags: UnitWriteFlags,
    to_string: impl FnOnce(&T) -> Result<S>,
    set: impl FnOnce(&mut Unit, T),
) -> BusResult<bool> {
    let v: T = message.read()?;
    let s = match to_string(&v) {
        Err(Errno::EINVAL) => return Err(invalid_setting(name, v)),
        r => r?,
    };
    if !flags.is_noop() {
        set(&mut m[u], v);
        let _ = unit_write_setting(m, u, flags, name, &format!("{name}={}", s.as_ref()));
    }
    Ok(true)
}

/// `BUS_DEFINE_SET_TRANSIENT_PARSE()`
pub fn bus_set_transient_parse<V>(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    parse: impl FnOnce(&str) -> Option<V>,
    set: impl FnOnce(&mut Unit, V),
) -> BusResult<bool> {
    let s: &str = message.read()?;
    let v = parse(s).ok_or_else(|| invalid_setting(name, s))?;
    if !flags.is_noop() {
        set(&mut m[u], v);
        let _ = unit_write_setting(m, u, flags, name, &format!("{name}={s}"));
    }
    Ok(true)
}

/// `BUS_DEFINE_SET_TRANSIENT_PARSE_PTR()`
pub fn bus_set_transient_parse_ptr<V>(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    parse: impl FnOnce(&str) -> Result<V>,
    set: impl FnOnce(&mut Unit, V),
) -> BusResult<bool> {
    bus_set_transient_parse(m, u, name, message, flags, |s| parse(s).ok(), set)
}

/// `BUS_DEFINE_SET_TRANSIENT_STRING_WITH_CHECK()`: an empty string is always fine, it unsets.
pub fn bus_set_transient_string_with_check(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    check: impl FnOnce(&str) -> bool,
    set: impl FnOnce(&mut Unit, Option<String>),
) -> BusResult<bool> {
    let v: &str = message.read()?;
    if !v.is_empty() && !check(v) {
        return Err(invalid_setting(name, v));
    }
    if !flags.is_noop() {
        set(&mut m[u], empty_to_null(Some(v)).map(Into::into));
        let _ = unit_write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            &format!("{name}={v}"),
        );
    }
    Ok(true)
}

pub fn bus_set_transient_mode_t(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, libc::mode_t),
) -> BusResult<bool> {
    bus_set_transient(m, u, name, message, flags, |v| format!("{v:04o}"), set)
}

pub fn bus_set_transient_unsigned(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, u32),
) -> BusResult<bool> {
    bus_set_transient(m, u, name, message, flags, ToString::to_string, set)
}

pub fn bus_set_transient_user_relaxed(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, Option<String>),
) -> BusResult<bool> {
    let check =
        |s: &str| valid_user_group_name(s, ValidUserFlags::ALLOW_NUMERIC | ValidUserFlags::RELAX);
    bus_set_transient_string_with_check(m, u, name, message, flags, check, set)
}

pub fn bus_set_transient_path(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, Option<String>),
) -> BusResult<bool> {
    bus_set_transient_string_with_check(m, u, name, message, flags, path_is_absolute, set)
}

pub fn bus_set_transient_reboot_parameter(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, Option<String>),
) -> BusResult<bool> {
    bus_set_transient_string_with_check(m, u, name, message, flags, reboot_parameter_is_valid, set)
}

pub fn bus_set_transient_string(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, Option<String>),
) -> BusResult<bool> {
    bus_set_transient_string_with_check(m, u, name, message, flags, |_| true, set)
}

pub fn bus_set_transient_bool(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, bool),
) -> BusResult<bool> {
    bus_set_transient(m, u, name, message, flags, |v| yes_no(*v).into(), set)
}

pub fn bus_set_transient_tristate(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, Option<bool>),
) -> BusResult<bool> {
    bus_set_transient_bool(m, u, name, message, flags, |u, v| set(u, Some(v)))
}

/// The property ends in "USec", the setting in "Sec".
pub fn bus_set_transient_usec(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, Usec),
) -> BusResult<bool> {
    let v: u64 = message.read()?;
    if !flags.is_noop() {
        set(&mut m[u], v);
        let n = &name[..name.len() - "USec".len()];
        let _ = unit_write_setting(
            m,
            u,
            flags,
            name,
            &format!("{n}Sec={}", format_timespan(v, USEC_PER_MSEC)),
        );
    }
    Ok(true)
}

/// Stores 0 as infinity.
pub fn bus_set_transient_usec_fix_0(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, Usec),
) -> BusResult<bool> {
    bus_set_transient_usec(m, u, name, message, flags, |u, v| {
        set(u, if v != 0 { v } else { USEC_INFINITY })
    })
}

// Access checks. True if the caller may go on. If not, polkit is being asked: the handler returns
// `Ok(())` without a reply and is called again with the same message once there is an answer.

pub fn bus_verify_manage_units_async_impl(
    m: &mut Manager,
    id: Option<&str>,
    verb: Option<&str>,
    polkit_message: Option<&str>,
    call: &Message,
) -> BusResult<bool> {
    let mut details = Vec::new();
    if let Some(id) = id {
        details.push(("unit", id));
    }
    if let Some(verb) = verb {
        details.push(("verb", verb));
    }
    if let Some(polkit_message) = polkit_message {
        details.push(("polkit.message", polkit_message));
        details.push(("polkit.gettext_domain", "systemd"));
    }
    bus_verify_polkit_async(m, call, "org.freedesktop.systemd1.manage-units", &details)
}

/// `polkit_message` is what polkit shows to the user, `$(unit)` and so on refer to the details.
pub fn bus_verify_manage_units_async_full<'a>(
    m: &mut Manager,
    u: UnitIdx,
    verb: &str,
    polkit_message: impl Into<Option<&'a str>>,
    call: &Message,
) -> BusResult<bool> {
    let id = m[u].id.clone();
    bus_verify_manage_units_async_impl(m, Some(&id), Some(verb), polkit_message.into(), call)
}

pub fn bus_verify_manage_units_async(m: &mut Manager, call: &Message) -> BusResult<bool> {
    bus_verify_manage_units_async_impl(m, None, None, None, call)
}

pub fn bus_verify_manage_unit_files_async(m: &mut Manager, call: &Message) -> BusResult<bool> {
    bus_verify_polkit_async(m, call, "org.freedesktop.systemd1.manage-unit-files", &[])
}

pub fn bus_verify_reload_daemon_async(m: &mut Manager, call: &Message) -> BusResult<bool> {
    bus_verify_polkit_async(m, call, "org.freedesktop.systemd1.reload-daemon", &[])
}

pub fn bus_verify_set_environment_async(m: &mut Manager, call: &Message) -> BusResult<bool> {
    bus_verify_polkit_async(m, call, "org.freedesktop.systemd1.set-environment", &[])
}

pub fn bus_verify_bypass_dump_ratelimit_async(m: &mut Manager, call: &Message) -> BusResult<bool> {
    bus_verify_polkit_async(
        m,
        call,
        "org.freedesktop.systemd1.bypass-dump-ratelimit",
        &[],
    )
}

/// Whether upstream would only have an errno here, and no `sd_bus_error` that is set. Then the caller
/// may know a better message.
pub fn error_is_errno(e: &Error) -> bool {
    *e == Error::from(e.errno())
}

/// Reads `a(ss)`: partitions and their mount options, `None` if the array is empty. What was read is
/// appended to `format.0` in the syntax of unit files, separated by `format.1`.
pub fn bus_read_mount_options(
    message: &Message,
    format: Option<(&mut String, &str)>,
) -> BusResult<Option<MountOptions>> {
    let mut options: Option<MountOptions> = None;
    let separator = format.as_ref().map_or("", |f| f.1);
    let mut format_str = String::new();

    for (partition, mount_options) in message.read::<Vec<(&str, &str)>>()? {
        if chars_intersect(mount_options, " \t\n\r") {
            return Err(Error::new(
                SD_BUS_ERROR_INVALID_ARGS,
                format!(
                    "Invalid mount options string, contains whitespace character(s): {mount_options}"
                ),
            ));
        }
        let designator = PartitionDesignator::from_string(partition).ok_or_else(|| {
            Error::new(
                SD_BUS_ERROR_INVALID_ARGS,
                format!("Invalid partition name {partition}"),
            )
        })?;
        options
            .get_or_insert_default()
            .set(designator, Some(mount_options.into()));

        if format.is_some() && !mount_options.is_empty() {
            // With the escapes, so that it can be parsed again.
            let escaped = shell_escape(mount_options, ":");
            strextend_with_separator(
                &mut format_str,
                separator,
                &format!("{partition}:{escaped}"),
            );
        }
    }

    if let Some((out, _)) = format
        && !format_str.is_empty()
    {
        strextend_with_separator(out, separator, &format_str);
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_bus::bus_objects::*;

    static VTABLE: BusVtable = BusVtable::new(
        0,
        &[
            unit_property!("Id", "s", |m, u| m[u].id, SD_BUS_VTABLE_PROPERTY_CONST),
            unit_property!("Two", "u", |m, u, reply| Ok(reply.append(&2u32)?), 0),
            unit_property!("Unit", "s", bus_property_get_triggered_unit, 0),
            unit_method!(
                "Kill",
                [("s", "whom"), ("i", "signal")],
                [],
                kill,
                SD_BUS_VTABLE_UNPRIVILEGED
            ),
            BusVtable::signal("RequestStop", &[], 0),
        ],
    );

    fn kill(_: &mut Manager, _: UnitIdx, _: &Message) -> BusResult {
        Ok(())
    }

    #[test]
    fn vtable() {
        assert_eq!(VTABLE.entries.len(), 5);
    }
}
