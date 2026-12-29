//! Upstream's `fuzz-bus-match.c`, `fuzz-bus-message.c`, `fuzz-json.c`, `fuzz-varlink.c` and `fuzz-varlink-idl.c` with the functions of
//! the C library, see `fuzz-harness`. Here a mistake can be one with memory, so run them in valgrind as well.

use super::message::bus_message_from_malloc;
use super::*;
use crate::sd_event::*;
use crate::sd_json::*;
use crate::sd_varlink::*;
use crate::sd_varlink_idl::*;
use fuzz_harness::Target;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};

/// Up to the first NUL byte.
fn c_string(data: &[u8]) -> CString {
    let end = data.iter().position(|b| *b == 0).unwrap_or(data.len());
    CString::new(&data[..end]).unwrap()
}

/// Where the output goes.
struct Null(*mut libc::FILE);

impl Null {
    fn new() -> Self {
        // SAFETY: both are strings.
        Self(unsafe { libc::fopen(c"/dev/null".as_ptr(), c"we".as_ptr()) })
    }
}

impl Drop for Null {
    fn drop(&mut self) {
        // SAFETY: opened by new(), and nobody else has it.
        unsafe { libc::fclose(self.0) };
    }
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_c_bus_match() {
    unsafe extern "C" fn callback(
        _: *mut sd_bus_message,
        _: *mut c_void,
        _: *mut sd_bus_error,
    ) -> c_int {
        0
    }
    Target::new("fuzz-bus-match").run(|data| {
        let mut bus = null_mut();
        // SAFETY: the bus lives until the end, and its matches with it. The slots of some are given back before that.
        unsafe {
            assert_eq!(sd_bus_new(&raw mut bus), 0);
            let mut slots = Vec::new();
            for line in data.split(|b| *b == b'\n') {
                let mut slot = null_mut();
                let r = sd_bus_add_match(
                    bus,
                    &raw mut slot,
                    c_string(line).as_ptr(),
                    Some(callback),
                    null_mut(),
                );
                assert!(r >= 0 || r == -libc::EINVAL, "{r}");
                slots.push(slot);
            }
            for slot in slots.into_iter().rev().filter(|s| !s.is_null()) {
                sd_bus_slot_unref(slot);
            }
            sd_bus_unref(bus);
        }
    });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_c_bus_message() {
    let null_file = Null::new();
    Target::new("fuzz-bus-message").run(|data| {
        let (mut bus, mut m, mut v) = (null_mut(), null_mut(), null_mut());
        // SAFETY: the buffer comes from malloc(), as the function wants it, and belongs to the message if there is one.
        unsafe {
            assert_eq!(sd_bus_new(&raw mut bus), 0);
            let buffer = libc::malloc(data.len().max(1));
            buffer
                .cast::<u8>()
                .copy_from_nonoverlapping(data.as_ptr(), data.len());
            let r = bus_message_from_malloc(
                bus,
                buffer,
                data.len(),
                null_mut(),
                0,
                false,
                null(),
                &raw mut m,
            );
            if r < 0 {
                assert_eq!(r, -libc::EBADMSG);
                libc::free(buffer);
            } else {
                let with_header = 1;
                sd_bus_message_dump(m, null_file.0, with_header);
                if sd_bus_message_dump_json(m, with_header, &raw mut v) >= 0 {
                    sd_json_variant_dump(v, 0, null_file.0, null());
                }
                sd_json_variant_unref(v);
                assert!(sd_bus_message_rewind(m, 1) >= 0);
                while sd_bus_message_skip(m, null()) > 0 {}
                sd_bus_message_unref(m);
            }
            sd_bus_unref(bus);
        }
    });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_c_json() {
    let null_file = Null::new();
    Target::new("fuzz-json").run(|data| {
        let text = c_string(data);
        let mut v = null_mut();
        // SAFETY: `v` is a value or NULL throughout, which all of these functions replace themselves.
        unsafe {
            if sd_json_parse(text.as_ptr(), 0, &raw mut v, null_mut(), null_mut()) < 0 {
                return;
            }
            sd_json_variant_dump(v, 0, null_file.0, null());
            let pretty_color_source = 1 << 2 | 1 << 4 | 1 << 6;
            sd_json_variant_dump(v, pretty_color_source, null_file.0, null());
            assert!(sd_json_variant_sort(&raw mut v) < 0 || sd_json_variant_is_sorted(v) != 0);
            assert!(
                sd_json_variant_normalize(&raw mut v) < 0 || sd_json_variant_is_normalized(v) != 0
            );
            sd_json_variant_real(v);
            sd_json_variant_is_negative(v);
            sd_json_variant_is_blank_object(v);
            sd_json_variant_is_blank_array(v);
            for i in 0..sd_json_variant_elements(v) + 2 {
                sd_json_variant_by_index(v, i);
            }
            assert_ne!(sd_json_variant_equal(v, v), 0);
            assert_eq!(sd_json_variant_equal(v, null_mut()), 0);
            sd_json_variant_sensitive(v);
            sd_json_variant_is_sensitive(v);

            let mut list = [c"e-1", c"e-2", c"e-3"]
                .map(|s| s.as_ptr().cast_mut())
                .to_vec();
            list.push(null_mut());
            sd_json_variant_set_field_string(&raw mut v, c"a".as_ptr(), c"string-a".as_ptr());
            sd_json_variant_set_field_integer(&raw mut v, c"b".as_ptr(), -12345);
            sd_json_variant_set_field_unsigned(&raw mut v, c"c".as_ptr(), 12345);
            sd_json_variant_set_field_boolean(&raw mut v, c"d".as_ptr(), 0);
            sd_json_variant_set_field_strv(&raw mut v, c"e".as_ptr(), list.as_mut_ptr());
            let mut fields = [c"a", c"b", c"c", c"d", c"e"]
                .map(|s| s.as_ptr().cast_mut())
                .to_vec();
            fields.push(null_mut());
            sd_json_variant_filter(&raw mut v, fields.as_mut_ptr());
            sd_json_variant_merge_object(&raw mut v, v);
            sd_json_variant_append_array(&raw mut v, v);
            sd_json_variant_unref(v);
        }
    });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_c_varlink_idl() {
    Target::new("fuzz-varlink-idl").run(|data| {
        let text = c_string(data);
        let mut interface = null_mut();
        let mut again = null_mut();
        // SAFETY: what was returned is given back once.
        unsafe {
            if sd_varlink_idl_parse(text.as_ptr(), null_mut(), null_mut(), &raw mut interface) < 0 {
                return;
            }
            assert!(sd_varlink_idl_format(interface, &raw mut again) >= 0);
            libc::free(again.cast());
            sd_varlink_interface_free(interface);
        }
    });
}

unsafe extern "C" fn method(_: *mut sd_varlink, p: Ptr, _: i64, _: *mut c_void) -> c_int {
    let null_file = Null::new();
    // SAFETY: valid while the callback runs.
    unsafe { sd_json_variant_dump(p, 0, null_file.0, null()) };
    0
}

unsafe extern "C" fn reply(
    _: *mut sd_varlink,
    p: Ptr,
    _: *const c_char,
    _: i64,
    _: *mut c_void,
) -> c_int {
    let null_file = Null::new();
    // SAFETY: valid while the callback runs.
    unsafe { sd_json_variant_dump(p, 0, null_file.0, null()) };
    0
}

/// The other end: writes a bit at a time, so that it arrives in pieces, and reads whatever comes.
unsafe extern "C" fn peer(
    s: *mut sd_event_source,
    fd: c_int,
    revents: u32,
    userdata: *mut c_void,
) -> c_int {
    // SAFETY: what fuzz_c_varlink() gave to sd_event_add_io(), which outlives the event source.
    let data = unsafe { &mut *userdata.cast::<&[u8]>() };
    let gone = (libc::EPOLLHUP | libc::EPOLLERR) as u32;
    let mut eof = false;
    if revents & (libc::EPOLLOUT as u32 | gone) != 0 && !data.is_empty() {
        let n = data.len().min(143);
        // SAFETY: the slice is that long.
        let n = unsafe {
            libc::send(
                fd,
                data.as_ptr().cast(),
                n,
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        *data = if n < 0 { &[] } else { &data[n as usize..] };
    }
    if revents & libc::EPOLLIN as u32 != 0 {
        let mut c = [0u8; 137];
        // SAFETY: the array is that long.
        eof = unsafe { libc::recv(fd, c.as_mut_ptr().cast(), c.len(), libc::MSG_DONTWAIT) } <= 0;
    }
    if data.is_empty() {
        // SAFETY: the source that this was called for.
        unsafe {
            if eof || revents & gone != 0 {
                sd_event_source_set_enabled(s, 0);
            } else {
                sd_event_source_set_io_events(s, libc::EPOLLIN as u32);
            }
        }
    }
    0
}

unsafe extern "C" fn idle(s: *mut sd_event_source, _: *mut c_void) -> c_int {
    // SAFETY: the source that this was called for.
    unsafe { sd_event_exit(sd_event_source_get_event(s), 0) }
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_c_varlink() {
    const NAME: &CStr = c"io.test.DoSomething";
    const IDLE: i64 = 100;
    Target::new("fuzz-varlink").run(|data| {
        let (mut to_server, mut to_client) = (data, data);
        let (mut e, mut s, mut c) = (null_mut(), null_mut(), null_mut());
        let mut sources = [null_mut(); 3];
        let pair = || {
            let mut fds = [-1; 2];
            // SAFETY: the array has two elements.
            assert_eq!(
                unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
                0
            );
            fds
        };
        let (server_pair, client_pair) = (pair(), pair());
        let events = (libc::EPOLLIN | libc::EPOLLOUT) as u32;
        // SAFETY: the objects are given back at the end, the sources before what they work on.
        unsafe {
            assert!(sd_event_new(&raw mut e) >= 0);

            assert!(sd_varlink_server_new(&raw mut s, 0) >= 0);
            let info = [c"Vendor", c"Product", c"Version", c"URL"].map(CStr::as_ptr);
            assert!(sd_varlink_server_set_info(s, info[0], info[1], info[2], info[3]) >= 0);
            assert!(sd_varlink_server_attach_event(s, e, 0) >= 0);
            assert!(sd_varlink_server_add_connection(s, server_pair[0], null_mut()) >= 0);
            assert!(sd_varlink_server_bind_method(s, NAME.as_ptr(), Some(method)) >= 0);
            let userdata = (&raw mut to_server).cast();
            assert!(
                sd_event_add_io(
                    e,
                    &raw mut sources[0],
                    server_pair[1],
                    events,
                    Some(peer),
                    userdata
                ) >= 0
            );

            assert!(sd_varlink_connect_fd(&raw mut c, client_pair[0]) >= 0);
            assert!(sd_varlink_attach_event(c, e, 0) >= 0);
            assert!(sd_varlink_bind_reply(c, Some(reply)) >= 0);
            assert!(sd_varlink_invoke(c, NAME.as_ptr(), null_mut()) >= 0);
            let userdata = (&raw mut to_client).cast();
            assert!(
                sd_event_add_io(
                    e,
                    &raw mut sources[1],
                    client_pair[1],
                    events,
                    Some(peer),
                    userdata
                ) >= 0
            );

            assert!(sd_event_add_defer(e, &raw mut sources[2], Some(idle), null_mut()) >= 0);
            assert!(sd_event_source_set_priority(sources[2], IDLE) >= 0);
            assert!(sd_event_loop(e) >= 0);

            for source in sources {
                sd_event_source_unref(source);
            }
            sd_varlink_flush_close_unref(c);
            sd_varlink_server_unref(s);
            sd_event_unref(e);
            libc::close(server_pair[1]);
            libc::close(client_pair[1]);
        }
    });
}
