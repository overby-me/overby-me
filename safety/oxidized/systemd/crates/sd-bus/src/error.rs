//! Bus errors and their mapping to and from errno.

use crate::names;
use sd_basic::errno::{errno_from_name, errno_to_name, errno_to_string};
use sd_basic::utf8::utf8_escape_non_printable;
use sd_basic::{Errno, Result};

/// A D-Bus error: the reverse domain name and the human readable message, empty if there is none.
#[derive(Clone, Debug)]
pub struct Error {
    pub name: String,
    pub message: String,
    /// What a local function failed with. The name alone is lossy (EPERM and EACCES share one).
    errno: Option<Errno>,
}

impl PartialEq for Error {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.message == other.message
    }
}

impl Eq for Error {}

/// For messages, whose text the caller makes.
impl sd_basic::log::ToErrno for Error {
    fn to_errno(&self) -> Errno {
        self.errno()
    }
}

impl Error {
    /// `sd_bus_error_setf()`
    pub fn new(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: utf8_escape_non_printable(message.into()),
            errno: None,
        }
    }

    /// `sd_bus_error_set_errnof()`
    pub fn from_errno(errno: Errno, message: impl Into<String>) -> Self {
        Self {
            name: errno_to_bus_error_name(errno),
            message: message.into(),
            errno: Some(errno),
        }
    }

    pub fn errno(&self) -> Errno {
        self.errno
            .unwrap_or_else(|| bus_error_name_to_errno(&self.name))
    }

    pub fn has_name(&self, name: &str) -> bool {
        self.name == name
    }

    pub fn has_names(&self, names: &[&str]) -> bool {
        names.contains(&self.name.as_str())
    }

    /// `bus_error_message()`: what to show to a human.
    pub fn bus_error_message(&self) -> String {
        // The D-Bus server is a little too verbose with this one.
        if self.has_name(names::SD_BUS_ERROR_ACCESS_DENIED) {
            return "Access denied".into();
        }

        if !self.message.is_empty() {
            return self.message.clone();
        }

        errno_to_string(self.errno() as i32)
    }
}

impl From<Errno> for Error {
    /// `sd_bus_error_set_errno()`
    fn from(errno: Errno) -> Self {
        Self::from_errno(errno, errno_to_string(errno as i32))
    }
}

impl From<Error> for Errno {
    fn from(e: Error) -> Errno {
        e.errno()
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.bus_error_message())
    }
}

impl std::error::Error for Error {}

/// EIO for a name nobody knows.
pub fn bus_error_name_to_errno(name: &str) -> Errno {
    if let Some(p) = name.strip_prefix("System.Error.") {
        return errno_from_name(p).map_or(Errno::EIO, Errno::from_raw);
    }

    ERROR_MAP
        .iter()
        .find(|(n, _)| *n == name)
        .map_or(Errno::EIO, |(_, e)| *e)
}

fn errno_to_bus_error_name(errno: Errno) -> String {
    let name = match errno {
        Errno::ENOMEM => names::SD_BUS_ERROR_NO_MEMORY,
        Errno::EPERM | Errno::EACCES => names::SD_BUS_ERROR_ACCESS_DENIED,
        Errno::EINVAL => names::SD_BUS_ERROR_INVALID_ARGS,
        Errno::ESRCH => names::SD_BUS_ERROR_UNIX_PROCESS_ID_UNKNOWN,
        Errno::ENOENT => names::SD_BUS_ERROR_FILE_NOT_FOUND,
        Errno::EEXIST => names::SD_BUS_ERROR_FILE_EXISTS,
        Errno::ETIMEDOUT | Errno::ETIME => names::SD_BUS_ERROR_TIMEOUT,
        Errno::EIO => names::SD_BUS_ERROR_IO_ERROR,
        Errno::ENETRESET | Errno::ECONNABORTED | Errno::ECONNRESET => {
            names::SD_BUS_ERROR_DISCONNECTED
        }
        Errno::EOPNOTSUPP => names::SD_BUS_ERROR_NOT_SUPPORTED,
        Errno::EADDRNOTAVAIL => names::SD_BUS_ERROR_BAD_ADDRESS,
        Errno::ENOBUFS => names::SD_BUS_ERROR_LIMITS_EXCEEDED,
        Errno::EADDRINUSE => names::SD_BUS_ERROR_ADDRESS_IN_USE,
        Errno::EBADMSG => names::SD_BUS_ERROR_INCONSISTENT_MESSAGE,
        // A name part must not start with a digit, so an errno without a name cannot be spelled.
        _ => {
            return errno_to_name(errno as i32).map_or_else(
                || names::SD_BUS_ERROR_FAILED.into(),
                |n| format!("System.Error.{n}"),
            );
        }
    };
    name.into()
}

/// What an operation that may fail with a remote or local bus error returns.
pub type BusResult<T = ()> = std::result::Result<T, Error>;

/// For callers that only care about the errno.
pub fn to_errno<T>(r: BusResult<T>) -> Result<T> {
    r.map_err(|e| e.errno())
}

const ERROR_MAP: &[(&str, Errno)] = &[
    (names::SD_BUS_ERROR_FAILED, Errno::EACCES),
    (names::SD_BUS_ERROR_NO_MEMORY, Errno::ENOMEM),
    (names::SD_BUS_ERROR_SERVICE_UNKNOWN, Errno::EHOSTUNREACH),
    (names::SD_BUS_ERROR_NAME_HAS_NO_OWNER, Errno::ENXIO),
    (names::SD_BUS_ERROR_NO_REPLY, Errno::ETIMEDOUT),
    (names::SD_BUS_ERROR_IO_ERROR, Errno::EIO),
    (names::SD_BUS_ERROR_BAD_ADDRESS, Errno::EADDRNOTAVAIL),
    (names::SD_BUS_ERROR_NOT_SUPPORTED, Errno::EOPNOTSUPP),
    (names::SD_BUS_ERROR_LIMITS_EXCEEDED, Errno::ENOBUFS),
    (names::SD_BUS_ERROR_ACCESS_DENIED, Errno::EACCES),
    (names::SD_BUS_ERROR_AUTH_FAILED, Errno::EACCES),
    (names::SD_BUS_ERROR_NO_SERVER, Errno::EHOSTDOWN),
    (names::SD_BUS_ERROR_TIMEOUT, Errno::ETIMEDOUT),
    (names::SD_BUS_ERROR_NO_NETWORK, Errno::ENONET),
    (names::SD_BUS_ERROR_ADDRESS_IN_USE, Errno::EADDRINUSE),
    (names::SD_BUS_ERROR_DISCONNECTED, Errno::ECONNRESET),
    (names::SD_BUS_ERROR_INVALID_ARGS, Errno::EINVAL),
    (names::SD_BUS_ERROR_FILE_NOT_FOUND, Errno::ENOENT),
    (names::SD_BUS_ERROR_FILE_EXISTS, Errno::EEXIST),
    (names::SD_BUS_ERROR_UNKNOWN_METHOD, Errno::EBADR),
    (names::SD_BUS_ERROR_UNKNOWN_OBJECT, Errno::EBADR),
    (names::SD_BUS_ERROR_UNKNOWN_INTERFACE, Errno::EBADR),
    (names::SD_BUS_ERROR_UNKNOWN_PROPERTY, Errno::EBADR),
    (names::SD_BUS_ERROR_PROPERTY_READ_ONLY, Errno::EROFS),
    (names::SD_BUS_ERROR_UNIX_PROCESS_ID_UNKNOWN, Errno::ESRCH),
    (names::SD_BUS_ERROR_INVALID_SIGNATURE, Errno::EINVAL),
    (names::SD_BUS_ERROR_INCONSISTENT_MESSAGE, Errno::EBADMSG),
    (names::SD_BUS_ERROR_TIMED_OUT, Errno::ETIMEDOUT),
    (names::SD_BUS_ERROR_MATCH_RULE_NOT_FOUND, Errno::ENOENT),
    (names::SD_BUS_ERROR_MATCH_RULE_INVALID, Errno::EINVAL),
    (
        names::SD_BUS_ERROR_INTERACTIVE_AUTHORIZATION_REQUIRED,
        Errno::EACCES,
    ),
    (names::SD_BUS_ERROR_INVALID_FILE_CONTENT, Errno::EINVAL),
    (
        names::SD_BUS_ERROR_SELINUX_SECURITY_CONTEXT_UNKNOWN,
        Errno::ESRCH,
    ),
    (names::SD_BUS_ERROR_OBJECT_PATH_IN_USE, Errno::EBUSY),
    (names::BUS_ERROR_NO_SUCH_UNIT, Errno::ENOENT),
    (names::BUS_ERROR_NO_SUCH_PROCESS, Errno::ESRCH),
    (names::BUS_ERROR_NO_UNIT_FOR_PID, Errno::ESRCH),
    (names::BUS_ERROR_NO_UNIT_FOR_INVOCATION_ID, Errno::ENOENT),
    (names::BUS_ERROR_UNIT_EXISTS, Errno::EEXIST),
    (names::BUS_ERROR_LOAD_FAILED, Errno::EIO),
    (names::BUS_ERROR_BAD_UNIT_SETTING, Errno::ENOEXEC),
    (names::BUS_ERROR_JOB_FAILED, Errno::EREMOTEIO),
    (names::BUS_ERROR_NO_SUCH_JOB, Errno::ENOENT),
    (names::BUS_ERROR_NOT_SUBSCRIBED, Errno::EINVAL),
    (names::BUS_ERROR_ALREADY_SUBSCRIBED, Errno::EINVAL),
    (names::BUS_ERROR_ONLY_BY_DEPENDENCY, Errno::EINVAL),
    (
        names::BUS_ERROR_TRANSACTION_JOBS_CONFLICTING,
        Errno::EDEADLK,
    ),
    (names::BUS_ERROR_TRANSACTION_ORDER_IS_CYCLIC, Errno::EDEADLK),
    (names::BUS_ERROR_TRANSACTION_IS_DESTRUCTIVE, Errno::EDEADLK),
    (names::BUS_ERROR_UNIT_MASKED, Errno::ERFKILL),
    (names::BUS_ERROR_UNIT_GENERATED, Errno::EADDRNOTAVAIL),
    (names::BUS_ERROR_UNIT_LINKED, Errno::ELOOP),
    (names::BUS_ERROR_JOB_TYPE_NOT_APPLICABLE, Errno::EBADR),
    (
        names::BUS_ERROR_CONCURRENCY_LIMIT_REACHED,
        Errno::ETOOMANYREFS,
    ),
    (names::BUS_ERROR_NO_ISOLATION, Errno::EPERM),
    (names::BUS_ERROR_SHUTTING_DOWN, Errno::ECANCELED),
    (names::BUS_ERROR_SCOPE_NOT_RUNNING, Errno::EHOSTDOWN),
    (names::BUS_ERROR_NO_SUCH_DYNAMIC_USER, Errno::ESRCH),
    (names::BUS_ERROR_NOT_REFERENCED, Errno::EUNATCH),
    (names::BUS_ERROR_UNIT_BUSY, Errno::EBUSY),
    (names::BUS_ERROR_UNIT_INACTIVE, Errno::EHOSTDOWN),
    (names::BUS_ERROR_FREEZE_CANCELLED, Errno::ECANCELED),
    (
        names::BUS_ERROR_FILE_DESCRIPTOR_STORE_DISABLED,
        Errno::EHOSTDOWN,
    ),
    (names::BUS_ERROR_FROZEN_BY_PARENT, Errno::EDEADLK),
    (names::BUS_ERROR_NO_SUCH_MACHINE, Errno::ENXIO),
    (names::BUS_ERROR_NO_SUCH_IMAGE, Errno::ENOENT),
    (names::BUS_ERROR_NO_MACHINE_FOR_PID, Errno::ENXIO),
    (names::BUS_ERROR_MACHINE_EXISTS, Errno::EEXIST),
    (names::BUS_ERROR_NO_PRIVATE_NETWORKING, Errno::ENOSYS),
    (names::BUS_ERROR_NO_SUCH_USER_MAPPING, Errno::ENXIO),
    (names::BUS_ERROR_NO_SUCH_GROUP_MAPPING, Errno::ENXIO),
    (names::BUS_ERROR_NO_SUCH_PORTABLE_IMAGE, Errno::ENOENT),
    (names::BUS_ERROR_BAD_PORTABLE_IMAGE_TYPE, Errno::EMEDIUMTYPE),
    (names::BUS_ERROR_NO_MATCHING_UNIT_FILES, Errno::ENOENT),
    (names::BUS_ERROR_NO_SUCH_SESSION, Errno::ENXIO),
    (names::BUS_ERROR_NO_SESSION_FOR_PID, Errno::ENXIO),
    (names::BUS_ERROR_NO_SUCH_USER, Errno::ENXIO),
    (names::BUS_ERROR_NO_USER_FOR_PID, Errno::ENXIO),
    (names::BUS_ERROR_NO_SUCH_SEAT, Errno::ENXIO),
    (names::BUS_ERROR_SESSION_NOT_ON_SEAT, Errno::EINVAL),
    (names::BUS_ERROR_NOT_IN_CONTROL, Errno::EINVAL),
    (names::BUS_ERROR_DEVICE_IS_TAKEN, Errno::EINVAL),
    (names::BUS_ERROR_DEVICE_NOT_TAKEN, Errno::EINVAL),
    (names::BUS_ERROR_OPERATION_IN_PROGRESS, Errno::EINPROGRESS),
    (names::BUS_ERROR_SLEEP_VERB_NOT_SUPPORTED, Errno::EOPNOTSUPP),
    (names::BUS_ERROR_SESSION_BUSY, Errno::EBUSY),
    (names::BUS_ERROR_NOT_YOUR_DEVICE, Errno::EPERM),
    (
        names::BUS_ERROR_DESIGNATED_MAINTENANCE_TIME_NOT_SCHEDULED,
        Errno::EBADSLT,
    ),
    (names::BUS_ERROR_BLOCKED_BY_INHIBITOR_LOCK, Errno::EACCES),
    (
        names::BUS_ERROR_AUTOMATIC_TIME_SYNC_ENABLED,
        Errno::EALREADY,
    ),
    (names::BUS_ERROR_NO_NTP_SUPPORT, Errno::EOPNOTSUPP),
    (names::BUS_ERROR_NO_NAME_SERVERS, Errno::ESRCH),
    (names::BUS_ERROR_INVALID_REPLY, Errno::EINVAL),
    (names::BUS_ERROR_NO_SUCH_RR, Errno::ENOENT),
    (names::BUS_ERROR_CNAME_LOOP, Errno::EDEADLK),
    (names::BUS_ERROR_ABORTED, Errno::ECANCELED),
    (names::BUS_ERROR_NO_SUCH_SERVICE, Errno::EUNATCH),
    (
        names::BUS_ERROR_INCONSISTENT_SERVICE_RECORDS,
        Errno::EUNATCH,
    ),
    (names::BUS_ERROR_DNSSEC_FAILED, Errno::EHOSTUNREACH),
    (names::BUS_ERROR_NO_TRUST_ANCHOR, Errno::EHOSTUNREACH),
    (names::BUS_ERROR_RR_TYPE_UNSUPPORTED, Errno::EOPNOTSUPP),
    (names::BUS_ERROR_NO_SUCH_LINK, Errno::ENXIO),
    (names::BUS_ERROR_LINK_BUSY, Errno::EBUSY),
    (names::BUS_ERROR_NETWORK_DOWN, Errno::ENETDOWN),
    (names::BUS_ERROR_NO_SOURCE, Errno::ESRCH),
    (names::BUS_ERROR_STUB_LOOP, Errno::ELOOP),
    (names::BUS_ERROR_NO_SUCH_DNSSD_SERVICE, Errno::ENOENT),
    (names::BUS_ERROR_DNSSD_SERVICE_EXISTS, Errno::EEXIST),
    (names::BUS_ERROR_NO_SUCH_DELEGATE, Errno::ENXIO),
    (names::BUS_ERROR_DNS_FORMERR, Errno::EBADMSG),
    (names::BUS_ERROR_DNS_SERVFAIL, Errno::EHOSTDOWN),
    (names::BUS_ERROR_DNS_NXDOMAIN, Errno::ENXIO),
    (names::BUS_ERROR_DNS_NOTIMP, Errno::ENOSYS),
    (names::BUS_ERROR_DNS_REFUSED, Errno::EACCES),
    (names::BUS_ERROR_DNS_YXDOMAIN, Errno::EEXIST),
    (names::BUS_ERROR_DNS_YRRSET, Errno::EEXIST),
    (names::BUS_ERROR_DNS_NXRRSET, Errno::ENOENT),
    (names::BUS_ERROR_DNS_NOTAUTH, Errno::EACCES),
    (names::BUS_ERROR_DNS_NOTZONE, Errno::EREMOTE),
    (names::BUS_ERROR_DNS_BADVERS, Errno::EBADMSG),
    (names::BUS_ERROR_DNS_BADKEY, Errno::EKEYREJECTED),
    (names::BUS_ERROR_DNS_BADTIME, Errno::EBADMSG),
    (names::BUS_ERROR_DNS_BADMODE, Errno::EBADMSG),
    (names::BUS_ERROR_DNS_BADNAME, Errno::EBADMSG),
    (names::BUS_ERROR_DNS_BADALG, Errno::EBADMSG),
    (names::BUS_ERROR_DNS_BADTRUNC, Errno::EBADMSG),
    (names::BUS_ERROR_DNS_BADCOOKIE, Errno::EBADR),
    (names::BUS_ERROR_NO_SUCH_TRANSFER, Errno::ENXIO),
    (names::BUS_ERROR_TRANSFER_IN_PROGRESS, Errno::EBUSY),
    (names::BUS_ERROR_NO_PRODUCT_UUID, Errno::EOPNOTSUPP),
    (names::BUS_ERROR_NO_HARDWARE_SERIAL, Errno::EOPNOTSUPP),
    (names::BUS_ERROR_FIELD_NOT_SET, Errno::ENODATA),
    (names::BUS_ERROR_FILE_IS_PROTECTED, Errno::EACCES),
    (names::BUS_ERROR_READ_ONLY_FILESYSTEM, Errno::EROFS),
    (names::BUS_ERROR_SPEED_METER_INACTIVE, Errno::EOPNOTSUPP),
    (names::BUS_ERROR_UNMANAGED_INTERFACE, Errno::EOPNOTSUPP),
    (names::BUS_ERROR_NETWORK_ALREADY_RELOADING, Errno::EBUSY),
    (names::BUS_ERROR_NO_SUCH_HOME, Errno::EEXIST),
    (names::BUS_ERROR_UID_IN_USE, Errno::EEXIST),
    (names::BUS_ERROR_USER_NAME_EXISTS, Errno::EEXIST),
    (names::BUS_ERROR_HOME_EXISTS, Errno::EEXIST),
    (names::BUS_ERROR_HOME_ALREADY_ACTIVE, Errno::EALREADY),
    (names::BUS_ERROR_HOME_ALREADY_FIXATED, Errno::EALREADY),
    (names::BUS_ERROR_HOME_UNFIXATED, Errno::EADDRNOTAVAIL),
    (names::BUS_ERROR_HOME_NOT_ACTIVE, Errno::EALREADY),
    (names::BUS_ERROR_HOME_ABSENT, Errno::EREMOTE),
    (names::BUS_ERROR_HOME_BUSY, Errno::EBUSY),
    (names::BUS_ERROR_BAD_PASSWORD, Errno::ENOKEY),
    (names::BUS_ERROR_LOW_PASSWORD_QUALITY, Errno::EUCLEAN),
    (names::BUS_ERROR_BAD_PASSWORD_AND_NO_TOKEN, Errno::EBADSLT),
    (names::BUS_ERROR_TOKEN_PIN_NEEDED, Errno::ENOANO),
    (
        names::BUS_ERROR_TOKEN_PROTECTED_AUTHENTICATION_PATH_NEEDED,
        Errno::ERFKILL,
    ),
    (
        names::BUS_ERROR_TOKEN_USER_PRESENCE_NEEDED,
        Errno::EMEDIUMTYPE,
    ),
    (
        names::BUS_ERROR_TOKEN_USER_VERIFICATION_NEEDED,
        Errno::ENOCSI,
    ),
    (names::BUS_ERROR_TOKEN_ACTION_TIMEOUT, Errno::ENOSTR),
    (names::BUS_ERROR_TOKEN_PIN_LOCKED, Errno::EOWNERDEAD),
    (names::BUS_ERROR_TOKEN_BAD_PIN, Errno::ENOLCK),
    (
        names::BUS_ERROR_TOKEN_BAD_PIN_FEW_TRIES_LEFT,
        Errno::ETOOMANYREFS,
    ),
    (names::BUS_ERROR_TOKEN_BAD_PIN_ONE_TRY_LEFT, Errno::EUCLEAN),
    (names::BUS_ERROR_BAD_SIGNATURE, Errno::EKEYREJECTED),
    (names::BUS_ERROR_HOME_RECORD_MISMATCH, Errno::EUCLEAN),
    (names::BUS_ERROR_HOME_RECORD_DOWNGRADE, Errno::ESTALE),
    (names::BUS_ERROR_HOME_RECORD_SIGNED, Errno::EROFS),
    (names::BUS_ERROR_BAD_HOME_SIZE, Errno::ERANGE),
    (names::BUS_ERROR_NO_PRIVATE_KEY, Errno::ENOPKG),
    (names::BUS_ERROR_HOME_LOCKED, Errno::ENOEXEC),
    (names::BUS_ERROR_HOME_NOT_LOCKED, Errno::ENOEXEC),
    (names::BUS_ERROR_TOO_MANY_OPERATIONS, Errno::ENOBUFS),
    (
        names::BUS_ERROR_AUTHENTICATION_LIMIT_HIT,
        Errno::ETOOMANYREFS,
    ),
    (names::BUS_ERROR_HOME_CANT_AUTHENTICATE, Errno::EKEYREVOKED),
    (names::BUS_ERROR_HOME_IN_USE, Errno::EADDRINUSE),
    (names::BUS_ERROR_REBALANCE_NOT_NEEDED, Errno::EALREADY),
    (names::BUS_ERROR_HOME_NOT_REFERENCED, Errno::EBADR),
    (names::BUS_ERROR_NO_SUCH_KEY, Errno::ENOKEY),
    (
        names::BUS_ERROR_UNRECOGNIZED_HOME_FORMAT,
        Errno::EMEDIUMTYPE,
    ),
    (names::BUS_ERROR_NO_UPDATE_CANDIDATE, Errno::EALREADY),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_mapping() {
        for (errno, name) in [
            (Errno::EBUSY, "System.Error.EBUSY"),
            (Errno::ENOMEM, names::SD_BUS_ERROR_NO_MEMORY),
            (Errno::EPERM, names::SD_BUS_ERROR_ACCESS_DENIED),
            (Errno::ENOENT, names::SD_BUS_ERROR_FILE_NOT_FOUND),
            (Errno::ENOANO, "System.Error.ENOANO"),
        ] {
            let e = Error::from(errno);
            assert_eq!(e.name, name);
            assert_eq!(e.message, errno_to_string(errno as i32));
            assert_eq!(e.errno(), errno);
        }
    }

    // test_error() of test-bus-error.c
    #[test]
    fn set_and_map() {
        let e = Error::new(names::SD_BUS_ERROR_NOT_SUPPORTED, "xxx");
        assert_eq!(e.message, "xxx");
        assert!(e.has_name(names::SD_BUS_ERROR_NOT_SUPPORTED));
        assert!(e.has_names(&[names::SD_BUS_ERROR_NOT_SUPPORTED]));
        assert!(e.has_names(&["xxx", names::SD_BUS_ERROR_NOT_SUPPORTED]));
        assert!(!e.has_names(&["xxx", "yyy"]));
        assert_eq!(e.errno(), Errno::EOPNOTSUPP);

        let e = Error::new(names::SD_BUS_ERROR_FILE_NOT_FOUND, "yyy -> yyy");
        assert_eq!(e.errno(), Errno::ENOENT);
        assert_eq!(e.bus_error_message(), "yyy -> yyy");

        assert_eq!(Error::new("foobar", "").errno(), Errno::EIO);
        assert_eq!(
            Error::new("System.Error.EUCLEAN", "").errno(),
            Errno::EUCLEAN
        );
        assert_eq!(Error::new("System.Error.NOPE", "").errno(), Errno::EIO);
        assert_eq!(
            Error::new(names::BUS_ERROR_NO_SUCH_UNIT, "").errno(),
            Errno::ENOENT
        );
        assert_eq!(
            Error::new(names::SD_BUS_ERROR_ACCESS_DENIED, "too much detail").to_string(),
            "Access denied"
        );
    }

    #[test]
    fn map_names_are_unique() {
        for (i, (a, _)) in ERROR_MAP.iter().enumerate() {
            assert!(ERROR_MAP[i + 1..].iter().all(|(b, _)| a != b), "{a}");
        }
    }
}
