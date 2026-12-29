//! `sd-bus.c`: a bus in an event loop.

use std::ffi::{c_int, c_void};
use std::ptr;

use sd_basic::log_debug;

use super::bus::*;
use super::process::{
    bus_enter_closing, sd_bus_flush, sd_bus_get_events, sd_bus_get_timeout, sd_bus_process,
};
use super::types::*;
use super::util::*;
use crate::sd_event::{
    SD_EVENT_OFF, SD_EVENT_ONESHOT, sd_event_add_exit, sd_event_add_io, sd_event_add_time,
    sd_event_default, sd_event_source_disable_unref, sd_event_source_set_description,
    sd_event_source_set_enabled, sd_event_source_set_io_events, sd_event_source_set_io_fd,
    sd_event_source_set_prepare, sd_event_source_set_priority, sd_event_source_set_time,
};
pub(super) use crate::sd_event::{sd_event_exit, sd_event_get_tid, sd_event_ref, sd_event_unref};

const POLLIN: u32 = libc::POLLIN as u32;
const POLLOUT: u32 = libc::POLLOUT as u32;

pub(super) unsafe fn disable_unref(source: *mut *mut sd_event_source) {
    *source = sd_event_source_disable_unref(*source);
}

unsafe fn process(bus: *mut sd_bus) -> c_int {
    let r = sd_bus_process(bus, ptr::null_mut());
    if r < 0 {
        log_debug!(
            "Processing of bus failed, closing down: {}",
            sd_basic::errno::errno_to_string(-r)
        );
        bus_enter_closing(bus, r);
    }
    1
}

/// For the descriptors of the connection, and for the one of inotify.
unsafe extern "C" fn io_callback(
    _: *mut sd_event_source,
    _: c_int,
    _: u32,
    userdata: *mut c_void,
) -> c_int {
    process(userdata.cast())
}

unsafe extern "C" fn time_callback(
    _: *mut sd_event_source,
    _: u64,
    userdata: *mut c_void,
) -> c_int {
    process(userdata.cast())
}

unsafe fn prepare(bus: *mut sd_bus) -> c_int {
    let e = check!(sd_bus_get_events(bus)).cast_unsigned();
    if (*bus).output_fd == (*bus).input_fd {
        check!(sd_event_source_set_io_events(
            (*bus).input_io_event_source,
            e
        ));
    } else {
        check!(sd_event_source_set_io_events(
            (*bus).input_io_event_source,
            e & POLLIN
        ));
        check!(sd_event_source_set_io_events(
            (*bus).output_io_event_source,
            e & POLLOUT
        ));
    }
    let mut until = 0;
    let r = check!(sd_bus_get_timeout(bus, &raw mut until));
    if r > 0 {
        check!(sd_event_source_set_time((*bus).time_event_source, until));
    }
    sd_event_source_set_enabled(
        (*bus).time_event_source,
        if r > 0 {
            SD_EVENT_ONESHOT
        } else {
            SD_EVENT_OFF
        },
    )
}

unsafe extern "C" fn prepare_callback(_: *mut sd_event_source, userdata: *mut c_void) -> c_int {
    let bus = userdata.cast();
    let r = prepare(bus);
    if r < 0 {
        log_debug!(
            "Preparing of bus events failed, closing down: {}",
            sd_basic::errno::errno_to_string(-r)
        );
        bus_enter_closing(bus, r);
    }
    1
}

unsafe extern "C" fn quit_callback(_: *mut sd_event_source, userdata: *mut c_void) -> c_int {
    let bus: *mut sd_bus = userdata.cast();
    if (*bus).close_on_exit {
        sd_bus_flush(bus);
        sd_bus_close(bus);
    }
    1
}

pub(super) unsafe fn bus_attach_io_events(bus: *mut sd_bus) -> c_int {
    if (*bus).input_fd < 0 || (*bus).event.is_null() {
        return 0;
    }
    let source = &raw mut (*bus).input_io_event_source;
    if (*source).is_null() {
        check!(sd_event_add_io(
            (*bus).event,
            source,
            (*bus).input_fd,
            0,
            Some(io_callback),
            bus.cast()
        ));
        check!(sd_event_source_set_prepare(*source, Some(prepare_callback)));
        check!(sd_event_source_set_priority(
            *source,
            (*bus).event_priority.into()
        ));
        check!(sd_event_source_set_description(
            *source,
            c"bus-input".as_ptr()
        ));
    } else {
        check!(sd_event_source_set_io_fd(*source, (*bus).input_fd));
    }

    if (*bus).output_fd == (*bus).input_fd {
        return 0;
    }
    let source = &raw mut (*bus).output_io_event_source;
    if (*source).is_null() {
        check!(sd_event_add_io(
            (*bus).event,
            source,
            (*bus).output_fd,
            0,
            Some(io_callback),
            bus.cast()
        ));
        check!(sd_event_source_set_priority(
            *source,
            (*bus).event_priority.into()
        ));
        check!(sd_event_source_set_description(
            *source,
            c"bus-output".as_ptr()
        ));
    } else {
        check!(sd_event_source_set_io_fd(*source, (*bus).output_fd));
    }
    0
}

pub(super) unsafe fn bus_detach_io_events(bus: *mut sd_bus) {
    disable_unref(&raw mut (*bus).input_io_event_source);
    disable_unref(&raw mut (*bus).output_io_event_source);
}

pub(super) unsafe fn bus_attach_inotify_event(bus: *mut sd_bus) -> c_int {
    if (*bus).inotify_fd < 0 || (*bus).event.is_null() {
        return 0;
    }
    let source = &raw mut (*bus).inotify_event_source;
    if (*source).is_null() {
        check!(sd_event_add_io(
            (*bus).event,
            source,
            (*bus).inotify_fd,
            libc::EPOLLIN.cast_unsigned(),
            Some(io_callback),
            bus.cast()
        ));
        check!(sd_event_source_set_priority(
            *source,
            (*bus).event_priority.into()
        ));
        check!(sd_event_source_set_description(
            *source,
            c"bus-inotify".as_ptr()
        ));
    } else {
        check!(sd_event_source_set_io_fd(*source, (*bus).inotify_fd));
    }
    0
}

unsafe fn bus_attach_event(bus: *mut sd_bus) -> c_int {
    let source = &raw mut (*bus).time_event_source;
    check!(sd_event_add_time(
        (*bus).event,
        source,
        libc::CLOCK_MONOTONIC,
        0,
        0,
        Some(time_callback),
        bus.cast()
    ));
    check!(sd_event_source_set_priority(
        *source,
        (*bus).event_priority.into()
    ));
    check!(sd_event_source_set_description(
        *source,
        c"bus-time".as_ptr()
    ));

    let source = &raw mut (*bus).quit_event_source;
    check!(sd_event_add_exit(
        (*bus).event,
        source,
        Some(quit_callback),
        bus.cast()
    ));
    check!(sd_event_source_set_description(
        *source,
        c"bus-exit".as_ptr()
    ));

    check!(bus_attach_io_events(bus));
    bus_attach_inotify_event(bus)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_attach_event(
    bus: *mut sd_bus,
    event: *mut sd_event,
    priority: c_int,
) -> c_int {
    let bus = resolve!(bus);
    assert_return!((*bus).event.is_null(), -EBUSY);
    if event.is_null() {
        check!(sd_event_default(&raw mut (*bus).event));
    } else {
        (*bus).event = sd_event_ref(event);
    }
    (*bus).event_priority = priority;
    let r = bus_attach_event(bus);
    if r < 0 {
        sd_bus_detach_event(bus);
        return r;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_detach_event(bus: *mut sd_bus) -> c_int {
    let bus = resolve!(bus);
    if (*bus).event.is_null() {
        return 0;
    }
    bus_detach_io_events(bus);
    disable_unref(&raw mut (*bus).inotify_event_source);
    disable_unref(&raw mut (*bus).time_event_source);
    disable_unref(&raw mut (*bus).quit_event_source);
    (*bus).event = sd_event_unref((*bus).event);
    1
}
