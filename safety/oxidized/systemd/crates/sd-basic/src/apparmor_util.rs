use crate::fileio::{WriteStringFileFlags, read_boolean_file, write_string_file};
use crate::{Errno, Result};
use std::sync::OnceLock;

pub fn mac_apparmor_use() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| match read_boolean_file("/sys/module/apparmor/parameters/enabled") {
        Ok(b) => b,
        Err(e) => {
            if e != Errno::ENOENT {
                log_debug_errno!(
                    e,
                    "Failed to read and parse /sys/module/apparmor/parameters/enabled, assuming AppArmor is not available"
                );
            }
            false
        }
    })
}

/// The profile to switch to when this thread executes something.
pub fn aa_change_onexec(profile: &str) -> Result {
    let write = |file: &str| {
        write_string_file(
            &format!("/proc/thread-self/attr/{file}"),
            &format!("exec {profile}"),
            WriteStringFileFlags::DISABLE_BUFFER | WriteStringFileFlags::AVOID_NEWLINE,
        )
    };
    match write("apparmor/exec") {
        // Before Linux 5.8 all security modules shared the files.
        Err(Errno::ENOENT) => write("exec"),
        r => r,
    }
}
