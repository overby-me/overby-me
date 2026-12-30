use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use sd_driver::tcti::TIMEOUT_BLOCK;

use super::*;

/// The context of a module that turns the bytes of a command around.
#[repr(C)]
struct Mirror {
    common: Common,
    command: [u8; 64],
    size: usize,
}

static FINALIZED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn init(context: *mut Common, size: *mut usize, config: *const c_char) -> u32 {
    // SAFETY: what the interface says about the arguments.
    unsafe {
        if context.is_null() {
            size.write(size_of::<Mirror>());
            return 0;
        }
        assert!(size.read() >= size_of::<Mirror>());
        if !config.is_null() && CStr::from_ptr(config) != c"good=1" {
            return 0xa_0008;
        }
        context.write(Common {
            magic: 1,
            version: 1,
            transmit: Some(transmit),
            receive: Some(receive),
            finalize: Some(finalize),
            cancel: None,
            get_poll_handles: None,
            set_locality: None,
        });
    }
    0
}

unsafe extern "C" fn transmit(context: *mut Common, size: usize, command: *const u8) -> u32 {
    // SAFETY: init() has made the context, and the command has this size.
    unsafe {
        let m = &mut *context.cast::<Mirror>();
        let command = std::slice::from_raw_parts(command, size);
        m.command[..size].copy_from_slice(command);
        m.size = size;
    }
    0
}

unsafe extern "C" fn receive(
    context: *mut Common,
    size: *mut usize,
    response: *mut u8,
    timeout: i32,
) -> u32 {
    assert_eq!(timeout, -1);
    // SAFETY: init() has made the context, and there is room for the response.
    unsafe {
        let m = &mut *context.cast::<Mirror>();
        assert!(size.read() >= m.size);
        m.command[..m.size].reverse();
        response.copy_from_nonoverlapping(m.command.as_ptr(), m.size);
        size.write(m.size);
    }
    0
}

unsafe extern "C" fn finalize(_: *mut Common) {
    FINALIZED.store(true, Relaxed);
}

#[test]
fn module_of_somebody_else() {
    let info = Info {
        version: 2,
        name: c"mirror".as_ptr(),
        description: std::ptr::null(),
        config_help: std::ptr::null(),
        init: Some(init),
    };
    // SAFETY: the functions above are like the interface.
    let open = |param: Option<&CStr>| unsafe { Module::new(&info, param) };
    assert!(matches!(
        open(Some(c"good=0")),
        Err(OpenError::Failed(0xa_0008))
    ));
    assert!(open(None).is_ok());
    let mut m = open(Some(c"good=1")).unwrap();
    for (command, response) in [(&b"abc"[..], &b"cba"[..]), (b"defg", b"gfed")] {
        m.transmit(command).unwrap();
        assert_eq!(*m.receive(TIMEOUT_BLOCK).unwrap(), *response);
    }
    assert_eq!(m.cancel(), Err(RC_NOT_IMPLEMENTED));
    assert_eq!(m.set_locality(1), Err(RC_NOT_IMPLEMENTED));
    drop(m);
    assert!(FINALIZED.load(Relaxed));
}
