//! `bus-track.c`

use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::ops::Bound;
use std::ptr;

use super::bus::{
    bus_origin_changed, bus_resolve, sd_bus_add_match_async, sd_bus_ref, sd_bus_unref,
};
use super::control::sd_bus_get_name_creds;
use super::error::{bus_error_message, sd_bus_error_get_errno};
use super::internal::service_name_is_valid;
use super::message::*;
use super::slot::sd_bus_slot_unref;
use super::types::*;
use super::util::*;
use sd_basic::{log_debug, log_debug_errno_field};

unsafe fn track_item_free(i: *mut BusTrackItem) {
    sd_bus_slot_unref((*i).slot);
    free((*i).name);
    drop(Box::from_raw(i));
}

unsafe fn get(track: *mut sd_bus_track, name: *const c_char) -> *mut BusTrackItem {
    let names = &(*track).names;
    names
        .get(std::ffi::CStr::from_ptr(name))
        .copied()
        .unwrap_or(ptr::null_mut())
}

/// Has the handler called soon, if nothing is tracked.
unsafe fn bus_track_add_to_queue(track: *mut sd_bus_track) {
    if (*track).in_queue
        || (*track).n_adding > 0
        || !(*track).names.is_empty()
        || (*track).handler.is_none()
        || !(*track).in_list
    {
        return;
    }
    list_prepend!(queue_next, queue_prev, (*(*track).bus).track_queue, track);
    (*track).in_queue = true;
}

unsafe fn bus_track_remove_from_queue(track: *mut sd_bus_track) {
    if !(*track).in_queue {
        return;
    }
    list_remove!(queue_next, queue_prev, (*(*track).bus).track_queue, track);
    (*track).in_queue = false;
}

/// However often it was added.
unsafe fn bus_track_remove_name_fully(track: *mut sd_bus_track, name: *const c_char) -> c_int {
    let i = (*track).names.remove(std::ffi::CStr::from_ptr(name));
    let Some(i) = i else {
        return 0;
    };
    // The name may be the one of the item.
    track_item_free(i);
    bus_track_add_to_queue(track);
    (*track).modified = true;
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_new(
    bus: *mut sd_bus,
    ret: *mut *mut sd_bus_track,
    handler: sd_bus_track_handler_t,
    userdata: *mut c_void,
) -> c_int {
    assert_return!(!bus.is_null(), -EINVAL);
    let bus = bus_resolve(bus);
    assert_return!(!bus.is_null(), -ENOPKG);
    assert_return!(!ret.is_null(), -EINVAL);
    // C forgets this one. It returns an object without a bus then, and crashes when that is freed.
    assert_return!(!bus_origin_changed(bus), -ECHILD);
    if !(*bus).bus_client {
        return -EINVAL;
    }
    let t = Box::into_raw(Box::new(sd_bus_track {
        n_ref: 1,
        n_adding: 0,
        bus: sd_bus_ref(bus),
        handler,
        userdata,
        names: BTreeMap::new(),
        queue_next: ptr::null_mut(),
        queue_prev: ptr::null_mut(),
        iterator: None,
        in_list: true,
        in_queue: false,
        modified: false,
        recursive: false,
        destroy_callback: None,
        tracks_next: ptr::null_mut(),
        tracks_prev: ptr::null_mut(),
    }));
    list_prepend!(tracks_next, tracks_prev, (*bus).tracks, t);
    bus_track_add_to_queue(t);
    *ret = t;
    0
}

unsafe fn forget_names(track: *mut sd_bus_track) {
    while let Some((_, i)) = (*track).names.pop_first() {
        track_item_free(i);
    }
}

unsafe fn track_free(track: *mut sd_bus_track) {
    if (*track).in_list {
        list_remove!(tracks_next, tracks_prev, (*(*track).bus).tracks, track);
    }
    bus_track_remove_from_queue(track);
    forget_names(track);
    sd_bus_unref((*track).bus);
    if let Some(destroy) = (*track).destroy_callback {
        destroy((*track).userdata);
    }
    drop(Box::from_raw(track));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_ref(track: *mut sd_bus_track) -> *mut sd_bus_track {
    if !track.is_null() {
        assert!((*track).n_ref > 0, "a reference to a freed object");
        (*track).n_ref += 1;
    }
    track
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_unref(track: *mut sd_bus_track) -> *mut sd_bus_track {
    if !track.is_null() {
        assert!((*track).n_ref > 0, "a reference to a freed object");
        (*track).n_ref -= 1;
        if (*track).n_ref == 0 {
            track_free(track);
        }
    }
    ptr::null_mut()
}

unsafe extern "C" fn on_name_owner_changed(
    message: *mut sd_bus_message,
    userdata: *mut c_void,
    _: *mut sd_bus_error,
) -> c_int {
    let item = userdata.cast::<BusTrackItem>();
    let mut name: *const c_char = ptr::null();
    let none = ptr::null_mut::<c_void>();
    if sd_bus_message_read(message, c"sss".as_ptr(), &raw mut name, none, none) >= 0 {
        bus_track_remove_name_fully((*item).track, name);
    }
    0
}

unsafe extern "C" fn name_owner_changed_install_callback(
    message: *mut sd_bus_message,
    userdata: *mut c_void,
    _: *mut sd_bus_error,
) -> c_int {
    let item = userdata.cast::<BusTrackItem>();
    let e = sd_bus_message_get_error(message);
    if !e.is_null() {
        let r = sd_bus_error_get_errno(e);
        log_debug_errno_field!(
            sd_basic::Errno::from_raw(r),
            "Failed to install match for tracking name '{}': {}",
            Na((*item).name),
            bus_error_message(e, r)
        );
        bus_track_remove_name_fully((*item).track, (*item).name);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_add_name(
    track: *mut sd_bus_track,
    name: *const c_char,
) -> c_int {
    assert_return!(!track.is_null(), -EINVAL);
    assert_return!(service_name_is_valid(name), -EINVAL);

    let i = get(track, name);
    if !i.is_null() {
        if (*track).recursive {
            // Clients may control how often this is called, so it is no assertion.
            let Some(n) = (*i).n_ref.checked_add(1) else {
                return -libc::EOVERFLOW;
            };
            (*i).n_ref = n;
        }
        bus_track_remove_from_queue(track);
        return 0;
    }

    let n = Box::into_raw(Box::new(BusTrackItem {
        n_ref: 1,
        track,
        name: strdup(name),
        slot: ptr::null_mut(),
    }));
    let rule = to_c(format!(
        "type='signal',sender='org.freedesktop.DBus',path='/org/freedesktop/DBus',\
         interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{}'",
        text(name)
    ));
    let rule = Owned::<c_char>(rule);

    // The handler must not be called while a name is being added.
    bus_track_remove_from_queue(track);
    let r = sd_bus_add_match_async(
        (*track).bus,
        &raw mut (*n).slot,
        rule.0,
        Some(on_name_owner_changed),
        Some(name_owner_changed_install_callback),
        n.cast(),
    );
    if r < 0 {
        bus_track_add_to_queue(track);
        track_item_free(n);
        return r;
    }
    (*track).names.insert(boxed(name), n);

    // Only now that nothing can be missed: is the name still there?
    (*track).n_adding += 1;
    let r = sd_bus_get_name_creds((*track).bus, name, 0, ptr::null_mut());
    (*track).n_adding -= 1;
    if r < 0 {
        (*track).names.remove(std::ffi::CStr::from_ptr(name));
        bus_track_add_to_queue(track);
        track_item_free(n);
        return r;
    }
    bus_track_remove_from_queue(track);
    (*track).modified = true;
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_remove_name(
    track: *mut sd_bus_track,
    name: *const c_char,
) -> c_int {
    assert_return!(!name.is_null(), -EINVAL);
    if track.is_null() {
        return 0;
    }
    let i = get(track, name);
    if i.is_null() {
        return 0;
    }
    if (*i).n_ref <= 1 {
        return bus_track_remove_name_fully(track, name);
    }
    (*i).n_ref -= 1;
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_count(track: *mut sd_bus_track) -> c_uint {
    if track.is_null() {
        return 0;
    }
    (*track).names.len() as c_uint
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_contains(
    track: *mut sd_bus_track,
    name: *const c_char,
) -> *const c_char {
    assert_return!(!name.is_null(), ptr::null());
    if track.is_null() || get(track, name).is_null() {
        ptr::null()
    } else {
        name
    }
}

/// The first name after the iterator.
unsafe fn advance(track: *mut sd_bus_track) -> *const c_char {
    let from = (*track).iterator.take();
    let from = from
        .as_deref()
        .map_or(Bound::Unbounded, Bound::Excluded::<&std::ffi::CStr>);
    let names = &(*track).names;
    let Some((name, item)) = names
        .range::<std::ffi::CStr, _>((from, Bound::Unbounded))
        .next()
    else {
        // From now on there is nothing, until somebody begins again.
        (*track).modified = true;
        return ptr::null();
    };
    (*track).iterator = Some(name.clone());
    (**item).name
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_first(track: *mut sd_bus_track) -> *const c_char {
    if track.is_null() {
        return ptr::null();
    }
    (*track).modified = false;
    (*track).iterator = None;
    advance(track)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_next(track: *mut sd_bus_track) -> *const c_char {
    if track.is_null() || (*track).modified {
        return ptr::null();
    }
    advance(track)
}

/// Who sent the message, if it came over the bus of the track.
unsafe fn sender_of(track: *mut sd_bus_track, m: *mut sd_bus_message) -> *const c_char {
    if sd_bus_message_get_bus(m) == (*track).bus {
        sd_bus_message_get_sender(m)
    } else {
        ptr::null()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_add_sender(
    track: *mut sd_bus_track,
    m: *mut sd_bus_message,
) -> c_int {
    assert_return!(!track.is_null(), -EINVAL);
    assert_return!(!m.is_null(), -EINVAL);
    let sender = sender_of(track, m);
    if sender.is_null() {
        return -EINVAL;
    }
    sd_bus_track_add_name(track, sender)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_remove_sender(
    track: *mut sd_bus_track,
    m: *mut sd_bus_message,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    if track.is_null() {
        return 0;
    }
    let sender = sender_of(track, m);
    if sender.is_null() {
        return -EINVAL;
    }
    sd_bus_track_remove_name(track, sender)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_count_sender(
    track: *mut sd_bus_track,
    m: *mut sd_bus_message,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    if track.is_null() {
        return 0;
    }
    let sender = sender_of(track, m);
    if sender.is_null() {
        return -EINVAL;
    }
    sd_bus_track_count_name(track, sender)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_count_name(
    track: *mut sd_bus_track,
    name: *const c_char,
) -> c_int {
    assert_return!(service_name_is_valid(name), -EINVAL);
    if track.is_null() {
        return 0;
    }
    let i = get(track, name);
    if i.is_null() { 0 } else { (*i).n_ref as c_int }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_get_bus(track: *mut sd_bus_track) -> *mut sd_bus {
    assert_return!(!track.is_null(), ptr::null_mut());
    (*track).bus
}

pub(super) unsafe fn bus_track_dispatch(track: *mut sd_bus_track) {
    bus_track_remove_from_queue(track);
    let Some(handler) = (*track).handler else {
        return;
    };
    sd_bus_track_ref(track);
    let r = handler(track, (*track).userdata);
    if r < 0 {
        log_debug!(
            "Failed to process track handler: {}",
            sd_basic::errno::errno_to_string(-r)
        );
    } else if r == 0 {
        bus_track_add_to_queue(track);
    }
    sd_bus_track_unref(track);
}

/// The bus was closed, so nothing that is tracked is there any more.
pub(super) unsafe fn bus_track_close(track: *mut sd_bus_track) {
    if !(*track).in_list {
        return;
    }
    list_remove!(tracks_next, tracks_prev, (*(*track).bus).tracks, track);
    (*track).in_list = false;
    if (*track).names.is_empty() {
        return;
    }
    forget_names(track);
    if (*track).handler.is_some() {
        bus_track_dispatch(track);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_get_userdata(track: *mut sd_bus_track) -> *mut c_void {
    assert_return!(!track.is_null(), ptr::null_mut());
    (*track).userdata
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_set_userdata(
    track: *mut sd_bus_track,
    userdata: *mut c_void,
) -> *mut c_void {
    assert_return!(!track.is_null(), ptr::null_mut());
    std::mem::replace(&mut (*track).userdata, userdata)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_set_destroy_callback(
    track: *mut sd_bus_track,
    callback: sd_bus_destroy_t,
) -> c_int {
    assert_return!(!track.is_null(), -EINVAL);
    (*track).destroy_callback = callback;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_get_destroy_callback(
    track: *mut sd_bus_track,
    ret: *mut sd_bus_destroy_t,
) -> c_int {
    assert_return!(!track.is_null(), -EINVAL);
    if !ret.is_null() {
        *ret = (*track).destroy_callback;
    }
    (*track).destroy_callback.is_some().into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_set_recursive(track: *mut sd_bus_track, b: c_int) -> c_int {
    assert_return!(!track.is_null(), -EINVAL);
    if (*track).recursive == (b != 0) {
        return 0;
    }
    if !(*track).names.is_empty() {
        return -EBUSY;
    }
    (*track).recursive = b != 0;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_track_get_recursive(track: *mut sd_bus_track) -> c_int {
    assert_return!(!track.is_null(), -EINVAL);
    (*track).recursive.into()
}
