//! `src/journal/journald-wall.c`

use sd_basic::log::log_pri;
use sd_basic::log_debug_errno;
use sd_basic::wall::wall;

use crate::console::header;
use crate::manager::{Manager, cstring};

pub fn manager_forward_wall(
    m: &Manager,
    priority: i32,
    identifier: Option<&[u8]>,
    message: &[u8],
    ucred: Option<&libc::ucred>,
) {
    if log_pri(priority) > m.config.max_level_wall {
        return;
    }

    let mut l = header(identifier, ucred);
    l.extend_from_slice(cstring(message));

    if let Err(e) = wall(
        &String::from_utf8_lossy(&l),
        Some("systemd-journald"),
        None,
        None,
    ) {
        log_debug_errno!(e, "Failed to send wall message");
    }
}
