//! `src/shared/curl-util.c`: libcurl, loaded at run time, in an event loop.
//!
//! Everything curl calls back gets the state `M` that the event loop belongs to. For that the functions here that make curl
//! call back take the state, and lend it to the callbacks while curl runs.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_void};
use std::os::fd::RawFd;
use std::ptr::{NonNull, null_mut};
use std::rc::{Rc, Weak};

use sd_basic::argv_util::get_program_name;
use sd_basic::build::GIT_VERSION;
use sd_basic::log::{LOG_DEBUG, log_get_max_level};
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, Usec};
use sd_basic::{Errno, Result, dlsym_table, log_debug, log_debug_errno};
use sd_event::{Enabled, Fired, HasEventLoop, SourceId};

/// What an accuracy of 0 stands for.
const EVENT_DEFAULT_ACCURACY_USEC: Usec = 250 * USEC_PER_MSEC;

/// The opaque types of `curl.h` and `multi.h`.
pub enum CURL {}
pub enum CURLM {}
#[repr(C)]
pub struct CurlSlistNode {
    data: *mut c_char,
    next: *mut Self,
}
pub enum CurlHeader {}

/// `struct CURLMsg`, whose last member is a union of a pointer and the result.
#[repr(C)]
pub struct CURLMsg {
    msg: c_int,
    easy_handle: *mut CURL,
    result: CURLcode,
}

pub type CURLcode = c_int;

pub const CURLE_OK: CURLcode = 0;
pub const CURLE_FILE_COULDNT_READ_FILE: CURLcode = 37;

const CURLM_OK: c_int = 0;
const CURLMSG_DONE: c_int = 1;
const CURL_POLL_IN: c_int = 1;
const CURL_POLL_OUT: c_int = 2;
const CURL_POLL_INOUT: c_int = 3;
const CURL_POLL_REMOVE: c_int = 4;
const CURL_SOCKET_TIMEOUT: c_int = -1;
const CURLMOPT_SOCKETFUNCTION: c_int = 20001;
const CURLMOPT_SOCKETDATA: c_int = 10002;
const CURLMOPT_TIMERFUNCTION: c_int = 20004;
const CURLMOPT_TIMERDATA: c_int = 10005;

const CURL_SOCKOPT_OK: c_int = 0;
const CURL_SOCKOPT_ERROR: c_int = 1;
pub const CURLSOCKTYPE_IPCXN: c_int = 0;

/// An option of curl_easy_setopt() that takes a number.
#[derive(Clone, Copy, Debug)]
pub struct LongOption(c_int);
/// An option that takes a string, which curl copies.
#[derive(Clone, Copy, Debug)]
pub struct StringOption(c_int);

pub const CURLOPT_LOW_SPEED_LIMIT: LongOption = LongOption(19);
pub const CURLOPT_LOW_SPEED_TIME: LongOption = LongOption(20);
pub const CURLOPT_VERBOSE: LongOption = LongOption(41);
pub const CURLOPT_NOPROGRESS: LongOption = LongOption(43);
pub const CURLOPT_FOLLOWLOCATION: LongOption = LongOption(52);
pub const CURLOPT_NOSIGNAL: LongOption = LongOption(99);
pub const CURLOPT_LOCALPORT: LongOption = LongOption(139);
pub const CURLOPT_LOCALPORTRANGE: LongOption = LongOption(140);

pub const CURLOPT_URL: StringOption = StringOption(10002);
pub const CURLOPT_USERAGENT: StringOption = StringOption(10018);
pub const CURLOPT_CUSTOMREQUEST: StringOption = StringOption(10036);
pub const CURLOPT_PROTOCOLS_STR: StringOption = StringOption(10318);

const CURLOPT_WRITEDATA: c_int = 10001;
const CURLOPT_WRITEFUNCTION: c_int = 20011;
const CURLOPT_HTTPHEADER: c_int = 10023;
const CURLOPT_HEADERDATA: c_int = 10029;
const CURLOPT_HEADERFUNCTION: c_int = 20079;
const CURLOPT_XFERINFODATA: c_int = 10057;
const CURLOPT_XFERINFOFUNCTION: c_int = 20219;
const CURLOPT_SOCKOPTFUNCTION: c_int = 20148;
const CURLOPT_SOCKOPTDATA: c_int = 10149;

const CURLINFO_RESPONSE_CODE: c_int = 0x20_0000 + 2;
const CURLINFO_SCHEME: c_int = 0x10_0000 + 49;

dlsym_table! {
    /// The functions of libcurl that upstream uses.
    pub struct LibCurl("libcurl.so.4") {
        curl_easy_cleanup: fn(*mut CURL),
        curl_easy_getinfo: fn(*mut CURL, c_int; ...) -> CURLcode,
        curl_easy_init: fn() -> *mut CURL,
        curl_easy_perform: fn(*mut CURL) -> CURLcode,
        curl_easy_setopt: fn(*mut CURL, c_int; ...) -> CURLcode,
        curl_easy_strerror: fn(CURLcode) -> *const c_char,
        curl_easy_header: fn(*mut CURL, *const c_char, usize, c_uint, c_int, *mut *mut CurlHeader) -> c_int,
        curl_getdate: fn(*const c_char, *const libc::time_t) -> libc::time_t,
        curl_multi_add_handle: fn(*mut CURLM, *mut CURL) -> c_int,
        curl_multi_assign: fn(*mut CURLM, c_int, *mut c_void) -> c_int,
        curl_multi_cleanup: fn(*mut CURLM) -> c_int,
        curl_multi_info_read: fn(*mut CURLM, *mut c_int) -> *mut CURLMsg,
        curl_multi_init: fn() -> *mut CURLM,
        curl_multi_remove_handle: fn(*mut CURLM, *mut CURL) -> c_int,
        curl_multi_setopt: fn(*mut CURLM, c_int; ...) -> c_int,
        curl_multi_socket_action: fn(*mut CURLM, c_int, c_int, *mut c_int) -> c_int,
        curl_slist_append: fn(*mut CurlSlistNode, *const c_char) -> *mut CurlSlistNode,
        curl_slist_free_all: fn(*mut CurlSlistNode),
    }
}

pub fn dlopen_curl(log_level: i32) -> Result<&'static LibCurl> {
    LibCurl::get(log_level)
}

/// What curl says about a result. Only for results that curl has returned, so it is there.
pub fn curl_easy_strerror(code: CURLcode) -> String {
    let Ok(lib) = dlopen_curl(LOG_DEBUG) else {
        return format!("{code}");
    };
    // SAFETY: any number will do.
    let s = unsafe { (lib.curl_easy_strerror)(code) };
    // SAFETY: the string is part of the library, which stays loaded.
    unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
}

/// The state that the callbacks of transfers get.
pub trait HasCurl: HasEventLoop + 'static {
    /// Whether the exit code of the event loop is set, `sd_event_get_exit_code()`. No more transfers are reported then.
    fn exiting(&mut self) -> bool;
}

/// A `struct curl_slist`, the lines of a request header.
struct Slist {
    lib: &'static LibCurl,
    list: *mut CurlSlistNode,
}

impl Slist {
    fn new(lib: &'static LibCurl, items: &[String]) -> Result<Self> {
        let mut l = Self {
            lib,
            list: null_mut(),
        };
        for i in items {
            let i = CString::new(i.as_str()).map_err(|_e| Errno::EINVAL)?;
            // SAFETY: the list is valid or empty, and the string is copied.
            let n = unsafe { (lib.curl_slist_append)(l.list, i.as_ptr()) };
            if n.is_null() {
                return Err(Errno::ENOMEM);
            }
            l.list = n;
        }
        Ok(l)
    }
}

impl Drop for Slist {
    fn drop(&mut self) {
        // SAFETY: it is ours, and no handle uses it any more.
        unsafe { (self.lib.curl_slist_free_all)(self.list) }
    }
}

/// Gets a piece of the body, or a line of the header. False makes the transfer fail with `CURLE_WRITE_ERROR`.
pub type DataHandler<M> = Rc<dyn Fn(&mut M, &[u8]) -> bool>;
/// Gets the number of bytes to download and those we have so far, then the same for the upload.
pub type ProgressHandler<M> = Rc<dyn Fn(&mut M, i64, i64, i64, i64)>;
/// Gets a new socket and what it is for. False makes the transfer fail.
pub type SockoptHandler<M> = Rc<dyn Fn(&mut M, RawFd, c_int) -> bool>;
/// Gets the handle and the result of a transfer that is complete.
pub type FinishedHandler<M> = Rc<dyn Fn(&mut M, &CurlEasy<M>, CURLcode) -> Result>;

/// The state, while curl is running on behalf of a function that has it.
type Lent<M> = Rc<Cell<*mut M>>;

struct Handlers<M> {
    lent: RefCell<Option<Lent<M>>>,
    write: RefCell<Option<DataHandler<M>>>,
    header: RefCell<Option<DataHandler<M>>>,
    progress: RefCell<Option<ProgressHandler<M>>>,
    sockopt: RefCell<Option<SockoptHandler<M>>>,
}

impl<M> Handlers<M> {
    fn state(&self) -> *mut M {
        self.lent
            .borrow()
            .as_ref()
            .map_or(null_mut(), |lent| lent.get())
    }
}

/// A `CURL` easy handle.
pub struct CurlEasy<M> {
    lib: &'static LibCurl,
    curl: NonNull<CURL>,
    handlers: Rc<Handlers<M>>,
    request_header: Option<Slist>,
}

impl<M> Drop for CurlEasy<M> {
    fn drop(&mut self) {
        // SAFETY: it is ours, and in no multi handle any more. The callbacks and the header are dropped after this.
        unsafe { (self.lib.curl_easy_cleanup)(self.curl.as_ptr()) }
    }
}

fn check(code: CURLcode) -> std::result::Result<(), CURLcode> {
    if code == CURLE_OK { Ok(()) } else { Err(code) }
}

/// # Safety
/// `data` and `size * nmemb` describe memory that can be read, and `userdata` is a `Handlers<M>` that is still there.
unsafe fn call_data_handler<M>(
    data: *const c_char,
    size: usize,
    userdata: *mut c_void,
    pick: fn(&Handlers<M>) -> &RefCell<Option<DataHandler<M>>>,
) -> usize {
    // SAFETY: the caller guarantees that the handlers are there.
    let handlers = unsafe { &*userdata.cast_const().cast::<Handlers<M>>() };
    let handler = pick(handlers).borrow().clone();
    // SAFETY: the function that lent the state does not touch it before curl returns.
    let (Some(m), Some(handler)) = (unsafe { handlers.state().as_mut() }, handler) else {
        return 0;
    };
    let data = if size == 0 {
        &[]
    } else {
        // SAFETY: the caller guarantees that the memory can be read.
        unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size) }
    };
    if handler(m, data) { size } else { 0 }
}

unsafe extern "C" fn write_callback<M>(
    contents: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    // SAFETY: that is what curl calls us with, and what was set as CURLOPT_WRITEDATA.
    unsafe { call_data_handler::<M>(contents, size * nmemb, userdata, |h| &h.write) }
}

unsafe extern "C" fn header_callback<M>(
    contents: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    // SAFETY: that is what curl calls us with, and what was set as CURLOPT_HEADERDATA.
    unsafe { call_data_handler::<M>(contents, size * nmemb, userdata, |h| &h.header) }
}

unsafe extern "C" fn xferinfo_callback<M>(
    userdata: *mut c_void,
    dltotal: i64,
    dlnow: i64,
    ultotal: i64,
    ulnow: i64,
) -> c_int {
    // SAFETY: that is what was set as CURLOPT_XFERINFODATA, and it lives longer than the handle.
    let handlers = unsafe { &*userdata.cast_const().cast::<Handlers<M>>() };
    let handler = handlers.progress.borrow().clone();
    // SAFETY: the function that lent the state does not touch it before curl returns.
    if let (Some(m), Some(handler)) = (unsafe { handlers.state().as_mut() }, handler) {
        handler(m, dltotal, dlnow, ultotal, ulnow);
    }
    0
}

unsafe extern "C" fn sockopt_callback<M>(
    userdata: *mut c_void,
    fd: c_int,
    purpose: c_int,
) -> c_int {
    // SAFETY: that is what was set as CURLOPT_SOCKOPTDATA, and it lives longer than the handle.
    let handlers = unsafe { &*userdata.cast_const().cast::<Handlers<M>>() };
    let handler = handlers.sockopt.borrow().clone();
    // SAFETY: the function that lent the state does not touch it before curl returns.
    let (Some(m), Some(handler)) = (unsafe { handlers.state().as_mut() }, handler) else {
        return CURL_SOCKOPT_ERROR;
    };
    if handler(m, fd, purpose) {
        CURL_SOCKOPT_OK
    } else {
        CURL_SOCKOPT_ERROR
    }
}

type DataCallback = unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize;
type XferinfoCallback = unsafe extern "C" fn(*mut c_void, i64, i64, i64, i64) -> c_int;
type SockoptCallback = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int;

impl<M> CurlEasy<M> {
    fn new(lib: &'static LibCurl) -> Result<Self> {
        // SAFETY: takes no arguments.
        let curl = NonNull::new(unsafe { (lib.curl_easy_init)() }).ok_or(Errno::ENOMEM)?;
        Ok(Self {
            lib,
            curl,
            handlers: Rc::new(Handlers {
                lent: RefCell::new(None),
                write: RefCell::new(None),
                header: RefCell::new(None),
                progress: RefCell::new(None),
                sockopt: RefCell::new(None),
            }),
            request_header: None,
        })
    }

    pub fn setopt_long(
        &self,
        option: LongOption,
        value: c_long,
    ) -> std::result::Result<(), CURLcode> {
        // SAFETY: the handle is valid, and the option takes a long.
        check(unsafe { (self.lib.curl_easy_setopt)(self.curl.as_ptr(), option.0, value) })
    }

    pub fn setopt_str(
        &self,
        option: StringOption,
        value: &str,
    ) -> std::result::Result<(), CURLcode> {
        const CURLE_BAD_FUNCTION_ARGUMENT: CURLcode = 43;
        let value = CString::new(value).map_err(|_e| CURLE_BAD_FUNCTION_ARGUMENT)?;
        // SAFETY: the handle is valid, and the option takes a string, which is copied.
        check(unsafe { (self.lib.curl_easy_setopt)(self.curl.as_ptr(), option.0, value.as_ptr()) })
    }

    fn setopt_userdata(&self, option: c_int) -> std::result::Result<(), CURLcode> {
        let userdata: *mut c_void = Rc::as_ptr(&self.handlers).cast_mut().cast();
        // SAFETY: the handle is valid, and the option takes a pointer, which stays valid as long as the handle.
        check(unsafe { (self.lib.curl_easy_setopt)(self.curl.as_ptr(), option, userdata) })
    }

    /// `CURLOPT_HTTPHEADER`
    pub fn set_request_header(&mut self, lines: &[String]) -> Result {
        let list = Slist::new(self.lib, lines)?;
        // SAFETY: the handle is valid, and the option takes a list, which lives as long as the handle.
        let r = unsafe {
            (self.lib.curl_easy_setopt)(self.curl.as_ptr(), CURLOPT_HTTPHEADER, list.list)
        };
        check(r).map_err(|_e| Errno::EIO)?;
        // The previous one is not used any more.
        self.request_header = Some(list);
        Ok(())
    }

    /// `CURLOPT_WRITEFUNCTION` and `CURLOPT_WRITEDATA`
    pub fn set_write_handler(&self, handler: DataHandler<M>) -> std::result::Result<(), CURLcode> {
        *self.handlers.write.borrow_mut() = Some(handler);
        let f: DataCallback = write_callback::<M>;
        // SAFETY: the handle is valid, and the option takes such a function.
        check(unsafe {
            (self.lib.curl_easy_setopt)(self.curl.as_ptr(), CURLOPT_WRITEFUNCTION, f)
        })?;
        self.setopt_userdata(CURLOPT_WRITEDATA)
    }

    /// `CURLOPT_HEADERFUNCTION` and `CURLOPT_HEADERDATA`
    pub fn set_header_handler(&self, handler: DataHandler<M>) -> std::result::Result<(), CURLcode> {
        *self.handlers.header.borrow_mut() = Some(handler);
        let f: DataCallback = header_callback::<M>;
        // SAFETY: the handle is valid, and the option takes such a function.
        check(unsafe {
            (self.lib.curl_easy_setopt)(self.curl.as_ptr(), CURLOPT_HEADERFUNCTION, f)
        })?;
        self.setopt_userdata(CURLOPT_HEADERDATA)
    }

    /// `CURLOPT_XFERINFOFUNCTION` and `CURLOPT_XFERINFODATA`
    pub fn set_progress_handler(
        &self,
        handler: ProgressHandler<M>,
    ) -> std::result::Result<(), CURLcode> {
        *self.handlers.progress.borrow_mut() = Some(handler);
        let f: XferinfoCallback = xferinfo_callback::<M>;
        // SAFETY: the handle is valid, and the option takes such a function.
        check(unsafe {
            (self.lib.curl_easy_setopt)(self.curl.as_ptr(), CURLOPT_XFERINFOFUNCTION, f)
        })?;
        self.setopt_userdata(CURLOPT_XFERINFODATA)
    }

    /// `CURLOPT_SOCKOPTFUNCTION` and `CURLOPT_SOCKOPTDATA`
    pub fn set_sockopt_handler(
        &self,
        handler: SockoptHandler<M>,
    ) -> std::result::Result<(), CURLcode> {
        *self.handlers.sockopt.borrow_mut() = Some(handler);
        let f: SockoptCallback = sockopt_callback::<M>;
        // SAFETY: the handle is valid, and the option takes such a function.
        check(unsafe {
            (self.lib.curl_easy_setopt)(self.curl.as_ptr(), CURLOPT_SOCKOPTFUNCTION, f)
        })?;
        self.setopt_userdata(CURLOPT_SOCKOPTDATA)
    }

    /// `CURLINFO_RESPONSE_CODE`, 0 if there is no response yet.
    pub fn response_code(&self) -> std::result::Result<c_long, CURLcode> {
        let mut status: c_long = 0;
        // SAFETY: the handle is valid, and the information is a long.
        check(unsafe {
            (self.lib.curl_easy_getinfo)(
                self.curl.as_ptr(),
                CURLINFO_RESPONSE_CODE,
                &raw mut status,
            )
        })?;
        Ok(status)
    }

    /// `CURLINFO_SCHEME`
    pub fn scheme(&self) -> std::result::Result<Option<String>, CURLcode> {
        let mut scheme: *const c_char = null_mut();
        // SAFETY: the handle is valid, and the information is a string.
        check(unsafe {
            (self.lib.curl_easy_getinfo)(self.curl.as_ptr(), CURLINFO_SCHEME, &raw mut scheme)
        })?;
        if scheme.is_null() {
            return Ok(None);
        }
        // SAFETY: the string belongs to the handle, which does not change while we copy it.
        let scheme = unsafe { CStr::from_ptr(scheme) };
        Ok(Some(scheme.to_string_lossy().into_owned()))
    }
}

struct Glue<M> {
    me: Weak<Self>,
    lib: &'static LibCurl,
    curl: NonNull<CURLM>,
    lent: Lent<M>,
    timer: Cell<Option<SourceId>>,
    ios: RefCell<BTreeMap<RawFd, SourceId>>,
    defer: Cell<Option<SourceId>>,
    slots: RefCell<Vec<Rc<Slot<M>>>>,
}

/// Transfers in the event loop of `M`.
pub struct CurlGlue<M>(Rc<Glue<M>>);

impl<M> Clone for CurlGlue<M> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

struct Slot<M> {
    /// None once it is disconnected: the callback was called, the transfer cancelled, or the glue is gone.
    easy: RefCell<Option<CurlEasy<M>>>,
    /// Keeps the glue until this is disconnected. Not for floating slots, which end with the glue.
    glue: RefCell<Option<CurlGlue<M>>>,
    callback: FinishedHandler<M>,
    /// Its callback is running, after which it is disconnected in any case.
    pinned: Cell<bool>,
}

/// A transfer. Whoever drops it cancels the transfer, but preferably with [`curl_slot_unref`].
pub struct CurlSlot<M> {
    slot: Rc<Slot<M>>,
}

impl<M> Glue<M> {
    /// Runs `f`, whose calls to curl can use the state.
    fn lend<T>(&self, m: &mut M, f: impl FnOnce() -> T) -> T {
        let previous = self.lent.replace(m);
        let r = f();
        self.lent.set(previous);
        r
    }

    fn slot_disconnect(&self, slot: &Rc<Slot<M>>) {
        let Some(easy) = slot.easy.take() else {
            return;
        };
        // SAFETY: both handles are valid, and the easy one is in the multi one.
        unsafe { (self.lib.curl_multi_remove_handle)(self.curl.as_ptr(), easy.curl.as_ptr()) };
        drop(easy);
        self.slots.borrow_mut().retain(|s| !Rc::ptr_eq(s, slot));
        drop(slot.glue.take());
    }
}

impl<M> Drop for Glue<M> {
    fn drop(&mut self) {
        // Nobody is there to change the event sources, which go away on their own when they fire.
        for option in [CURLMOPT_SOCKETFUNCTION, CURLMOPT_TIMERFUNCTION] {
            // SAFETY: the handle is valid, and NULL stands for no callback.
            unsafe {
                (self.lib.curl_multi_setopt)(self.curl.as_ptr(), option, null_mut::<c_void>())
            };
        }
        // Only floating slots can be here, the others keep the glue alive.
        for slot in self.slots.take() {
            self.slot_disconnect(&slot);
        }
        // SAFETY: it is ours, and there are no easy handles in it any more.
        unsafe { (self.lib.curl_multi_cleanup)(self.curl.as_ptr()) };
    }
}

impl<M> Drop for CurlSlot<M> {
    fn drop(&mut self) {
        if self.slot.pinned.get() {
            return;
        }
        let glue = self.slot.glue.borrow().clone();
        if let Some(glue) = glue {
            glue.0.slot_disconnect(&self.slot);
        }
    }
}

/// Cancels a transfer that is not complete. In contrast to dropping it, this lets curl adjust the event sources for the
/// remaining transfers.
pub fn curl_slot_unref<M: HasCurl>(m: &mut M, slot: Option<CurlSlot<M>>) {
    let Some(slot) = slot else { return };
    let glue = slot.slot.glue.borrow().clone();
    match glue {
        Some(glue) => glue.0.lend(m, || drop(slot)),
        None => drop(slot),
    }
}

impl<M> CurlSlot<M> {
    /// Calls `f` with the handle, unless the transfer is over. `curl_slot_get_easy()`
    pub fn with_easy<T>(&self, f: impl FnOnce(&CurlEasy<M>) -> T) -> Option<T> {
        self.slot.easy.borrow().as_ref().map(f)
    }

    /// `curl_slot_get_glue()`
    pub fn glue(&self) -> Option<CurlGlue<M>> {
        self.slot.glue.borrow().clone()
    }
}

fn curl_glue_check_finished<M: HasCurl>(m: &mut M, g: &Rc<Glue<M>>) {
    if m.exiting() {
        return;
    }

    let mut k = 0;
    // SAFETY: the handle is valid.
    let msg = unsafe { (g.lib.curl_multi_info_read)(g.curl.as_ptr(), &raw mut k) };
    // SAFETY: it is null, or valid until the next call for this handle.
    let Some((msg, easy, code)) =
        (unsafe { msg.as_ref() }).map(|msg| (msg.msg, msg.easy_handle, msg.result))
    else {
        return;
    };

    if msg == CURLMSG_DONE {
        let is_it = |s: &&Rc<Slot<M>>| {
            s.easy
                .borrow()
                .as_ref()
                .is_some_and(|e| e.curl.as_ptr() == easy)
        };
        let slot = g.slots.borrow().iter().find(is_it).cloned();
        if let Some(slot) = slot {
            slot.pinned.set(true);
            let r = slot
                .easy
                .borrow()
                .as_ref()
                .map_or(Ok(()), |easy| (slot.callback)(m, easy, code));
            if let Err(e) = r {
                log_debug_errno!(e, "Curl finished callback returned error, ignoring");
            }
            g.lend(m, || g.slot_disconnect(&slot));
        }
    }

    // This is a queue, process another item soon, but do so in a later event loop iteration.
    if let Some(defer) = g.defer.get() {
        let _ = m.event_loop().set_enabled(defer, Enabled::OneShot);
    }
}

fn curl_glue_on_io<M: HasCurl>(
    m: &mut M,
    g: &Rc<Glue<M>>,
    source: SourceId,
    fd: RawFd,
    revents: u32,
) -> Result {
    // Curl lost interest while nobody could tell the event loop.
    if g.ios.borrow().get(&fd) != Some(&source) {
        m.event_loop().remove(source);
        return Ok(());
    }

    let input = revents & libc::EPOLLIN as u32 != 0;
    let output = revents & libc::EPOLLOUT as u32 != 0;
    let action = match (input, output) {
        (true, true) => CURL_POLL_INOUT,
        (true, false) => CURL_POLL_IN,
        (false, true) => CURL_POLL_OUT,
        (false, false) => 0,
    };
    let mut k = 0;
    // SAFETY: the handle is valid.
    let r = g.lend(m, || unsafe {
        (g.lib.curl_multi_socket_action)(g.curl.as_ptr(), fd, action, &raw mut k)
    });
    if r != CURLM_OK {
        log_debug!("Failed to propagate IO event.");
        return Err(Errno::EINVAL);
    }

    curl_glue_check_finished(m, g);
    Ok(())
}

fn curl_glue_on_timer<M: HasCurl>(m: &mut M, g: &Rc<Glue<M>>) -> Result {
    let mut k = 0;
    // SAFETY: the handle is valid.
    let r = g.lend(m, || unsafe {
        (g.lib.curl_multi_socket_action)(g.curl.as_ptr(), CURL_SOCKET_TIMEOUT, 0, &raw mut k)
    });
    if r != CURLM_OK {
        log_debug!("Failed to propagate timeout.");
        return Err(Errno::EINVAL);
    }

    curl_glue_check_finished(m, g);
    Ok(())
}

/// Calls `f` with the glue, or drops an event source whose glue is gone.
fn handler<M: HasCurl>(
    g: &Weak<Glue<M>>,
    f: fn(&mut M, &Rc<Glue<M>>, SourceId, Fired) -> Result,
) -> sd_event::Handler<M> {
    let g = g.clone();
    Rc::new(move |m, source, fired| match g.upgrade() {
        Some(g) => f(m, &g, source, fired),
        None => {
            m.event_loop().remove(source);
            Ok(())
        }
    })
}

fn socket_changed<M: HasCurl>(m: &mut M, g: &Glue<M>, fd: RawFd, action: c_int) -> Result {
    let events = match action {
        CURL_POLL_IN => libc::EPOLLIN,
        CURL_POLL_OUT => libc::EPOLLOUT,
        CURL_POLL_INOUT => libc::EPOLLIN | libc::EPOLLOUT,
        _ => 0,
    } as u32;
    let io = g.ios.borrow().get(&fd).copied();
    if let Some(io) = io {
        m.event_loop().set_io_events(io, events)?;
        return m.event_loop().set_enabled(io, Enabled::On);
    }
    let io = m.event_loop().add_io(
        fd,
        events,
        handler(&g.me, |m, g, source, fired| match fired {
            Fired::Io { fd, revents } => curl_glue_on_io(m, g, source, fd, revents),
            _ => Ok(()),
        }),
    )?;
    m.event_loop().set_description(io, "curl-io");
    g.ios.borrow_mut().insert(fd, io);
    Ok(())
}

unsafe extern "C" fn curl_glue_socket_callback<M: HasCurl>(
    _curl: *mut CURL,
    fd: c_int,
    action: c_int,
    userdata: *mut c_void,
    _socketp: *mut c_void,
) -> c_int {
    // SAFETY: that is what was set as CURLMOPT_SOCKETDATA, and it takes the callback back before it goes away.
    let g = unsafe { &*userdata.cast_const().cast::<Glue<M>>() };
    // SAFETY: the function that lent the state does not touch it before curl returns.
    let m = unsafe { g.lent.get().as_mut() };

    if action == CURL_POLL_REMOVE {
        let io = g.ios.borrow_mut().remove(&fd);
        if let (Some(m), Some(io)) = (m, io) {
            m.event_loop().remove(io);
        }
        return 0;
    }

    // Nothing is started any more when the state goes away.
    let Some(m) = m else { return 0 };
    if socket_changed(m, g, fd, action).is_ok() {
        0
    } else {
        -1
    }
}

fn timer_changed<M: HasCurl>(m: &mut M, g: &Glue<M>, timeout_ms: c_long) -> Result {
    let Ok(timeout_ms) = Usec::try_from(timeout_ms) else {
        return match g.timer.get() {
            Some(timer) => m.event_loop().set_enabled(timer, Enabled::Off),
            // sd_event_source_set_enabled() does not mind to turn off nothing.
            None => Ok(()),
        };
    };

    let usec = timeout_ms * USEC_PER_MSEC + USEC_PER_MSEC - 1;

    // Curl often asks for very short timeouts, for example to start a transfer, which the default accuracy would delay.
    let accuracy = Usec::from(usec < EVENT_DEFAULT_ACCURACY_USEC);

    if let Some(timer) = g.timer.get() {
        m.event_loop().set_time_relative(timer, usec)?;
        m.event_loop().set_time_accuracy(timer, accuracy)?;
        return m.event_loop().set_enabled(timer, Enabled::OneShot);
    }
    let timer = m.event_loop().add_time_relative(
        libc::CLOCK_BOOTTIME,
        usec,
        accuracy,
        handler(&g.me, |m, g, _, _| curl_glue_on_timer(m, g)),
    )?;
    m.event_loop().set_description(timer, "curl-timer");
    g.timer.set(Some(timer));
    Ok(())
}

unsafe extern "C" fn curl_glue_timer_callback<M: HasCurl>(
    _curl: *mut CURLM,
    timeout_ms: c_long,
    userdata: *mut c_void,
) -> c_int {
    // SAFETY: that is what was set as CURLMOPT_TIMERDATA, and it takes the callback back before it goes away.
    let g = unsafe { &*userdata.cast_const().cast::<Glue<M>>() };
    // SAFETY: the function that lent the state does not touch it before curl returns.
    let Some(m) = (unsafe { g.lent.get().as_mut() }) else {
        return 0;
    };
    if timer_changed(m, g, timeout_ms).is_ok() {
        0
    } else {
        -1
    }
}

type SocketCallback =
    unsafe extern "C" fn(*mut CURL, c_int, c_int, *mut c_void, *mut c_void) -> c_int;
type TimerCallback = unsafe extern "C" fn(*mut CURLM, c_long, *mut c_void) -> c_int;

pub fn curl_glue_new<M: HasCurl>(m: &mut M) -> Result<CurlGlue<M>> {
    let lib = dlopen_curl(LOG_DEBUG)?;

    // SAFETY: takes no arguments.
    let curl = NonNull::new(unsafe { (lib.curl_multi_init)() }).ok_or(Errno::ENOMEM)?;
    let g = Rc::new_cyclic(|me| Glue {
        me: me.clone(),
        lib,
        curl,
        lent: Rc::new(Cell::new(null_mut())),
        timer: Cell::new(None),
        ios: RefCell::new(BTreeMap::new()),
        defer: Cell::new(None),
        slots: RefCell::new(Vec::new()),
    });

    let ok = |r: c_int| {
        if r == CURLM_OK {
            Ok(())
        } else {
            Err(Errno::EINVAL)
        }
    };
    let userdata: *mut c_void = Rc::as_ptr(&g).cast_mut().cast();
    let c = curl.as_ptr();
    // SAFETY: the handle is valid, and the option takes a pointer, which is valid as long as the callback is set.
    ok(unsafe { (lib.curl_multi_setopt)(c, CURLMOPT_SOCKETDATA, userdata) })?;
    let f: SocketCallback = curl_glue_socket_callback::<M>;
    // SAFETY: the handle is valid, and the option takes such a function.
    ok(unsafe { (lib.curl_multi_setopt)(c, CURLMOPT_SOCKETFUNCTION, f) })?;
    // SAFETY: the handle is valid, and the option takes a pointer, which is valid as long as the callback is set.
    ok(unsafe { (lib.curl_multi_setopt)(c, CURLMOPT_TIMERDATA, userdata) })?;
    let f: TimerCallback = curl_glue_timer_callback::<M>;
    // SAFETY: the handle is valid, and the option takes such a function.
    ok(unsafe { (lib.curl_multi_setopt)(c, CURLMOPT_TIMERFUNCTION, f) })?;

    let defer = m.event_loop().add_defer(handler(&g.me, |m, g, _, _| {
        curl_glue_check_finished(m, g);
        Ok(())
    }))?;
    m.event_loop().set_description(defer, "curl-defer");
    g.defer.set(Some(defer));

    Ok(CurlGlue(g))
}

/// A handle with sane defaults. The caller configures the rest before [`curl_glue_perform_async`].
pub fn curl_glue_make<M>(url: &str) -> Result<CurlEasy<M>> {
    let c = CurlEasy::new(dlopen_curl(LOG_DEBUG)?)?;

    if log_get_max_level() >= LOG_DEBUG {
        let _ = c.setopt_long(CURLOPT_VERBOSE, 1);
    }

    let eio = |_e: CURLcode| Errno::EIO;
    c.setopt_str(CURLOPT_URL, url).map_err(eio)?;
    let useragent = format!("{}/{GIT_VERSION}", get_program_name());
    c.setopt_str(CURLOPT_USERAGENT, &useragent).map_err(eio)?;
    c.setopt_long(CURLOPT_FOLLOWLOCATION, 1).map_err(eio)?;
    c.setopt_long(CURLOPT_NOSIGNAL, 1).map_err(eio)?;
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
    *easy.handlers.lent.borrow_mut() = Some(g.lent.clone());
    let curl = easy.curl.as_ptr();
    let slot = Rc::new(Slot {
        easy: RefCell::new(Some(easy)),
        glue: RefCell::new(None),
        callback,
        pinned: Cell::new(false),
    });
    // SAFETY: both handles are valid.
    let r = g.lend(m, || unsafe {
        (g.lib.curl_multi_add_handle)(g.curl.as_ptr(), curl)
    });
    if r != CURLM_OK {
        return Err(Errno::EIO);
    }
    g.slots.borrow_mut().push(slot.clone());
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
    let lib = dlopen_curl(LOG_DEBUG)?;
    let t = CString::new(t).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: the string is valid, and the second argument is not used.
    let v = unsafe { (lib.curl_getdate)(t.as_ptr(), std::ptr::null()) };
    if v == -1 {
        return Err(Errno::EINVAL);
    }
    // Negative ones are too large, as in C.
    let v = v as Usec;
    if v >= USEC_INFINITY / USEC_PER_SEC {
        return Err(Errno::ERANGE);
    }
    Ok(v * USEC_PER_SEC)
}

#[cfg(test)]
mod tests;
