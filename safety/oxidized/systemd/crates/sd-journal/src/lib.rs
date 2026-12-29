//! The journal: upstream's `src/libsystemd/sd-journal`, and what `src/shared` has around it.

#[macro_use(println)]
extern crate sd_basic;

pub mod audit_type;
pub mod catalog;
pub mod compress;
pub mod fsprg;
pub mod journal_authenticate;
pub mod journal_authenticate_internal;
pub mod journal_def;
pub mod journal_file;
pub mod journal_file_util;
pub mod journal_importer;
pub mod journal_send;
pub mod journal_util;
pub mod journal_vacuum;
pub mod journal_verify;
pub mod logs_show;
pub mod lookup3;
pub mod mmap_cache;
pub mod pcre2_util;
pub mod sd_journal;
pub mod sigbus;

use std::ops::Deref;

use mmap_cache::Mapped;
use sd_basic::Errno;
use sd_basic::log::{LOG_DEBUG, log_get_max_level};
use sd_basic::time::{RateLimit, USEC_PER_SEC};

/// The payload of a data object, either as it is in the file, or decompressed.
#[derive(Clone, Debug)]
pub enum Data {
    Mapped(Mapped),
    Owned(Vec<u8>),
}

impl Deref for Data {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Mapped(m) => m.bytes(0, m.len()),
            Self::Owned(v) => v,
        }
    }
}

impl AsRef<[u8]> for Data {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

/// `log_ratelimit_full(level, JOURNAL_LOG_RATELIMIT, ...)`: three times a minute per place that logs.
#[macro_export]
macro_rules! log_ratelimit_full {
    ($level:expr, $($arg:tt)+) => {
        $crate::log_ratelimit_internal!($level, None::<sd_basic::Errno>, &[], $($arg)+)
    };
}

/// As above, but only sets `ERRNO=`, for messages without the text of the error. Evaluates to the error.
#[macro_export]
macro_rules! log_ratelimit_full_errno_field {
    ($level:expr, $error:expr, $($arg:tt)+) => {{
        let error: sd_basic::Errno = $error;
        $crate::log_ratelimit_internal!(
            $level, None::<sd_basic::Errno>, &[("ERRNO", &(error as i32))], $($arg)+);
        error
    }};
}

/// As above, with an error that is appended and is the value of the expression.
#[macro_export]
macro_rules! log_ratelimit_full_errno {
    ($level:expr, $error:expr, $($arg:tt)+) => {{
        let error: sd_basic::Errno = $error;
        $crate::log_ratelimit_internal!($level, Some(error), &[], $($arg)+);
        error
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! log_ratelimit_internal {
    ($level:expr, $error:expr, $fields:expr, $($arg:tt)+) => {{
        static STATE: std::sync::Mutex<$crate::LogRateLimit> = std::sync::Mutex::new($crate::LogRateLimit::new());
        let (level, error) = ($level, $error);
        if sd_basic::log::log_enabled(level)
            && let Some(dropped) = STATE.lock().unwrap_or_else(|e| e.into_inner()).check(level, error)
        {
            let suffix = $crate::DroppedSuffix(dropped);
            sd_basic::log::log_internal(level, error, (file!(), line!(), module_path!()), $fields,
                format_args!("{}{suffix}", format_args!($($arg)+)));
        }
    }};
}

/// For errors that do not come from a call: logs without the text of the error, and evaluates to it.
#[macro_export]
macro_rules! log_debug_synthetic {
    ($error:expr, $($arg:tt)+) => {{
        sd_basic::log_debug!($($arg)+);
        $error
    }};
}

#[doc(hidden)]
#[derive(Debug)]
pub struct LogRateLimit {
    error: Option<Errno>,
    level: i32,
    ratelimit: RateLimit,
}

#[doc(hidden)]
impl LogRateLimit {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Self {
            error: None,
            level: 0,
            ratelimit: RateLimit::new(60 * USEC_PER_SEC, 3),
        }
    }

    /// How many messages were dropped before this one, `None` if it is to be dropped, too.
    pub fn check(&mut self, level: i32, error: Option<Errno>) -> Option<u32> {
        let dropped = self.ratelimit.num_dropped();
        if (error, level) != (self.error, self.level) {
            self.ratelimit.reset();
            (self.error, self.level) = (error, level);
        }
        (log_get_max_level() == LOG_DEBUG || self.ratelimit.below()).then_some(dropped)
    }
}

#[doc(hidden)]
pub struct DroppedSuffix(pub u32);

impl std::fmt::Display for DroppedSuffix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            0 => Ok(()),
            n => write!(f, " (Dropped {n} similar message(s))"),
        }
    }
}

/// For messages, with one digit after the point
#[expect(
    clippy::cast_precision_loss,
    reason = "for people, who do not see the difference"
)]
pub(crate) fn percentage(n: u64, all: u64) -> f64 {
    100.0 * n as f64 / all as f64
}

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
