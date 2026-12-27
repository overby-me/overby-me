//! `src/test/test-nss-hosts.c`: calls all functions of a module of the name service switch as glibc does.
//!
//! With the directory of another build of the same module in `$NSS_REFERENCE_DIR` its answers have to be the same.
//! `$NSS_MODULE_DIR` is where the module to test is, if it is not the one just built.

#![allow(dead_code)]

use std::ffi::{CString, c_char, c_int, c_void};
use std::net::IpAddr;
use std::path::PathBuf;

type Byname4 = unsafe extern "C" fn(
    *const c_char,
    *mut *mut GaihAddrtuple,
    *mut c_char,
    usize,
    *mut c_int,
    *mut c_int,
    *mut i32,
) -> c_int;
type Byname3 = unsafe extern "C" fn(
    *const c_char,
    c_int,
    *mut libc::hostent,
    *mut c_char,
    usize,
    *mut c_int,
    *mut c_int,
    *mut i32,
    *mut *mut c_char,
) -> c_int;
type Byname2 = unsafe extern "C" fn(
    *const c_char,
    c_int,
    *mut libc::hostent,
    *mut c_char,
    usize,
    *mut c_int,
    *mut c_int,
) -> c_int;
type Byname = unsafe extern "C" fn(
    *const c_char,
    *mut libc::hostent,
    *mut c_char,
    usize,
    *mut c_int,
    *mut c_int,
) -> c_int;
type Byaddr2 = unsafe extern "C" fn(
    *const c_void,
    libc::socklen_t,
    c_int,
    *mut libc::hostent,
    *mut c_char,
    usize,
    *mut c_int,
    *mut c_int,
    *mut i32,
) -> c_int;
type Byaddr = unsafe extern "C" fn(
    *const c_void,
    libc::socklen_t,
    c_int,
    *mut libc::hostent,
    *mut c_char,
    usize,
    *mut c_int,
    *mut c_int,
) -> c_int;

#[repr(C)]
struct GaihAddrtuple {
    next: *mut GaihAddrtuple,
    name: *mut c_char,
    family: c_int,
    addr: [u8; 16],
    scopeid: u32,
}

#[repr(C)]
struct ResState {
    retrans: c_int,
    retry: c_int,
    options: libc::c_ulong,
}

unsafe extern "C" {
    fn __h_errno_location() -> *mut c_int;
    fn __res_state() -> *mut ResState;
}

pub const TRYAGAIN: c_int = -2;
pub const UNAVAIL: c_int = -1;
pub const NOTFOUND: c_int = 0;
pub const SUCCESS: c_int = 1;

pub struct Module {
    byname4: Byname4,
    byname3: Byname3,
    byname2: Byname2,
    byname: Byname,
    byaddr2: Byaddr2,
    byaddr: Byaddr,
}

/// What a call is made with.
#[derive(Clone, Debug)]
pub enum Call {
    Byname4 { name: CString, have_pat: bool },
    Byname3 { name: CString, af: c_int },
    Byname2 { name: CString, af: c_int },
    Byname { name: CString, inet6: bool },
    Byaddr2 { addr: Vec<u8>, af: c_int },
    Byaddr { addr: Vec<u8>, af: c_int },
}

/// A string or an address in the buffer, and at which offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece<T> {
    pub at: usize,
    pub value: T,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tuple {
    pub at: Option<usize>,
    pub name: String,
    pub family: c_int,
    pub addr: Vec<u8>,
    pub scopeid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hostent {
    pub name: Piece<String>,
    pub aliases: Vec<Piece<String>>,
    pub family: c_int,
    pub addresses: Vec<Piece<Vec<u8>>>,
    pub canonical: Option<String>,
}

/// Everything a caller can see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub status: c_int,
    pub errno: c_int,
    pub h_errno: c_int,
    pub ttl: i32,
    /// What the variables of the thread are afterwards.
    pub thread_errno: c_int,
    pub thread_h_errno: c_int,
    pub tuples: Vec<Tuple>,
    pub host: Option<Hostent>,
}

fn dlerror() -> String {
    // SAFETY: a string that is valid until the next call of one of these functions.
    unsafe {
        let e = libc::dlerror();
        if e.is_null() {
            return String::new();
        }
        std::ffi::CStr::from_ptr(e).to_string_lossy().into_owned()
    }
}

impl Module {
    pub fn open(path: &std::path::Path, module: &str) -> Self {
        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: the functions have the types glibc expects of them.
        unsafe {
            let handle = libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            assert!(!handle.is_null(), "{}: {}", path.display(), dlerror());
            let sym = |f: &str| {
                let name = CString::new(format!("_nss_{module}_{f}")).unwrap();
                let p = libc::dlsym(handle, name.as_ptr());
                assert!(!p.is_null(), "{}: {}", path.display(), dlerror());
                p
            };
            Self {
                byname4: std::mem::transmute::<*mut c_void, Byname4>(sym("gethostbyname4_r")),
                byname3: std::mem::transmute::<*mut c_void, Byname3>(sym("gethostbyname3_r")),
                byname2: std::mem::transmute::<*mut c_void, Byname2>(sym("gethostbyname2_r")),
                byname: std::mem::transmute::<*mut c_void, Byname>(sym("gethostbyname_r")),
                byaddr2: std::mem::transmute::<*mut c_void, Byaddr2>(sym("gethostbyaddr2_r")),
                byaddr: std::mem::transmute::<*mut c_void, Byaddr>(sym("gethostbyaddr_r")),
            }
        }
    }

    /// The one that was built for this test. Only `cargo build` puts it next to the programs, so there can be an older one.
    pub fn ours(module: &str) -> Self {
        if let Some(m) = Self::in_directory("NSS_MODULE_DIR", module) {
            return m;
        }
        let exe = std::env::current_exe().unwrap();
        let name = format!("libnss_{module}.so");
        let sibling = |d: &std::path::Path| {
            let entries = std::fs::read_dir(d).into_iter().flatten().flatten();
            entries
                .map(|e| e.path().join("out").join(&name))
                .collect::<Vec<_>>()
        };
        let path = exe
            .ancestors()
            .skip(1)
            .take(5)
            .flat_map(|d| [vec![d.join(&name)], sibling(d)].concat())
            .filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f)))
            .max()
            .unwrap_or_else(|| panic!("{name} is not built"))
            .1;
        Self::open(&path, module)
    }

    pub fn reference(module: &str) -> Option<Self> {
        Self::in_directory("NSS_REFERENCE_DIR", module)
    }

    fn in_directory(variable: &str, module: &str) -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os(variable)?);
        Some(Self::open(
            &dir.join(format!("libnss_{module}.so.2")),
            module,
        ))
    }

    pub fn call(&self, call: &Call, bufsize: usize) -> Outcome {
        // One more word, so that size 0 has an address as well. Poisoned, so that what is not written can be seen.
        let mut memory = vec![0xa5a5_a5a5_a5a5_a5a5_u64; bufsize / 8 + 2];
        let buffer: *mut c_char = memory.as_mut_ptr().cast();
        let offset = |p: *const c_void| (p as usize).checked_sub(buffer as usize);
        let string = |p: *const c_char| {
            // SAFETY: a string in the buffer.
            let value = unsafe { std::ffi::CStr::from_ptr(p) };
            let at = offset(p.cast()).unwrap();
            assert!(at + value.count_bytes() < bufsize);
            Piece {
                at,
                value: value.to_str().unwrap().to_owned(),
            }
        };

        let (mut errno, mut h_errno, mut ttl) = (999, 999, i32::MAX);
        let mut host = std::mem::MaybeUninit::<libc::hostent>::uninit();
        let mut canon = std::ptr::null_mut();
        let mut first = GaihAddrtuple {
            next: std::ptr::null_mut(),
            name: std::ptr::null_mut(),
            family: 0,
            addr: [0; 16],
            scopeid: 0,
        };
        let mut pat = std::ptr::null_mut();
        let (status, thread_errno, thread_h_errno);
        // SAFETY: all pointers are valid, and the buffer is as large as we say.
        unsafe {
            let mut mask_before = std::mem::zeroed::<libc::sigset_t>();
            let mut mask_after = std::mem::zeroed::<libc::sigset_t>();
            libc::sigprocmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask_before);

            let options = (*__res_state()).options;
            *libc::__errno_location() = 77;
            *__h_errno_location() = 78;
            status = match call {
                Call::Byname4 { name, have_pat } => {
                    if *have_pat {
                        pat = &raw mut first;
                    }
                    (self.byname4)(
                        name.as_ptr(),
                        &mut pat,
                        buffer,
                        bufsize,
                        &mut errno,
                        &mut h_errno,
                        &mut ttl,
                    )
                }
                Call::Byname3 { name, af } => (self.byname3)(
                    name.as_ptr(),
                    *af,
                    host.as_mut_ptr(),
                    buffer,
                    bufsize,
                    &mut errno,
                    &mut h_errno,
                    &mut ttl,
                    &mut canon,
                ),
                Call::Byname2 { name, af } => (self.byname2)(
                    name.as_ptr(),
                    *af,
                    host.as_mut_ptr(),
                    buffer,
                    bufsize,
                    &mut errno,
                    &mut h_errno,
                ),
                Call::Byname { name, inet6 } => {
                    if *inet6 {
                        (*__res_state()).options = options | 0x2000;
                    }
                    let r = (self.byname)(
                        name.as_ptr(),
                        host.as_mut_ptr(),
                        buffer,
                        bufsize,
                        &mut errno,
                        &mut h_errno,
                    );
                    (*__res_state()).options = options;
                    r
                }
                Call::Byaddr2 { addr, af } => (self.byaddr2)(
                    addr.as_ptr().cast(),
                    addr.len() as libc::socklen_t,
                    *af,
                    host.as_mut_ptr(),
                    buffer,
                    bufsize,
                    &mut errno,
                    &mut h_errno,
                    &mut ttl,
                ),
                Call::Byaddr { addr, af } => (self.byaddr)(
                    addr.as_ptr().cast(),
                    addr.len() as libc::socklen_t,
                    *af,
                    host.as_mut_ptr(),
                    buffer,
                    bufsize,
                    &mut errno,
                    &mut h_errno,
                ),
            };
            thread_errno = *libc::__errno_location();
            thread_h_errno = *__h_errno_location();
            libc::sigprocmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask_after);
            for s in 1..32 {
                assert_eq!(
                    libc::sigismember(&mask_before, s),
                    libc::sigismember(&mask_after, s)
                );
            }
        }

        let mut tuples = Vec::new();
        let mut hostent = None;
        if status == SUCCESS && matches!(call, Call::Byname4 { .. }) {
            let mut t: *const GaihAddrtuple = pat;
            while !t.is_null() {
                // SAFETY: an element of the list the function returned.
                let tuple = unsafe { &*t };
                let len = if tuple.family == libc::AF_INET { 4 } else { 16 };
                let at = offset(t.cast()).filter(|at| *at < bufsize);
                // As assert_myhostname_gaih_addrtuples() wants it.
                assert!(tuple.addr[len..].iter().all(|b| matches!(b, 0 | 0xa5)));
                tuples.push(Tuple {
                    at,
                    name: string(tuple.name).value,
                    family: tuple.family,
                    addr: tuple.addr[..len].to_vec(),
                    scopeid: tuple.scopeid,
                });
                t = tuple.next;
            }
        } else if status == SUCCESS {
            // SAFETY: it was written, as the status says, and the lists end with a null pointer.
            unsafe {
                let host = host.assume_init();
                let list = |p: *mut *mut c_char| {
                    (0..)
                        .map(move |i| *p.add(i))
                        .take_while(|p| !p.is_null())
                        .collect::<Vec<_>>()
                };
                let len = host.h_length as usize;
                hostent = Some(Hostent {
                    name: string(host.h_name),
                    aliases: list(host.h_aliases)
                        .into_iter()
                        .map(|p| string(p))
                        .collect(),
                    family: host.h_addrtype,
                    addresses: list(host.h_addr_list)
                        .into_iter()
                        .map(|p| Piece {
                            at: offset(p.cast()).unwrap(),
                            value: std::slice::from_raw_parts(p.cast::<u8>(), len).to_vec(),
                        })
                        .collect(),
                    canonical: (!canon.is_null()).then(|| string(canon).value),
                });
            }
        }
        // What is behind the buffer belongs to somebody else.
        let used = bufsize.div_ceil(8);
        assert!(memory[used..].iter().all(|w| *w == 0xa5a5_a5a5_a5a5_a5a5));

        Outcome {
            status,
            errno,
            h_errno,
            ttl,
            thread_errno,
            thread_h_errno,
            tuples,
            host: hostent,
        }
    }
}

/// `test_byname()`
pub fn calls_for_name(name: &str) -> Vec<Call> {
    calls_for_c_name(&CString::new(name).unwrap())
}

pub fn calls_for_c_name(name: &std::ffi::CStr) -> Vec<Call> {
    let name = name.to_owned();
    let mut calls = Vec::new();
    for have_pat in [false, true] {
        calls.push(Call::Byname4 {
            name: name.clone(),
            have_pat,
        });
    }
    for af in [
        libc::AF_INET,
        libc::AF_INET6,
        libc::AF_UNSPEC,
        libc::AF_UNIX,
    ] {
        calls.push(Call::Byname3 {
            name: name.clone(),
            af,
        });
        calls.push(Call::Byname2 {
            name: name.clone(),
            af,
        });
    }
    for inet6 in [false, true] {
        calls.push(Call::Byname {
            name: name.clone(),
            inet6,
        });
    }
    calls
}

/// `test_byaddr()`
pub fn calls_for_address(address: IpAddr) -> Vec<Call> {
    let (af, addr) = match address {
        IpAddr::V4(a) => (libc::AF_INET, a.octets().to_vec()),
        IpAddr::V6(a) => (libc::AF_INET6, a.octets().to_vec()),
    };
    let short = addr[..3].to_vec();
    let mut calls = Vec::new();
    for (addr, af) in [(addr.clone(), af), (short, af), (addr, libc::AF_UNIX)] {
        calls.push(Call::Byaddr2 {
            addr: addr.clone(),
            af,
        });
        calls.push(Call::Byaddr { addr, af });
    }
    calls
}

/// Makes the calls with all sizes of the buffer, and with one that is large enough. Returns the results for the latter.
pub fn exercise(module: &str, calls: &[Call]) -> Vec<(Call, Outcome)> {
    exercise_sizes(module, calls, 512)
}

/// The same with sizes up to `max`.
pub fn exercise_sizes(module: &str, calls: &[Call], max: usize) -> Vec<(Call, Outcome)> {
    let ours = Module::ours(module);
    let reference = Module::reference(module);
    let (mut n, mut different) = (0, 0);
    let mut results = Vec::new();
    for call in calls {
        let large = ours.call(call, 4096);
        for bufsize in (0..=max).chain([4096]) {
            let a = ours.call(call, bufsize);
            // Either it is too small or it does not matter.
            if a.status == TRYAGAIN && a.h_errno == -1 {
                assert_eq!((a.errno, a.thread_errno), (libc::ERANGE, 77));
            } else {
                assert_eq!(a, large, "{call:?} with {bufsize} bytes");
            }
            if let Some(reference) = &reference {
                n += 1;
                let b = reference.call(call, bufsize);
                if a != b {
                    different += 1;
                    eprintln!("{call:?} with {bufsize} bytes:\n  ours {a:?}\n  reference {b:?}");
                }
            }
        }
        results.push((call.clone(), large));
    }
    if reference.is_some() {
        eprintln!("{module}: {} of {n} calls as the reference", n - different);
        assert_eq!(different, 0);
    }
    results
}
