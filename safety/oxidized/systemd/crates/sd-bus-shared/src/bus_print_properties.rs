//! `src/shared/bus-print-properties.c`: properties as `NAME=VALUE` lines.

use std::collections::HashSet;

use sd_basic::capability_util::capability_set_to_string;
use sd_basic::cgroup_util::{CGROUP_LIMIT_MAX, CGROUP_WEIGHT_IDLE, CGROUP_WEIGHT_INVALID};
use sd_basic::escape::{ShellEscapeFlags, shell_maybe_quote};
use sd_basic::mountpoint_util::mount_propagation_flag_to_string;
use sd_basic::nsflags::{NAMESPACE_FLAGS_ALL, namespace_flags_to_string};
use sd_basic::parse_util::parse_boolean;
use sd_basic::string_util::{endswith_set, yes_no};
use sd_basic::time::{
    TimestampStyle, USEC_INFINITY, format_timespan, format_timestamp, format_timestamp_style,
};
use sd_basic::user_util::UID_INVALID;
use sd_basic::{Errno, Result};
use sd_bus::{Bus, BusResult, Message};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct BusPrintPropertyFlags: u32 {
        /// E.g. systemctl --value.
        const ONLY_VALUE = 1 << 0;
        /// E.g. systemctl --all.
        const SHOW_EMPTY = 1 << 1;
    }
}

/// A property that is to be printed.
#[derive(Clone, Copy)]
pub struct Property<'a> {
    pub name: &'a str,
    /// Print it only if it has this value.
    pub expected_value: Option<&'a str>,
    pub type_: u8,
    /// The signature of what is in a container, empty for a basic type.
    pub contents: &'a str,
    pub flags: BusPrintPropertyFlags,
}

/// Prints a property and returns true, or false without having read anything.
pub type BusMessagePrint<'a> = &'a mut dyn FnMut(&Property, &Message) -> Result<bool>;

pub fn bus_property_is_timestamp(name: &str) -> bool {
    // This naming convention is ironclad, except for these.
    name.ends_with("Timestamp")
        || matches!(
            name,
            "NextElapseUSecRealtime" | "LastTriggerUSec" | "TimeUSec" | "RTCTimeUSec"
        )
}

pub fn bus_print_property_value(
    name: &str,
    expected_value: Option<&str>,
    flags: BusPrintPropertyFlags,
    value: Option<&str>,
) {
    if expected_value.is_some() && expected_value != value {
        return;
    }
    let value = value.unwrap_or("");
    if !flags.contains(BusPrintPropertyFlags::SHOW_EMPTY) && value.is_empty() {
        return;
    }
    if flags.contains(BusPrintPropertyFlags::ONLY_VALUE) {
        println!("{value}");
    } else {
        println!("{name}={value}");
    }
}

impl Property<'_> {
    pub fn print(&self, value: &str) {
        bus_print_property_value(self.name, self.expected_value, self.flags, Some(value));
    }

    pub fn print_opt(&self, value: Option<&str>) {
        bus_print_property_value(self.name, self.expected_value, self.flags, value);
    }

    pub fn show_empty(&self) -> bool {
        self.flags.contains(BusPrintPropertyFlags::SHOW_EMPTY)
    }

    /// The name and the equal sign, or nothing if only the value is wanted.
    pub fn prefix(&self) -> String {
        if self.flags.contains(BusPrintPropertyFlags::ONLY_VALUE) {
            String::new()
        } else {
            format!("{}=", self.name)
        }
    }
}

fn print_uint64(p: &Property, u: u64) -> Result {
    let name = p.name;
    let unlimited = u == u64::MAX;

    if bus_property_is_timestamp(name) {
        // Always UTC, consistent with timedatectl status.
        if name == "RTCTimeUSec" {
            p.print_opt(format_timestamp_style(u, TimestampStyle::Utc).as_deref());
        } else {
            p.print_opt(format_timestamp(u).as_deref());
        }
    } else if name == "ManagedOOMMemoryPressureDurationUSec" && u == USEC_INFINITY {
        // It is "unset", which stands for the default in oomd.conf, and not for no limit.
        p.print("[not set]");
    } else if name.contains("USec") {
        p.print(&format_timespan(u, 0));
    } else if name == "CoredumpFilter" {
        p.print(&format!("0x{u:x}"));
    } else if name == "RestrictNamespaces" {
        if u & NAMESPACE_FLAGS_ALL == 0 {
            p.print("yes");
        } else if u & NAMESPACE_FLAGS_ALL == NAMESPACE_FLAGS_ALL {
            p.print("no");
        } else {
            p.print(&namespace_flags_to_string(u));
        }
    } else if name == "MountFlags" {
        let flags = nix::mount::MsFlags::from_bits_retain(u as libc::c_ulong);
        p.print(mount_propagation_flag_to_string(flags).ok_or(Errno::EINVAL)?);
    } else if matches!(name, "CapabilityBoundingSet" | "AmbientCapabilities") {
        p.print(&capability_set_to_string(u));
    } else if matches!(name, "CPUWeight" | "StartupCPUWeight") && u == CGROUP_WEIGHT_IDLE {
        p.print("idle");
    } else if (matches!(
        name,
        "CPUWeight" | "StartupCPUWeight" | "IOWeight" | "StartupIOWeight"
    ) && u == CGROUP_WEIGHT_INVALID)
        || (matches!(name, "MemoryCurrent" | "MemoryAvailable" | "TasksCurrent") && unlimited)
        || (name.starts_with("Memory")
            && endswith_set(name, &["Current", "Peak"]).is_some()
            && u == CGROUP_LIMIT_MAX)
        || (name.starts_with("IO")
            && endswith_set(name, &["Bytes", "Operations"]).is_some()
            && unlimited)
        || (name.ends_with("NSec") && unlimited)
    {
        p.print("[not set]");
    } else if (endswith_set(
        name,
        &[
            "MemoryLow",
            "MemoryMin",
            "MemoryHigh",
            "MemoryMax",
            "MemorySwapMax",
            "MemoryZSwapMax",
            "MemoryLimit",
        ],
    )
    .is_some()
        && u == CGROUP_LIMIT_MAX)
        || (name.ends_with("TasksMax") && unlimited)
        || (name.starts_with("Limit") && unlimited)
        || (name.starts_with("DefaultLimit") && unlimited)
    {
        p.print("infinity");
    } else if matches!(
        name,
        "IPIngressBytes" | "IPIngressPackets" | "IPEgressBytes" | "IPEgressPackets"
    ) && unlimited
    {
        p.print("[no data]");
    } else {
        p.print(&u.to_string());
    }
    Ok(())
}

fn bus_print_property(p: &Property, m: &Message) -> Result<bool> {
    match p.type_ {
        b's' => {
            let s = m.read::<&str>()?;
            if p.show_empty() || !s.is_empty() {
                // It is a single value, a new line in it would look like another property.
                p.print(if s.contains('\n') { "[unprintable]" } else { s });
            }
        }
        b'b' => {
            let b = m.read::<bool>()?;
            if p.expected_value.is_some_and(|e| parse_boolean(e) != Ok(b)) {
                return Ok(true);
            }
            bus_print_property_value(p.name, None, p.flags, Some(yes_no(b)));
        }
        b't' => print_uint64(p, m.read()?)?,
        b'x' => p.print(&m.read::<i64>()?.to_string()),
        b'u' => {
            let u = m.read::<u32>()?;
            if p.name.contains("UMask") || p.name.contains("Mode") {
                p.print(&format!("{u:04o}"));
            } else if matches!(p.name, "UID" | "GID") && u == UID_INVALID {
                p.print("[not set]");
            } else {
                p.print(&u.to_string());
            }
        }
        b'i' => p.print(&m.read::<i32>()?.to_string()),
        b'd' => p.print(&format_g(m.read()?)),
        b'a' => match p.contents {
            "s" => {
                let l: Vec<String> = m
                    .read_strv()?
                    .iter()
                    .map(|s| shell_maybe_quote(s, ShellEscapeFlags::empty()))
                    .collect();
                if p.show_empty() || !l.is_empty() {
                    println!("{}{}", p.prefix(), l.join(" "));
                }
            }
            "y" => {
                let a = m.read::<&[u8]>()?;
                if p.show_empty() || !a.is_empty() {
                    println!(
                        "{}{}",
                        p.prefix(),
                        a.iter().map(|b| format!("{b:02x}")).collect::<String>()
                    );
                }
            }
            "u" => {
                let a = m.read::<Vec<u32>>()?;
                if p.show_empty() || !a.is_empty() {
                    println!(
                        "{}{}",
                        p.prefix(),
                        a.iter().map(|u| format!("{u:08x}")).collect::<String>()
                    );
                }
            }
            _ => return Ok(false),
        },
        _ => return Ok(false),
    }
    Ok(true)
}

/// What `%g` prints.
pub fn format_g(d: f64) -> String {
    let c_format = c"%g";
    let mut buf = [0u8; 64];
    // SAFETY: the buffer is as large as we say, and the format matches the argument.
    let n = unsafe { libc::snprintf(buf.as_mut_ptr().cast(), buf.len(), c_format.as_ptr(), d) };
    String::from_utf8_lossy(&buf[..n.clamp(0, 63) as usize]).into_owned()
}

/// The filter has names, and `NAME=VALUE` for a property that is only wanted if it has that value.
fn match_filter<'a>(filter: Option<&'a [String]>, name: &str) -> Option<Option<&'a str>> {
    let Some(filter) = filter else {
        return Some(None);
    };
    let mut expected_value = None;
    for f in filter {
        match f.strip_prefix(name) {
            Some("") => return Some(None),
            Some(p) if expected_value.is_none() => expected_value = p.strip_prefix('='),
            _ => {}
        }
    }
    expected_value.map(Some)
}

/// Prints an `a{sv}`. `func` gets every property first. Without a filter all are printed, with an
/// empty one none.
#[expect(
    clippy::implicit_hasher,
    reason = "most callers pass None, from which no other hasher can be inferred"
)]
pub fn bus_message_print_all_properties(
    m: &Message,
    mut func: Option<BusMessagePrint<'_>>,
    filter: Option<&[String]>,
    flags: BusPrintPropertyFlags,
    mut found_properties: Option<&mut HashSet<String>>,
) -> Result {
    if !m.enter_container(b'a', Some("{sv}"))? {
        return Err(Errno::ENXIO);
    }
    while m.enter_container(b'e', Some("sv"))? {
        let name = m.read::<&str>()?;
        if let Some(found) = &mut found_properties {
            found.insert(name.into());
        }

        if let Some(expected_value) = match_filter(filter, name) {
            let contents = m.peek_type()?.and_then(|(_, c)| c).ok_or(Errno::ENXIO)?;
            m.enter_container(b'v', Some(&contents))?;
            let (type_, value_contents) = m.peek_type()?.ok_or(Errno::ENXIO)?;
            let p = Property {
                name,
                expected_value,
                type_,
                contents: value_contents.as_deref().unwrap_or(""),
                flags,
            };

            let handled = match &mut func {
                Some(func) => func(&p, m)?,
                None => false,
            };
            if !handled && !bus_print_property(&p, m)? {
                if p.show_empty() && expected_value.is_none() {
                    println!("{name}=[unprintable]");
                }
                m.skip(Some(&contents))?;
            }
            m.exit_container()?;
        } else {
            m.skip(Some("v"))?;
        }
        m.exit_container()?;
    }
    m.exit_container()
}

pub fn bus_print_all_properties(
    bus: &Bus,
    dest: &str,
    path: &str,
    func: Option<BusMessagePrint<'_>>,
    filter: Option<&[String]>,
    flags: BusPrintPropertyFlags,
) -> BusResult {
    let reply = bus.call_method(
        Some(dest),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "GetAll",
        &("",),
    )?;
    Ok(bus_message_print_all_properties(
        &reply, func, filter, flags, None,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter() {
        let f: Vec<String> = ["Id", "ActiveState=active", "Sub"].map(Into::into).into();
        assert_eq!(match_filter(None, "Id"), Some(None));
        assert_eq!(match_filter(Some(&[]), "Id"), None);
        assert_eq!(match_filter(Some(&f), "Id"), Some(None));
        assert_eq!(match_filter(Some(&f), "ActiveState"), Some(Some("active")));
        assert_eq!(match_filter(Some(&f), "SubState"), None);
        assert_eq!(match_filter(Some(&f), "Active"), None);
    }

    #[test]
    fn g() {
        assert_eq!(format_g(1.5), "1.5");
        assert_eq!(format_g(1e10), "1e+10");
        assert_eq!(format_g(0.0), "0");
    }
}
