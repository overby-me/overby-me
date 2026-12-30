//! `src/shared/curl-util.c`: transfers in an event loop. The names are those of libcurl, whose place `transfer.rs` takes.
//!
//! Everything that a transfer calls back gets the state `M` that the event loop belongs to.

use std::cell::{Cell, RefCell};
use std::os::fd::RawFd;
use std::pin::Pin;
use std::rc::{Rc, Weak};

use sd_basic::argv_util::get_program_name;
use sd_basic::build::GIT_VERSION;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, now};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_event::{Enabled, Fired, HasEventLoop, SourceId};

use crate::codes::{CURLE_BAD_FUNCTION_ARGUMENT, CURLE_OPERATION_TIMEDOUT};
pub use crate::codes::{CURLE_FILE_COULDNT_READ_FILE, CURLE_OK, CURLcode, curl_easy_strerror};
use crate::date;
use crate::http_client::Pool;
use crate::transfer::{Event, Options, SpeedCheck, State, transfer};
use crate::wait::{Wait, poll_once};

pub const CURLSOCKTYPE_IPCXN: i32 = 0;

/// How often a transfer goes on before the event loop gets a chance.
const ROUNDS_MAX: usize = 16;

/// An option of [`CurlEasy::setopt_long`]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(non_camel_case_types, reason = "curl's names")]
pub enum LongOption {
    CURLOPT_LOW_SPEED_LIMIT,
    CURLOPT_LOW_SPEED_TIME,
    CURLOPT_NOPROGRESS,
    CURLOPT_FOLLOWLOCATION,
    CURLOPT_LOCALPORT,
    CURLOPT_LOCALPORTRANGE,
}

/// An option of [`CurlEasy::setopt_str`]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(non_camel_case_types, reason = "curl's names")]
pub enum StringOption {
    CURLOPT_URL,
    CURLOPT_USERAGENT,
    CURLOPT_CUSTOMREQUEST,
    CURLOPT_PROTOCOLS_STR,
}

pub use LongOption::*;
pub use StringOption::*;

/// The state that the callbacks of transfers get.
pub trait HasCurl: HasEventLoop + 'static {
    /// Whether the exit code of the event loop is set, `sd_event_get_exit_code()`. No more transfers are reported then.
    fn exiting(&mut self) -> bool;
}

/// Gets a piece of the body, or a line of the header. False makes the transfer fail with `CURLE_WRITE_ERROR`.
pub type DataHandler<M> = Rc<dyn Fn(&mut M, &[u8]) -> bool>;
/// Gets the number of bytes to download and those we have so far, then the same for the upload.
pub type ProgressHandler<M> = Rc<dyn Fn(&mut M, i64, i64, i64, i64)>;
/// Gets a new socket and what it is for. False makes the transfer fail.
pub type SockoptHandler<M> = Rc<dyn Fn(&mut M, RawFd, i32) -> bool>;
/// Gets the handle and the result of a transfer that is complete.
pub type FinishedHandler<M> = Rc<dyn Fn(&mut M, &CurlEasy<M>, CURLcode) -> Result>;

struct Handlers<M> {
    write: Option<DataHandler<M>>,
    header: Option<DataHandler<M>>,
    progress: Option<ProgressHandler<M>>,
    sockopt: Option<SockoptHandler<M>>,
}

/// What to transfer, a `CURL` easy handle.
pub struct CurlEasy<M> {
    options: RefCell<Options>,
    handlers: RefCell<Handlers<M>>,
    show_progress: Cell<bool>,
    state: Rc<State>,
}

type SetOption = std::result::Result<(), CURLcode>;

impl<M> CurlEasy<M> {
    fn new() -> Self {
        Self {
            options: RefCell::default(),
            handlers: RefCell::new(Handlers {
                write: None,
                header: None,
                progress: None,
                sockopt: None,
            }),
            show_progress: Cell::new(false),
            state: Rc::default(),
        }
    }

    pub fn setopt_long(&self, option: LongOption, value: i64) -> SetOption {
        let bad = |_e| CURLE_BAD_FUNCTION_ARGUMENT;
        let mut o = self.options.borrow_mut();
        match option {
            CURLOPT_LOW_SPEED_LIMIT => o.low_speed_limit = value.try_into().map_err(bad)?,
            CURLOPT_LOW_SPEED_TIME => o.low_speed_time = value.try_into().map_err(bad)?,
            CURLOPT_NOPROGRESS => self.show_progress.set(value == 0),
            CURLOPT_FOLLOWLOCATION => o.follow_location = value != 0,
            CURLOPT_LOCALPORT => o.local_port = value.try_into().map_err(bad)?,
            CURLOPT_LOCALPORTRANGE => o.local_port_range = value.try_into().map_err(bad)?,
        }
        Ok(())
    }

    pub fn setopt_str(&self, option: StringOption, value: &str) -> SetOption {
        if value.contains('\0') {
            return Err(CURLE_BAD_FUNCTION_ARGUMENT);
        }
        let mut o = self.options.borrow_mut();
        match option {
            CURLOPT_URL => o.url = value.into(),
            CURLOPT_USERAGENT => o.user_agent = value.into(),
            CURLOPT_CUSTOMREQUEST => o.custom_request = Some(value.into()),
            CURLOPT_PROTOCOLS_STR => {
                o.protocols = value.split(',').map(str::to_owned).collect();
            }
        }
        Ok(())
    }

    /// `CURLOPT_HTTPHEADER`
    pub fn set_request_header(&mut self, lines: &[String]) -> Result {
        if lines.iter().any(|l| l.contains('\0')) {
            return Err(Errno::EINVAL);
        }
        self.options.get_mut().headers = lines.to_vec();
        Ok(())
    }

    /// `CURLOPT_WRITEFUNCTION` and `CURLOPT_WRITEDATA`
    pub fn set_write_handler(&self, handler: DataHandler<M>) -> SetOption {
        self.handlers.borrow_mut().write = Some(handler);
        Ok(())
    }

    /// `CURLOPT_HEADERFUNCTION` and `CURLOPT_HEADERDATA`
    pub fn set_header_handler(&self, handler: DataHandler<M>) -> SetOption {
        self.handlers.borrow_mut().header = Some(handler);
        Ok(())
    }

    /// `CURLOPT_XFERINFOFUNCTION` and `CURLOPT_XFERINFODATA`
    pub fn set_progress_handler(&self, handler: ProgressHandler<M>) -> SetOption {
        self.handlers.borrow_mut().progress = Some(handler);
        Ok(())
    }

    /// `CURLOPT_SOCKOPTFUNCTION` and `CURLOPT_SOCKOPTDATA`
    pub fn set_sockopt_handler(&self, handler: SockoptHandler<M>) -> SetOption {
        self.handlers.borrow_mut().sockopt = Some(handler);
        self.state.sockets.set(true);
        Ok(())
    }

    /// `CURLINFO_RESPONSE_CODE`, 0 if there is no response yet.
    pub fn response_code(&self) -> std::result::Result<i64, CURLcode> {
        Ok(self.state.status.get().into())
    }

    /// `CURLINFO_SCHEME`
    pub fn scheme(&self) -> std::result::Result<Option<String>, CURLcode> {
        Ok(self.state.scheme.get().map(str::to_owned))
    }

    /// Calls the handler of an event. False if somebody does not want to go on.
    fn dispatch(&self, m: &mut M, event: &Event) -> bool {
        let handlers = self.handlers.borrow();
        let (write, header) = (handlers.write.clone(), handlers.header.clone());
        let sockopt = handlers.sockopt.clone();
        drop(handlers);
        match event {
            Event::Header(status, line) => {
                self.state.status.set(*status);
                line.is_empty() || header.is_none_or(|h| h(m, line))
            }
            // curl prints it. Nobody wants that here.
            Event::Data(data) => write.is_none_or(|w| w(m, data)),
            Event::Socket(fd) => sockopt.is_none_or(|s| s(m, *fd, CURLSOCKTYPE_IPCXN)),
        }
    }

    fn report_progress(&self, m: &mut M) {
        let progress = self.handlers.borrow().progress.clone();
        if let Some(progress) = progress.filter(|_| self.show_progress.get()) {
            let n = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
            let length = self.state.length.get().unwrap_or(0);
            progress(m, n(length), n(self.state.received.get()), 0, 0);
        }
    }
}

type Running = Pin<Box<dyn Future<Output = CURLcode>>>;

/// What a transfer waits for in the event loop.
#[derive(Default)]
struct Sources {
    ios: Vec<SourceId>,
    timer: Option<SourceId>,
}

struct Slot<M> {
    /// None once it is disconnected: the callback was called, the transfer cancelled, or the glue is gone.
    easy: RefCell<Option<Rc<CurlEasy<M>>>>,
    /// Keeps the glue until this is disconnected. Not for floating slots, which end with the glue.
    glue: RefCell<Option<CurlGlue<M>>>,
    callback: FinishedHandler<M>,
    /// Where it belongs, floating or not
    floating_in: RefCell<Weak<Glue<M>>>,
    /// None while it runs, and after its end
    running: RefCell<Option<Running>>,
    sources: RefCell<Sources>,
    speed: RefCell<SpeedCheck>,
    /// Until somebody hears of it
    result: Cell<Option<CURLcode>>,
}

struct Glue<M> {
    me: Weak<Self>,
    pool: Rc<Pool>,
    defer: Cell<Option<SourceId>>,
    slots: RefCell<Vec<Rc<Slot<M>>>>,
    /// Those that were dropped without the state. They keep their sockets until the event loop knows that they are gone.
    dropped: RefCell<Vec<Rc<Slot<M>>>>,
}

/// Transfers in the event loop of `M`.
pub struct CurlGlue<M>(Rc<Glue<M>>);

impl<M> Clone for CurlGlue<M> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

/// A transfer. Whoever drops it cancels the transfer, but preferably with [`curl_slot_unref`].
pub struct CurlSlot<M> {
    slot: Rc<Slot<M>>,
}

impl<M> Glue<M> {
    /// Nobody hears of it any more. It is still to be taken out of the event loop.
    fn slot_disconnect(&self, slot: &Rc<Slot<M>>) -> bool {
        if slot.easy.take().is_none() {
            return false;
        }
        self.slots.borrow_mut().retain(|s| !Rc::ptr_eq(s, slot));
        drop(slot.glue.take());
        true
    }
}

impl<M> Drop for CurlSlot<M> {
    fn drop(&mut self) {
        let glue = self.slot.glue.borrow().clone();
        if let Some(CurlGlue(glue)) = glue
            && glue.slot_disconnect(&self.slot)
        {
            glue.dropped.borrow_mut().push(Rc::clone(&self.slot));
        }
    }
}

impl<M: HasCurl> Slot<M> {
    /// The descriptors must still be open.
    fn forget_ios(&self, m: &mut M) {
        for io in self.sources.borrow_mut().ios.drain(..) {
            m.event_loop().remove(io);
        }
    }

    fn end(&self, m: &mut M) {
        self.forget_ios(m);
        if let Some(timer) = self.sources.borrow_mut().timer.take() {
            m.event_loop().remove(timer);
        }
        drop(self.running.take());
    }
}

/// Cancels a transfer that is not complete. In contrast to dropping it, this lets the event loop know at once.
pub fn curl_slot_unref<M: HasCurl>(m: &mut M, slot: Option<CurlSlot<M>>) {
    let Some(slot) = slot else { return };
    let s = Rc::clone(&slot.slot);
    let glue = s.glue.borrow().clone();
    drop(slot);
    if let Some(glue) = glue {
        forget_dropped(m, &glue.0);
    }
}

fn forget_dropped<M: HasCurl>(m: &mut M, g: &Glue<M>) {
    for slot in g.dropped.take() {
        // One that runs at the moment sees that it has no handle any more.
        slot.end(m);
    }
}

impl<M> CurlSlot<M> {
    /// Calls `f` with the handle, unless the transfer is over. `curl_slot_get_easy()`
    pub fn with_easy<T>(&self, f: impl FnOnce(&CurlEasy<M>) -> T) -> Option<T> {
        let easy = self.slot.easy.borrow().clone();
        easy.as_deref().map(f)
    }

    /// `curl_slot_get_glue()`
    pub fn glue(&self) -> Option<CurlGlue<M>> {
        self.slot.glue.borrow().clone()
    }
}

/// Tells one of those who wait for it that their transfer is complete.
fn curl_glue_check_finished<M: HasCurl>(m: &mut M, g: &Rc<Glue<M>>) {
    if m.exiting() {
        return;
    }
    let slot = g
        .slots
        .borrow()
        .iter()
        .find(|s| s.result.get().is_some())
        .cloned();
    let Some(slot) = slot else { return };

    let easy = slot.easy.borrow().clone();
    if let (Some(easy), Some(code)) = (easy, slot.result.take())
        && let Err(e) = (slot.callback)(m, &easy, code)
    {
        log_debug_errno!(e, "Curl finished callback returned error, ignoring");
    }
    g.slot_disconnect(&slot);
    slot.end(m);

    // There may be another one, which has to wait for a later iteration of the event loop.
    if let Some(defer) = g.defer.get() {
        let _ = m.event_loop().set_enabled(defer, Enabled::OneShot);
    }
}

/// Lets a transfer go on until it waits for something.
fn proceed<M: HasCurl>(m: &mut M, g: &Rc<Glue<M>>, slot: &Rc<Slot<M>>) -> Result {
    // Sockets come and go while it runs, and a descriptor can be another one after that.
    slot.forget_ios(m);
    for _ in 0..ROUNDS_MAX {
        let (Some(easy), Some(mut running)) = (slot.easy.borrow().clone(), slot.running.take())
        else {
            return Ok(());
        };
        let r = poll_once(running.as_mut());
        *slot.running.borrow_mut() = Some(running);

        let had_events = !easy.state.events.borrow().is_empty();
        while let Some(event) = { easy.state.events.borrow_mut().pop_front() } {
            let wanted = easy.dispatch(m, &event);
            if slot.easy.borrow().is_none() {
                slot.end(m);
                return Ok(());
            }
            if !wanted {
                easy.state.refused.set(true);
                easy.state.events.borrow_mut().clear();
            }
        }
        if had_events {
            easy.report_progress(m);
        }

        let wait = match r {
            Ok(code) => return finish(m, g, slot, code),
            Err(wait) => wait,
        };
        if wait.until > 0 || !wait.fds.is_empty() {
            let t = now(libc::CLOCK_MONOTONIC);
            let options = easy.options.borrow();
            let received = easy.state.received.get();
            if easy.state.connecting.get() {
                *slot.speed.borrow_mut() = SpeedCheck::new();
            } else if slot.speed.borrow_mut().is_too_slow(t, received, &options) {
                drop(options);
                sd_basic::log_debug!("Operation too slow.");
                return finish(m, g, slot, CURLE_OPERATION_TIMEDOUT);
            }
            let next = if options.low_speed_time > 0 {
                wait.until.min(t + USEC_PER_SEC)
            } else {
                wait.until
            };
            drop(options);
            let usec = match next {
                USEC_INFINITY => USEC_INFINITY,
                next => next.saturating_sub(t),
            };
            return wait_in_loop(m, slot, &wait, usec);
        }
    }
    // Somebody else first.
    wait_in_loop(
        m,
        slot,
        &Wait {
            fds: Vec::new(),
            until: 0,
        },
        0,
    )
}

fn finish<M: HasCurl>(m: &mut M, g: &Rc<Glue<M>>, slot: &Rc<Slot<M>>, code: CURLcode) -> Result {
    if let Some(easy) = slot.easy.borrow().clone() {
        easy.report_progress(m);
    }
    if slot.easy.borrow().is_none() {
        slot.end(m);
        return Ok(());
    }
    slot.result.set(Some(code));
    slot.end(m);
    curl_glue_check_finished(m, g);
    Ok(())
}

fn wait_in_loop<M: HasCurl>(m: &mut M, slot: &Rc<Slot<M>>, wait: &Wait, usec: Usec) -> Result {
    for (fd, events) in &wait.fds {
        let io = m
            .event_loop()
            .add_io(*fd, u32::from(*events as u16), go_on(slot))?;
        m.event_loop().set_description(io, "curl-io");
        slot.sources.borrow_mut().ios.push(io);
    }
    let timer = slot.sources.borrow().timer;
    let Some(timer) = timer else { return Ok(()) };
    if usec == USEC_INFINITY {
        return m.event_loop().set_enabled(timer, Enabled::Off);
    }
    m.event_loop().set_time_relative(timer, usec)?;
    // The default accuracy would delay short waits, for example the start of a transfer.
    m.event_loop()
        .set_time_accuracy(timer, if usec < USEC_PER_SEC { 1 } else { 0 })?;
    m.event_loop().set_enabled(timer, Enabled::OneShot)
}

/// Whatever happens to a transfer, it finds out itself.
fn go_on<M: HasCurl>(slot: &Rc<Slot<M>>) -> sd_event::Handler<M> {
    let slot = Rc::downgrade(slot);
    Rc::new(move |m, source, _: Fired| {
        let Some(slot) = slot.upgrade() else {
            m.event_loop().remove(source);
            return Ok(());
        };
        let glue = slot.glue.borrow().clone();
        // A floating one has none of its own, but is in the list of one that is there.
        let glue = glue.or_else(|| slot.floating_in.borrow().upgrade().map(CurlGlue));
        match glue {
            Some(glue) => {
                forget_dropped(m, &glue.0);
                proceed(m, &glue.0, &slot)
            }
            None => {
                slot.end(m);
                Ok(())
            }
        }
    })
}

pub fn curl_glue_new<M: HasCurl>(m: &mut M) -> Result<CurlGlue<M>> {
    let g = Rc::new_cyclic(|me: &Weak<Glue<M>>| Glue {
        me: me.clone(),
        pool: Rc::default(),
        defer: Cell::new(None),
        slots: RefCell::default(),
        dropped: RefCell::default(),
    });
    let me = Weak::clone(&g.me);
    let defer = m
        .event_loop()
        .add_defer(Rc::new(move |m, source, _| match me.upgrade() {
            Some(g) => {
                forget_dropped(m, &g);
                curl_glue_check_finished(m, &g);
                Ok(())
            }
            None => {
                m.event_loop().remove(source);
                Ok(())
            }
        }))?;
    m.event_loop().set_description(defer, "curl-defer");
    g.defer.set(Some(defer));
    Ok(CurlGlue(g))
}

/// A handle with sane defaults. The caller configures the rest before [`curl_glue_perform_async`].
pub fn curl_glue_make<M>(url: &str) -> Result<CurlEasy<M>> {
    let c = CurlEasy::new();
    let eio = |_e: CURLcode| Errno::EIO;
    c.setopt_str(CURLOPT_URL, url).map_err(eio)?;
    let useragent = format!("{}/{GIT_VERSION}", get_program_name());
    c.setopt_str(CURLOPT_USERAGENT, &useragent).map_err(eio)?;
    c.setopt_long(CURLOPT_FOLLOWLOCATION, 1).map_err(eio)?;
    c.setopt_long(CURLOPT_LOW_SPEED_TIME, 60).map_err(eio)?;
    c.setopt_long(CURLOPT_LOW_SPEED_LIMIT, 30).map_err(eio)?;
    c.setopt_str(CURLOPT_PROTOCOLS_STR, "HTTP,HTTPS,FILE")
        .map_err(eio)?;
    Ok(c)
}

fn perform_async<M: HasCurl>(
    m: &mut M,
    glue: &CurlGlue<M>,
    easy: CurlEasy<M>,
    callback: FinishedHandler<M>,
) -> Result<Rc<Slot<M>>> {
    let g = &glue.0;
    let options = Rc::new(easy.options.borrow().clone());
    let running = transfer(options, Rc::clone(&easy.state), Rc::clone(&g.pool));
    let slot = Rc::new(Slot {
        easy: RefCell::new(Some(Rc::new(easy))),
        glue: RefCell::new(None),
        floating_in: RefCell::new(Weak::clone(&g.me)),
        callback,
        running: RefCell::new(Some(Box::pin(running))),
        sources: RefCell::default(),
        speed: RefCell::new(SpeedCheck::new()),
        result: Cell::new(None),
    });
    // Not at once: the caller has no slot yet.
    let timer = m
        .event_loop()
        .add_time_relative(libc::CLOCK_MONOTONIC, 0, 1, go_on(&slot))?;
    m.event_loop().set_description(timer, "curl-timer");
    slot.sources.borrow_mut().timer = Some(timer);
    g.slots.borrow_mut().push(Rc::clone(&slot));
    Ok(slot)
}

/// Starts a transfer, and calls `callback` once it is complete, unless the slot is dropped before that.
pub fn curl_glue_perform_async<M: HasCurl>(
    m: &mut M,
    glue: &CurlGlue<M>,
    easy: CurlEasy<M>,
    callback: FinishedHandler<M>,
) -> Result<CurlSlot<M>> {
    let slot = perform_async(m, glue, easy, callback)?;
    *slot.glue.borrow_mut() = Some(glue.clone());
    Ok(CurlSlot { slot })
}

/// The same without a slot: the transfer lives until it is complete or the glue is dropped.
pub fn curl_glue_perform_async_floating<M: HasCurl>(
    m: &mut M,
    glue: &CurlGlue<M>,
    easy: CurlEasy<M>,
    callback: FinishedHandler<M>,
) -> Result {
    perform_async(m, glue, easy, callback).map(drop)
}

/// The value of the header line, if it is about `field`, which includes the colon.
pub fn curl_header_strdup(contents: &[u8], field: &str) -> Option<Vec<u8>> {
    let is_space = |c: &u8| b" \t\n\r".contains(c);
    let field = field.as_bytes();
    let p = contents
        .get(..field.len())
        .filter(|p| p.eq_ignore_ascii_case(field))
        .map(|_| &contents[field.len()..])?;
    if p.contains(&0) {
        return None;
    }
    let start = p.iter().position(|c| !is_space(c)).unwrap_or(p.len());
    let end = p
        .iter()
        .rposition(|c| !is_space(c))
        .map_or(start, |e| e + 1);
    Some(p[start..end].to_vec())
}

pub fn curl_parse_http_time(t: &str) -> Result<Usec> {
    let v = date::parse(t).ok_or(Errno::EINVAL)?;
    // Negative ones are too large, as in C.
    let v = v as Usec;
    if v >= USEC_INFINITY / USEC_PER_SEC {
        return Err(Errno::ERANGE);
    }
    Ok(v * USEC_PER_SEC)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod oracle;
