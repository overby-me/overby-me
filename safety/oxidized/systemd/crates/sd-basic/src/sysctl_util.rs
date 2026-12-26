use crate::af_list::af_to_ipv4_ipv6;
use crate::fileio::{WriteStringFileFlags, read_full_virtual_file_string, write_string_file};
use crate::parse_util::{safe_atoi, safe_atou, safe_atou64};
use crate::path_util::{path_is_normalized, path_simplify};
use crate::socket_util::{IfnameValidFlags, ifname_valid_full};
use crate::string_util::{NEWLINE, delete_trailing_chars, one_zero};
use crate::{Errno, Result};
use std::collections::HashMap;

/// What was written, by path.
pub type SysctlShadow = HashMap<String, String>;

/// If the first separator is a dot, slashes and dots change places. A leading slash is dropped.
pub fn sysctl_normalize(s: &str) -> String {
    let mut s = s.to_owned();
    if s.find(['/', '.']).is_some_and(|i| s.as_bytes()[i] == b'.') {
        let swap = |c| match c {
            '.' => '/',
            '/' => '.',
            c => c,
        };
        s = s.chars().map(swap).collect();
    }
    let s = path_simplify(&s);
    match s.strip_prefix('/') {
        Some(rest) if !rest.is_empty() => rest.into(),
        _ => s,
    }
}

fn sysctl_path(property: &str) -> Result<String> {
    let p = path_simplify(&format!("/proc/sys/{property}"));
    if path_is_normalized(&p) {
        Ok(p)
    } else {
        Err(Errno::EINVAL)
    }
}

/// `shadow` records the value.
pub fn sysctl_write_full(property: &str, value: &str, shadow: Option<&mut SysctlShadow>) -> Result {
    let p = sysctl_path(property)?;
    log_debug!("Setting '{p}' to '{value}'");
    if let Some(shadow) = shadow {
        shadow.insert(p.clone(), value.into());
    }
    let flags = WriteStringFileFlags::VERIFY_ON_FAILURE
        | WriteStringFileFlags::DISABLE_BUFFER
        | WriteStringFileFlags::SUPPRESS_REDUNDANT_VIRTUAL;
    write_string_file(&p, value, flags)
}

pub fn sysctl_write(property: &str, value: &str) -> Result {
    sysctl_write_full(property, value, None)
}

/// Restores the old value if the kernel does not return the new one. Some settings accept invalid
/// values, and only refuse to read them back.
pub fn sysctl_write_verify(property: &str, value: &str) -> Result {
    let original = sysctl_read(property).ok();
    if original.as_deref() == Some(value) {
        return Ok(());
    }
    let r = sysctl_write(property, value).and_then(|()| {
        if sysctl_read(property)? == value {
            Ok(())
        } else {
            Err(Errno::EINVAL)
        }
    });
    if r.is_err()
        && let Some(original) = original
    {
        let _ = sysctl_write(property, &original);
    }
    r
}

fn ip_property(af: i32, ifname: Option<&str>, property: &str) -> Result<String> {
    let dir = if af == libc::AF_MPLS {
        Some("mpls")
    } else {
        af_to_ipv4_ipv6(af)
    };
    let dir = dir.ok_or(Errno::EAFNOSUPPORT)?;
    match ifname {
        Some(ifname) if !ifname_valid_full(ifname, IfnameValidFlags::SPECIAL) => Err(Errno::EINVAL),
        Some(ifname) => Ok(format!("net/{dir}/conf/{ifname}/{property}")),
        None => Ok(format!("net/{dir}/{property}")),
    }
}

pub fn sysctl_write_ip_property(
    af: i32,
    ifname: Option<&str>,
    property: &str,
    value: &str,
    shadow: Option<&mut SysctlShadow>,
) -> Result {
    sysctl_write_full(&ip_property(af, ifname, property)?, value, shadow)
}

pub fn sysctl_write_ip_property_boolean(
    af: i32,
    ifname: Option<&str>,
    property: &str,
    value: bool,
    shadow: Option<&mut SysctlShadow>,
) -> Result {
    sysctl_write_ip_property(af, ifname, property, one_zero(value), shadow)
}

pub fn sysctl_write_ip_neighbor_property(
    af: i32,
    ifname: Option<&str>,
    property: &str,
    value: &str,
    shadow: Option<&mut SysctlShadow>,
) -> Result {
    let dir = af_to_ipv4_ipv6(af).ok_or(Errno::EAFNOSUPPORT)?;
    let ifname = ifname.unwrap_or("default");
    if !ifname_valid_full(ifname, IfnameValidFlags::SPECIAL) {
        return Err(Errno::EINVAL);
    }
    sysctl_write_full(
        &format!("net/{dir}/neigh/{ifname}/{property}"),
        value,
        shadow,
    )
}

pub fn sysctl_read(property: &str) -> Result<String> {
    let s = read_full_virtual_file_string(&sysctl_path(property)?)?;
    Ok(delete_trailing_chars(&s, NEWLINE).into())
}

pub fn sysctl_read_int(property: &str) -> Result<i32> {
    safe_atoi(&sysctl_read(property)?)
}

pub fn sysctl_read_unsigned(property: &str) -> Result<u32> {
    safe_atou(&sysctl_read(property)?)
}

pub fn sysctl_read_uint64(property: &str) -> Result<u64> {
    safe_atou64(&sysctl_read(property)?)
}

pub fn sysctl_read_ip_property(af: i32, ifname: Option<&str>, property: &str) -> Result<String> {
    sysctl_read(&ip_property(af, ifname, property)?)
}

pub fn sysctl_read_ip_property_int(af: i32, ifname: Option<&str>, property: &str) -> Result<i32> {
    safe_atoi(&sysctl_read_ip_property(af, ifname, property)?)
}

pub fn sysctl_read_ip_property_uint32(
    af: i32,
    ifname: Option<&str>,
    property: &str,
) -> Result<u32> {
    safe_atou(&sysctl_read_ip_property(af, ifname, property)?)
}

#[cfg(test)]
#[path = "tests/sysctl_util.rs"]
mod tests;
