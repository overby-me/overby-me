//! What upstream keeps in `src/shared` and command line tools build on.
//! Modules and functions carry their upstream names.

#[macro_use(print, println)]
extern crate sd_basic;

pub mod ansi_color;
pub mod battery_util;
pub mod build;
pub mod compressor;
pub mod crypto_util;
pub mod cryptsetup_util;
pub mod curl_util;
pub mod daemon_util;
pub mod dns_domain;
pub mod elf_util;
pub mod event_util;
pub mod format_table;
pub mod generator;
pub mod gpt;
pub mod import_util;
pub mod install_file;
pub mod journal_send;
pub mod key_loader;
pub mod libarchive_util;
pub mod main_func;
pub mod metrics;
pub mod mkfs_util;
pub mod network_util;
pub mod notify_recv;
pub mod nss_util;
pub mod options;
pub mod output_mode;
pub mod pager;
pub mod parse_argument;
pub mod pkcs7;
pub mod pretty_print;
pub mod prompt_util;
pub mod ptyfwd;
pub mod sd_network;
pub mod socket_forward;
pub mod tar_util;
pub mod tpm2_util;
pub mod tsm_report;
pub mod udev_util;
pub mod verbs;

pub use sd_basic::{Errno, Result};

/// `log_full_synthetic!(level, errno, "format", args...)` logs a message about
/// an error that no system call reported, and evaluates to the errno.
#[macro_export]
macro_rules! log_full_synthetic {
    ($level:expr, $errno:expr, $($arg:tt)+) => {{
        sd_basic::log_full!($level, $($arg)+);
        $errno
    }};
}

#[macro_export]
macro_rules! log_error_synthetic {
    ($errno:expr, $($arg:tt)+) => { $crate::log_full_synthetic!(sd_basic::log::LOG_ERR, $errno, $($arg)+) };
}
