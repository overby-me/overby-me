//! Calls all functions of a module for users and groups as glibc does.
//!
//! With the directory of another build of the module in `$NSS_REFERENCE_DIR` its answers have to be the same, down to every
//! byte in the buffer. `$NSS_MODULE_DIR` is where the module to test is, if it is not the one just built.

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_void};
use std::fmt::Debug;
use std::path::{Path, PathBuf};

pub const TRYAGAIN: c_int = -2;
pub const UNAVAIL: c_int = -1;
pub const NOTFOUND: c_int = 0;
pub const SUCCESS: c_int = 1;

/// `struct sgrp`
#[repr(C)]
pub struct Sgrp {
    sg_namp: *mut c_char,
    sg_passwd: *mut c_char,
    sg_adm: *mut *mut c_char,
    sg_mem: *mut *mut c_char,
}

type ByName<T> =
    unsafe extern "C" fn(*const c_char, *mut T, *mut c_char, usize, *mut c_int) -> c_int;
type ById<T> = unsafe extern "C" fn(u32, *mut T, *mut c_char, usize, *mut c_int) -> c_int;
type Next<T> = unsafe extern "C" fn(*mut T, *mut c_char, usize, *mut c_int) -> c_int;
type Set = unsafe extern "C" fn(c_int) -> c_int;
type End = unsafe extern "C" fn() -> c_int;
type Initgroups = unsafe extern "C" fn(
    *const c_char,
    u32,
    *mut c_long,
    *mut c_long,
    *mut *mut u32,
    c_long,
    *mut c_int,
) -> c_int;

/// The functions for one of the four lists.
struct List<T> {
    set: Set,
    next: Next<T>,
    end: End,
}

pub struct Module {
    getpwnam: ByName<libc::passwd>,
    getpwuid: ById<libc::passwd>,
    getspnam: ByName<libc::spwd>,
    getgrnam: ByName<libc::group>,
    getgrgid: ById<libc::group>,
    getsgnam: ByName<Sgrp>,
    pwent: List<libc::passwd>,
    spent: List<libc::spwd>,
    grent: List<libc::group>,
    sgent: List<Sgrp>,
    initgroups: Initgroups,
    pub block: unsafe extern "C" fn(bool) -> c_int,
    pub is_blocked: unsafe extern "C" fn() -> bool,
}

#[derive(Clone, Debug)]
pub enum Call {
    Getpwnam(CString),
    Getpwuid(u32),
    Getspnam(CString),
    Getgrnam(CString),
    Getgrgid(u32),
    Getsgnam(CString),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Passwd,
    Shadow,
    Group,
    Gshadow,
}

pub const LISTS: [Which; 4] = [Which::Passwd, Which::Shadow, Which::Group, Which::Gshadow];

/// Strings and lists with where they are in the buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub strings: Vec<(usize, String)>,
    pub lists: Vec<(usize, Vec<(usize, String)>)>,
    pub numbers: Vec<i64>,
}

/// Everything a caller can see.
#[derive(Clone, PartialEq, Eq)]
pub struct Outcome {
    pub status: c_int,
    /// What `errnop` points to, and the `errno` of the thread, which is the same in some calls.
    pub errno: c_int,
    pub thread_errno: c_int,
    pub record: Option<Record>,
    result_written: bool,
    buffer: Vec<u8>,
}

impl Debug for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} errno {}/{}",
            self.status, self.errno, self.thread_errno
        )?;
        if self.result_written != self.record.is_some() {
            write!(f, " RESULT WRITTEN: {}", self.result_written)?;
        }
        self.record.as_ref().map_or(Ok(()), |r| {
            write!(f, " {:?} {:?} {:?}", r.strings, r.lists, r.numbers)
        })
    }
}

/// What a call gets.
#[derive(Clone, Copy, Debug)]
pub struct Setup {
    pub bufsize: usize,
    /// How far the buffer is away from being aligned.
    pub offset: usize,
    /// As in glibc `errnop` points to `errno`.
    pub errnop_is_errno: bool,
}

pub const LARGE: Setup = Setup {
    bufsize: 4096,
    offset: 0,
    errnop_is_errno: false,
};

const POISON: u8 = 0xa5;

/// Where the buffer of all calls is, so that pointers in it are the same for both modules.
pub struct Memory(Vec<u64>);

impl Memory {
    pub fn new() -> Self {
        Self(vec![0; 1 << 17])
    }

    /// The start of the buffer, with everything poisoned.
    fn prepare(&mut self, setup: Setup) -> *mut c_char {
        assert!(setup.bufsize + 64 < size_of_val(&self.0[..]));
        self.0.fill(u64::from_ne_bytes([POISON; 8]));
        self.0
            .as_mut_ptr()
            .cast::<c_char>()
            .wrapping_add(setup.offset)
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: integers are bytes, and there are as many.
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast(), size_of_val(&self.0[..])) }
    }
}

/// Reads what is in the buffer.
struct Reader {
    start: usize,
    bufsize: usize,
}

impl Reader {
    fn place(&self, p: usize, size: usize) -> usize {
        let at = p.checked_sub(self.start).expect("in the buffer");
        assert!(
            at + size <= self.bufsize,
            "{at} is not in the buffer of {} bytes",
            self.bufsize
        );
        at
    }

    fn string(&self, p: *const c_char) -> (usize, String) {
        self.place(p.addr(), 1);
        // SAFETY: there is a string in the buffer.
        let s = unsafe { CStr::from_ptr(p) };
        (
            self.place(p.addr(), s.count_bytes() + 1),
            s.to_str().unwrap().to_owned(),
        )
    }

    fn list(&self, p: *const *mut c_char) -> (usize, Vec<(usize, String)>) {
        let element = |i: usize| {
            self.place(p.addr() + i * 8, 8);
            // SAFETY: it is in the buffer.
            unsafe { p.wrapping_add(i).read_unaligned() }
        };
        let strings = (0..)
            .map(element)
            .take_while(|s| !s.is_null())
            .map(|s| self.string(s));
        (self.place(p.addr(), 8), strings.collect())
    }
}

trait Entry {
    fn read(&self, b: &Reader) -> Record;
}

impl Entry for libc::passwd {
    fn read(&self, b: &Reader) -> Record {
        let strings = [
            self.pw_name,
            self.pw_passwd,
            self.pw_gecos,
            self.pw_dir,
            self.pw_shell,
        ];
        Record {
            strings: strings.map(|s| b.string(s)).to_vec(),
            numbers: vec![self.pw_uid.into(), self.pw_gid.into()],
            ..Default::default()
        }
    }
}

impl Entry for libc::spwd {
    fn read(&self, b: &Reader) -> Record {
        Record {
            strings: vec![b.string(self.sp_namp), b.string(self.sp_pwdp)],
            numbers: vec![
                self.sp_lstchg,
                self.sp_min,
                self.sp_max,
                self.sp_warn,
                self.sp_inact,
                self.sp_expire,
                self.sp_flag as i64,
            ],
            ..Default::default()
        }
    }
}

impl Entry for libc::group {
    fn read(&self, b: &Reader) -> Record {
        Record {
            strings: vec![b.string(self.gr_name), b.string(self.gr_passwd)],
            lists: vec![b.list(self.gr_mem)],
            numbers: vec![self.gr_gid.into()],
        }
    }
}

impl Entry for Sgrp {
    fn read(&self, b: &Reader) -> Record {
        Record {
            strings: vec![b.string(self.sg_namp), b.string(self.sg_passwd)],
            lists: vec![b.list(self.sg_adm), b.list(self.sg_mem)],
            ..Default::default()
        }
    }
}

fn dlerror() -> String {
    // SAFETY: takes no arguments.
    let e = unsafe { libc::dlerror() };
    // SAFETY: a string that is valid until the next call of one of these functions.
    if e.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
    }
}

fn signal_mask() -> Vec<c_int> {
    // SAFETY: the mask is ours, and is filled in by the first call.
    unsafe {
        let mut mask = std::mem::zeroed();
        libc::sigprocmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask);
        (1..32).map(|s| libc::sigismember(&mask, s)).collect()
    }
}

impl Module {
    fn open(path: &Path) -> Self {
        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: loading it has no other effect.
        let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        assert!(!handle.is_null(), "{}: {}", path.display(), dlerror());
        macro_rules! sym {
            ($f:expr) => {{
                let name = CString::new(format!("_nss_systemd_{}", $f)).unwrap();
                // SAFETY: the handle is valid.
                let p: *mut c_void = unsafe { libc::dlsym(handle, name.as_ptr()) };
                assert!(!p.is_null(), "{}: {}", path.display(), dlerror());
                // SAFETY: the function has the type glibc expects of it.
                unsafe { std::mem::transmute::<*mut c_void, _>(p) }
            }};
        }
        macro_rules! list {
            ($l:expr) => {
                List {
                    set: sym!(concat!("set", $l, "ent")),
                    next: sym!(concat!("get", $l, "ent_r")),
                    end: sym!(concat!("end", $l, "ent")),
                }
            };
        }
        Self {
            getpwnam: sym!("getpwnam_r"),
            getpwuid: sym!("getpwuid_r"),
            getspnam: sym!("getspnam_r"),
            getgrnam: sym!("getgrnam_r"),
            getgrgid: sym!("getgrgid_r"),
            getsgnam: sym!("getsgnam_r"),
            pwent: list!("pw"),
            spent: list!("sp"),
            grent: list!("gr"),
            sgent: list!("sg"),
            initgroups: sym!("initgroups_dyn"),
            block: sym!("block"),
            is_blocked: sym!("is_blocked"),
        }
    }

    /// The one that was built for this test. Only `cargo build` puts it next to the programs, so there can be an older one.
    pub fn ours() -> Self {
        if let Some(m) = Self::in_directory("NSS_MODULE_DIR") {
            return m;
        }
        let exe = std::env::current_exe().unwrap();
        let sibling = |d: &Path| {
            let entries = std::fs::read_dir(d).into_iter().flatten().flatten();
            entries
                .map(|e| e.path().join("out").join("libnss_systemd.so"))
                .collect::<Vec<_>>()
        };
        let path = exe
            .ancestors()
            .skip(1)
            .take(5)
            .flat_map(|d| [vec![d.join("libnss_systemd.so")], sibling(d)].concat())
            .filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f)))
            .max()
            .expect("libnss_systemd.so is not built")
            .1;
        Self::open(&path)
    }

    pub fn reference() -> Option<Self> {
        Self::in_directory("NSS_REFERENCE_DIR")
    }

    fn in_directory(variable: &str) -> Option<Self> {
        Some(Self::open(
            &PathBuf::from(std::env::var_os(variable)?).join("libnss_systemd.so.2"),
        ))
    }

    pub fn call(&self, memory: &mut Memory, call: &Call, setup: Setup) -> Outcome {
        // SAFETY: the arguments of `run` are valid, and so are the strings.
        unsafe {
            match call {
                Call::Getpwnam(n) => run(memory, setup, |r, b, l, e| {
                    (self.getpwnam)(n.as_ptr(), r, b, l, e)
                }),
                Call::Getpwuid(i) => {
                    run(memory, setup, |r, b, l, e| (self.getpwuid)(*i, r, b, l, e))
                }
                Call::Getspnam(n) => run(memory, setup, |r, b, l, e| {
                    (self.getspnam)(n.as_ptr(), r, b, l, e)
                }),
                Call::Getgrnam(n) => run(memory, setup, |r, b, l, e| {
                    (self.getgrnam)(n.as_ptr(), r, b, l, e)
                }),
                Call::Getgrgid(i) => {
                    run(memory, setup, |r, b, l, e| (self.getgrgid)(*i, r, b, l, e))
                }
                Call::Getsgnam(n) => run(memory, setup, |r, b, l, e| {
                    (self.getsgnam)(n.as_ptr(), r, b, l, e)
                }),
            }
        }
    }

    pub fn set(&self, which: Which) -> c_int {
        let f = match which {
            Which::Passwd => self.pwent.set,
            Which::Shadow => self.spent.set,
            Which::Group => self.grent.set,
            Which::Gshadow => self.sgent.set,
        };
        // SAFETY: it has no conditions.
        undisturbed(|| unsafe { f(0) })
    }

    pub fn end(&self, which: Which) -> c_int {
        let f = match which {
            Which::Passwd => self.pwent.end,
            Which::Shadow => self.spent.end,
            Which::Group => self.grent.end,
            Which::Gshadow => self.sgent.end,
        };
        // SAFETY: it has no conditions.
        undisturbed(|| unsafe { f() })
    }

    pub fn next(&self, memory: &mut Memory, which: Which, setup: Setup) -> Outcome {
        // SAFETY: the arguments of `run` are valid.
        unsafe {
            match which {
                Which::Passwd => run(memory, setup, |r, b, l, e| (self.pwent.next)(r, b, l, e)),
                Which::Shadow => run(memory, setup, |r, b, l, e| (self.spent.next)(r, b, l, e)),
                Which::Group => run(memory, setup, |r, b, l, e| (self.grent.next)(r, b, l, e)),
                Which::Gshadow => run(memory, setup, |r, b, l, e| (self.sgent.next)(r, b, l, e)),
            }
        }
    }

    /// The whole list. A record that does not fit is gone, the next call returns the one after it.
    pub fn enumerate(
        &self,
        memory: &mut Memory,
        which: Which,
        setup: Setup,
    ) -> (c_int, Vec<Outcome>) {
        let set = self.set(which);
        let mut list = Vec::new();
        loop {
            let o = self.next(memory, which, setup);
            let status = o.status;
            list.push(o);
            if !matches!(status, SUCCESS | TRYAGAIN) {
                break;
            }
            assert!(list.len() < 100_000, "it does not end");
        }
        assert_eq!(self.end(which), SUCCESS);
        (set, list)
    }

    /// Adds to a list that has `start` elements and room for `size`. Returns the status, both errors, these two numbers and
    /// the list afterwards.
    pub fn initgroups(
        &self,
        name: &CStr,
        gid: u32,
        start: c_long,
        size: c_long,
        limit: c_long,
    ) -> InitgroupsOutcome {
        // SAFETY: as many elements as we say, and the module reallocates them if it needs more.
        unsafe {
            let mut groups = libc::calloc(size.max(1) as usize, 4).cast::<u32>();
            for i in 0..start as usize {
                groups.add(i).write(1000 + i as u32);
            }
            let (mut start, mut size, mut errno) = (start, size, 999);
            *libc::__errno_location() = 77;
            let status = (self.initgroups)(
                name.as_ptr(),
                gid,
                &mut start,
                &mut size,
                &mut groups,
                limit,
                &mut errno,
            );
            let thread_errno = *libc::__errno_location();
            let list = (0..start as usize).map(|i| groups.add(i).read()).collect();
            libc::free(groups.cast());
            InitgroupsOutcome {
                status,
                errno,
                thread_errno,
                size,
                list,
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitgroupsOutcome {
    pub status: c_int,
    pub errno: c_int,
    pub thread_errno: c_int,
    pub size: c_long,
    pub list: Vec<u32>,
}

/// For functions that do not report an error: they must leave `errno` and the signals alone.
fn undisturbed(f: impl FnOnce() -> c_int) -> c_int {
    let mask = signal_mask();
    // SAFETY: a variable of this thread.
    unsafe { *libc::__errno_location() = 77 };
    let r = f();
    // SAFETY: as above.
    assert_eq!(unsafe { *libc::__errno_location() }, 77);
    assert_eq!(signal_mask(), mask);
    r
}

fn run<T: Entry>(
    memory: &mut Memory,
    setup: Setup,
    f: impl FnOnce(*mut T, *mut c_char, usize, *mut c_int) -> c_int,
) -> Outcome {
    let buffer = memory.prepare(setup);
    let mut result = std::mem::MaybeUninit::<T>::uninit();
    let bytes = |r: &std::mem::MaybeUninit<T>| {
        // SAFETY: everything is initialized by the poison, and stays so.
        unsafe { std::slice::from_raw_parts(r.as_ptr().cast::<u8>(), size_of::<T>()) }.to_vec()
    };
    // SAFETY: it is as large as that.
    unsafe {
        result
            .as_mut_ptr()
            .cast::<u8>()
            .write_bytes(POISON, size_of::<T>())
    };

    let mask = signal_mask();
    let mut separate = 999;
    // SAFETY: a variable of this thread.
    let thread = unsafe { libc::__errno_location() };
    // SAFETY: as above.
    unsafe { *thread = 77 };
    let errnop = if setup.errnop_is_errno {
        thread
    } else {
        &raw mut separate
    };
    let status = f(result.as_mut_ptr(), buffer, setup.bufsize, errnop);
    // SAFETY: as above.
    let (errno, thread_errno) = unsafe { (*errnop, *thread) };
    assert_eq!(signal_mask(), mask);

    let result_written = bytes(&result).iter().any(|b| *b != POISON);
    let used = memory.bytes()[..setup.offset + setup.bufsize + 64].to_vec();
    let mut o = Outcome {
        status,
        errno,
        thread_errno,
        record: None,
        result_written,
        buffer: used,
    };
    if status == SUCCESS && !o.overflow(setup) {
        let reader = Reader {
            start: buffer.addr(),
            bufsize: setup.bufsize,
        };
        // SAFETY: the module says that it was written.
        o.record = Some(unsafe { result.assume_init_ref() }.read(&reader));
    }
    o
}

impl Outcome {
    /// Whether something was written that does not belong to the buffer.
    pub fn overflow(&self, setup: Setup) -> bool {
        let is_poisoned = |b: &[u8]| b.iter().all(|b| *b == POISON);
        !is_poisoned(&self.buffer[..setup.offset])
            || !is_poisoned(&self.buffer[setup.offset + setup.bufsize..])
    }

    pub fn buffer_untouched(&self) -> bool {
        self.buffer.iter().all(|b| *b == POISON)
    }
}

/// Counts how many answers were the same.
#[derive(Default)]
pub struct Comparison {
    n: usize,
    different: usize,
}

impl Comparison {
    pub fn check<T: PartialEq + Debug>(&mut self, what: impl Debug, ours: &T, reference: &T) {
        self.n += 1;
        if ours != reference {
            self.different += 1;
            if self.different <= 20 {
                eprintln!("{what:?}:\n  ours      {ours:?}\n  reference {reference:?}");
            }
        }
    }

    pub fn finish(&self, what: &str) {
        eprintln!(
            "{what}: {} of {} as the reference",
            self.n - self.different,
            self.n
        );
        assert_eq!(self.different, 0);
    }
}

pub fn calls_for_name(name: &CStr) -> [Call; 4] {
    [
        Call::Getpwnam,
        Call::Getspnam,
        Call::Getgrnam,
        Call::Getsgnam,
    ]
    .map(|c| c(name.to_owned()))
}

pub fn calls_for_id(id: u32) -> [Call; 2] {
    [Call::Getpwuid(id), Call::Getgrgid(id)]
}
