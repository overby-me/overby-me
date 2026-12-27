//! `src/login/logind-polkit.c`

use sd_bus::{BusResult, Message};
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;

use crate::logind::Manager;

/// Whether the sender may switch to another session.
pub fn check_polkit_chvt(m: &mut Manager, message: &Message) -> BusResult<bool> {
    bus_verify_polkit_async(m, message, "org.freedesktop.login1.chvt", &[])
}
