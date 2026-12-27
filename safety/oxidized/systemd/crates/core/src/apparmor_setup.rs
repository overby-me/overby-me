//! `src/core/apparmor-setup.c`, without AppArmor support.

use sd_basic::Result;

pub fn mac_apparmor_setup() -> Result {
    Ok(())
}
