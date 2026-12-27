//! `event_reset_time()` for the timers of the manager.

use sd_basic::Result;
use sd_basic::time::Usec;
use sd_event::{Enabled, Handler, SourceId};

use crate::logind::Manager;

/// Sets the timer that `get` finds, and makes one if there is none.
pub fn reset_time(
    m: &mut Manager,
    get: fn(&mut Manager) -> &mut Option<SourceId>,
    clock: libc::clockid_t,
    usec: Usec,
    handler: Handler<Manager>,
    description: &'static str,
) -> Result {
    if let Some(source) = *get(m) {
        m.daemon.event.set_time(source, usec)?;
        return m.daemon.event.set_enabled(source, Enabled::OneShot);
    }
    let source = m.daemon.event.add_time(clock, usec, 0, handler)?;
    m.daemon.event.set_description(source, description);
    *get(m) = Some(source);
    Ok(())
}
