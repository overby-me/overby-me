use crate::errno::errno_of;
use crate::{Errno, Result};

/// How to print an interface that has no name (anymore).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatIfnameFlag {
    /// Fail with `ENXIO`.
    Name,
    Ifindex,
    /// The number with a `%` in front.
    IfindexWithPercent,
}

pub fn format_ifname_full(ifindex: i32, flag: FormatIfnameFlag) -> Result<String> {
    if ifindex <= 0 {
        return Err(Errno::EINVAL);
    }
    let mut buf = [0u8; libc::IF_NAMESIZE];
    // SAFETY: the buffer has the size the function wants.
    if !unsafe { libc::if_indextoname(ifindex as u32, buf.as_mut_ptr().cast()) }.is_null() {
        let n = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        return Ok(String::from_utf8_lossy(&buf[..n]).into_owned());
    }
    match flag {
        FormatIfnameFlag::Name => Err(errno_of(&std::io::Error::last_os_error())),
        FormatIfnameFlag::Ifindex => Ok(ifindex.to_string()),
        FormatIfnameFlag::IfindexWithPercent => Ok(format!("%{ifindex}")),
    }
}

pub fn format_ifname(ifindex: i32) -> Result<String> {
    format_ifname_full(ifindex, FormatIfnameFlag::Name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_interfaces_show_their_number() {
        assert_eq!(format_ifname(1).unwrap(), "lo");
        assert_eq!(format_ifname(i32::MAX), Err(Errno::ENXIO));
        assert_eq!(format_ifname(0), Err(Errno::EINVAL));
        assert_eq!(
            format_ifname_full(i32::MAX, FormatIfnameFlag::Ifindex).unwrap(),
            "2147483647"
        );
        assert_eq!(
            format_ifname_full(i32::MAX, FormatIfnameFlag::IfindexWithPercent).unwrap(),
            "%2147483647"
        );
    }
}
