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

pub use sd_basic::log_debug_synthetic;
