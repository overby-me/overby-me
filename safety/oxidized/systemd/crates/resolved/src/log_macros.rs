//! `log_link_*()`: messages that carry the name of an interface. The first argument is anything that implements [`HasIfname`]: a
//! link, or an `Option` of one.

use std::rc::Rc;

use sd_basic::log::Cause;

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

#[macro_export]
macro_rules! log_link_full {
    ($link:expr, $level:expr, $($arg:tt)+) => {
        $crate::log_macros::log_internal(
            &$link, $level, None, (file!(), line!(), module_path!()), format_args!($($arg)+))
    };
}

/// Appends the description of the error, and evaluates to it.
#[macro_export]
macro_rules! log_link_full_errno {
    ($link:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = sd_basic::log::ToErrno::to_errno(&$error);
        $crate::log_macros::log_internal(
            &$link, $level, Some(error), (file!(), line!(), module_path!()), format_args!($($arg)+));
        error
    }};
}

macro_rules! levels {
    ($d:tt $($name:ident, $errno:ident: $level:ident;)*) => {
        $(
            #[macro_export]
            macro_rules! $name {
                ($d link:expr, $d($d arg:tt)+) => {
                    $d crate::log_link_full!($d link, sd_basic::log::$level, $d($d arg)+)
                };
            }
            #[macro_export]
            macro_rules! $errno {
                ($d link:expr, $d e:expr, $d($d arg:tt)+) => {
                    $d crate::log_link_full_errno!($d link, sd_basic::log::$level, $d e, $d($d arg)+)
                };
            }
        )*
    };
}

levels! { $
    log_link_debug, log_link_debug_errno: LOG_DEBUG;
    log_link_info, log_link_info_errno: LOG_INFO;
    log_link_notice, log_link_notice_errno: LOG_NOTICE;
    log_link_warning, log_link_warning_errno: LOG_WARNING;
    log_link_error, log_link_error_errno: LOG_ERR;
}
