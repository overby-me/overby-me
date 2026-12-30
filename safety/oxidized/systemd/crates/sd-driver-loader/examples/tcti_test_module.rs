//! A driver for a TPM that is none: the command says what it is to do or to tell about its process, see [`answer()`].

use std::ffi::{CStr, c_char, c_void};
use std::io::Read;
use std::sync::Mutex;

use nix::sys::prctl::{get_dumpable, get_pdeathsig};
use nix::sys::signal::{Signal, raise};

type Transmit = unsafe extern "C" fn(*mut Context, usize, *const u8) -> u32;
type Receive = unsafe extern "C" fn(*mut Context, *mut usize, *mut u8, i32) -> u32;

#[repr(C)]
struct Context {
    magic: u64,
    version: u32,
    transmit: Transmit,
    receive: Receive,
    finalize: unsafe extern "C" fn(*mut Context),
    cancel: unsafe extern "C" fn(*mut Context) -> u32,
    get_poll_handles: *const c_void,
    set_locality: unsafe extern "C" fn(*mut Context, u8) -> u32,
}

#[repr(C)]
struct Info {
    version: u32,
    name: *const c_char,
    description: *const c_char,
    config_help: *const c_char,
    init: unsafe extern "C" fn(*mut Context, *mut usize, *const c_char) -> u32,
}

// SAFETY: the pointers are to constants.
unsafe impl Sync for Info {}

/// The parameter, what was asked for last, and what else was called.
static STATE: Mutex<(String, Vec<u8>, String)> =
    Mutex::new((String::new(), Vec::new(), String::new()));

const NO_CONNECTION: u32 = 0xa_0008;
const TRY_AGAIN: u32 = 0xa_0009;

unsafe extern "C" fn init(context: *mut Context, size: *mut usize, param: *const c_char) -> u32 {
    if context.is_null() {
        // SAFETY: there is room for the size.
        unsafe { size.write(size_of::<Context>()) };
        return 0;
    }
    let param = if param.is_null() {
        "NULL".into()
    } else {
        // SAFETY: a string.
        unsafe { CStr::from_ptr(param) }.to_string_lossy()
    };
    if param == "fail" {
        return NO_CONNECTION;
    }
    STATE.lock().unwrap().0 = param.into_owned();
    // SAFETY: there is room for a context.
    unsafe {
        context.write(Context {
            magic: 1,
            version: 2,
            transmit,
            receive,
            finalize,
            cancel,
            get_poll_handles: std::ptr::null(),
            set_locality,
        });
    };
    0
}

unsafe extern "C" fn transmit(_: *mut Context, size: usize, command: *const u8) -> u32 {
    // SAFETY: a command of this size
    let command = unsafe { std::slice::from_raw_parts(command, size) };
    STATE.lock().unwrap().1 = command.to_vec();
    0
}

fn descriptors() -> String {
    (0..1000)
        // SAFETY: any number is allowed.
        .filter(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } >= 0)
        .map(|fd| {
            // SAFETY: as above.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            format!(
                "{fd}{} ",
                if flags & libc::FD_CLOEXEC == 0 {
                    ""
                } else {
                    "x"
                }
            )
        })
        .collect()
}

fn answer(command: &[u8], state: &(String, Vec<u8>, String)) -> Vec<u8> {
    let text = match command {
        b"crash" => std::process::abort(),
        b"exit" => std::process::exit(0),
        b"hang" => loop {
            std::thread::park();
        },
        b"print" => {
            println!("a driver that says something");
            "printed".into()
        }
        b"stdin" => {
            let mut read = Vec::new();
            std::io::stdin().read_to_end(&mut read).unwrap();
            format!("{}", read.len())
        }
        b"signals" => {
            for s in [
                Signal::SIGHUP,
                Signal::SIGINT,
                Signal::SIGQUIT,
                Signal::SIGTERM,
            ] {
                raise(s).unwrap();
            }
            "still here".into()
        }
        b"descriptors" => descriptors(),
        b"process" => format!(
            "{} {} {:?} {:?}",
            std::process::id(),
            std::os::unix::process::parent_id(),
            get_dumpable(),
            get_pdeathsig()
        ),
        b"locked memory" => std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("VmLck:"))
            .unwrap()
            .trim()
            .to_owned(),
        b"param" => state.0.clone(),
        b"calls" => state.2.clone(),
        b"too much" => return vec![b'x'; 5000],
        // The name of a variable
        [b'$', name @ ..] => {
            std::env::var(String::from_utf8_lossy(name).as_ref()).unwrap_or("not set".into())
        }
        other => return other.iter().rev().copied().collect(),
    };
    text.into_bytes()
}

unsafe extern "C" fn receive(
    _: *mut Context,
    size: *mut usize,
    response: *mut u8,
    timeout: i32,
) -> u32 {
    let command = {
        let mut state = STATE.lock().unwrap();
        state.2 += &format!("receive {timeout}\n");
        state.1.clone()
    };
    if command == b"slow" && timeout >= 0 {
        return TRY_AGAIN;
    }
    // Not while the lock is held: some of it takes forever.
    let state = STATE.lock().unwrap().clone();
    let answer = answer(&command, &state);
    // SAFETY: there is room for this many bytes.
    unsafe {
        let n = answer.len().min(size.read());
        response.copy_from_nonoverlapping(answer.as_ptr(), n);
        size.write(answer.len());
    }
    0
}

unsafe extern "C" fn finalize(_: *mut Context) {}

unsafe extern "C" fn cancel(_: *mut Context) -> u32 {
    STATE.lock().unwrap().2 += "cancel\n";
    0
}

unsafe extern "C" fn set_locality(_: *mut Context, locality: u8) -> u32 {
    STATE.lock().unwrap().2 += &format!("locality {locality}\n");
    if locality > 4 { 0xa_000b } else { 0 }
}

static INFO: Info = Info {
    version: 2,
    name: c"test".as_ptr(),
    description: std::ptr::null(),
    config_help: std::ptr::null(),
    init,
};

#[unsafe(no_mangle)]
extern "C" fn Tss2_Tcti_Info() -> *const Info {
    &raw const INFO
}
