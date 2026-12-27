//! nss-mymachines: the module of glibc's name service switch that resolves names of local containers.
//!
//! It runs in any process that looks up a name. So it must not print anything, must not leave a trace in the state of
//! the process (`errno`, signals), and a panic must not leave it.

use std::ffi::{CStr, c_char, c_int};
use std::net::IpAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Once;

use sd_basic::log::{log_parse_environment_variables, log_set_max_level_from_string};
use sd_basic::sd_login::{sd_machine_get_class, sd_machine_get_ifindices};
use sd_basic::{Errno, Result, log_warning_errno};
use sd_bus::{Bus, Error};
use sd_bus_shared::bus_locator::{BUS_MACHINE_MGR, bus_call_method};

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
    next: *mut GaihAddrtuple,
    name: *mut c_char,
    family: c_int,
    addr: [u32; 4],
    scopeid: u32,
}

const HOST_NOT_FOUND: c_int = 1;
const NO_RECOVERY: c_int = 3;
const NETDB_INTERNAL: c_int = -1;
const NETDB_SUCCESS: c_int = 0;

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

const RES_USE_INET6: libc::c_ulong = 0x2000;

// What upstream has in nss-util.h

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

/// `BLOCK_SIGNALS()`: handlers of the process shall not run in the middle of this, and children we have are not its.
struct BlockedSignals(Option<libc::sigset_t>);

impl BlockedSignals {
    fn new() -> Self {
        const SIGNALS: [c_int; 12] = [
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
        // SAFETY: a set is an array of integers, for which zeros are a value.
        let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut saved = mask;
        // SAFETY: a set of our own.
        unsafe { libc::sigemptyset(&raw mut mask) };
        for s in SIGNALS {
            // SAFETY: a set of our own, which is initialized by now.
            unsafe { libc::sigaddset(&raw mut mask, s) };
        }
        // SAFETY: both are ours, and only the second one is written to.
        let r = unsafe { libc::sigprocmask(libc::SIG_BLOCK, &raw const mask, &raw mut saved) };
        Self((r >= 0).then_some(saved))
    }
}

impl Drop for BlockedSignals {
    fn drop(&mut self) {
        if let Some(saved) = &self.0 {
            // SAFETY: a set that the kernel has filled in.
            unsafe { libc::sigprocmask(libc::SIG_SETMASK, saved, std::ptr::null_mut()) };
        }
    }
}

/// Why there is no result.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    NotFound,
    BufferTooSmall,
    Error(Errno),
}

impl From<Errno> for Failure {
    fn from(e: Errno) -> Self {
        Self::Error(e)
    }
}

type Lookup<T = ()> = std::result::Result<T, Failure>;

/// `NSS_ENTRYPOINT_BEGIN`, `PROTECT_ERRNO` and what follows the label `fail` in the functions of upstream.
///
/// # Safety
/// `errnop` and `h_errnop` point to integers that only the calling thread uses. They can be its `errno` and `h_errno`.
unsafe fn entrypoint(
    errnop: *mut c_int,
    h_errnop: *mut c_int,
    f: impl FnOnce() -> Lookup,
) -> NssStatus {
    // SAFETY: cannot fail, every thread has one.
    let errno = unsafe { libc::__errno_location() };
    // SAFETY: it stays where it is as long as the thread runs, and no other thread uses it.
    let saved = unsafe { errno.read() };
    let r = catch_unwind(AssertUnwindSafe(|| {
        log_setup_nss();
        let _blocked = BlockedSignals::new();
        f()
    }));
    // SAFETY: as before, the thread is the same.
    unsafe { errno.write(saved) };

    let (status, error, h_error) = match r.unwrap_or(Err(Failure::Error(Errno::EIO))) {
        Ok(()) => (NssStatus::Success, None, NETDB_SUCCESS),
        Err(Failure::NotFound) => (NssStatus::NotFound, None, HOST_NOT_FOUND),
        Err(Failure::BufferTooSmall) => (NssStatus::TryAgain, Some(libc::ERANGE), NETDB_INTERNAL),
        Err(Failure::Error(e)) => (NssStatus::Unavail, Some(e as c_int), NO_RECOVERY),
    };
    // As in C this can change the errno restored above, because usually errnop points to it.
    if let Some(e) = error {
        // SAFETY: the caller guarantees that it can be written to.
        unsafe { errnop.write(e) };
    }
    // SAFETY: the caller guarantees that it can be written to.
    unsafe { h_errnop.write(h_error) };
    if status == NssStatus::Success {
        // Both are set because of https://bugzilla.redhat.com/show_bug.cgi?id=1125975
        // SAFETY: cannot fail, every thread has one.
        let h_errno = unsafe { __h_errno_location() };
        // SAFETY: it belongs to this thread, like errno.
        unsafe { h_errno.write(0) };
    }
    status
}

// Lookup

/// Whether we could be asked by PID 1 while it activates machined, which must not wait for machined. That is not every
/// possible deadlock, but the most obvious one.
fn avoid_deadlock() -> bool {
    // SAFETY: cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        return false;
    }
    let is = |name, value| std::env::var_os(name).is_some_and(|v| v == value);
    is("SYSTEMD_ACTIVATION_UNIT", "systemd-machined.service")
        && is("SYSTEMD_ACTIVATION_SCOPE", "system")
}

/// Closed when it is dropped.
struct Connection(Bus);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.flush_close();
    }
}

/// Of the names of errors only those that every bus has mean something here. C's module goes without the table of systemd's
/// own ones, so what machined itself reports is `EIO` for callers of getaddrinfo().
fn bus_error_to_errno(e: &Error) -> Errno {
    if e.name.starts_with("org.freedesktop.DBus.Error.") || e.name.starts_with("System.Error.") {
        e.errno()
    } else {
        Errno::EIO
    }
}

/// The addresses of a container with a network of its own.
fn machine_addresses(name: &str) -> Result<Vec<IpAddr>> {
    if avoid_deadlock() {
        return Err(Errno::EDEADLK);
    }
    let bus = Connection(Bus::open_system()?);
    let reply = bus_call_method(&bus.0, &BUS_MACHINE_MGR, "GetMachineAddresses", &(name,))
        .map_err(|e| bus_error_to_errno(&e))?;
    let list: Vec<(i32, &[u8])> = reply.read()?;
    list.into_iter()
        .map(|(family, a)| parse_address(family, a))
        .collect()
}

fn parse_address(family: i32, a: &[u8]) -> Result<IpAddr> {
    let address = match family {
        libc::AF_INET => a.as_array::<4>().map(|a| IpAddr::from(*a)),
        libc::AF_INET6 => a.as_array::<16>().map(|a| IpAddr::from(*a)),
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    address.ok_or(Errno::EINVAL)
}

/// # Safety
/// `name` is a string with a zero byte at its end, and stays as it is for `'a`.
unsafe fn container_name<'a>(name: *const c_char) -> Result<&'a str> {
    // SAFETY: that is what our caller guarantees.
    let name = unsafe { CStr::from_ptr(name) };
    let name = name.to_str().map_err(|_not_utf8| Errno::EINVAL)?;
    if sd_machine_get_class(name)? != "container" {
        return Err(Errno::ENOTTY);
    }
    Ok(name)
}

/// `ALIGN()`
const fn align(n: usize) -> usize {
    n.next_multiple_of(size_of::<usize>())
}

/// Hands out pieces of the buffer of the caller, each aligned like a pointer.
struct Buffer {
    next: *mut u8,
    left: usize,
}

impl Buffer {
    /// # Safety
    /// There are `len` bytes at `buffer`, and nobody else uses them. What is returned by the methods is valid as long as
    /// they are.
    unsafe fn new(buffer: *mut c_char, len: usize) -> Self {
        Self {
            next: buffer.cast(),
            left: len,
        }
    }

    /// Room for `n` elements, not initialized. No two calls return the same memory.
    fn array<T: Copy>(&mut self, n: usize) -> Lookup<*mut T> {
        const {
            assert!(
                align_of::<T>() <= align_of::<usize>(),
                "the pieces are aligned like a pointer only"
            );
        };
        let padding = self.next.align_offset(align_of::<usize>());
        let size = align(n * size_of::<T>());
        if self.left < padding + size {
            return Err(Failure::BufferTooSmall);
        }
        // SAFETY: `padding` is not more than `left`, the number of bytes that `new()` was promised from `next` on.
        let p = unsafe { self.next.add(padding) };
        self.next = p.wrapping_add(size);
        self.left -= padding + size;
        Ok(p.cast())
    }

    fn bytes(&mut self, bytes: &[u8]) -> Lookup<*mut c_char> {
        let p = self.array::<u8>(bytes.len())?;
        // SAFETY: `array()` has reserved as many bytes, which belong to us only and so cannot be those of the slice.
        unsafe { p.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        Ok(p.cast())
    }

    fn string(&mut self, s: &str) -> Lookup<*mut c_char> {
        self.bytes(&[s.as_bytes(), &[0]].concat())
    }
}

fn octets(a: &IpAddr) -> Vec<u8> {
    match a {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}

/// Returns the first element of a list in the buffer.
fn fill_addrtuples(
    name: &str,
    addresses: &[IpAddr],
    scopeid: u32,
    buffer: &mut Buffer,
) -> Lookup<*mut GaihAddrtuple> {
    let r_name = buffer.string(name)?;
    let first = buffer.array::<GaihAddrtuple>(addresses.len())?;
    for (i, a) in addresses.iter().enumerate() {
        let mut addr = [0u32; 4];
        for (word, bytes) in addr.iter_mut().zip(octets(a).as_chunks().0) {
            *word = u32::from_ne_bytes(*bytes);
        }
        let last = i + 1 == addresses.len();
        let tuple = GaihAddrtuple {
            next: if last {
                std::ptr::null_mut()
            } else {
                first.wrapping_add(i + 1)
            },
            name: r_name,
            family: if a.is_ipv4() {
                libc::AF_INET
            } else {
                libc::AF_INET6
            },
            addr,
            scopeid,
        };
        // SAFETY: `array()` has reserved room for one per address and has aligned it, and `i` counts the addresses.
        unsafe { first.wrapping_add(i).write(tuple) };
    }
    Ok(first)
}

fn fill_hostent(
    name: &str,
    af: c_int,
    addresses: &[IpAddr],
    buffer: &mut Buffer,
) -> Lookup<libc::hostent> {
    let h_name = buffer.string(name)?;
    let h_aliases = buffer.array::<*mut c_char>(1)?;
    // SAFETY: `array()` has reserved room for this one and has aligned it.
    unsafe { h_aliases.write(std::ptr::null_mut()) };
    let list = addresses
        .iter()
        .map(|a| buffer.bytes(&octets(a)))
        .collect::<Lookup<Vec<_>>>()?;
    let h_addr_list = buffer.array::<*mut c_char>(list.len() + 1)?;
    for (i, a) in list.into_iter().chain([std::ptr::null_mut()]).enumerate() {
        // SAFETY: `array()` has reserved room for all of the list and the null pointer at the end, and has aligned it.
        unsafe { h_addr_list.wrapping_add(i).write(a) };
    }
    let h_length = if af == libc::AF_INET { 4 } else { 16 };
    Ok(libc::hostent {
        h_name,
        h_aliases,
        h_addrtype: af,
        h_length,
        h_addr_list,
    })
}

// Entry points
//
// What glibc guarantees to a module, which the comments below refer to: `name` is a string. At `buffer` there are `buflen`
// bytes for nobody but the module. `errnop` and `h_errnop` point to integers of the calling thread, `pat` and the structure
// for the result to something that can be written to. `ttlp` and `canonp` can be null. All of it is valid until we return.

/// # Safety
/// To be called by glibc, or with arguments that hold what it guarantees.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_mymachines_gethostbyname4_r(
    name: *const c_char,
    pat: *mut *mut GaihAddrtuple,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    h_errnop: *mut c_int,
    ttlp: *mut i32,
) -> NssStatus {
    let lookup = || -> Lookup {
        // SAFETY: glibc passes a string, which outlives this call.
        let name = unsafe { container_name(name) }?;
        let ifindices = sd_machine_get_ifindices(name)?;
        let addresses = machine_addresses(name)?;
        if addresses.is_empty() {
            return Err(Failure::NotFound);
        }
        let scopeid = if let [ifindex] = ifindices[..] {
            ifindex as u32
        } else {
            0
        };
        // SAFETY: glibc passes the size of its buffer with it, and uses it only after we have returned.
        let mut buffer = unsafe { Buffer::new(buffer, buflen) };
        let first = fill_addrtuples(name, &addresses, scopeid, &mut buffer)?;

        // SAFETY: never null, and initialized: with null or with a place for the first tuple.
        let place = unsafe { pat.read() };
        if place.is_null() {
            // SAFETY: it was just read from.
            unsafe { pat.write(first) };
        } else {
            // SAFETY: the place is one for a tuple if it is not null, and there is a first one as there is an address.
            unsafe { place.copy_from(first, 1) };
        }
        if !ttlp.is_null() {
            // SAFETY: if it is not null it points to an integer for us.
            unsafe { ttlp.write(0) };
        }
        Ok(())
    };
    // SAFETY: both point to integers of the calling thread.
    unsafe { entrypoint(errnop, h_errnop, lookup) }
}

/// # Safety
/// To be called by glibc, or with arguments that hold what it guarantees.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_mymachines_gethostbyname3_r(
    name: *const c_char,
    af: c_int,
    result: *mut libc::hostent,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    h_errnop: *mut c_int,
    ttlp: *mut i32,
    canonp: *mut *mut c_char,
) -> NssStatus {
    let lookup = || -> Lookup {
        let af = if af == libc::AF_UNSPEC {
            libc::AF_INET
        } else {
            af
        };
        if !matches!(af, libc::AF_INET | libc::AF_INET6) {
            return Err(Errno::EAFNOSUPPORT.into());
        }
        // SAFETY: glibc passes a string, which outlives this call.
        let name = unsafe { container_name(name) }?;
        let mut addresses = machine_addresses(name)?;
        addresses.retain(|a| a.is_ipv4() == (af == libc::AF_INET));
        if addresses.is_empty() {
            return Err(Failure::NotFound);
        }
        // SAFETY: glibc passes the size of its buffer with it, and uses it only after we have returned.
        let mut buffer = unsafe { Buffer::new(buffer, buflen) };
        let hostent = fill_hostent(name, af, &addresses, &mut buffer)?;
        if !canonp.is_null() {
            // SAFETY: if it is not null it points to a pointer for us.
            unsafe { canonp.write(hostent.h_name) };
        }
        if !ttlp.is_null() {
            // SAFETY: if it is not null it points to an integer for us.
            unsafe { ttlp.write(0) };
        }
        // SAFETY: never null, a structure for the result.
        unsafe { result.write(hostent) };
        Ok(())
    };
    // SAFETY: both point to integers of the calling thread.
    unsafe { entrypoint(errnop, h_errnop, lookup) }
}

/// # Safety
/// To be called by glibc, or with arguments that hold what it guarantees.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_mymachines_gethostbyname2_r(
    name: *const c_char,
    af: c_int,
    host: *mut libc::hostent,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    h_errnop: *mut c_int,
) -> NssStatus {
    let (ttlp, canonp) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: what our caller guarantees for them is what this function wants, and the other two can be null.
    unsafe {
        _nss_mymachines_gethostbyname3_r(
            name, af, host, buffer, buflen, errnop, h_errnop, ttlp, canonp,
        )
    }
}

/// # Safety
/// To be called by glibc, or with arguments that hold what it guarantees.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_mymachines_gethostbyname_r(
    name: *const c_char,
    host: *mut libc::hostent,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    h_errnop: *mut c_int,
) -> NssStatus {
    let lookup = |af| {
        // SAFETY: what our caller guarantees for them is what this function wants. The first call is over before the second.
        unsafe {
            _nss_mymachines_gethostbyname2_r(name, af, host, buffer, buflen, errnop, h_errnop)
        }
    };
    // SAFETY: cannot fail, every thread has one.
    let state = unsafe { __res_state() };
    // SAFETY: it belongs to this thread, and begins with the fields that our structure has.
    let options = unsafe { (*state).options };
    if options & RES_USE_INET6 != 0 {
        let r = lookup(libc::AF_INET6);
        if r != NssStatus::NotFound {
            return r;
        }
    }
    lookup(libc::AF_INET)
}

// Users and groups come from nss-systemd by now. These remain for configurations that name us for them.

macro_rules! no_records {
    ($($name:ident($key:ty, $record:ty);)*) => {$(
        /// # Safety
        /// To be called by glibc.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            _: $key,
            _: *mut $record,
            _: *mut c_char,
            _: usize,
            _: *mut c_int,
        ) -> NssStatus {
            NssStatus::NotFound
        }
    )*};
}

no_records! {
    _nss_mymachines_getpwnam_r(*const c_char, libc::passwd);
    _nss_mymachines_getpwuid_r(libc::uid_t, libc::passwd);
    _nss_mymachines_getgrnam_r(*const c_char, libc::group);
    _nss_mymachines_getgrgid_r(libc::gid_t, libc::group);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addresses() -> Vec<IpAddr> {
        ["10.1.2.3", "fe80::1", "10.1.2.4"]
            .map(|a| a.parse().unwrap())
            .to_vec()
    }

    /// The size upstream wants, which is all that is used if the buffer is aligned.
    fn addrtuple_size(name: &str, n: usize) -> usize {
        align(name.len() + 1) + align(size_of::<GaihAddrtuple>()) * n
    }

    #[test]
    fn addrtuples() {
        assert_eq!(size_of::<GaihAddrtuple>(), 40);
        let size = addrtuple_size("foo", 3);
        let mut memory = vec![0u64; size / 8 + 1];
        let p = memory.as_mut_ptr().cast::<c_char>();
        // SAFETY: the buffer is as large as we say.
        unsafe {
            let short = fill_addrtuples("foo", &addresses(), 7, &mut Buffer::new(p, size - 1));
            assert_eq!(short, Err(Failure::BufferTooSmall));
            let mut t = fill_addrtuples("foo", &addresses(), 7, &mut Buffer::new(p, size)).unwrap();
            for (i, family) in [libc::AF_INET, libc::AF_INET6, libc::AF_INET]
                .into_iter()
                .enumerate()
            {
                assert_eq!(CStr::from_ptr((*t).name).to_str(), Ok("foo"));
                assert_eq!(((*t).family, (*t).scopeid), (family, 7));
                let bytes: Vec<u8> = (*t).addr.iter().flat_map(|w| w.to_ne_bytes()).collect();
                assert!(bytes.starts_with(&octets(&addresses()[i])));
                t = (*t).next;
            }
            assert!(t.is_null());
        }
    }

    #[test]
    fn hostent() {
        let list: Vec<_> = addresses().into_iter().filter(IpAddr::is_ipv4).collect();
        let size = align(4) + 2 * align(4) + (2 + 2) * 8;
        // Not aligned, for which glibc makes no promise.
        let mut memory = vec![0u64; size / 8 + 2];
        // SAFETY: the buffer is as large as we say.
        unsafe {
            let p = memory.as_mut_ptr().cast::<c_char>();
            assert!(fill_hostent("foo", libc::AF_INET, &list, &mut Buffer::new(p, size)).is_ok());
            let short = fill_hostent(
                "foo",
                libc::AF_INET,
                &list,
                &mut Buffer::new(p.add(1), size),
            );
            assert_eq!(short.err(), Some(Failure::BufferTooSmall));
            let h = fill_hostent(
                "foo",
                libc::AF_INET,
                &list,
                &mut Buffer::new(p.add(1), size + 8),
            )
            .unwrap();
            assert_eq!((h.h_addrtype, h.h_length), (libc::AF_INET, 4));
            assert!((*h.h_aliases).is_null());
            assert_eq!(*(*h.h_addr_list.add(1)).cast::<[u8; 4]>(), [10, 1, 2, 4]);
            assert!((*h.h_addr_list.add(2)).is_null());
        }
    }

    #[test]
    fn unknown_machine() {
        let mut host = std::mem::MaybeUninit::<libc::hostent>::uninit();
        let mut buffer = [0 as c_char; 512];
        let (mut errno, mut h_errno) = (0, 0);
        // SAFETY: all pointers are valid.
        unsafe {
            *libc::__errno_location() = 77;
            let r = _nss_mymachines_gethostbyname_r(
                c"no-such-machine".as_ptr(),
                host.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut errno,
                &mut h_errno,
            );
            assert_eq!(r, NssStatus::Unavail);
            assert_eq!((errno, h_errno), (libc::ENXIO, NO_RECOVERY));
            assert_eq!(*libc::__errno_location(), 77);
        }
    }

    #[test]
    fn errors_of_the_bus() {
        use sd_bus::names::{BUS_ERROR_NO_PRIVATE_NETWORKING, SD_BUS_ERROR_SERVICE_UNKNOWN};
        let errno = |name| bus_error_to_errno(&Error::new(name, ""));
        assert_eq!(errno(BUS_ERROR_NO_PRIVATE_NETWORKING), Errno::EIO);
        assert_eq!(errno(SD_BUS_ERROR_SERVICE_UNKNOWN), Errno::EHOSTUNREACH);
        assert_eq!(bus_error_to_errno(&Errno::ENOSYS.into()), Errno::ENOSYS);
    }

    #[test]
    fn panics_stay_here() {
        let (mut errno, mut h_errno) = (0, 0);
        // SAFETY: all pointers are valid.
        let r = unsafe { entrypoint(&mut errno, &mut h_errno, || panic!("oops")) };
        assert_eq!((r, errno), (NssStatus::Unavail, libc::EIO));
    }
}
