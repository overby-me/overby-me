//! `src/core/selinux-setup.c`, without SELinux support.

use sd_basic::Result;

/// Returns whether a policy was loaded.
pub fn mac_selinux_setup() -> Result<bool> {
    Ok(false)
}
