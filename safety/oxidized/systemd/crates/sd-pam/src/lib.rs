//! What libpam does for a program that opens sessions: it reads `/etc/pam.d` or `/etc/pam.conf`, loads the modules that are named there, and
//! runs them one after the other. A translation of Linux-PAM 1.7.3 under its BSD license, which is in `LICENSE`.
//!
//! - [`Transaction`] is for the program: `pam_start()`, `pam_acct_mgmt()`, `pam_setcred()`, `pam_open_session()`, `pam_close_session()`, `pam_end()`
//!   and what goes with them.
//! - [`capi`] has all functions that libpam exports. Modules in C find them if the program is linked as docs/ARCHITECTURE.md says.
//!
//! Not there: `pam_authenticate()` and `pam_chauthtok()`, since no program of systemd calls them: these two functions only fail. The entries for them are read and their modules
//! loaded nevertheless, as a mistake in them has to be one here, too. Neither are translations of texts, `PAM_READ_BOTH_CONFS`, and the lock file
//! of `PAM_LOCKING`, which are options of libpam's build.

pub mod capi;
mod config;
mod dispatch;
mod handle;
mod module;
mod modules;
mod modutil;
mod transaction;

pub use transaction::{Directories, Transaction, log_error};

#[cfg(test)]
mod tests;
