//! TPM2 support: `src/shared/tpm2-util.c` and what is built on it, over a command layer of our own instead of the TSS
//! libraries (`tss`).

pub mod analyze;
pub mod creds_hook;
pub mod crypto_util;
pub mod cryptsetup_tpm2;
pub mod pcrextend_util;
pub mod swtpm_util;
pub mod tpm2_event_log;
pub mod tpm2_report;
pub mod tpm2_util;
pub mod tss;

pub use sd_basic::{Errno, Result};

/// `log_debug_synthetic!(errno, "format", args...)` logs a message about an error that no system call reported, and
/// evaluates to the errno.
#[macro_export]
macro_rules! log_debug_synthetic {
    ($errno:expr, $($arg:tt)+) => { sd_shared::log_full_synthetic!(sd_basic::log::LOG_DEBUG, $errno, $($arg)+) };
}
