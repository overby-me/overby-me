use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock};

use sd_basic::{Errno, Result};

const SIGBUS_QUEUE_MAX: usize = 64;

static SIGBUS_QUEUE: [AtomicPtr<libc::c_void>; SIGBUS_QUEUE_MAX] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; SIGBUS_QUEUE_MAX];
pub(crate) static N_SIGBUS_QUEUE: AtomicUsize = AtomicUsize::new(0);
/// How often. The lock keeps the calls of sigaction() apart, too.
struct Installed(usize);

static INSTALLED: Mutex<Installed> = Mutex::new(Installed(0));
static OLD_SIGACTION: OnceLock<libc::sigaction> = OnceLock::new();
static PAGE_SIZE: AtomicUsize = AtomicUsize::new(0);

pub fn page_size() -> usize {
    match PAGE_SIZE.load(SeqCst) {
        0 => {
            // SAFETY: sysconf() has no preconditions.
            let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
            PAGE_SIZE.store(n, SeqCst);
            n
        }
        n => n,
    }
}

fn sigbus_push(addr: *mut libc::c_void) {
    for u in &SIGBUS_QUEUE {
        if u.compare_exchange(std::ptr::null_mut(), addr, SeqCst, SeqCst)
            .is_ok()
        {
            N_SIGBUS_QUEUE.fetch_add(1, SeqCst);
            return;
        }
    }

    // No free place: a count that is out of bounds marks the queue as overflowed.
    loop {
        let c = N_SIGBUS_QUEUE.load(SeqCst);
        if c > SIGBUS_QUEUE_MAX {
            return;
        }
        if N_SIGBUS_QUEUE
            .compare_exchange(c, c + SIGBUS_QUEUE_MAX, SeqCst, SeqCst)
            .is_ok()
        {
            return;
        }
    }
}

/// The page of the oldest unhandled SIGBUS, `EOVERFLOW` if more happened than could be recorded.
pub fn sigbus_pop() -> Result<Option<usize>> {
    loop {
        let c = N_SIGBUS_QUEUE.load(SeqCst);
        if c == 0 {
            return Ok(None);
        }
        if c > SIGBUS_QUEUE_MAX {
            return Err(Errno::EOVERFLOW);
        }

        for u in &SIGBUS_QUEUE {
            let addr = u.load(SeqCst);
            if addr.is_null() {
                continue;
            }
            if u.compare_exchange(addr, std::ptr::null_mut(), SeqCst, SeqCst)
                .is_ok()
            {
                N_SIGBUS_QUEUE.fetch_sub(1, SeqCst);
                return Ok(Some(addr as usize));
            }
        }
    }
}

extern "C" fn sigbus_handler(sn: i32, si: *mut libc::siginfo_t, _data: *mut libc::c_void) {
    // SAFETY: the kernel passes a valid siginfo_t to an SA_SIGINFO handler.
    let si_ref = unsafe { &*si };
    // SAFETY: the signal is SIGBUS, for which the kernel fills in the address.
    let (code, addr) = (si_ref.si_code, unsafe { si_ref.si_addr() });

    if code != libc::BUS_ADRERR || addr.is_null() {
        if let Some(old) = OLD_SIGACTION.get() {
            // SAFETY: what sigaction() returned is valid for it, and it is async-signal-safe.
            unsafe { libc::sigaction(libc::SIGBUS, old, std::ptr::null_mut()) };
        }
        // SAFETY: both only return a number.
        let pid = unsafe { libc::getpid() };
        // SAFETY: as above.
        let tid = unsafe { libc::gettid() };
        // SAFETY: sends the signal on to ourselves, with the siginfo_t of the kernel.
        unsafe { libc::syscall(libc::SYS_rt_tgsigqueueinfo, pid, tid, sn, si) };
        return;
    }

    let size = PAGE_SIZE.load(SeqCst);
    let aligned = (addr as usize / size * size) as *mut libc::c_void;

    sigbus_push(aligned);

    // SAFETY: the page faulted because the file below it is gone; a page of zeroes takes its place,
    // so that execution can continue.
    let p = unsafe {
        libc::mmap(
            aligned,
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    if p != aligned {
        // SAFETY: abort() is async-signal-safe.
        unsafe { libc::abort() }
    }
}

/// To be called before a journal file is opened by a program that has to survive what others do to it.
///
/// # Panics
///
/// If sigaction() fails, which it does not for a valid signal.
pub fn sigbus_install() {
    // sysconf() is not async-signal-safe, so the handler has to find the size already there.
    page_size();

    let mut n = INSTALLED.lock().unwrap_or_else(|e| e.into_inner());
    n.0 += 1;
    if n.0 > 1 {
        return;
    }
    // SAFETY: a plain structure, for which all zeroes means no flags and an empty mask.
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = sigbus_handler as *const () as usize;
    sa.sa_flags = libc::SA_SIGINFO;
    let mut old = MaybeUninit::uninit();
    // SAFETY: both structures are valid, and the handler only does what is async-signal-safe.
    let r = unsafe { libc::sigaction(libc::SIGBUS, &sa, old.as_mut_ptr()) };
    assert!(r >= 0, "cannot catch SIGBUS");
    // SAFETY: the call succeeded, so the structure is filled in.
    let _ = OLD_SIGACTION.set(unsafe { old.assume_init() });
}

/// # Panics
///
/// If sigaction() fails, which it does not for a valid signal.
pub fn sigbus_reset() {
    let mut n = INSTALLED.lock().unwrap_or_else(|e| e.into_inner());
    if n.0 == 0 {
        return;
    }
    n.0 -= 1;
    if n.0 == 0
        && let Some(old) = OLD_SIGACTION.get()
    {
        // SAFETY: restores what sigbus_install() found.
        let r = unsafe { libc::sigaction(libc::SIGBUS, old, std::ptr::null_mut()) };
        assert!(r >= 0, "cannot restore the handler of SIGBUS");
    }
}

#[cfg(test)]
#[path = "tests/sigbus.rs"]
mod tests;
