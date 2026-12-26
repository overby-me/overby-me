//! `src/basic/hostname-util.c`

use std::sync::OnceLock;

use crate::env_file::parse_env_file;
use crate::env_util::secure_getenv;
use crate::os_util::parse_os_release;
use crate::string_util::{endswith_no_case, strv_case_in};
use crate::strv::strv_sort_uniq;
use crate::user_util::{ValidUserFlags, valid_user_group_name};
use crate::{Errno, Result};

/// Less than what DNS allows.
pub const LINUX_HOST_NAME_MAX: usize = 64;
pub const FALLBACK_HOSTNAME: &str = "localhost";

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ValidHostnameFlags: u32 {
        /// Accept a dot at the end of a name with several labels.
        const TRAILING_DOT = 1 << 0;
        /// Accept `.host`.
        const DOT_HOST = 1 << 1;
        /// Accept `?`, which stands for a digit derived from the machine ID.
        const QUESTION_MARK = 1 << 2;
        /// Accept `$`, which stands for a word from a list.
        const WORD_TOKEN = 1 << 3;
    }
}

/// What stands for something that depends on the machine.
pub const HOSTNAME_WILDCARDS: ValidHostnameFlags =
    ValidHostnameFlags::QUESTION_MARK.union(ValidHostnameFlags::WORD_TOKEN);

/// The default, with wildcards in it.
pub fn get_default_hostname_raw() -> String {
    if let Some(e) = secure_getenv("SYSTEMD_DEFAULT_HOSTNAME") {
        if hostname_is_valid(&e, HOSTNAME_WILDCARDS) {
            return e;
        }
        crate::log_debug!("Invalid hostname in $SYSTEMD_DEFAULT_HOSTNAME, ignoring: {e}");
    }
    match parse_os_release(None, ["DEFAULT_HOSTNAME"]) {
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to parse os-release, ignoring");
        }
        Ok([Some(f)]) if hostname_is_valid(&f, HOSTNAME_WILDCARDS) => return f,
        Ok([Some(f)]) => crate::log_debug!("Invalid hostname in os-release, ignoring: {f}"),
        Ok([None]) => {}
    }
    FALLBACK_HOSTNAME.to_owned()
}

/// Letters, digits and hyphens, as in RFC 5890, section 2.3.1.
pub fn valid_ldh_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-'
}

/// Whether this can be a host name or FQDN. Much stricter than what DNS accepts.
pub fn hostname_is_valid(s: &str, flags: ValidHostnameFlags) -> bool {
    if s.is_empty() {
        return false;
    }
    // How the host of containers is called.
    if s == ".host" {
        return flags.contains(ValidHostnameFlags::DOT_HOST);
    }
    let (mut dot, mut hyphen, mut n_dots) = (true, true, 0);
    for c in s.bytes() {
        match c {
            b'.' => {
                if dot || hyphen {
                    return false;
                }
                (dot, hyphen) = (true, false);
                n_dots += 1;
            }
            b'-' => {
                if dot {
                    return false;
                }
                (dot, hyphen) = (false, true);
            }
            _ => {
                let valid = valid_ldh_char(c)
                    || (c == b'?' && flags.contains(ValidHostnameFlags::QUESTION_MARK))
                    || (c == b'$' && flags.contains(ValidHostnameFlags::WORD_TOKEN));
                if !valid {
                    return false;
                }
                (dot, hyphen) = (false, false);
            }
        }
    }
    if dot && (n_dots < 2 || !flags.contains(ValidHostnameFlags::TRAILING_DOT)) {
        return false;
    }
    !hyphen && s.len() <= LINUX_HOST_NAME_MAX
}

/// Drops what is not valid. Possibly nothing is left.
pub fn hostname_cleanup(s: &str) -> String {
    let mut d = String::new();
    let (mut dot, mut hyphen) = (true, true);
    for c in s.bytes() {
        if d.len() >= LINUX_HOST_NAME_MAX {
            break;
        }
        match c {
            b'.' if dot || hyphen => continue,
            b'.' => (dot, hyphen) = (true, false),
            b'-' if dot => continue,
            b'-' => (dot, hyphen) = (false, true),
            _ if valid_ldh_char(c) || matches!(c, b'?' | b'$') => (dot, hyphen) = (false, false),
            _ => continue,
        }
        d.push(c.into());
    }
    d.truncate(d.trim_end_matches(['-', '.']).len());
    d
}

/// The names of RFC 6761, and localdomain.
pub fn is_localhost(hostname: &str) -> bool {
    strv_case_in(
        hostname,
        &[
            "localhost",
            "localhost.",
            "localhost.localdomain",
            "localhost.localdomain.",
        ],
    ) || [
        ".localhost",
        ".localhost.",
        ".localhost.localdomain",
        ".localhost.localdomain.",
    ]
    .iter()
    .any(|suffix| endswith_no_case(hostname, suffix).is_some())
}

/// The name that systemd-resolved makes up for the default gateway.
pub fn is_gateway_hostname(hostname: &str) -> bool {
    strv_case_in(hostname, &["_gateway", "_gateway."])
}

/// The name that systemd-resolved makes up for our address towards the default gateway.
pub fn is_outbound_hostname(hostname: &str) -> bool {
    strv_case_in(hostname, &["_outbound", "_outbound."])
}

pub fn is_dns_stub_hostname(hostname: &str) -> bool {
    strv_case_in(hostname, &["_localdnsstub", "_localdnsstub."])
}

pub fn is_dns_proxy_stub_hostname(hostname: &str) -> bool {
    strv_case_in(hostname, &["_localdnsproxy", "_localdnsproxy."])
}

fn overridable(cached: &'static OnceLock<String>, variable: &str, path: &str) -> &'static str {
    cached.get_or_init(|| secure_getenv(variable).unwrap_or_else(|| path.to_owned()))
}

pub fn etc_hostname() -> &'static str {
    static CACHED: OnceLock<String> = OnceLock::new();
    overridable(&CACHED, "SYSTEMD_ETC_HOSTNAME", "/etc/hostname")
}

pub fn etc_machine_info() -> &'static str {
    static CACHED: OnceLock<String> = OnceLock::new();
    overridable(&CACHED, "SYSTEMD_ETC_MACHINE_INFO", "/etc/machine-info")
}

pub fn get_pretty_hostname() -> Result<String> {
    let [n] = parse_env_file(etc_machine_info(), ["PRETTY_HOSTNAME"])?;
    n.filter(|n| !n.is_empty()).ok_or(Errno::ENXIO)
}

/// Splits `user@host`. Without the `@` it is all host. Empty parts are `None`.
pub fn split_user_at_host(s: &str) -> Result<(Option<&str>, Option<&str>)> {
    if s.is_empty() {
        return Err(Errno::EINVAL);
    }
    let some = |p: &'_ str| !p.is_empty();
    Ok(match s.split_once('@') {
        Some((user, host)) => (some(user).then_some(user), some(host).then_some(host)),
        None => (None, Some(s)),
    })
}

/// Whether this can be the argument of `--machine=`.
pub fn machine_spec_valid(s: &str) -> bool {
    let Ok((user, host)) = split_user_at_host(s) else {
        return false;
    };
    user.is_none_or(|u| {
        valid_user_group_name(u, ValidUserFlags::RELAX | ValidUserFlags::ALLOW_NUMERIC)
    }) && host.is_none_or(|h| hostname_is_valid(h, ValidHostnameFlags::DOT_HOST))
}

pub const MACHINE_TAGS_MAX: usize = 1024;

/// A name, or `name=value`.
pub fn machine_tag_is_valid(s: &str) -> bool {
    if s.is_empty() || s.len() >= 256 {
        return false;
    }
    // In front these could be taken for operators that add and remove tags.
    let key = s.split_once('=').map_or(s, |(key, _)| key);
    if s.starts_with(['-', '.', '=']) || key.ends_with(['-', '.']) {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-.=".contains(&b))
}

/// The key with the `=`, if there is one.
fn machine_tag_key(s: &str) -> Option<&str> {
    s.find('=').map(|at| &s[..=at])
}

/// Two different values for the same key are not valid.
pub fn machine_tag_list_is_valid<T: AsRef<str>>(l: &[T]) -> bool {
    l.len() <= MACHINE_TAGS_MAX
        && l.iter().enumerate().all(|(n, i)| {
            let i = i.as_ref();
            machine_tag_is_valid(i)
                && machine_tag_key(i).is_none_or(|key| {
                    l[..n]
                        .iter()
                        .map(AsRef::as_ref)
                        .all(|j| i == j || !j.starts_with(key))
                })
        })
}

/// Parses the `TAGS=` of /etc/machine-info, which are separated by colons, and sorts them. With
/// `graceful` invalid ones are left out, as well as further values of a key.
pub fn machine_tags_from_string(s: &str, graceful: bool) -> Result<Vec<String>> {
    let mut l: Vec<String> = s
        .split(':')
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect();
    strv_sort_uniq(&mut l);
    if !graceful {
        return if machine_tag_list_is_valid(&l) {
            Ok(l)
        } else {
            Err(Errno::EINVAL)
        };
    }
    let mut cleaned: Vec<String> = Vec::new();
    for (n, i) in l
        .into_iter()
        .filter(|i| machine_tag_is_valid(i))
        .enumerate()
    {
        if n >= MACHINE_TAGS_MAX {
            return Err(Errno::E2BIG);
        }
        if !machine_tag_key(&i).is_some_and(|key| cleaned.iter().any(|j| j.starts_with(key))) {
            cleaned.push(i);
        }
    }
    Ok(cleaned)
}

#[cfg(test)]
#[path = "tests/hostname_util.rs"]
mod tests;
