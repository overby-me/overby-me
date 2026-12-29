//! Conversion of the times in packets, and logging with the name of the interface.

use std::cell::RefCell;
use std::sync::LazyLock;

use sd_basic::env_util::getenv_bool;
use sd_basic::format_ifname::format_ifname;
use sd_basic::log::Cause;
use sd_basic::socket_util::ReceivedMessage;
use sd_basic::time::{
    TripleTimestamp, USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, Usec, timeval_load, usec_add,
};
use sd_basic::{Errno, log_debug_errno};

/// The name of the interface an object is for, looked up when it is needed first.
#[derive(Default)]
pub struct Ifname(RefCell<Option<String>>);

impl Ifname {
    pub fn set(&self, ifname: Option<String>) {
        *self.0.borrow_mut() = ifname;
    }

    /// `get_ifname()`
    pub fn get(&self, ifindex: i32) -> sd_basic::Result<String> {
        if let Some(name) = &*self.0.borrow() {
            return Ok(name.clone());
        }
        let name = format_ifname(ifindex)?;
        self.set(Some(name.clone()));
        Ok(name)
    }
}

/// `log_interface_prefix_full_errno!("NDISC: ", object, error, "format", args...)` logs for debugging, with the name that
/// `object.ifname()` returns, a `Result<String>`. Without an error, use [`log_interface_prefix_full!`]. Evaluates to the error.
#[macro_export]
macro_rules! log_interface_prefix_full_errno {
    ($prefix:literal, $object:expr, $error:expr, $format:literal $($arg:tt)*) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        if sd_basic::log::log_enabled(sd_basic::log::LOG_DEBUG) {
            $crate::network_common::log_interface(
                $object.ifname(), Some(error), (file!(), line!(), module_path!()),
                format_args!(concat!($prefix, $format) $($arg)*));
        }
        error
    }};
}

#[macro_export]
macro_rules! log_interface_prefix_full {
    ($prefix:literal, $object:expr, $format:literal $($arg:tt)*) => {
        if sd_basic::log::log_enabled(sd_basic::log::LOG_DEBUG) {
            $crate::network_common::log_interface(
                $object.ifname(), None, (file!(), line!(), module_path!()),
                format_args!(concat!($prefix, $format) $($arg)*));
        }
    };
}

/// Behind the macros.
pub fn log_interface(
    ifname: sd_basic::Result<String>,
    cause: impl Into<Cause>,
    code: (&'static str, u32, &'static str),
    message: std::fmt::Arguments<'_>,
) {
    let level = sd_basic::log::LOG_DEBUG;
    match ifname {
        Ok(ifname) => sd_net_shared::log_interface_internal(&ifname, level, cause, code, message),
        Err(_) => sd_basic::log::log_internal(level, cause, code, &[], message),
    }
}

/// `be32_sec_to_usec()`, of the number in the byte order of the host.
pub fn u32_sec_to_usec(s: u32, max_as_infinity: bool) -> Usec {
    if s == u32::MAX && max_as_infinity {
        USEC_INFINITY
    } else {
        Usec::from(s) * USEC_PER_SEC
    }
}

/// `be32_msec_to_usec()`
pub fn u32_msec_to_usec(s: u32, max_as_infinity: bool) -> Usec {
    if s == u32::MAX && max_as_infinity {
        USEC_INFINITY
    } else {
        Usec::from(s) * USEC_PER_MSEC
    }
}

/// `be16_sec_to_usec()`
pub fn u16_sec_to_usec(s: u16, max_as_infinity: bool) -> Usec {
    if s == u16::MAX && max_as_infinity {
        USEC_INFINITY
    } else {
        Usec::from(s) * USEC_PER_SEC
    }
}

/// What is infinite is the maximum, and what is finite but too large the number below that.
fn usec_to_units(t: Usec, unit: Usec, max: u32) -> u32 {
    if t == USEC_INFINITY {
        max
    } else {
        t.div_ceil(unit).min(Usec::from(max) - 1) as u32
    }
}

/// `usec_to_be32_sec()`, in the byte order of the host.
pub fn usec_to_u32_sec(t: Usec) -> u32 {
    usec_to_units(t, USEC_PER_SEC, u32::MAX)
}

/// `usec_to_be32_msec()`
pub fn usec_to_u32_msec(t: Usec) -> u32 {
    usec_to_units(t, USEC_PER_MSEC, u32::MAX)
}

/// `usec_to_be16_sec()`
pub fn usec_to_u16_sec(t: Usec) -> u16 {
    usec_to_units(t, USEC_PER_SEC, u16::MAX.into()) as u16
}

/// A lifetime of 0 means that something has to be dropped, and stays 0.
pub fn time_span_to_stamp(span: Usec, base: Usec) -> Usec {
    if span == 0 { 0 } else { usec_add(base, span) }
}

pub fn network_test_mode_enabled() -> bool {
    static TEST_MODE: LazyLock<bool> =
        LazyLock::new(|| match getenv_bool("SYSTEMD_NETWORK_TEST_MODE") {
            Ok(b) => b,
            Err(e) => {
                if e != Errno::ENXIO {
                    log_debug_errno!(
                        e,
                        "Failed to parse $SYSTEMD_NETWORK_TEST_MODE environment variable, ignoring"
                    );
                }
                false
            }
        });
    *TEST_MODE
}

/// When the kernel received the message if it says so, or else now. Asked for with `SO_TIMESTAMP`.
pub fn triple_timestamp_from_cmsg(message: &ReceivedMessage) -> TripleTimestamp {
    match message.timeval() {
        Some(tv) => TripleTimestamp::from_realtime(timeval_load(&tv)),
        None => TripleTimestamp::now(),
    }
}
