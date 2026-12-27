//! The state and the main loop all daemons have.

use std::rc::Rc;
use std::sync::OnceLock;

use sd_basic::daemon_util::NOTIFY_STOPPING_MESSAGE;
use sd_basic::env_util::getenv_bool;
use sd_basic::sd_daemon::{sd_notify, sd_watchdog_enabled};
use sd_basic::time::{USEC_INFINITY, Usec, format_timespan, now, usec_add};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_bus::Bus;
use sd_event::EventLoop;

use crate::bus_event::{BusEventState, HasBus, bus_add_match_async_floating, bus_close_unref};
use crate::event_source::add_signal;

struct Watchdog {
    period: Usec,
    last: Usec,
}

impl Watchdog {
    fn ping(&mut self) {
        self.last = now(libc::CLOCK_MONOTONIC);
        let _ = sd_notify(false, "WATCHDOG=1");
    }
}

/// An event loop with connections to the bus, to be embedded in the state of a daemon.
pub struct Daemon<M: HasBus> {
    pub event: EventLoop<M>,
    pub bus_event: BusEventState<M>,
    /// `sd_bus_set_close_on_exit()` for all connections, on by default. For programs that need the bus after the main loop.
    pub close_on_exit: bool,
    exit_code: Option<Result<i32>>,
    watchdog: Option<Watchdog>,
}

/// A daemon whose state contains a [`Daemon`]. The macro [`application!`](crate::application) implements it.
pub trait Application: HasBus {
    fn daemon(&mut self) -> &mut Daemon<Self>;
}

/// `application!(Manager, daemon)` makes `Manager` an application whose field `daemon` is its [`Daemon`]. There can be
/// types for the objects on the bus and for what is kept about Varlink clients: `application!(Manager, daemon, Object = u32, LinkData = Data)`.
#[macro_export]
macro_rules! application {
    ($name:ty, $field:ident) => {
        $crate::application!($name, $field, Object = (), LinkData = ());
    };
    ($name:ty, $field:ident, Object = $object:ty) => {
        $crate::application!($name, $field, Object = $object, LinkData = ());
    };
    ($name:ty, $field:ident, Object = $object:ty, LinkData = $link:ty) => {
        impl sd_event::HasEventLoop for $name {
            fn event_loop(&mut self) -> &mut sd_event::EventLoop<Self> {
                &mut self.$field.event
            }
        }
        impl $crate::HasBus for $name {
            type Object = $object;
            type LinkData = $link;
            fn bus_event_state(&mut self) -> &mut $crate::BusEventState<Self> {
                &mut self.$field.bus_event
            }
        }
        impl $crate::Application for $name {
            fn daemon(&mut self) -> &mut $crate::Daemon<Self> {
                &mut self.$field
            }
        }
    };
}

impl<M: HasBus> Daemon<M> {
    pub fn new() -> Result<Self> {
        Ok(Self {
            event: EventLoop::new()?,
            bus_event: BusEventState::default(),
            close_on_exit: true,
            exit_code: None,
            watchdog: None,
        })
    }

    /// `sd_event_set_watchdog(e, true)`
    pub fn set_watchdog(&mut self) {
        match sd_watchdog_enabled(false) {
            Ok(Some(period)) => {
                let mut w = Watchdog { period, last: 0 };
                w.ping();
                self.watchdog = Some(w);
            }
            Ok(None) => (),
            Err(e) => drop(log_debug_errno!(
                e,
                "Failed to parse watchdog settings, ignoring"
            )),
        }
    }

    /// The connection to the bus, for daemons that have only one.
    pub fn bus(&self) -> Option<Bus> {
        self.bus_event.connections.first().map(|c| c.bus.clone())
    }

    /// `sd_event_exit()`: ends the main loop after the current event.
    pub fn exit(&mut self, code: i32) {
        self.exit_code = Some(Ok(code));
    }

    /// The same, but the main loop fails with this error. For handlers of sources that are essential, which upstream marks
    /// with `sd_event_source_set_exit_on_failure()`.
    pub fn exit_on_failure(&mut self, r: Result) {
        if let Err(e) = r {
            self.exit_code = Some(Err(e));
        }
    }

    pub fn exit_code(&self) -> Option<Result<i32>> {
        self.exit_code
    }

    /// When the watchdog has to be told at the latest, the way C spreads that out.
    fn watchdog_timeout(&self) -> Usec {
        let Some(w) = &self.watchdog else {
            return USEC_INFINITY;
        };
        usec_add(w.last, w.period / 2).saturating_sub(now(libc::CLOCK_MONOTONIC))
    }
}

/// What a daemon leaves behind is sent, as `sd_bus_flush_close_unref()` does.
impl<M: HasBus> Drop for Daemon<M> {
    fn drop(&mut self) {
        for c in &self.bus_event.connections {
            c.bus.flush_close();
        }
    }
}

/// `sd_event_set_signal_exit()`
pub fn set_signal_exit<M: Application>(m: &mut M) -> Result {
    for signo in [libc::SIGTERM, libc::SIGINT] {
        add_signal(
            &mut m.daemon().event,
            signo,
            Rc::new(|m: &mut M, _| m.daemon().exit(0)),
        )?;
    }
    Ok(())
}

/// What `sd_bus_default_system()` does in a daemon: losing the bus ends it, with a failure.
pub fn bus_set_exit_on_disconnect<M: Application>(m: &mut M, bus: &Bus) -> Result {
    let rule = "type='signal',sender='org.freedesktop.DBus.Local',path='/org/freedesktop/DBus/Local',\
                interface='org.freedesktop.DBus.Local',member='Disconnected'";
    bus_add_match_async_floating(
        m,
        bus,
        rule,
        Rc::new(|m: &mut M, _| {
            m.daemon().exit(libc::EXIT_FAILURE);
            false
        }),
        None,
    )
}

/// `sd_event_run()`: returns false if `timeout` elapsed.
pub fn run<M: Application>(m: &mut M, timeout: Usec) -> Result<bool> {
    let end = usec_add(now(libc::CLOCK_MONOTONIC), timeout);
    loop {
        let wait = m.daemon().watchdog_timeout();
        if wait == 0
            && let Some(w) = &mut m.daemon().watchdog
        {
            w.ping();
        }
        let left = if end == USEC_INFINITY {
            end
        } else {
            end.saturating_sub(now(libc::CLOCK_MONOTONIC))
        };
        let left = left.min(m.daemon().watchdog_timeout());
        if sd_event::run(m, left)? {
            return Ok(true);
        }
        if end != USEC_INFINITY && now(libc::CLOCK_MONOTONIC) >= end {
            return Ok(false);
        }
    }
}

/// `quit_callback()` of sd-bus. Nobody shall hear of what is torn down after the main loop, for example that all objects
/// are gone.
fn close_connections<M: Application>(m: &mut M) {
    if m.daemon().close_on_exit {
        for c in &m.daemon().bus_event.connections {
            let _ = c.bus.flush();
            c.bus.close();
        }
    }
}

/// `sd_event_loop()`: returns what was passed to [`Daemon::exit`].
pub fn event_loop<M: Application>(m: &mut M) -> Result<i32> {
    loop {
        if let Some(code) = m.daemon().exit_code {
            close_connections(m);
            return code;
        }
        run(m, USEC_INFINITY)?;
    }
}

/// `bus_async_unregister_and_exit()`: exits once the bus has taken the name back. A request that arrives until then is
/// still served.
fn bus_async_unregister_and_exit<M: Application>(m: &mut M, bus: &Bus, name: &str) -> Result {
    let unique = bus.get_unique_name()?;
    let rule = format!(
        "sender='org.freedesktop.DBus',type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged',\
         path='/org/freedesktop/DBus',arg0='{name}',arg1='{unique}',arg2=''"
    );
    bus_add_match_async_floating(
        m,
        bus,
        &rule,
        Rc::new(|m: &mut M, message| {
            if let Some(bus) = message.bus() {
                bus_close_unref(m, &bus);
            }
            m.daemon().exit(0);
            true
        }),
        None,
    )?;
    bus.release_name_async(name).map(drop)
}

fn idle_allowed() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    *ALLOWED.get_or_init(|| match getenv_bool("SYSTEMD_EXIT_ON_IDLE") {
        Ok(b) => b,
        Err(e) => {
            if e != Errno::ENXIO {
                log_debug_errno!(e, "Failed to parse $SYSTEMD_EXIT_ON_IDLE, ignoring");
            }
            true
        }
    })
}

/// Runs until there was nothing to do for `timeout`, during which `check_idle` said that nothing is going on either.
pub fn bus_event_loop_with_idle<M: Application>(
    m: &mut M,
    bus: &Bus,
    name: &str,
    timeout: Usec,
    check_idle: fn(&mut M) -> bool,
) -> Result<i32> {
    let mut exiting = false;
    loop {
        if let Some(code) = m.daemon().exit_code {
            close_connections(m);
            return code;
        }
        let idle = idle_allowed() && bus.pending_method_calls() == 0 && check_idle(m);
        let ran = run(
            m,
            if exiting || !idle {
                USEC_INFINITY
            } else {
                timeout
            },
        )?;
        if !ran && !exiting && idle {
            log_debug!("Idle for {}, exiting.", format_timespan(timeout, 1));

            // So that the service manager queues further start requests instead of assuming that we are still there.
            let _ = sd_notify(false, NOTIFY_STOPPING_MESSAGE);
            bus_async_unregister_and_exit(m, bus, name)?;
            exiting = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
    use sd_basic::id128::Id128;
    use sd_bus::Processed;

    use super::*;
    use crate::bus_event::bus_attach_event;

    struct Nothing {
        daemon: Daemon<Self>,
    }

    crate::application!(Nothing, daemon);

    /// What the other end gets to see of a signal sent before the main loop ends, and one after that.
    fn seen_by_peer(close_on_exit: bool) -> Vec<String> {
        let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
        let (ours, theirs) =
            socketpair(AddressFamily::Unix, SockType::Stream, None, flags).unwrap();
        let peer = std::thread::spawn(move || {
            let bus = Bus::new();
            bus.set_fd(theirs).unwrap();
            bus.set_server(Id128 { bytes: [1; 16] }).unwrap();
            bus.start().unwrap();
            let mut seen = Vec::new();
            loop {
                match bus.process() {
                    Ok(Processed::Message(m)) if m.member() == Some("Disconnected") => return seen,
                    Ok(Processed::Message(m)) => seen.push(m.member().unwrap().to_owned()),
                    Ok(Processed::Progress) => (),
                    Ok(Processed::Idle) => drop(bus.wait(USEC_INFINITY).unwrap()),
                    Err(e) => panic!("{e}"),
                }
            }
        });

        let mut m = Nothing {
            daemon: Daemon::new().unwrap(),
        };
        m.daemon.close_on_exit = close_on_exit;
        let bus = Bus::new();
        bus.set_fd(ours).unwrap();
        bus.start().unwrap();
        bus_attach_event(&mut m, &bus, 0).unwrap();
        bus.ensure_running().unwrap();
        bus.emit_signal("/", "test.test", "Before", &()).unwrap();
        m.daemon.exit(7);
        assert_eq!(event_loop(&mut m), Ok(7));
        let _ = bus.emit_signal("/", "test.test", "After", &());
        drop((m, bus));
        peer.join().unwrap()
    }

    #[test]
    fn nothing_is_sent_after_the_main_loop() {
        assert_eq!(seen_by_peer(true), ["Before"]);
        assert_eq!(seen_by_peer(false), ["Before", "After"]);
    }
}
