//! Upstream reports failure as a negative errno; here that is `Err(Errno)`.

pub use nix::errno::Errno;

pub type Result<T = ()> = std::result::Result<T, Errno>;

/// The errno of an I/O error, `EIO` for one the standard library made up.
pub fn errno_of(e: &std::io::Error) -> Errno {
    e.raw_os_error().map_or(Errno::EIO, Errno::from_raw)
}

/// `strerror()`, i.e. what `%m` prints.
pub fn strerror(e: Errno) -> String {
    errno_to_string(e as i32)
}

pub fn errno_to_string(e: i32) -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer outlives the call and its length is passed along.
    let r = unsafe { libc::strerror_r(e, buf.as_mut_ptr().cast(), buf.len()) };
    if r != 0 {
        return format!("Unknown error {e}");
    }
    let n = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Too new for the crate libc.
const EFTYPE: i32 = 134;

macro_rules! errno_table {
    ($($name:ident)*) => {
        /// The symbolic name, e.g. `ENOENT`.
        pub fn errno_to_name(e: i32) -> Option<&'static str> {
            if e == EFTYPE { return Some("EFTYPE"); }
            $(if e == libc::$name { return Some(stringify!($name)); })*
            None
        }

        /// Knows the aliases too, for which [`errno_to_name`] prefers the other name.
        pub fn errno_from_name(name: &str) -> Option<i32> {
            match name {
                "EFTYPE" => Some(EFTYPE),
                "EWOULDBLOCK" => Some(libc::EWOULDBLOCK),
                "EDEADLOCK" => Some(libc::EDEADLOCK),
                "ENOTSUP" => Some(libc::ENOTSUP),
                $(stringify!($name) => Some(libc::$name),)*
                _ => None,
            }
        }
    };
}

errno_table! {
    EPERM ENOENT ESRCH EINTR EIO ENXIO E2BIG ENOEXEC EBADF ECHILD EAGAIN ENOMEM EACCES EFAULT
    ENOTBLK EBUSY EEXIST EXDEV ENODEV ENOTDIR EISDIR EINVAL ENFILE EMFILE ENOTTY ETXTBSY EFBIG
    ENOSPC ESPIPE EROFS EMLINK EPIPE EDOM ERANGE EDEADLK ENAMETOOLONG ENOLCK ENOSYS ENOTEMPTY
    ELOOP ENOMSG EIDRM ECHRNG EL2NSYNC EL3HLT EL3RST ELNRNG EUNATCH ENOCSI EL2HLT EBADE EBADR
    EXFULL ENOANO EBADRQC EBADSLT EBFONT ENOSTR ENODATA ETIME ENOSR ENONET ENOPKG EREMOTE ENOLINK
    EADV ESRMNT ECOMM EPROTO EMULTIHOP EDOTDOT EBADMSG EOVERFLOW ENOTUNIQ EBADFD EREMCHG ELIBACC
    ELIBBAD ELIBSCN ELIBMAX ELIBEXEC EILSEQ ERESTART ESTRPIPE EUSERS ENOTSOCK EDESTADDRREQ
    EMSGSIZE EPROTOTYPE ENOPROTOOPT EPROTONOSUPPORT ESOCKTNOSUPPORT EOPNOTSUPP EPFNOSUPPORT
    EAFNOSUPPORT EADDRINUSE EADDRNOTAVAIL ENETDOWN ENETUNREACH ENETRESET ECONNABORTED ECONNRESET
    ENOBUFS EISCONN ENOTCONN ESHUTDOWN ETOOMANYREFS ETIMEDOUT ECONNREFUSED EHOSTDOWN EHOSTUNREACH
    EALREADY EINPROGRESS ESTALE EUCLEAN ENOTNAM ENAVAIL EISNAM EREMOTEIO EDQUOT ENOMEDIUM
    EMEDIUMTYPE ECANCELED ENOKEY EKEYEXPIRED EKEYREVOKED EKEYREJECTED EOWNERDEAD ENOTRECOVERABLE
    ERFKILL EHWPOISON
}

/// Upstream's `ERRNO_IS_NOT_SUPPORTED()`.
pub fn errno_is_not_supported(e: Errno) -> bool {
    matches!(
        e,
        Errno::EOPNOTSUPP
            | Errno::ENOTTY
            | Errno::ENOSYS
            | Errno::EAFNOSUPPORT
            | Errno::EPFNOSUPPORT
            | Errno::EPROTONOSUPPORT
            | Errno::ESOCKTNOSUPPORT
            | Errno::ENOPROTOOPT
    )
}

/// Upstream's `ERRNO_IS_IOCTL_NOT_SUPPORTED()`.
pub fn errno_is_ioctl_not_supported(e: Errno) -> bool {
    errno_is_not_supported(e) || e == Errno::EINVAL
}

/// Upstream's `ERRNO_IS_XATTR_ABSENT()`.
pub fn errno_is_xattr_absent(e: Errno) -> bool {
    matches!(e, Errno::ENODATA | Errno::ENOENT) || errno_is_not_supported(e)
}

/// Upstream's `ERRNO_IS_DISK_SPACE()`.
pub fn errno_is_disk_space(e: Errno) -> bool {
    matches!(e, Errno::ENOSPC | Errno::EDQUOT | Errno::EFBIG)
}

/// Upstream's `ERRNO_IS_DEVICE_ABSENT_OR_EMPTY()`.
pub fn errno_is_device_absent_or_empty(e: Errno) -> bool {
    errno_is_device_absent(e) || e == Errno::ENOMEDIUM
}

/// Upstream's `ERRNO_IS_PRIVILEGE()`.
pub fn errno_is_privilege(e: Errno) -> bool {
    matches!(e, Errno::EACCES | Errno::EPERM)
}

/// Upstream's `ERRNO_IS_RESOURCE()`.
pub fn errno_is_resource(e: Errno) -> bool {
    matches!(e, Errno::EMFILE | Errno::ENFILE | Errno::ENOMEM)
}

/// Upstream's `ERRNO_IS_DISCONNECT()`.
pub fn errno_is_disconnect(e: Errno) -> bool {
    matches!(
        e,
        Errno::ECONNABORTED
            | Errno::ECONNREFUSED
            | Errno::ECONNRESET
            | Errno::EHOSTDOWN
            | Errno::EHOSTUNREACH
            | Errno::ENETDOWN
            | Errno::ENETRESET
            | Errno::ENETUNREACH
            | Errno::ENONET
            | Errno::ENOPROTOOPT
            | Errno::ENOTCONN
            | Errno::EPIPE
            | Errno::EPROTO
            | Errno::ESHUTDOWN
            | Errno::ETIMEDOUT
    )
}

/// Upstream's `ERRNO_IS_TRANSIENT()`.
pub fn errno_is_transient(e: Errno) -> bool {
    matches!(e, Errno::EAGAIN | Errno::EINTR)
}

/// Upstream's `ERRNO_IS_ACCEPT_AGAIN()`.
pub fn errno_is_accept_again(e: Errno) -> bool {
    errno_is_disconnect(e) || errno_is_transient(e) || e == Errno::EOPNOTSUPP
}

/// Upstream's `ERRNO_IS_DEVICE_ABSENT()`.
pub fn errno_is_device_absent(e: Errno) -> bool {
    matches!(e, Errno::ENODEV | Errno::ENXIO | Errno::ENOENT)
}

/// Upstream's `ERRNO_IS_FS_WRITE_REFUSED()`.
pub fn errno_is_fs_write_refused(e: Errno) -> bool {
    matches!(e, Errno::EROFS) || errno_is_privilege(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        assert_eq!(errno_to_name(libc::ENOENT), Some("ENOENT"));
        assert_eq!(errno_from_name("EAGAIN"), Some(libc::EAGAIN));
        assert_eq!(errno_from_name("ENOTANERRNO"), None);
        assert_eq!(strerror(Errno::ENOENT), "No such file or directory");
    }
}
