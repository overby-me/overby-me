//! `src/libsystemd/sd-event/event-util.c`, for sources that an object keeps in a `Cell`.

use std::cell::Cell;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::rc::Rc;

use sd_basic::time::{Usec, usec_add};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_event::{Enabled, EventLoop, Handler, HasEventLoop, SourceId};

/// Creates the timer or sets the time of an existing one, which keeps the handler that it was created with. Returns whether it was
/// created. This is what upstream does with `force_reset`.
#[allow(clippy::too_many_arguments)]
pub fn event_reset_time<M>(
    e: &mut EventLoop<M>,
    s: &Cell<Option<SourceId>>,
    clock: libc::clockid_t,
    usec: Usec,
    accuracy: Usec,
    callback: Handler<M>,
    priority: i64,
    description: &'static str,
) -> Result<bool> {
    let existing = s.get().filter(|id| e.exists(*id));
    let id = match existing {
        Some(id) => {
            e.set_time(id, usec).map_err(|r| {
                log_debug_errno!(
                    r,
                    "sd-event: Failed to set time for event source \"{}\"",
                    e.description(id)
                )
            })?;
            e.set_time_accuracy(id, accuracy).map_err(|r| {
                log_debug_errno!(
                    r,
                    "sd-event: Failed to set accuracy for event source \"{}\"",
                    e.description(id)
                )
            })?;
            e.set_enabled(id, Enabled::OneShot).map_err(|r| {
                log_debug_errno!(
                    r,
                    "sd-event: Failed to enable event source \"{}\"",
                    e.description(id)
                )
            })?;
            id
        }
        None => {
            let id = e.add_time(clock, usec, accuracy, callback).map_err(|r| {
                log_debug_errno!(
                    r,
                    "sd-event: Failed to create timer event \"{description}\""
                )
            })?;
            s.set(Some(id));
            id
        }
    };
    e.set_priority(id, priority).map_err(|r| {
        log_debug_errno!(
            r,
            "sd-event: Failed to set priority for event source \"{}\"",
            e.description(id)
        )
    })?;
    e.set_description(id, description);
    Ok(existing.is_none())
}

/// The same with a time from now. 0 is the past, not now.
#[allow(clippy::too_many_arguments)]
pub fn event_reset_time_relative<M>(
    e: &mut EventLoop<M>,
    s: &Cell<Option<SourceId>>,
    clock: libc::clockid_t,
    usec: Usec,
    accuracy: Usec,
    callback: Handler<M>,
    priority: i64,
    description: &'static str,
) -> Result<bool> {
    let usec = if usec > 0 {
        usec_add(e.now(clock), usec)
    } else {
        0
    };
    event_reset_time(e, s, clock, usec, accuracy, callback, priority, description)
}

/// The source stays, to be enabled again.
pub fn event_source_disable<M>(e: &mut EventLoop<M>, s: &Cell<Option<SourceId>>) {
    if let Some(id) = s.get() {
        let _ = e.set_enabled(id, Enabled::Off);
    }
}

/// `sd_event_source_disable_unref()`
pub fn event_source_disable_unref<M>(e: &mut EventLoop<M>, s: &Cell<Option<SourceId>>) {
    if let Some(id) = s.take() {
        e.remove(id);
    }
}

/// A handler of an object for the loop, which does not keep the object alive. If it is gone, so is its source.
pub fn weak_handler<M: HasEventLoop + 'static, T: 'static>(
    object: &Rc<T>,
    f: impl Fn(&Rc<T>, &mut M) -> Result + 'static,
) -> Handler<M> {
    let object = Rc::downgrade(object);
    Rc::new(move |m, id, _| match object.upgrade() {
        Some(object) => f(&object, m),
        None => {
            m.event_loop().remove(id);
            Ok(())
        }
    })
}

/// The descriptor that a source created with `add_io_owned()` watches.
pub fn event_source_get_io_fd<'a, M>(
    e: &'a EventLoop<M>,
    s: &Cell<Option<SourceId>>,
) -> Result<BorrowedFd<'a>> {
    let fd = s.get().and_then(|id| e.io_fd(id)).ok_or(Errno::EBADF)?;
    // SAFETY: the loop closes it only together with the source, for which it would have to be borrowed mutably.
    Ok(unsafe { BorrowedFd::borrow_raw(fd) })
}

/// Watches the descriptor for input in place of what the source watched before. The descriptor belongs to the source.
pub fn event_add_io<M>(
    e: &mut EventLoop<M>,
    s: &Cell<Option<SourceId>>,
    fd: OwnedFd,
    callback: Handler<M>,
    priority: i64,
    description: &'static str,
) -> Result {
    let id = e.add_io_owned(fd, libc::EPOLLIN as u32, callback)?;
    if let Err(r) = e.set_priority(id, priority) {
        e.remove(id);
        return Err(r);
    }
    e.set_description(id, description);
    event_source_disable_unref(e, s);
    s.set(Some(id));
    Ok(())
}
