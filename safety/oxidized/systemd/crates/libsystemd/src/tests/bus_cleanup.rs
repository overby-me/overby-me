//! `src/libsystemd/sd-bus/test-bus-cleanup.c`: who has a reference to whom

use super::*;
use std::ffi::c_int;
use std::ptr::null_mut;

#[test]
fn new_bus() {
    let mut bus = null_mut();
    // SAFETY: the only reference is given back at the end.
    unsafe {
        assert_eq!(sd_bus_new(&raw mut bus), 0);
        assert_eq!((*bus).n_ref, 1);

        // In a child process the functions leave the bus of the parent alone.
        let pid = libc::fork();
        if pid == 0 {
            let ok = sd_bus_is_ready(bus) == -libc::ECHILD
                && sd_bus_flush_close_unref(bus).is_null()
                && sd_bus_close_unref(bus).is_null()
                && sd_bus_unref(bus).is_null()
                && {
                    sd_bus_close(bus);
                    (*bus).n_ref == 1
                };
            libc::_exit(c_int::from(!ok));
        }
        let mut status = 0;
        assert_eq!(libc::waitpid(pid, &raw mut status, 0), pid);
        assert_eq!(status, 0);

        assert_eq!((*bus).n_ref, 1);
        assert!(sd_bus_unref(bus).is_null());
    }
}

#[test]
fn messages_outlive_the_bus() {
    let open = [sd_bus_open_user, sd_bus_open_system];
    let connected = |open: unsafe extern "C" fn(*mut *mut sd_bus) -> c_int| {
        let mut bus = null_mut();
        // SAFETY: a valid pointer.
        (unsafe { open(&raw mut bus) } >= 0).then_some(bus)
    };
    let Some(open) = open.into_iter().find(|open| {
        connected(*open).is_some_and(|bus| {
            // SAFETY: from sd_bus_open_*(), which sends a message that refers to the bus as well.
            unsafe {
                assert!((*bus).n_ref >= 1);
                sd_bus_flush_close_unref(bus);
            }
            true
        })
    }) else {
        println!("no bus, skipping");
        return;
    };

    for signal in [false, true] {
        let bus = connected(open).unwrap();
        let mut m = null_mut();
        let path = c"/an/object/path".as_ptr();
        let (interface, member) = (c"an.interface.name".as_ptr(), c"AMethodName".as_ptr());
        // SAFETY: the bus is given back while the message still has a reference to it.
        unsafe {
            let r = if signal {
                sd_bus_message_new_signal(bus, &raw mut m, path, interface, member)
            } else {
                let name = c"a.service.name".as_ptr();
                sd_bus_message_new_method_call(bus, &raw mut m, name, path, interface, member)
            };
            assert!(r >= 0);
            assert_eq!((*m).n_ref, 1);
            assert!((*bus).n_ref >= 2);
            sd_bus_flush_close_unref(bus);
            assert_eq!((*m).n_ref, 1);
            assert_eq!(sd_bus_message_get_bus(m), bus);
            sd_bus_message_unref(m);
        }
    }
}
