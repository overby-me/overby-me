//! `sd_bus_attach_event()`: a connection as part of an event loop. Every message that comes in is
//! handed to one handler, see the crate's documentation.

use std::cell::Cell;
use std::rc::Rc;

use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_bus::{Bus, Message, Processed};
use sd_event::{Enabled, EventLoop, Fired, HasEventLoop, SourceId};

pub type BusMessageHandler<M> = Rc<dyn Fn(&mut M, &Bus, &Message)>;

#[derive(Clone, Copy, Default)]
struct Sources {
    input: Option<SourceId>,
    output: Option<SourceId>,
    time: Option<SourceId>,
}

struct Shared<M> {
    bus: Bus,
    priority: i64,
    handler: BusMessageHandler<M>,
    sources: Cell<Sources>,
}

/// A connection that the loop takes care of until `bus_detach_event()`.
pub struct BusEvent<M>(Rc<Shared<M>>);

impl<M> BusEvent<M> {
    pub fn bus(&self) -> &Bus {
        &self.0.bus
    }
}

type Callback<M> = fn(&mut M, &Rc<Shared<M>>) -> Result;

fn source_handler<M: 'static>(
    s: &Rc<Shared<M>>,
    f: Callback<M>,
    what: &'static str,
) -> sd_event::Handler<M> {
    // The sources keep what they refer to alive, they are gone after detaching.
    let s = s.clone();
    Rc::new(move |m: &mut M, _, _: Fired| {
        if let Err(e) = f(m, &s) {
            log_debug_errno!(e, "{what} failed, closing down");
            s.bus.enter_closing(e);
        }
        Ok(())
    })
}

pub fn bus_attach_event<M: HasEventLoop + 'static>(
    m: &mut M,
    bus: &Bus,
    priority: i64,
    handler: BusMessageHandler<M>,
) -> Result<BusEvent<M>> {
    let s = Rc::new(Shared {
        bus: bus.clone(),
        priority,
        handler,
        sources: Cell::default(),
    });
    let event = m.event_loop();
    let r = (|| {
        let process = source_handler(&s, io_callback, "Processing of bus");
        let time = event.add_time(libc::CLOCK_MONOTONIC, 0, 0, process)?;
        event.set_priority(time, priority)?;
        s.sources.set(Sources {
            time: Some(time),
            ..Default::default()
        });
        attach_io_events(event, &s)
    })();
    match r {
        Ok(()) => Ok(BusEvent(s)),
        Err(e) => {
            remove_sources(m.event_loop(), &s);
            Err(e)
        }
    }
}

pub fn bus_detach_event<M: HasEventLoop>(m: &mut M, BusEvent(s): BusEvent<M>) {
    remove_sources(m.event_loop(), &s);
}

fn remove_sources<M>(event: &mut EventLoop<M>, s: &Shared<M>) {
    let sources = s.sources.take();
    for source in [sources.input, sources.output, sources.time]
        .into_iter()
        .flatten()
    {
        event.remove(source);
    }
}

/// The descriptors can change while the connection is being set up.
fn attach_io_events<M: HasEventLoop + 'static>(
    event: &mut EventLoop<M>,
    s: &Rc<Shared<M>>,
) -> Result {
    let (input, output) = match s.bus.fds() {
        Ok(fds) => fds,
        Err(Errno::ENOTCONN) => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut sources = s.sources.get();
    if sources.time.is_none() {
        // Detached by the handler.
        return Ok(());
    }

    if sources.input.and_then(|i| event.io_fd(i)) != Some(input) {
        event.drop_source(&mut sources.input);
        let source = event.add_io(
            input,
            0,
            source_handler(s, io_callback, "Processing of bus"),
        )?;
        event.set_prepare(
            source,
            Some(source_handler(
                s,
                prepare_callback,
                "Preparing of bus events",
            )),
        )?;
        event.set_priority(source, s.priority)?;
        sources.input = Some(source);
    }
    let output = Some(output).filter(|o| *o != input);
    if sources.output.and_then(|o| event.io_fd(o)) != output {
        event.drop_source(&mut sources.output);
        if let Some(output) = output {
            let source = event.add_io(
                output,
                0,
                source_handler(s, io_callback, "Processing of bus"),
            )?;
            event.set_priority(source, s.priority)?;
            sources.output = Some(source);
        }
    }
    s.sources.set(sources);
    Ok(())
}

/// Before the loop waits: tells it what the connection waits for.
fn prepare_callback<M: HasEventLoop>(m: &mut M, s: &Rc<Shared<M>>) -> Result {
    let events = s.bus.events()?;
    let until = s.bus.timeout()?;
    let sources = s.sources.get();
    let event = m.event_loop();

    let (pollin, pollout) = (
        (events & libc::POLLIN) as u32,
        (events & libc::POLLOUT) as u32,
    );
    match (sources.input, sources.output) {
        (Some(i), Some(o)) => {
            event.set_io_events(i, pollin)?;
            event.set_io_events(o, pollout)?;
        }
        (Some(i), None) => event.set_io_events(i, pollin | pollout)?,
        _ => {}
    }
    if let Some(time) = sources.time {
        if until == USEC_INFINITY {
            event.set_enabled(time, Enabled::Off)?;
        } else {
            event.set_time(time, until)?;
            event.set_enabled(time, Enabled::OneShot)?;
        }
    }
    Ok(())
}

fn io_callback<M: HasEventLoop + 'static>(m: &mut M, s: &Rc<Shared<M>>) -> Result {
    if let Processed::Message(message) = s.bus.process()? {
        (s.handler)(m, &s.bus, &message);
    }
    attach_io_events(m.event_loop(), s)
}
