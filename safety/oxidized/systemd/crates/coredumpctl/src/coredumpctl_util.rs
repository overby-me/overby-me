//! `src/coredump/coredumpctl-util.c`

use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::{Result, log_error_errno};
use sd_journal::sd_journal::{
    Journal, sd_journal_enumerate_available_data, sd_journal_restart_data,
};

pub fn resolve_filename(root: Option<&str>, p: &str) -> Result<String> {
    match chase(p, root, ChaseFlags::PREFIX_ROOT | ChaseFlags::NONEXISTENT) {
        Ok(c) => Ok(c.path),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to resolve \"{}{p}\"",
            root.unwrap_or_default()
        )),
    }
}

/// The value of a field `NAME=value` if it has that name.
pub fn retrieve(data: &[u8], name: &str) -> Option<String> {
    let value = data.strip_prefix(name.as_bytes())?.strip_prefix(b"=")?;
    Some(String::from_utf8_lossy(value).into_owned())
}

/// `SD_JOURNAL_FOREACH_DATA()`: all fields of the current entry that can be read.
pub fn foreach_data(j: &mut Journal, mut f: impl FnMut(&[u8])) {
    sd_journal_restart_data(j);
    while let Ok(Some(d)) = sd_journal_enumerate_available_data(j) {
        f(&d);
    }
}
