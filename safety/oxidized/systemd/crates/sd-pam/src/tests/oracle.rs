//! Runs the same stacks with libpam and with ours. libpam is in a linker namespace of its own, so that its modules get its functions, not ours.
//!
//! The test runs itself again in a mount namespace with an /etc of its own, and a /dev/log that it reads.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::ptr;

use nix::mount::{MsFlags, mount};
use nix::sched::{CloneFlags, unshare};
use sd_basic::pam_util::*;

use crate::handle::LOGGED;
use crate::{Directories, Transaction, capi};

macro_rules! api {
    ($($name:ident: fn($($arg:ty),* $(; $($var:tt)+)?) -> $ret:ty),+ $(,)?) => {
        #[derive(Clone, Copy)]
        struct Api { $($name: unsafe extern "C" fn($($arg),* $(, $($var)+)?) -> $ret),+ }

        impl Api {
            const OURS: Self = Self { $($name: capi::$name),+ };

            fn theirs(library: *mut c_void) -> Self {
                Self { $($name: {
                    let p = symbol(library, stringify!($name));
                    // SAFETY: the types are those of the headers.
                    unsafe {
                        std::mem::transmute::<
                            *mut c_void,
                            unsafe extern "C" fn($($arg),* $(, $($var)+)?) -> $ret,
                        >(p)
                    }
                }),+ }
            }
        }
    };
}

type H = *mut PamHandle;
type Text = *const c_char;

api! {
    pam_set_item: fn(H, c_int, *const c_void) -> c_int,
    pam_get_item: fn(*const PamHandle, c_int, *mut *const c_void) -> c_int,
    pam_get_user: fn(H, *mut Text, Text) -> c_int,
    pam_putenv: fn(H, Text) -> c_int,
    pam_getenv: fn(H, Text) -> Text,
    pam_getenvlist: fn(H) -> *mut *mut c_char,
    pam_strerror: fn(H, c_int) -> Text,
    pam_fail_delay: fn(H, u32) -> c_int,
    pam_set_data: fn(H, Text, *mut c_void, Option<PamCleanup>) -> c_int,
    pam_get_data: fn(*const PamHandle, Text, *mut *const c_void) -> c_int,
    pam_prompt: fn(H, c_int, *mut *mut c_char, Text; ...) -> c_int,
    pam_syslog: fn(*const PamHandle, c_int, Text; ...) -> (),
    pam_get_authtok: fn(H, c_int, *mut Text, Text) -> c_int,
    pam_get_authtok_noverify: fn(H, *mut Text, Text) -> c_int,
    pam_get_authtok_verify: fn(H, *mut Text, Text) -> c_int,
    pam_modutil_getpwnam: fn(H, Text) -> *mut libc::passwd,
    pam_modutil_getpwuid: fn(H, u32) -> *mut libc::passwd,
    pam_modutil_getgrnam: fn(H, Text) -> *mut libc::group,
    pam_modutil_getgrgid: fn(H, u32) -> *mut libc::group,
    pam_modutil_getspnam: fn(H, Text) -> *mut libc::spwd,
    pam_modutil_user_in_group_nam_nam: fn(H, Text, Text) -> c_int,
    pam_modutil_user_in_group_nam_gid: fn(H, Text, u32) -> c_int,
    pam_modutil_user_in_group_uid_nam: fn(H, u32, Text) -> c_int,
    pam_modutil_user_in_group_uid_gid: fn(H, u32, u32) -> c_int,
    pam_modutil_search_key: fn(H, Text, Text) -> *mut c_char,
    pam_modutil_check_user_in_passwd: fn(H, Text, Text) -> c_int,
    pam_modutil_audit_write: fn(H, c_int, Text, c_int) -> c_int,
    pam_acct_mgmt: fn(H, c_int) -> c_int,
    pam_open_session: fn(H, c_int) -> c_int,
    pam_end: fn(H, c_int) -> c_int,
}

fn symbol(library: *mut c_void, name: &str) -> *mut c_void {
    let name = CString::new(name).unwrap();
    // SAFETY: the library stays open, and the name is a string.
    let p = unsafe { libc::dlsym(library, name.as_ptr()) };
    assert!(!p.is_null(), "{name:?}");
    p
}

/// libpam, and the C library that it has for itself.
pub(super) struct Theirs {
    api: Api,
    strdup: unsafe extern "C" fn(Text) -> *mut c_char,
    calloc: unsafe extern "C" fn(usize, usize) -> *mut c_void,
    start: unsafe extern "C" fn(Text, Text, *const PamConv, *mut H) -> c_int,
    end: unsafe extern "C" fn(H, c_int) -> c_int,
    acct_mgmt: unsafe extern "C" fn(H, c_int) -> c_int,
    setcred: unsafe extern "C" fn(H, c_int) -> c_int,
    open_session: unsafe extern "C" fn(H, c_int) -> c_int,
    close_session: unsafe extern "C" fn(H, c_int) -> c_int,
}

impl Theirs {
    pub(super) fn load() -> Self {
        let path = std::env::var("LIBPAM").expect("$LIBPAM has to be the path of libpam.so.0");
        let name = CString::new(path).unwrap();
        // SAFETY: a library with harmless constructors.
        let l = unsafe { libc::dlmopen(libc::LM_ID_NEWLM, name.as_ptr(), libc::RTLD_NOW) };
        assert!(!l.is_null(), "cannot load {name:?}");
        // SAFETY: the types are those of the headers.
        unsafe {
            let of = |name| symbol(l, name);
            Self {
                api: Api::theirs(l),
                strdup: std::mem::transmute(of("strdup")),
                calloc: std::mem::transmute(of("calloc")),
                start: std::mem::transmute(of("pam_start")),
                end: std::mem::transmute(of("pam_end")),
                acct_mgmt: std::mem::transmute(of("pam_acct_mgmt")),
                setcred: std::mem::transmute(of("pam_setcred")),
                open_session: std::mem::transmute(of("pam_open_session")),
                close_session: std::mem::transmute(of("pam_close_session")),
            }
        }
    }
}

/// What a module may do. Our conversation function does it, since a module has called it.
#[derive(Clone, Debug)]
pub(super) enum Step {
    SetItem(c_int, Option<CString>),
    GetItem(c_int),
    User(Option<CString>),
    PutEnv(CString),
    GetEnv(CString),
    GetEnvList,
    SetData(CString, usize),
    GetData(CString),
    AuthTok(c_int, Option<CString>),
    NoVerify(Option<CString>),
    Verify(Option<CString>),
    Prompt(c_int, CString),
    Syslog(c_int, CString),
    StrError(c_int),
    UserByName(CString),
    UserById(u32),
    GroupByName(CString),
    GroupById(u32),
    Shadow(CString),
    InGroup(CString, CString, u32, u32),
    SearchKey(CString),
    CheckUser(CString),
    Audit(c_int),
    XAuth(CString),
    GetXAuth,
    /// Only for programs.
    Nested,
}

/// What the program does.
#[derive(Clone, Debug)]
pub(super) enum Call {
    Account(c_int),
    SetCred(c_int),
    Open(c_int),
    Close(c_int),
    /// The same as a module, which may be something else.
    Step(Step),
}

#[derive(Clone, Debug)]
pub(super) struct Case {
    service: CString,
    user: CString,
    calls: Vec<Call>,
    steps: Vec<Step>,
    /// How each conversation ends, over and over.
    codes: Vec<c_int>,
    status: c_int,
}

struct Context<'a> {
    api: Api,
    strdup: unsafe extern "C" fn(Text) -> *mut c_char,
    calloc: unsafe extern "C" fn(usize, usize) -> *mut c_void,
    handle: Cell<H>,
    trace: RefCell<Vec<String>>,
    steps: RefCell<VecDeque<Step>>,
    codes: &'a [c_int],
    conversations: Cell<usize>,
    /// 0 while no module is running.
    depth: Cell<usize>,
}

/// Text from C, or that there is none.
unsafe fn shown(p: Text) -> String {
    if p.is_null() {
        return "NULL".to_owned();
    }
    // SAFETY: up to the caller.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

thread_local! {
    static CLEANED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "C" fn cleanup(_: *mut PamHandle, data: *mut c_void, status: c_int) {
    CLEANED.with_borrow_mut(|l| l.push(format!("cleanup of {:#x}: {status:#x}", data.addr())));
}

impl Context<'_> {
    fn note(&self, line: String) {
        let mut trace = self.trace.borrow_mut();
        trace.append(&mut CLEANED.take());
        trace.push(line);
    }

    fn step(&self, step: &Step) {
        let (a, h) = (&self.api, self.handle.get());
        let opt = |t: &Option<CString>| t.as_ref().map_or(ptr::null(), |t| t.as_ptr());
        let mut out: Text = ptr::null();
        // SAFETY: the arguments are what the manual pages want, and the handle is valid during the calls.
        let result = unsafe {
            match step {
                Step::SetItem(i, t) => (a.pam_set_item)(h, *i, opt(t).cast()).to_string(),
                Step::GetItem(i) => {
                    let mut p = ptr::null();
                    let r = (a.pam_get_item)(h, *i, &raw mut p);
                    match *i {
                        PAM_CONV | PAM_FAIL_DELAY => format!("{r} {}", p.is_null()),
                        _ => format!("{r} {}", shown(p.cast())),
                    }
                }
                Step::User(p) => {
                    let r = (a.pam_get_user)(h, &raw mut out, opt(p));
                    format!("{r} {}", shown(out))
                }
                Step::PutEnv(t) => (a.pam_putenv)(h, t.as_ptr()).to_string(),
                Step::GetEnv(t) => shown((a.pam_getenv)(h, t.as_ptr())),
                Step::GetEnvList => {
                    let list = (a.pam_getenvlist)(h);
                    let mut all = Vec::new();
                    let mut p = list;
                    while !(*p).is_null() {
                        all.push(shown(*p));
                        p = p.add(1);
                    }
                    all.join(" ")
                }
                Step::SetData(n, d) => {
                    let data = ptr::without_provenance_mut(*d);
                    (a.pam_set_data)(h, n.as_ptr(), data, Some(cleanup)).to_string()
                }
                Step::GetData(n) => {
                    let mut p = ptr::null();
                    let r = (a.pam_get_data)(h, n.as_ptr(), &raw mut p);
                    format!("{r} {:#x}", p.addr())
                }
                Step::AuthTok(i, p) => {
                    let r = (a.pam_get_authtok)(h, *i, &raw mut out, opt(p));
                    format!("{r} {}", shown(out))
                }
                Step::NoVerify(p) => {
                    let r = (a.pam_get_authtok_noverify)(h, &raw mut out, opt(p));
                    format!("{r} {}", shown(out))
                }
                Step::Verify(p) => {
                    let r = (a.pam_get_authtok_verify)(h, &raw mut out, opt(p));
                    format!("{r} {}", shown(out))
                }
                Step::Prompt(style, t) => {
                    let mut answer = ptr::null_mut();
                    let format = c"%s, %d%%".as_ptr();
                    let r = (a.pam_prompt)(h, *style, &raw mut answer, format, t.as_ptr(), 42);
                    format!("{r} {}", shown(answer))
                }
                Step::Syslog(p, t) => {
                    (a.pam_syslog)(h, *p, c"%s %5.2f".as_ptr(), t.as_ptr(), 1.5_f64);
                    String::new()
                }
                Step::StrError(e) => {
                    let r = (a.pam_fail_delay)(h, 1000);
                    format!("{r} {}", shown((a.pam_strerror)(h, *e)))
                }
                Step::UserByName(n) => passwd((a.pam_modutil_getpwnam)(h, n.as_ptr())),
                Step::UserById(n) => passwd((a.pam_modutil_getpwuid)(h, *n)),
                Step::GroupByName(n) => group((a.pam_modutil_getgrnam)(h, n.as_ptr())),
                Step::GroupById(n) => group((a.pam_modutil_getgrgid)(h, *n)),
                Step::Shadow(n) => match (a.pam_modutil_getspnam)(h, n.as_ptr()).as_ref() {
                    None => "NULL".to_owned(),
                    Some(s) => format!("{} {} {}", shown(s.sp_namp), shown(s.sp_pwdp), s.sp_max),
                },
                Step::InGroup(user, group, uid, gid) => [
                    (a.pam_modutil_user_in_group_nam_nam)(h, user.as_ptr(), group.as_ptr()),
                    (a.pam_modutil_user_in_group_nam_gid)(h, user.as_ptr(), *gid),
                    (a.pam_modutil_user_in_group_uid_nam)(h, *uid, group.as_ptr()),
                    (a.pam_modutil_user_in_group_uid_gid)(h, *uid, *gid),
                ]
                .map(|r| r.to_string())
                .join(" "),
                Step::SearchKey(k) => shown((a.pam_modutil_search_key)(
                    h,
                    c"/etc/login.defs".as_ptr(),
                    k.as_ptr(),
                )),
                Step::CheckUser(u) => {
                    let check = a.pam_modutil_check_user_in_passwd;
                    let none = check(h, u.as_ptr(), c"/etc/there/is/none".as_ptr());
                    format!("{} {none}", check(h, u.as_ptr(), ptr::null()))
                }
                Step::Audit(r) => {
                    let kind = 1100;
                    (a.pam_modutil_audit_write)(h, kind, c"a test".as_ptr(), *r).to_string()
                }
                Step::XAuth(t) => {
                    let n = t.as_bytes().len() as c_int;
                    let data = XAuth(n, t.as_ptr(), n, t.as_ptr());
                    (a.pam_set_item)(h, PAM_XAUTHDATA, (&raw const data).cast()).to_string()
                }
                Step::Nested => {
                    let r = [
                        (a.pam_acct_mgmt)(h, 0),
                        (a.pam_open_session)(h, 0),
                        (a.pam_end)(h, 0),
                    ];
                    format!("{r:?}")
                }
                Step::GetXAuth => {
                    let mut p = ptr::null();
                    let r = (a.pam_get_item)(h, PAM_XAUTHDATA, &raw mut p);
                    let x = &*p.cast::<XAuth>();
                    format!("{r} {} {} {}", x.0, shown(x.1), x.2)
                }
            }
        };
        self.note(format!("{step:?}: {result}"));
    }
}

#[repr(C)]
struct XAuth(c_int, Text, c_int, Text);

unsafe fn passwd(p: *const libc::passwd) -> String {
    // SAFETY: NULL or an entry with strings.
    unsafe {
        p.as_ref().map_or("NULL".to_owned(), |p| {
            let texts = [p.pw_name, p.pw_passwd, p.pw_gecos, p.pw_dir, p.pw_shell];
            format!("{} {} {:?}", p.pw_uid, p.pw_gid, texts.map(|t| shown(t)))
        })
    }
}

unsafe fn group(p: *const libc::group) -> String {
    // SAFETY: NULL or an entry with strings.
    unsafe {
        p.as_ref().map_or("NULL".to_owned(), |g| {
            format!("{} {}", g.gr_gid, shown(g.gr_name))
        })
    }
}

unsafe extern "C" fn converse(
    n: c_int,
    messages: *const *const PamMessage,
    responses: *mut *mut PamResponse,
    data: *mut c_void,
) -> c_int {
    // SAFETY: run() has a context for this, and libpam passes messages and room for a pointer.
    unsafe {
        let c = &*data.cast::<Context>();
        assert_eq!(n, 1);
        let m = &**messages;
        c.note(format!("conversation: {} {:?}", m.msg_style, shown(m.msg)));
        let count = c.conversations.get();
        c.conversations.set(count + 1);
        if c.depth.get() == 1 {
            c.depth.set(2);
            for _ in 0..3 {
                let Some(s) = c.steps.borrow_mut().pop_front() else {
                    break;
                };
                c.step(&s);
            }
            c.depth.set(1);
        }
        let code = c.codes[count % c.codes.len()];
        // Some give an answer even then.
        if code == PAM_SUCCESS || count % 3 == 0 {
            let r = (c.calloc)(1, size_of::<PamResponse>()).cast::<PamResponse>();
            if count % 7 != 6 {
                let answer = CString::new(format!("answer {count}")).unwrap();
                (*r).resp = (c.strdup)(answer.as_ptr());
            }
            *responses = r;
        }
        code
    }
}

/// What goes to /dev/log.
pub(super) struct Log {
    lines: std::sync::mpsc::Receiver<Vec<u8>>,
    ours: UnixDatagram,
}

const END: &[u8] = b"end";

impl Log {
    /// What has come until now.
    pub(super) fn take(&self) -> Vec<(c_int, String)> {
        let mut lines = Vec::new();
        self.ours.send_to(END, "/dev/log").unwrap();
        while let Some(line) = self.lines.recv().ok().filter(|l| l != END) {
            let line = String::from_utf8_lossy(&line);
            // "<86>Jan  1 00:00:00 name: text"
            let (priority, rest) = line[1..].split_once('>').unwrap();
            let (_, text) = rest[16..].split_once(": ").unwrap();
            let text = text.trim_end_matches('\0').to_owned();
            lines.push((priority.parse().unwrap(), text));
        }
        lines
    }
}

/// Everything that can be seen from outside.
pub(super) type Trace = (Vec<String>, Vec<(c_int, String)>);

pub(super) fn ours(case: &Case, directories: &Directories) -> Trace {
    LOGGED.take();
    let context = Context {
        api: Api::OURS,
        strdup: libc::strdup,
        calloc: libc::calloc,
        handle: Cell::new(ptr::null_mut()),
        trace: RefCell::default(),
        steps: RefCell::new(case.steps.clone().into()),
        codes: &case.codes,
        conversations: Cell::new(0),
        depth: Cell::new(0),
    };
    let conv = PamConv {
        conv: Some(converse),
        appdata_ptr: (&raw const context).cast_mut().cast(),
    };
    // SAFETY: the context outlives the transaction.
    let t = unsafe { Transaction::start_in(directories.clone(), &case.service, &case.user, conv) };
    match t {
        Err(e) => context.note(format!("start: {e}")),
        Ok(t) => {
            context.handle.set(t.handle_ptr());
            for call in &case.calls {
                context
                    .depth
                    .set(usize::from(!matches!(call, Call::Step(_))));
                let r = match call {
                    Call::Account(flags) => t.acct_mgmt(*flags),
                    Call::SetCred(flags) => t.setcred(*flags),
                    Call::Open(flags) => t.open_session(*flags),
                    Call::Close(flags) => t.close_session(*flags),
                    Call::Step(s) => {
                        context.step(s);
                        continue;
                    }
                };
                context.note(format!("{call:?}: {}", r.err().unwrap_or(0)));
            }
            t.end(case.status);
            context.note("end".to_owned());
        }
    }
    (context.trace.take(), LOGGED.take())
}

pub(super) fn theirs(lib: &Theirs, case: &Case, log: Option<&Log>) -> Trace {
    let context = Context {
        api: lib.api,
        strdup: lib.strdup,
        calloc: lib.calloc,
        handle: Cell::new(ptr::null_mut()),
        trace: RefCell::default(),
        steps: RefCell::new(case.steps.clone().into()),
        codes: &case.codes,
        conversations: Cell::new(0),
        depth: Cell::new(0),
    };
    let conv = PamConv {
        conv: Some(converse),
        appdata_ptr: (&raw const context).cast_mut().cast(),
    };
    let mut handle = ptr::null_mut();
    // SAFETY: the context outlives the transaction, and the rest are strings.
    let r = unsafe {
        (lib.start)(
            case.service.as_ptr(),
            case.user.as_ptr(),
            &raw const conv,
            &raw mut handle,
        )
    };
    if r == PAM_SUCCESS {
        context.handle.set(handle);
        for call in &case.calls {
            context
                .depth
                .set(usize::from(!matches!(call, Call::Step(_))));
            // SAFETY: the handle is valid.
            let r = unsafe {
                match call {
                    Call::Account(flags) => (lib.acct_mgmt)(handle, *flags),
                    Call::SetCred(flags) => (lib.setcred)(handle, *flags),
                    Call::Open(flags) => (lib.open_session)(handle, *flags),
                    Call::Close(flags) => (lib.close_session)(handle, *flags),
                    Call::Step(s) => {
                        context.step(s);
                        continue;
                    }
                }
            };
            context.note(format!("{call:?}: {r}"));
        }
        // SAFETY: the handle is valid, and not used after this.
        unsafe { (lib.end)(handle, case.status) };
        context.note("end".to_owned());
    } else {
        context.note(format!("start: {r}"));
    }

    let lines = log.map_or_else(Vec::new, Log::take);
    (context.trace.take(), lines)
}

pub(super) struct Random(pub(super) u64);

impl Random {
    pub(super) fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    pub(super) fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }

    pub(super) fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

const CODES: [&str; 14] = [
    "success",
    "success",
    "success",
    "success",
    "ignore",
    "ignore",
    "perm_denied",
    "auth_err",
    "new_authtok_reqd",
    "user_unknown",
    "abort",
    "module_unknown",
    "conv_err",
    "session_err",
];

fn control(r: &mut Random) -> String {
    if !r.one_in(3) {
        let known = [
            "required",
            "required",
            "requisite",
            "sufficient",
            "optional",
            "optional",
            "Required",
        ];
        return r.pick(&known).to_owned();
    }
    let mut s = String::from("[");
    for _ in 0..r.below(6) {
        let code = match r.below(12) {
            0..=2 => "default",
            3 => "nonsense",
            4 => "success_",
            _ => r.pick(&CODES),
        };
        let actions = [
            "ok",
            "ok",
            "done",
            "bad",
            "die",
            "ignore",
            "reset",
            "1",
            "1",
            "2",
            "3",
            "0",
            "7",
            "-1",
            "",
            "99999999999",
            "okay",
            "\\]",
        ];
        let equals = if r.one_in(20) {
            r.pick(&[" ", "", "=="])
        } else {
            r.pick(&["=", "=", "=", " = "])
        };
        let n = if r.one_in(6) { actions.len() } else { 9 };
        s += &format!(
            "{code}{equals}{}{}",
            r.pick(&actions[..n]),
            r.pick(&[" ", " ", "  ", "\t"])
        );
    }
    s + r.pick(&["]", "]", "]", "]", "]", "]", ""])
}

fn module(r: &mut Random, modules: &Path, level: usize) -> String {
    let absolute = format!("{}/pam_debug.so", modules.display());
    let isa = format!("{}/$ISA/pam_debug.so", modules.display());
    let known = [
        "pam_debug.so",
        "pam_debug.so",
        "pam_debug.so",
        "pam_debug.so",
        "pam_debug.so",
        &absolute,
        "pam_permit.so",
        "pam_deny.so",
        "pam_warn.so",
        "pam_echo.so",
    ];
    if r.one_in(12) {
        let odd = [
            "pam_none.so",
            "/there/is/none.so",
            "pam_debug",
            "[pam_debug.so]",
            "a.b.c",
            "pam_none.so",
            &isa,
            "/etc/passwd",
            "/$ISA.so",
            ".",
            "?",
            "/",
        ];
        // The last ones have no name. C forgets to remove such an entry when it gives up on an included file, which changes the code of the error.
        let n = if level == 0 { odd.len() } else { odd.len() - 3 };
        return r.pick(&odd[..n]).to_owned();
    }
    r.pick(&known).to_owned()
}

/// A line of a file. `level` says which files can be included without a circle.
fn line(r: &mut Random, modules: &Path, level: usize) -> String {
    let kinds = [
        "session", "session", "session", "account", "account", "auth", "password", "-session",
        "SESSION",
    ];
    let kind = if r.one_in(40) {
        r.pick(&["", "sessions", "-", "[session]", "#"])
    } else {
        r.pick(&kinds)
    };
    let blank = r.pick(&[" ", " ", " ", "\t", "  \t ", " \\\n", "\\\n  "]);
    let mut s = format!("{kind}{blank}");
    if r.one_in(5) {
        let file = match r.below(12) {
            0 => "nothing".to_owned(),
            1 => String::new(),
            2 if level < 5 => "/etc/included/absolute".to_owned(),
            // Around and around, up to the limit. More than one of these in a file would take forever.
            3 if level == 5 => "inc5".to_owned(),
            _ if level < 5 => format!("inc{}", level + 1 + r.below(5 - level)),
            _ => r
                .pick(if level < 6 { &["inc6"] } else { &["nothing"] })
                .to_owned(),
        };
        s += &format!(
            "{} {file}",
            r.pick(&["include", "substack", "substack", "[include]"])
        );
    } else {
        s += &control(r);
        let named = !r.one_in(40);
        if named {
            s += &format!(" {}", module(r, modules, level));
        }
        for function in ["acct", "cred", "open_session", "close_session"] {
            if r.one_in(2) {
                s += &format!(
                    "{}{function}={}",
                    r.pick(&[" ", "\t", " \\\n"]),
                    r.pick(&CODES)
                );
            }
        }
        if named && r.one_in(12) {
            s += r.pick(&[
                " [a b\\] c]",
                " use_first_pass",
                " # comment",
                " use_first_pass=1",
                " []",
                "\r",
                " \\ x",
                " file=/etc/passwd",
            ]);
        }
    }
    s + r.pick(&[
        "\n",
        "\n",
        "\n",
        "\n",
        "\n",
        "\n",
        " \n",
        "\n\n",
        "\n# a comment\n",
        "\n#\\\n",
        " # x\\\n",
    ])
}

fn file(r: &mut Random, modules: &Path, level: usize) -> String {
    let n = 1 + r.below(6);
    let mut s: String = (0..n)
        .map(|i| line(r, modules, if level == 5 && i > 0 { 6 } else { level }))
        .collect();
    if r.one_in(30) {
        s += r.pick(&[
            "\\",
            "session",
            "session required",
            "session required pam_debug.so \\\n",
            "\0",
            "session required\0 x\n",
        ]);
    }
    s
}

/// Puts new files into /etc and /usr/lib.
fn configure(r: &mut Random, modules: &Path) {
    for d in ["/etc/pam.d", "/usr/lib/pam.d", "/etc/included"] {
        let _ = std::fs::remove_dir_all(d);
    }
    let _ = std::fs::remove_file("/etc/pam.conf");
    if r.one_in(8) {
        if !r.one_in(10) {
            let mut s = String::new();
            for _ in 0..8 {
                s += &format!(
                    "{} {}",
                    r.pick(&["svc", "svc", "Svc", "other", "another"]),
                    line(r, modules, 5)
                );
            }
            std::fs::write("/etc/pam.conf", s).unwrap();
        }
        return;
    }
    std::fs::create_dir_all("/etc/included").unwrap();
    std::fs::write("/etc/included/absolute", file(r, modules, 6)).unwrap();
    let main = if r.one_in(5) {
        "/usr/lib/pam.d"
    } else {
        "/etc/pam.d"
    };
    std::fs::create_dir_all(main).unwrap();
    for i in 1..=6 {
        if !r.one_in(12) {
            let dir = if r.one_in(5) {
                "/usr/lib/pam.d"
            } else {
                "/etc/pam.d"
            };
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(format!("{dir}/inc{i}"), file(r, modules, i)).unwrap();
        }
    }
    if !r.one_in(12) {
        std::fs::write(format!("{main}/svc"), file(r, modules, 0)).unwrap();
    }
    if !r.one_in(4) {
        std::fs::write(format!("{main}/other"), file(r, modules, 0)).unwrap();
    }
}

const ITEMS: [c_int; 13] = [
    PAM_SERVICE,
    PAM_USER,
    PAM_TTY,
    PAM_RHOST,
    PAM_CONV,
    PAM_AUTHTOK,
    PAM_OLDAUTHTOK,
    PAM_RUSER,
    PAM_USER_PROMPT,
    PAM_FAIL_DELAY,
    PAM_XDISPLAY,
    PAM_AUTHTOK_TYPE,
    99,
];

fn text(r: &mut Random) -> CString {
    let texts = [
        "",
        "a",
        "user",
        "root",
        "nobody",
        "A=1",
        "A=",
        "A",
        "B=2",
        "=",
        "tty1",
        // Not one that is there: root would wait for what somebody types.
        "/dev/ttyZ1",
        "long: a b\tc",
        "svc",
        "wheel",
        "UMASK",
        "ä",
    ];
    CString::new(r.pick(&texts)).unwrap()
}

fn step(r: &mut Random) -> Step {
    let item = ITEMS[r.below(ITEMS.len())];
    let t = text(r);
    let opt = if r.one_in(3) { None } else { Some(text(r)) };
    match r.below(28) {
        0..=3 => match item {
            PAM_CONV | PAM_FAIL_DELAY => Step::SetItem(item, None),
            // That is the directory, which C reads as a file without lines.
            PAM_SERVICE if opt.as_ref().is_some_and(|t| t.is_empty()) => Step::GetItem(item),
            // Whoever is logged in changes rarely.
            PAM_USER if r.one_in(2) => Step::SetItem(item, None),
            _ => Step::SetItem(item, opt),
        },
        4 | 5 => Step::GetItem(item),
        6 | 7 => Step::User(opt),
        8 | 9 => Step::PutEnv(t),
        10 => Step::GetEnv(t),
        11 => Step::GetEnvList,
        12 | 13 => Step::SetData(t, r.below(99)),
        14 => Step::GetData(t),
        15 => Step::AuthTok([PAM_AUTHTOK, PAM_OLDAUTHTOK][r.below(2)], opt),
        16 => Step::NoVerify(opt),
        17 => Step::Verify(opt),
        18 => Step::Prompt(1 + r.below(5) as c_int, t),
        19 => Step::Syslog(r.below(8) as c_int, t),
        20 => Step::StrError(r.below(34) as c_int),
        21 => Step::UserByName(t),
        22 => [
            Step::UserById(0),
            Step::UserById(77),
            Step::GroupById(10),
            Step::GroupByName(t),
        ][r.below(4)]
        .clone(),
        23 => Step::Shadow(t),
        24 => Step::InGroup(t, text(r), r.below(2) as u32, r.below(12) as u32),
        25 => [Step::SearchKey(t.clone()), Step::CheckUser(t)][r.below(2)].clone(),
        26 => [Step::Audit(r.below(3) as c_int), Step::Nested][r.below(2)].clone(),
        _ => [Step::XAuth(t), Step::GetXAuth][r.below(2)].clone(),
    }
}

fn case(r: &mut Random) -> Case {
    let flags = |r: &mut Random| if r.one_in(3) { PAM_SILENT } else { 0 };
    let mut calls = Vec::new();
    for _ in 0..1 + r.below(8) {
        calls.push(match r.below(10) {
            0 | 1 => Call::Account(flags(r)),
            2 | 3 => {
                let f = [0, PAM_ESTABLISH_CRED, PAM_DELETE_CRED, PAM_REFRESH_CRED][r.below(4)];
                Call::SetCred(f | flags(r))
            }
            4..=6 => Call::Open(flags(r)),
            7 | 8 => Call::Close(flags(r)),
            _ => Call::Step(match step(r) {
                // C looks for a free name without end if a program does that.
                Step::Nested
                | Step::UserByName(_)
                | Step::UserById(_)
                | Step::GroupByName(_)
                | Step::GroupById(_)
                | Step::Shadow(_)
                | Step::InGroup(..) => Step::GetEnvList,
                s => s,
            }),
        });
    }
    let code = |r: &mut Random| match r.below(12) {
        0 => PAM_CONV_ERR,
        1 => PAM_BUF_ERR,
        2 => PAM_CONV_AGAIN,
        3 => 77,
        _ => PAM_SUCCESS,
    };
    Case {
        service: CString::new(r.pick(&["svc", "svc", "svc", "SVC", "/a/svc", "other", "none"]))
            .unwrap(),
        user: text(r),
        calls,
        steps: (0..r.below(30)).map(|_| step(r)).collect(),
        codes: (0..5).map(|_| code(r)).collect(),
        status: [0, PAM_DATA_SILENT, PAM_PERM_DENIED][r.below(3)],
    }
}

/// A few calls for the users that there are.
pub(super) fn case_for_module(r: &mut Random, users: &[&str]) -> Case {
    let user = if r.one_in(15) { "" } else { r.pick(users) };
    let mut c = case(r);
    c.user = CString::new(user).unwrap();
    c.service = c"svc".to_owned();
    c.calls.retain(|c| !matches!(c, Call::Step(_)));
    c.calls.push(Call::Open(0));
    c.codes = vec![if r.one_in(8) {
        PAM_CONV_ERR
    } else {
        PAM_SUCCESS
    }];
    c.steps.clear();
    c.calls
        .insert(0, Call::Step(Step::PutEnv(c"A=before".to_owned())));
    if r.one_in(2) {
        c.calls.insert(
            0,
            Call::Step(Step::SetItem(PAM_TTY, Some(c"tty1".to_owned()))),
        );
    }
    c.calls.push(Call::Step(Step::GetEnvList));
    c
}

const NONE: Option<&str> = None;

/// Starts this test again where it can put what it wants into /etc.
pub(super) fn in_namespace(test: &str) -> bool {
    const INSIDE: &str = "SD_PAM_TEST_INSIDE";
    if std::env::var_os(INSIDE).is_some() {
        return true;
    }
    let (uid, gid) = (nix::unistd::getuid(), nix::unistd::getgid());
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args([test, "--exact", "--ignored", "--nocapture"])
        .env(INSIDE, "1");
    let enter = move || {
        if uid.is_root() {
            return Ok(unshare(CloneFlags::CLONE_NEWNS)?);
        }
        unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS)?;
        std::fs::write("/proc/self/setgroups", "deny")?;
        std::fs::write("/proc/self/uid_map", format!("0 {uid} 1"))?;
        std::fs::write("/proc/self/gid_map", format!("0 {gid} 1"))
    };
    // SAFETY: only files and system calls.
    unsafe { c.pre_exec(enter) };
    assert!(c.status().unwrap().success());
    false
}

/// An /etc and a /usr that are empty, and a socket in place of /dev/log.
pub(super) fn mount_everything() -> Log {
    mount(NONE, "/", NONE, MsFlags::MS_REC | MsFlags::MS_PRIVATE, NONE).unwrap();
    let log = std::fs::canonicalize("/dev/log").expect("a /dev/log to mount something over");
    let own = PathBuf::from(format!("/tmp/sd-pam-test-{}", std::process::id()));
    let socket = UnixDatagram::bind(&own).unwrap();
    mount(Some(&own), &log, NONE, MsFlags::MS_BIND, NONE).unwrap();
    std::fs::remove_file(&own).unwrap();
    // The last one so that nscd does not answer for another /etc.
    for d in ["/etc", "/usr", "/run/nscd"] {
        if !Path::new(d).exists() {
            continue;
        }
        mount(Some("tmpfs"), d, Some("tmpfs"), MsFlags::empty(), NONE).unwrap();
    }
    let files = [
        (
            "passwd",
            "root:x:0:0:System:/root:/bin/sh\nuser:pw:77:10:A user:/home/user:/bin/bash\na:x:1:1::/:\n",
        ),
        ("group", "root:x:0:\nwheel:x:10:root\nA:x:1:user,root\n"),
        (
            "shadow",
            "root:!:1:0:99999:7:::\nuser:$6$x$y:19000:0:90:7:14:20000:\n",
        ),
        (
            "login.defs",
            "# comment\nUMASK 022\n user\t=  x y # z\nA\nroot = \n",
        ),
        (
            "nsswitch.conf",
            "passwd: files\ngroup: files\nshadow: files\nhosts: files\n",
        ),
        ("hosts", "127.0.0.1 a\n::1 user\n"),
    ];
    for (name, contents) in files {
        std::fs::write(format!("/etc/{name}"), contents).unwrap();
    }
    // A socket only keeps so many lines, and then syslog() waits.
    let (sender, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = [0; 9000];
        while let Ok(n) = socket.recv(&mut buffer) {
            if sender.send(buffer[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let ours = UnixDatagram::unbound().unwrap();
    Log { lines, ours }
}

fn show_files() {
    let list = |d: &str| {
        std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().path())
    };
    let files = ["/etc/pam.d", "/usr/lib/pam.d", "/etc/included"]
        .into_iter()
        .flat_map(list);
    for f in files.chain(["/etc/pam.conf".into()]) {
        if let Ok(contents) = std::fs::read(&f) {
            println!("{}:\n{}", f.display(), String::from_utf8_lossy(&contents));
        }
    }
}

/// Where libpam is, and what it has compiled in.
pub(super) fn package_of_libpam() -> (PathBuf, Directories) {
    let path = PathBuf::from(std::env::var("LIBPAM").expect("$LIBPAM"));
    let package = path
        .canonicalize()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let directories = Directories {
        configuration: vec![
            "/etc/pam.d".into(),
            "/usr/lib/pam.d".into(),
            package.join("etc/pam.d"),
        ],
        modules: package.join("lib/security"),
        settings: package.join("etc/security"),
        vendor: Some(package.join("etc")),
        linked_in: false,
        ..Directories::default()
    };
    (package, directories)
}

/// A read error is the end of the file for C, and the lines before it count. For us it is an error.
#[test]
#[ignore = "needs $LIBPAM"]
fn same_stacks_as_libpam() {
    if !in_namespace("tests::oracle::same_stacks_as_libpam") {
        return;
    }
    let log = mount_everything();
    let lib = Theirs::load();
    let (_, directories) = package_of_libpam();
    let n: u64 = std::env::var("N").map_or(2_000, |n| n.parse().unwrap());
    let seed: u64 = std::env::var("SEED").map_or(1, |n| n.parse().unwrap());
    let (mut different, mut started, mut calls, mut good, mut lines) = (0, 0, 0, 0, 0);
    for i in seed..seed + n {
        let mut r = Random(i.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        configure(&mut r, &directories.modules);
        let case = case(&mut r);
        if std::env::var_os("SHOW").is_some() {
            show_files();
            println!("{case:?}");
        }
        let t = theirs(&lib, &case, Some(&log));
        let o = ours(&case, &directories);
        started += u64::from(!t.0[0].starts_with("start"));
        for l in &t.0 {
            if ["Account", "SetCred", "Open", "Close"]
                .iter()
                .any(|p| l.starts_with(p))
            {
                calls += 1;
                good += u64::from(l.ends_with(": 0"));
            }
        }
        lines += t.1.len();
        if t != o {
            different += 1;
            if different <= 3 {
                show_files();
                println!("SEED={i}: {case:?}");
                for (t, o) in [
                    (format!("{:#?}", t.0), format!("{:#?}", o.0)),
                    (format!("{:#?}", t.1), format!("{:#?}", o.1)),
                ] {
                    for (n, (t, o)) in t.lines().zip(o.lines()).enumerate() {
                        if t != o {
                            println!("line {n}:\n  libpam {t}\n  ours   {o}");
                            break;
                        }
                    }
                }
            }
        }
    }
    println!(
        "{n} configurations, {started} of them good enough to start, {calls} calls of which {good} succeed, {lines} lines in the log, {different} different"
    );
    assert_eq!(different, 0);
    assert!(good > 0);
}
