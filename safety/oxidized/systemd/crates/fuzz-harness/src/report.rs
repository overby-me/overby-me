//! Runs a round, sees how it ends, and keeps the input that made it end badly. What cannot be caught, such as a signal, is reported by code
//! that allocates nothing and takes no locks, just before the program dies.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeSet;
use std::ffi::c_int;
use std::fs::File;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicPtr, AtomicU64, AtomicUsize, Ordering::Relaxed,
};
use std::sync::{Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use crate::secrets;

/// What runs right now, for those who cannot be given it.
static DATA: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
static LEN: AtomicUsize = AtomicUsize::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// How often `ACTIVE` was set.
static TURN: AtomicU64 = AtomicU64::new(0);
/// The name of the target, its seed and the file for the input, with a NUL byte after each, in memory that is never freed.
static NAME: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
static FILE: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());

static LIVE: AtomicI64 = AtomicI64::new(0);
static PEAK: AtomicI64 = AtomicI64::new(0);
static LIMIT: AtomicI64 = AtomicI64::new(i64::MAX);

static FAILURES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static MESSAGE: Mutex<Option<String>> = Mutex::new(None);

/// Counts what is allocated while a round runs.
struct Counting;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn count(size: usize) {
    if ACTIVE.load(Relaxed) {
        let live = LIVE.fetch_add(size as i64, Relaxed) + size as i64;
        PEAK.fetch_max(live, Relaxed);
        if live > LIMIT.load(Relaxed) {
            die("takes too much memory");
        }
    }
}

// SAFETY: all of it is done by the allocator of the system.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: as promised by the caller.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: as promised by the caller.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if secrets::is_watched() {
            // Without the help of the system, which would not say whether it has moved it.
            // SAFETY: the alignment was right before.
            let new = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
            // SAFETY: as promised by the caller.
            let p = unsafe { self.alloc(new) };
            if !p.is_null() {
                // SAFETY: both have as many bytes.
                unsafe { p.copy_from_nonoverlapping(ptr, layout.size().min(new_size)) };
                // SAFETY: nobody uses the old one any more.
                unsafe { self.dealloc(ptr, layout) };
            }
            return p;
        }
        count(new_size);
        LIVE.fetch_sub(
            layout.size() as i64 * i64::from(ACTIVE.load(Relaxed)),
            Relaxed,
        );
        // SAFETY: as promised by the caller.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if secrets::is_watched() {
            // SAFETY: as promised by the caller.
            unsafe { secrets::look_at(ptr, layout.size()) };
        }
        LIVE.fetch_sub(
            layout.size() as i64 * i64::from(ACTIVE.load(Relaxed)),
            Relaxed,
        );
        // SAFETY: as promised by the caller.
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn say(text: &[u8]) {
    // SAFETY: the bytes are valid for their length.
    unsafe { libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len()) };
}

fn say_string(text: &AtomicPtr<u8>) {
    let p = text.load(Relaxed);
    if !p.is_null() {
        // SAFETY: set by leak(), which appends the NUL byte.
        let len = unsafe { libc::strlen(p.cast()) };
        // SAFETY: as before.
        say(unsafe { std::slice::from_raw_parts(p, len) });
    }
}

/// Writes the input to the file and says so. Only system calls.
fn keep_input(what: &str) {
    if !ACTIVE.swap(false, Relaxed) {
        return;
    }
    let path = FILE.load(Relaxed);
    // SAFETY: a string from leak().
    let fd = unsafe {
        libc::open(
            path.cast(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
            0o644,
        )
    };
    if fd >= 0 {
        // SAFETY: the slice that round() was given, which it still has.
        unsafe { libc::write(fd, DATA.load(Relaxed).cast(), LEN.load(Relaxed)) };
        // SAFETY: opened above.
        unsafe { libc::close(fd) };
    }
    say(b"\n");
    say_string(&NAME);
    say(b" ");
    say(what.as_bytes());
    say(b". Again with FUZZ_INPUT=");
    say_string(&FILE);
    say(b"\n");
}

fn die(what: &str) -> ! {
    keep_input(what);
    // SAFETY: always sound.
    unsafe { libc::_exit(1) }
}

extern "C" fn on_signal(signal: c_int) {
    keep_input(match signal {
        libc::SIGSEGV => "crashed with SIGSEGV",
        libc::SIGBUS => "crashed with SIGBUS",
        libc::SIGILL => "crashed with SIGILL",
        libc::SIGFPE => "crashed with SIGFPE",
        _ => "aborted",
    });
    // The handler is gone now, so this time the signal ends the program.
    // SAFETY: always sound.
    unsafe { libc::raise(signal) };
}

extern "C" fn on_exit() {
    keep_input("called exit()");
}

fn leak(text: &str) -> *mut u8 {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    bytes.leak().as_mut_ptr()
}

fn install() {
    // Each core dump would end up in the journal of the machine.
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is valid.
    unsafe { libc::setrlimit(libc::RLIMIT_CORE, &raw const none) };
    // Input can ask for a sparse file of any size. Beyond `ulimit -f` that is to be an error like others.
    // SAFETY: nothing else in this program has to do with the signal.
    unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };

    for signal in [
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGILL,
        libc::SIGFPE,
        libc::SIGABRT,
    ] {
        // SAFETY: all of it may be zero.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_signal as *const () as usize;
        // On the other stack that Rust gives its threads, since this one may be used up.
        action.sa_flags = libc::SA_ONSTACK | libc::SA_RESETHAND | libc::SA_NODEFER;
        // SAFETY: the pointers are valid, and the handler only does what one may do.
        unsafe { libc::sigaction(signal, &raw const action, std::ptr::null_mut()) };
    }
    // SAFETY: the function lives as long as the program.
    unsafe { libc::atexit(on_exit) };

    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !ACTIVE.load(Relaxed) {
            return default(info);
        }
        let place = info.location().map(ToString::to_string).unwrap_or_default();
        let text = info.payload_as_str().unwrap_or_default();
        *MESSAGE.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(format!("panicked at {place}: {text}"));
    }));

    std::thread::spawn(watch);
}

/// While it exists standard output goes to `/dev/null`.
pub struct Quiet(OwnedFd);

impl Quiet {
    pub fn new() -> Self {
        // SAFETY: it stays open while this function runs.
        let output = unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) }.try_clone_to_owned();
        let null = File::options().write(true).open("/dev/null");
        let (Ok(output), Ok(null)) = (output, null) else {
            crate::fail("cannot redirect standard output");
        };
        // SAFETY: both are open.
        unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) };
        Self(output)
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        // SAFETY: both are open.
        unsafe { libc::dup2(self.0.as_raw_fd(), libc::STDOUT_FILENO) };
    }
}

static SECONDS: AtomicU64 = AtomicU64::new(0);

/// Is worth a look, but no failure: the machine may just have been busy.
const SLOW: Duration = Duration::from_millis(200);

/// Of the whole program, which may keep some of each round.
const RESIDENT_MAX: u64 = 6 << 30;

/// Ends the program if a round does not, or fills the memory.
fn watch() {
    let mut turn = 0;
    let mut since = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(200));
        // In pages. What is only reserved does not count.
        let resident = std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| s.split(' ').nth(1)?.parse::<u64>().ok());
        if ACTIVE.load(Relaxed) && resident.is_some_and(|n| n > RESIDENT_MAX / 4096) {
            die("takes too much memory");
        }
        let now = TURN.load(Relaxed);
        if now != turn || !ACTIVE.load(Relaxed) {
            turn = now;
            since = Instant::now();
        } else if since.elapsed().as_secs() > SECONDS.load(Relaxed) {
            die("does not end");
        }
    }
}

pub struct Guard {
    file: String,
    worst: Mutex<Worst>,
}

#[derive(Default)]
struct Worst {
    time: Duration,
    round: u64,
    memory: i64,
    /// What the rounds did not give back, all together.
    kept: i64,
    /// The input after which most was kept, and how much.
    keeper: (i64, Vec<u8>),
}

const KEPT_MAX: i64 = 1 << 20;

/// How many panics at different places there were.
pub fn failures() -> usize {
    FAILURES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .len()
}

pub fn take_failures() -> Option<String> {
    let failures = std::mem::take(&mut *FAILURES.lock().unwrap_or_else(PoisonError::into_inner));
    (!failures.is_empty()).then(|| failures.into_iter().collect::<Vec<_>>().join("\n"))
}

impl Guard {
    pub fn new(name: &str, seed: u64, memory: usize, seconds: u64) -> Self {
        static INSTALLED: Once = Once::new();
        INSTALLED.call_once(install);

        let directory =
            std::env::var_os("FUZZ_OUTPUT").map_or_else(std::env::temp_dir, PathBuf::from);
        let file = format!("{}/{name}.{seed}.failed", directory.display());
        NAME.store(leak(&format!("{name}, seed {seed}:")), Relaxed);
        FILE.store(leak(&file), Relaxed);
        LIMIT.store(memory as i64, Relaxed);
        SECONDS.store(seconds, Relaxed);
        Self {
            file,
            worst: Mutex::default(),
        }
    }

    pub fn round(&self, round: u64, data: &[u8], function: &mut impl FnMut(&[u8])) {
        DATA.store(data.as_ptr().cast_mut(), Relaxed);
        LEN.store(data.len(), Relaxed);
        LIVE.store(0, Relaxed);
        PEAK.store(0, Relaxed);
        TURN.fetch_add(1, Relaxed);
        let start = Instant::now();
        ACTIVE.store(true, Relaxed);
        let result = catch_unwind(AssertUnwindSafe(|| function(data)));
        ACTIVE.store(false, Relaxed);
        let time = start.elapsed();

        let mut worst = self.worst.lock().unwrap_or_else(PoisonError::into_inner);
        worst.memory = worst.memory.max(PEAK.load(Relaxed));
        let kept = LIVE.load(Relaxed);
        worst.kept += kept;
        if kept > worst.keeper.0 {
            worst.keeper = (kept, data.to_vec());
        }
        if time > worst.time {
            worst.time = time;
            worst.round = round;
            if time > SLOW {
                let _ = std::fs::write(self.file.replace(".failed", ".slowest"), data);
            }
        }
        if result.is_err() {
            self.panicked(round, data);
        }
    }

    fn panicked(&self, round: u64, data: &[u8]) {
        let message = MESSAGE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_default();
        let place = message.split(": ").next().unwrap_or_default().to_owned();
        let mut failures = FAILURES.lock().unwrap_or_else(PoisonError::into_inner);
        if failures.insert(place) {
            let file = format!("{}.{}", self.file, failures.len());
            let written = std::fs::write(&file, data)
                .map_or_else(|e| e.to_string(), |()| format!("FUZZ_INPUT={file}"));
            eprintln!("round {round} {message}. Again with {written}");
        }
    }

    /// What to say if the rounds kept too much.
    pub fn leak(&self) -> Option<String> {
        let worst = self.worst.lock().unwrap_or_else(PoisonError::into_inner);
        (worst.kept > KEPT_MAX).then(|| {
            let (kept, data) = &worst.keeper;
            let file = self.file.replace(".failed", ".kept");
            let written = std::fs::write(&file, data)
                .map_or_else(|e| e.to_string(), |()| format!("FUZZ_INPUT={file}"));
            let total = worst.kept / 1024;
            format!("keeps memory: {total} KiB in all, {kept} bytes of it after {written}")
        })
    }

    pub fn finish(&self) -> String {
        let worst = self.worst.lock().unwrap_or_else(PoisonError::into_inner);
        format!(
            "at most {:.1} ms (round {}) and {} KiB, {} KiB kept",
            worst.time.as_secs_f64() * 1000.0,
            worst.round,
            worst.memory / 1024,
            worst.kept / 1024,
        )
    }
}
