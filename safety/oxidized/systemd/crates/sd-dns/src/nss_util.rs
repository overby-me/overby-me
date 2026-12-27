//! `src/shared/nss-util.[ch]`: what the modules of glibc's name service switch that resolve host names have in common.
//!
//! They run in any process that looks up a name. So they must not print anything, must not leave a trace in the state of
//! the process (`errno`, signals), and a panic must not leave them.

use std::ffi::{CStr, c_char, c_int};
use std::net::IpAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Once;

use sd_basic::log::{
    LOG_DEBUG, log_enabled, log_parse_environment_variables, log_set_max_level_from_string,
};
use sd_basic::signal_util::BlockSignals;
use sd_basic::{Errno, log_warning_errno};
use sd_varlink::json::DispatchFlags;

/// `enum nss_status`
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NssStatus {
    TryAgain = -2,
    Unavail = -1,
    NotFound = 0,
    Success = 1,
}

/// `struct gaih_addrtuple`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GaihAddrtuple {
    pub next: *mut GaihAddrtuple,
    pub name: *mut c_char,
    pub family: c_int,
    pub addr: [u32; 4],
    pub scopeid: u32,
}

const NETDB_INTERNAL: c_int = -1;
const NETDB_SUCCESS: c_int = 0;
const HOST_NOT_FOUND: c_int = 1;
const TRY_AGAIN: c_int = 2;
const NO_RECOVERY: c_int = 3;
const NO_DATA: c_int = 4;

unsafe extern "C" {
    fn __h_errno_location() -> *mut c_int;
    fn __res_state() -> *mut ResState;
}

/// The beginning of `struct __res_state`, more of it is not needed.
#[repr(C)]
struct ResState {
    retrans: c_int,
    retry: c_int,
    options: libc::c_ulong,
}

/// `_res.options & RES_USE_INET6`
pub fn res_use_inet6() -> bool {
    const RES_USE_INET6: libc::c_ulong = 0x2000;
    // SAFETY: it has no conditions.
    let res = unsafe { __res_state() };
    // SAFETY: every thread has this variable, and it begins like our declaration of it.
    unsafe { (*res).options & RES_USE_INET6 != 0 }
}

fn log_setup_nss() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Of our copy of the standard library only.
        std::panic::set_hook(Box::new(|_| ()));
        log_parse_environment_variables();
        if let Ok(level) = std::env::var("SYSTEMD_NSS_LOG_LEVEL")
            && let Err(e) = log_set_max_level_from_string(&level)
        {
            log_warning_errno!(e, "Failed to parse NSS log level '{level}', ignoring");
        }
    });
}

/// `nss_json_dispatch_flags`
pub fn nss_json_dispatch_flags() -> DispatchFlags {
    if log_enabled(LOG_DEBUG) {
        DispatchFlags::LOG
    } else {
        DispatchFlags::ALLOW_EXTENSIONS
    }
}

/// Handlers of the process shall not run in the middle of this, and children we have are not its.
const BLOCKED_SIGNALS: [c_int; 12] = [
    libc::SIGALRM,
    libc::SIGVTALRM,
    libc::SIGPIPE,
    libc::SIGCHLD,
    libc::SIGTSTP,
    libc::SIGIO,
    libc::SIGHUP,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGPROF,
    libc::SIGURG,
    libc::SIGWINCH,
];

/// Why there is no result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// There is no such name.
    NotFound,
    /// There is one, but it has no address of this kind.
    NoData,
    /// It may work later. What to write to `*errnop`.
    TryAgain(c_int),
    BufferTooSmall,
    AddressFamily,
    /// The name of this system is not known, which upstream takes for a lack of memory.
    Hostname,
    /// Ask another module. What to write to `*errnop`.
    Unavail(c_int),
}

impl From<Errno> for Failure {
    fn from(e: Errno) -> Self {
        Self::Unavail(e as c_int)
    }
}

impl Failure {
    /// The status, `*errnop` and `*h_errnop`.
    fn codes(self) -> (NssStatus, Option<c_int>, c_int) {
        match self {
            Self::NotFound => (NssStatus::NotFound, None, HOST_NOT_FOUND),
            Self::NoData => (NssStatus::NotFound, None, NO_DATA),
            Self::TryAgain(e) => (NssStatus::TryAgain, Some(e), TRY_AGAIN),
            Self::BufferTooSmall => (NssStatus::TryAgain, Some(libc::ERANGE), NETDB_INTERNAL),
            Self::AddressFamily => (NssStatus::Unavail, Some(libc::EAFNOSUPPORT), NO_DATA),
            Self::Hostname => (NssStatus::TryAgain, Some(libc::ENOMEM), NO_RECOVERY),
            Self::Unavail(e) => (NssStatus::Unavail, Some(e), NO_RECOVERY),
        }
    }
}

/// `NSS_ENTRYPOINT_BEGIN`, `PROTECT_ERRNO` and what the functions of upstream do before they return.
///
/// # Safety
/// The pointers are valid, as glibc guarantees.
pub unsafe fn nss_entrypoint(
    errnop: *mut c_int,
    h_errnop: *mut c_int,
    f: impl FnOnce() -> Result<(), Failure>,
) -> NssStatus {
    // SAFETY: it has no conditions.
    let errno = unsafe { libc::__errno_location() };
    // SAFETY: a variable of the calling thread, which is this one.
    let saved = unsafe { *errno };
    let r = catch_unwind(AssertUnwindSafe(|| {
        log_setup_nss();
        let _blocked = BlockSignals::new(&BLOCKED_SIGNALS).ok();
        f()
    }));
    // SAFETY: as above.
    unsafe { *errno = saved };
    match r.unwrap_or(Err(Failure::Unavail(libc::EIO))) {
        Ok(()) => {
            // Both are set because of https://bugzilla.redhat.com/show_bug.cgi?id=1125975
            // SAFETY: the caller says that it is valid.
            unsafe { *h_errnop = NETDB_SUCCESS };
            // SAFETY: it has no conditions.
            let h_errno = unsafe { __h_errno_location() };
            // SAFETY: a variable of the calling thread, like errno.
            unsafe { *h_errno = 0 };
            NssStatus::Success
        }
        Err(failure) => {
            let (status, e, h) = failure.codes();
            // This changes errno: usually errnop points to it.
            if let Some(e) = e {
                // SAFETY: the caller says that it is valid.
                unsafe { *errnop = e };
            }
            // SAFETY: the caller says that it is valid.
            unsafe { *h_errnop = h };
            status
        }
    }
}

/// For results that the caller may not want.
///
/// # Safety
/// `p` is null or valid for a write.
pub unsafe fn write_unless_null<T>(p: *mut T, value: T) {
    if !p.is_null() {
        // SAFETY: it is not null, so the caller says that it is valid.
        unsafe { p.write(value) };
    }
}

/// `ALIGN()`
pub const fn align(n: usize) -> usize {
    n.next_multiple_of(size_of::<usize>())
}

const PTR: usize = size_of::<*mut c_char>();

/// Hands out pieces of the buffer of the caller, each aligned like a pointer.
pub struct Buffer {
    next: *mut u8,
    left: usize,
}

impl Buffer {
    /// Fails if there is not enough room, before anything is written.
    ///
    /// # Safety
    /// There are `len` bytes at `buffer`, and nobody else uses them. What is returned by the methods is valid as long as
    /// they are.
    pub unsafe fn new(buffer: *mut c_char, len: usize, needed: usize) -> Result<Self, Failure> {
        // glibc makes no promise that it is aligned.
        let padding = buffer.align_offset(align_of::<usize>());
        if len < padding.saturating_add(needed) {
            return Err(Failure::BufferTooSmall);
        }
        Ok(Self {
            next: buffer.cast::<u8>().wrapping_add(padding),
            left: needed,
        })
    }

    /// Room for `n` elements.
    ///
    /// # Panics
    /// If that is more than what is left of `needed`.
    pub fn array<T: Copy>(&mut self, n: usize) -> *mut T {
        const {
            assert!(
                align_of::<T>() <= align_of::<usize>(),
                "a piece is only aligned like a pointer"
            )
        };
        let size = align(n * size_of::<T>());
        assert!(size <= self.left, "a result larger than announced");
        let p = self.next;
        self.next = p.wrapping_add(size);
        self.left -= size;
        p.cast()
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> *mut c_char {
        let p = self.array::<u8>(bytes.len());
        // SAFETY: there is room for them, and it does not overlap.
        unsafe { p.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        p.cast()
    }

    pub fn string(&mut self, s: &str) -> *mut c_char {
        self.bytes(&[s.as_bytes(), &[0]].concat())
    }

    /// An array of pointers with a null pointer at the end.
    pub fn pointers(&mut self, list: &[*mut c_char]) -> *mut *mut c_char {
        let p = self.array::<*mut c_char>(list.len() + 1);
        for (i, a) in list.iter().chain([&std::ptr::null_mut()]).enumerate() {
            // SAFETY: the array has one element more than the list, for the null pointer.
            unsafe { p.wrapping_add(i).write(*a) };
        }
        p
    }
}

pub fn octets(a: &IpAddr) -> Vec<u8> {
    match a {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}

pub fn family_of(a: &IpAddr) -> c_int {
    match a {
        IpAddr::V4(_) => libc::AF_INET,
        IpAddr::V6(_) => libc::AF_INET6,
    }
}

/// What `gethostbyname4_r()` returns: a list, of which `*pat` is the first. Its elements can be `backwards` in memory.
///
/// # Safety
/// As for [`Buffer::new`].
pub unsafe fn fill_addrtuples(
    name: &str,
    addresses: &[(IpAddr, u32)],
    backwards: bool,
    buffer: *mut c_char,
    buflen: usize,
) -> Result<*mut GaihAddrtuple, Failure> {
    let ms = align(name.len() + 1) + align(size_of::<GaihAddrtuple>()) * addresses.len();
    // SAFETY: as above.
    let mut buffer = unsafe { Buffer::new(buffer, buflen, ms)? };
    let r_name = buffer.string(name);
    let tuples = buffer.array::<GaihAddrtuple>(addresses.len());
    let place = |i: usize| {
        let i = if backwards {
            addresses.len() - 1 - i
        } else {
            i
        };
        tuples.wrapping_add(i)
    };
    for (i, (a, scopeid)) in addresses.iter().enumerate() {
        let mut addr = [0u32; 4];
        for (word, bytes) in addr.iter_mut().zip(octets(a).as_chunks().0) {
            *word = u32::from_ne_bytes(*bytes);
        }
        let last = i + 1 == addresses.len();
        let tuple = GaihAddrtuple {
            next: if last {
                std::ptr::null_mut()
            } else {
                place(i + 1)
            },
            name: r_name,
            family: family_of(a),
            addr,
            scopeid: *scopeid,
        };
        // SAFETY: there is room for all of them.
        unsafe { place(i).write(tuple) };
    }
    Ok(place(0))
}

/// Hands the list of [`fill_addrtuples`] to the caller of `gethostbyname4_r()`.
///
/// # Safety
/// `first` is a tuple, and `pat` points to a null pointer or to one to a place for a tuple.
pub unsafe fn return_addrtuples(pat: *mut *mut GaihAddrtuple, first: *mut GaihAddrtuple) {
    // SAFETY: the caller says that it is valid.
    let place = unsafe { *pat };
    if place.is_null() {
        // SAFETY: as above.
        unsafe { *pat = first };
    } else {
        // nscd has a place for the first one already.
        // SAFETY: both are valid, and may even overlap.
        unsafe { first.copy_to(place, 1) };
    }
}

/// What the other functions return. All addresses are of the family `af`.
///
/// # Safety
/// As for [`Buffer::new`].
pub unsafe fn fill_hostent(
    canonical: &str,
    aliases: &[&str],
    af: c_int,
    addresses: &[IpAddr],
    buffer: *mut c_char,
    buflen: usize,
) -> Result<libc::hostent, Failure> {
    let alen = if af == libc::AF_INET { 4 } else { 16 };
    let ms = align(canonical.len() + 1)
        + aliases.iter().map(|a| align(a.len() + 1)).sum::<usize>()
        + (aliases.len() + 1) * PTR
        + addresses.len() * align(alen)
        + (addresses.len() + 1) * PTR;
    // SAFETY: as above.
    let mut buffer = unsafe { Buffer::new(buffer, buflen, ms)? };
    let h_name = buffer.string(canonical);
    let aliases: Vec<_> = aliases.iter().map(|a| buffer.string(a)).collect();
    let h_aliases = buffer.pointers(&aliases);
    let addresses: Vec<_> = addresses.iter().map(|a| buffer.bytes(&octets(a))).collect();
    let h_addr_list = buffer.pointers(&addresses);
    Ok(libc::hostent {
        h_name,
        h_aliases,
        h_addrtype: af,
        h_length: alen as c_int,
        h_addr_list,
    })
}

/// The address family of a request, that stands for IPv4 if it is not specified.
pub fn check_family(af: c_int) -> Option<c_int> {
    match af {
        libc::AF_UNSPEC => Some(libc::AF_INET),
        libc::AF_INET | libc::AF_INET6 => Some(af),
        _ => None,
    }
}

/// The address `gethostbyaddr2_r()` is asked for.
///
/// # Safety
/// There are `len` bytes at `addr`.
pub unsafe fn read_address(
    addr: *const libc::c_void,
    len: libc::socklen_t,
    af: c_int,
) -> Result<IpAddr, Failure> {
    match (af, len) {
        // SAFETY: the caller says that there are as many bytes, and they need no alignment.
        (libc::AF_INET, 4) => Ok(unsafe { addr.cast::<[u8; 4]>().read() }.into()),
        // SAFETY: as above.
        (libc::AF_INET6, 16) => Ok(unsafe { addr.cast::<[u8; 16]>().read() }.into()),
        (libc::AF_INET | libc::AF_INET6, _) => Err(Errno::EINVAL.into()),
        _ => Err(Failure::AddressFamily),
    }
}

/// # Safety
/// `name` is a valid string.
pub unsafe fn read_name<'a>(name: *const c_char) -> &'a CStr {
    // SAFETY: as above.
    unsafe { CStr::from_ptr(name) }
}

/// `NSS_GETHOSTBYNAME_FALLBACKS()`: `gethostbyname_r()` and `gethostbyname2_r()` of a module, by its `gethostbyname3_r()`.
#[macro_export]
macro_rules! nss_gethostbyname_fallbacks {
    ($gethostbyname:ident, $gethostbyname2:ident, $gethostbyname3:ident) => {
        /// # Safety
        /// To be called by glibc.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $gethostbyname2(
            name: *const std::ffi::c_char,
            af: std::ffi::c_int,
            host: *mut libc::hostent,
            buffer: *mut std::ffi::c_char,
            buflen: usize,
            errnop: *mut std::ffi::c_int,
            h_errnop: *mut std::ffi::c_int,
        ) -> $crate::nss_util::NssStatus {
            let (ttlp, canonp) = (std::ptr::null_mut(), std::ptr::null_mut());
            // SAFETY: the same arguments.
            unsafe {
                $gethostbyname3(
                    name, af, host, buffer, buflen, errnop, h_errnop, ttlp, canonp,
                )
            }
        }

        /// # Safety
        /// To be called by glibc.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $gethostbyname(
            name: *const std::ffi::c_char,
            host: *mut libc::hostent,
            buffer: *mut std::ffi::c_char,
            buflen: usize,
            errnop: *mut std::ffi::c_int,
            h_errnop: *mut std::ffi::c_int,
        ) -> $crate::nss_util::NssStatus {
            // SAFETY: the same arguments.
            let call =
                |af| unsafe { $gethostbyname2(name, af, host, buffer, buflen, errnop, h_errnop) };
            let mut ret = $crate::nss_util::NssStatus::NotFound;
            if $crate::nss_util::res_use_inet6() {
                ret = call(libc::AF_INET6);
            }
            if ret == $crate::nss_util::NssStatus::NotFound {
                ret = call(libc::AF_INET);
            }
            ret
        }
    };
}

/// `NSS_GETHOSTBYADDR_FALLBACKS()`: `gethostbyaddr_r()` of a module, by its `gethostbyaddr2_r()`.
#[macro_export]
macro_rules! nss_gethostbyaddr_fallbacks {
    ($gethostbyaddr:ident, $gethostbyaddr2:ident) => {
        /// # Safety
        /// To be called by glibc.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $gethostbyaddr(
            addr: *const libc::c_void,
            len: libc::socklen_t,
            af: std::ffi::c_int,
            host: *mut libc::hostent,
            buffer: *mut std::ffi::c_char,
            buflen: usize,
            errnop: *mut std::ffi::c_int,
            h_errnop: *mut std::ffi::c_int,
        ) -> $crate::nss_util::NssStatus {
            let ttlp = std::ptr::null_mut();
            // SAFETY: the same arguments.
            unsafe { $gethostbyaddr2(addr, len, af, host, buffer, buflen, errnop, h_errnop, ttlp) }
        }
    };
}

#[cfg(test)]
#[path = "tests/nss_util.rs"]
mod tests;
