use crate::af_list::{af_from_ipv4_ipv6, af_from_name};
use crate::conf_log;
use crate::conf_parser::{ParseContext, log_syntax_invalid_utf8};
use crate::errno::{Errno, Result};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::ip_protocol_list::ip_protocol_from_tcp_udp;
use crate::log::{LOG_ERR, LOG_WARNING, SyntaxLocation};
use crate::mountpoint_util::path_below_api_vfs;
use crate::parse_util::parse_ip_port_range;
use crate::path_util::{
    path_is_absolute, path_is_normalized, path_is_valid, path_simplify_full, path_startswith,
};
use crate::utf8::utf8_is_valid;
use indexmap::IndexSet;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct PathSimplifyWarnFlags: u32 {
        /// Unless set the messages end in "ignoring".
        const CHECK_FATAL = 1 << 0;
        const CHECK_ABSOLUTE = 1 << 1;
        const CHECK_RELATIVE = 1 << 2;
        const KEEP_TRAILING_SLASH = 1 << 3;
        const CHECK_NON_API_VFS = 1 << 4;
        const CHECK_NON_API_VFS_DEV_OK = 1 << 5;
    }
}

fn validate_api_vfs(path: &str, flags: PathSimplifyWarnFlags) -> bool {
    use PathSimplifyWarnFlags as F;
    !flags.intersects(F::CHECK_NON_API_VFS | F::CHECK_NON_API_VFS_DEV_OK)
        || !path_below_api_vfs(path)
        || (flags.contains(F::CHECK_NON_API_VFS_DEV_OK) && path_startswith(path, "/dev").is_some())
}

/// Returns the simplified path. `EINVAL` if it is not acceptable, which was logged then.
pub fn path_simplify_and_warn<'a>(
    path: &str,
    flags: PathSimplifyWarnFlags,
    at: impl Into<SyntaxLocation<'a>>,
    lvalue: &str,
) -> Result<String> {
    use PathSimplifyWarnFlags as F;
    let at = at.into();
    let fatal = flags.contains(F::CHECK_FATAL);
    let (level, suffix) = if fatal {
        (LOG_ERR, "")
    } else {
        (LOG_WARNING, ", ignoring")
    };

    // Unlike str this refuses noncharacters.
    if !utf8_is_valid(path) {
        return Err(log_syntax_invalid_utf8(at, LOG_ERR, path.as_bytes()));
    }

    let absolute = path_is_absolute(path);
    if !absolute && flags.contains(F::CHECK_ABSOLUTE) {
        conf_log!(at, level, "{lvalue}= path is not absolute{suffix}: {path}");
        return Err(Errno::EINVAL);
    }
    if absolute && flags.contains(F::CHECK_RELATIVE) {
        conf_log!(at, level, "{lvalue}= path is absolute{suffix}: {path}");
        return Err(Errno::EINVAL);
    }

    let path = path_simplify_full(path, flags.contains(F::KEEP_TRAILING_SLASH));
    if !path_is_valid(&path) {
        conf_log!(
            at,
            level,
            "{lvalue}= path has invalid length ({} bytes){suffix}.",
            path.len()
        );
        return Err(Errno::EINVAL);
    }
    if !path_is_normalized(&path) {
        conf_log!(
            at,
            level,
            "{lvalue}= path is not normalized{suffix}: {path}"
        );
        return Err(Errno::EINVAL);
    }
    if !validate_api_vfs(&path, flags) {
        let suffix = if fatal { ", refusing" } else { suffix };
        conf_log!(at, level, "{lvalue}= path is below API VFS{suffix}: {path}");
        return Err(Errno::EINVAL);
    }
    Ok(path)
}

/// Applies a list of address families, which is inverted by a leading `~`, to what was configured
/// before. The empty string resets it, `none` allows nothing.
pub fn parse_address_families(
    rvalue: &str,
    families: &mut IndexSet<i32>,
    is_allowlist: &mut bool,
) -> Result {
    if rvalue.is_empty() || rvalue == "none" {
        families.clear();
        *is_allowlist = !rvalue.is_empty();
        return Ok(());
    }

    let (invert, rvalue) = match rvalue.strip_prefix('~') {
        Some(rest) => (true, rest),
        None => (false, rvalue),
    };
    // The first assignment decides what kind of list this is.
    if families.is_empty() {
        *is_allowlist = !invert;
    }

    let mut p = Some(rvalue);
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::UNQUOTE)? {
        let af = af_from_name(&word)?;
        if invert != *is_allowlist {
            families.insert(af);
        } else {
            families.shift_remove(&af);
        }
    }
    Ok(())
}

/// What SocketBindAllow= and SocketBindDeny= apply to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketBindItem {
    /// `AF_UNSPEC` for both.
    pub address_family: i32,
    /// 0 for both.
    pub ip_protocol: i32,
    /// 0 for all.
    pub nr_ports: u16,
    pub port_min: u16,
}

/// `[address family:][protocol:]port[-port]`, or `any` for the ports.
pub fn parse_socket_bind_item(s: &str) -> Result<SocketBindItem> {
    let mut item = SocketBindItem::default();
    let parsers: [fn(&str, &mut SocketBindItem) -> Result; 3] = [
        |token, item| {
            item.address_family = af_from_ipv4_ipv6(token);
            if item.address_family == libc::AF_UNSPEC {
                Err(Errno::EINVAL)
            } else {
                Ok(())
            }
        },
        |token, item| {
            item.ip_protocol = ip_protocol_from_tcp_udp(token)?;
            Ok(())
        },
        |token, item| {
            if token == "any" {
                (item.nr_ports, item.port_min) = (0, 0);
                return Ok(());
            }
            let (min, max) = parse_ip_port_range(token, true)?;
            // All 65536 ports wrap around to 0, which means the same.
            (item.nr_ports, item.port_min) = ((max - min).wrapping_add(1), min);
            Ok(())
        },
    ];
    if s.is_empty() {
        return Err(Errno::EINVAL);
    }

    // Each of them applies to one token at most, in this order.
    let mut parsers = parsers.into_iter();
    let mut p = Some(s);
    while let Some(token) =
        extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
    {
        if token.is_empty() {
            return Err(Errno::EINVAL);
        }
        let mut r = Err(Errno::EINVAL);
        for parse in parsers.by_ref() {
            r = parse(&token, &mut item);
            if r.is_ok() {
                break;
            }
        }
        r?;
        if parsers.len() == 0 {
            break;
        }
    }
    if p.is_some() {
        Err(Errno::EINVAL)
    } else {
        Ok(item)
    }
}

/// `-` is taken as it is, for the program to tell it from the default. `ltype` tells whether a bad value is an
/// error, `ENOEXEC`.
pub fn config_parse_path_or_ignore(
    c: &ParseContext<'_>,
    data: &mut Option<String>,
) -> Result<bool> {
    if c.rvalue == "-" {
        *data = Some("-".into());
        return Ok(true);
    }
    crate::conf_parser::config_parse_path(c, data)
}

#[cfg(test)]
#[path = "tests/parse_helpers.rs"]
mod tests;
