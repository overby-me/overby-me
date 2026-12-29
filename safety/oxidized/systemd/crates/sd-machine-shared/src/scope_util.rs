//! Not from upstream: starts the scope of a machine although that of an earlier one with the same name is not quite gone.
//!
//! The kernel tells the service manager at most once in 10 ms that a cgroup is empty, so for a moment after the end of a machine its
//! scope is still there. In C the next machine fails then, unless it takes longer than that to get here.

use std::time::Duration;

use sd_basic::cgroup_util::cg_is_empty;
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_bus::names::BUS_ERROR_UNIT_EXISTS;
use sd_bus::{Bus, Error, Variant};

const PAUSE: Duration = Duration::from_millis(10);
const TRIES: u32 = 50;

/// Whether the scope only waits to be removed: nobody is left in it, or it has lost its cgroup already.
fn is_deserted(bus: &Bus, scope: &str) -> bool {
    let group = bus.get_property(
        Some("org.freedesktop.systemd1"),
        &unit_dbus_path_from_name(scope),
        Some("org.freedesktop.systemd1.Scope"),
        "ControlGroup",
    );
    let Some(Variant(group)) = group.ok().and_then(|m| m.read::<Variant<String>>().ok()) else {
        return false;
    };
    group.is_empty() || cg_is_empty(&group).unwrap_or(false)
}

/// Calls `start` again as long as a deserted scope is in the way. One that is in use is an error at once, as in C. `reply` tells
/// the answer of the service manager from other errors.
pub fn start_scope<T, E>(
    bus: &Bus,
    scope: &str,
    mut start: impl FnMut() -> Result<T, E>,
    reply: impl Fn(&E) -> Option<&Error>,
) -> Result<T, E> {
    for _ in 0..TRIES {
        match start() {
            Err(e)
                if reply(&e).is_some_and(|e| e.has_names(&[BUS_ERROR_UNIT_EXISTS]))
                    && is_deserted(bus, scope) =>
            {
                std::thread::sleep(PAUSE);
            }
            r => return r,
        }
    }
    start()
}
