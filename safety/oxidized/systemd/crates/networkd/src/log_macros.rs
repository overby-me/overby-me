//! `log_link_*()`, `log_netdev_*()` and the like: messages that carry the name of an interface. The first argument is anything that
//! implements [`HasIfname`]: a link, a netdev, a wiphy, or an `Option` of one.

use std::rc::Rc;

use sd_basic::log::Cause;
use sd_netlink::{Message, NLMSGERR_ATTR_MSG};

pub trait HasIfname {
    fn log_ifname(&self) -> Option<Rc<str>>;
}

impl<T: HasIfname + ?Sized> HasIfname for &T {
    fn log_ifname(&self) -> Option<Rc<str>> {
        (**self).log_ifname()
    }
}

impl<T: HasIfname + ?Sized> HasIfname for Rc<T> {
    fn log_ifname(&self) -> Option<Rc<str>> {
        (**self).log_ifname()
    }
}

impl<T: HasIfname> HasIfname for Option<T> {
    fn log_ifname(&self) -> Option<Rc<str>> {
        self.as_ref()?.log_ifname()
    }
}

/// Behind the macros.
pub fn log_internal(
    object: &dyn HasIfname,
    level: i32,
    cause: impl Into<Cause>,
    code: (&'static str, u32, &'static str),
    message: std::fmt::Arguments<'_>,
) {
    if !sd_basic::log::log_enabled(level) {
        return;
    }
    match object.log_ifname() {
        Some(ifname) => sd_net_shared::log_interface_internal(&ifname, level, cause, code, message),
        None => sd_basic::log::log_internal(level, cause, code, &[], message),
    }
}

/// What the kernel had to say about an error, as it goes between the text and the error.
pub fn error_message(m: Option<&Message>) -> String {
    let Some(text) = m
        .and_then(|m| m.read_string(NLMSGERR_ATTR_MSG).ok())
        .filter(|t| !t.is_empty())
    else {
        return String::new();
    };
    let dot = if text.ends_with('.') { "" } else { "." };
    format!(": {text}{dot}")
}

macro_rules! log_link_full {
    ($link:expr, $level:expr, $($arg:tt)+) => {
        $crate::log_macros::log_internal(
            &$link, $level, None, (file!(), line!(), module_path!()), format_args!($($arg)+))
    };
}

/// Appends the description of the error, and evaluates to it.
macro_rules! log_link_full_errno {
    ($link:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        $crate::log_macros::log_internal(
            &$link, $level, Some(error), (file!(), line!(), module_path!()), format_args!($($arg)+));
        error
    }};
}

/// The same for messages that do not say what the error is.
macro_rules! log_link_full_errno_field {
    ($link:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        $crate::log_macros::log_internal(
            &$link, $level, sd_basic::log::Cause::Field(error), (file!(), line!(), module_path!()),
            format_args!($($arg)+));
        error
    }};
}

/// `log_link_message_full_errno!(link, message, level, error, "format", args...)` also appends what the kernel said. The message is
/// something that `Some()` can be put around, a `&Message` or a `&mut Message`.
macro_rules! log_link_message_full_errno {
    ($link:expr, $message:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        let text = $crate::log_macros::error_message(Some(&*$message));
        if text.is_empty() {
            log_link_full_errno!($link, $level, error, $($arg)+)
        } else {
            let what = sd_basic::errno::strerror(error);
            log_link_full_errno_field!($link, $level, error, "{}{text} {what}", format_args!($($arg)+))
        }
    }};
}

macro_rules! levels {
    ($d:tt $($name:ident, $errno:ident, $field:ident, $message:ident: $level:ident;)*) => {
        $(
            #[allow(unused_macros)]
            macro_rules! $name {
                ($d link:expr, $d($d arg:tt)+) => { log_link_full!($d link, sd_basic::log::$level, $d($d arg)+) };
            }
            #[allow(unused_macros)]
            macro_rules! $errno {
                ($d link:expr, $d e:expr, $d($d arg:tt)+) => {
                    log_link_full_errno!($d link, sd_basic::log::$level, $d e, $d($d arg)+)
                };
            }
            #[allow(unused_macros)]
            macro_rules! $field {
                ($d link:expr, $d e:expr, $d($d arg:tt)+) => {
                    log_link_full_errno_field!($d link, sd_basic::log::$level, $d e, $d($d arg)+)
                };
            }
            #[allow(unused_macros)]
            macro_rules! $message {
                ($d link:expr, $d m:expr, $d e:expr, $d($d arg:tt)+) => {
                    log_link_message_full_errno!($d link, $d m, sd_basic::log::$level, $d e, $d($d arg)+)
                };
            }
        )*
    };
}

levels! { $
    log_link_debug, log_link_debug_errno, log_link_debug_errno_field, log_link_message_debug_errno: LOG_DEBUG;
    log_link_info, log_link_info_errno, log_link_info_errno_field, log_link_message_info_errno: LOG_INFO;
    log_link_notice, log_link_notice_errno, log_link_notice_errno_field, log_link_message_notice_errno: LOG_NOTICE;
    log_link_warning, log_link_warning_errno, log_link_warning_errno_field, log_link_message_warning_errno: LOG_WARNING;
    log_link_error, log_link_error_errno, log_link_error_errno_field, log_link_message_error_errno: LOG_ERR;
}

/// `log_message_warning_errno()`: the same for what is not about an interface.
macro_rules! log_message_warning_errno {
    ($($arg:tt)+) => { log_link_message_warning_errno!(None::<&$crate::networkd_link::Link>, $($arg)+) };
}
