//! `bus-slot.c`

use std::ffi::{c_char, c_int, c_void};
use std::ptr;

use super::bus::{sd_bus_ref, sd_bus_unref};
use super::control::bus_remove_match_internal;
use super::matches::bus_match_remove;
use super::objects::{bus_node_gc, vtable_elements};
use super::types::*;
use super::util::*;

pub(super) unsafe fn bus_slot_allocate(
    bus: *mut sd_bus,
    floating: bool,
    type_: BusSlotType,
    userdata: *mut c_void,
) -> *mut sd_bus_slot {
    let slot = Box::into_raw(Box::new(sd_bus_slot {
        n_ref: 1,
        type_,
        floating,
        match_added: false,
        bus,
        userdata,
        destroy_callback: None,
        description: ptr::null_mut(),
        slots_next: ptr::null_mut(),
        slots_prev: ptr::null_mut(),
        callbacks_next: ptr::null_mut(),
        callbacks_prev: ptr::null_mut(),
        reply_callback: BusReplyCallback {
            callback: None,
            timeout_usec: 0,
            cookie: 0,
            seqnum: 0,
        },
        filter_callback: BusFilterCallback {
            callback: None,
            last_iteration: 0,
        },
        match_callback: BusMatchCallback {
            callback: None,
            install_callback: None,
            install_slot: ptr::null_mut(),
            last_iteration: 0,
            after: 0,
            match_string: ptr::null_mut(),
            match_node: ptr::null_mut(),
        },
        node_callback: BusNodeCallback::NONE,
    }));
    if !floating {
        sd_bus_ref(bus);
    }
    list_prepend!(slots_next, slots_prev, (*bus).slots, slot);
    slot
}

/// The list of its node that a slot is in.
unsafe fn list_of(slot: *mut sd_bus_slot) -> *mut *mut sd_bus_slot {
    let node = (*slot).node_callback.node;
    match (*slot).type_ {
        BusSlotType::NodeCallback => &raw mut (*node).callbacks,
        BusSlotType::NodeEnumerator => &raw mut (*node).enumerators,
        BusSlotType::NodeObjectManager => &raw mut (*node).object_managers,
        BusSlotType::NodeVtable => &raw mut (*node).vtables,
        _ => ptr::null_mut(),
    }
}

/// Puts the slot into the list that its type says.
pub(super) unsafe fn bus_slot_add_to_node(slot: *mut sd_bus_slot, node: *mut BusNode) {
    bus_slot_insert_after(slot, node, ptr::null_mut());
}

/// Likewise, behind another one, or to the front if that is NULL.
pub(super) unsafe fn bus_slot_insert_after(
    slot: *mut sd_bus_slot,
    node: *mut BusNode,
    after: *mut sd_bus_slot,
) {
    (*slot).node_callback.node = node;
    if after.is_null() {
        let list = list_of(slot);
        list_prepend!(callbacks_next, callbacks_prev, *list, slot);
        return;
    }
    let next = (*after).callbacks_next;
    (*slot).callbacks_prev = after;
    (*slot).callbacks_next = next;
    (*after).callbacks_next = slot;
    if !next.is_null() {
        (*next).callbacks_prev = slot;
    }
}

unsafe fn forget_vtable(slot: *mut sd_bus_slot) {
    let c = &raw mut (*slot).node_callback;
    let bus = (*slot).bus;
    if !(*c).node.is_null() && !(*c).interface.is_null() && !(*c).vtable.is_null() {
        for v in vtable_elements((*c).vtable) {
            let key = MemberKey {
                path: (*(*c).node).path,
                interface: (*c).interface,
                // In the same place for methods and properties.
                member: (*v).x.method.member,
            };
            match sd_bus_vtable::type_(v) {
                SD_BUS_VTABLE_METHOD => {
                    (*bus).vtable_methods.remove(&key);
                }
                SD_BUS_VTABLE_PROPERTY | SD_BUS_VTABLE_WRITABLE_PROPERTY => {
                    (*bus).vtable_properties.remove(&key);
                }
                _ => {}
            }
        }
    }
    replace(&raw mut (*c).interface, ptr::null_mut());
}

pub(super) unsafe fn bus_slot_disconnect(slot: *mut sd_bus_slot, unref: bool) {
    let bus = (*slot).bus;
    if bus.is_null() {
        return;
    }

    match (*slot).type_ {
        BusSlotType::ReplyCallback => {
            let c = &raw const (*slot).reply_callback;
            if (*c).cookie != 0 {
                (*bus).reply_callbacks.remove(&(*c).cookie);
                (*bus).reply_callbacks_order.remove(&(*c).seqnum);
            }
            if (*c).timeout_usec != 0 {
                (*bus)
                    .reply_callbacks_prioq
                    .remove(&((*c).timeout_usec, (*c).seqnum));
            }
        }

        BusSlotType::FilterCallback => {
            (*bus).filter_callbacks_modified = true;
            list_remove!(
                callbacks_next,
                callbacks_prev,
                (*bus).filter_callbacks,
                slot
            );
        }

        BusSlotType::MatchCallback => {
            let c = &raw mut (*slot).match_callback;
            if (*slot).match_added {
                bus_remove_match_internal(bus, (*c).match_string);
            }
            if !(*c).install_slot.is_null() {
                bus_slot_disconnect((*c).install_slot, true);
                (*c).install_slot = sd_bus_slot_unref((*c).install_slot);
            }
            (*bus).match_callbacks_modified = true;
            bus_match_remove(slot);
            replace(&raw mut (*c).match_string, ptr::null_mut());
        }

        BusSlotType::NodeCallback
        | BusSlotType::NodeEnumerator
        | BusSlotType::NodeObjectManager
        | BusSlotType::NodeVtable => {
            if (*slot).type_ == BusSlotType::NodeVtable {
                forget_vtable(slot);
            }
            let node = (*slot).node_callback.node;
            if !node.is_null() {
                let list = list_of(slot);
                list_remove!(callbacks_next, callbacks_prev, *list, slot);
                (*bus).nodes_modified = true;
                bus_node_gc(bus, node);
            }
        }

        BusSlotType::Invalid => {}
    }

    (*slot).type_ = BusSlotType::Invalid;
    (*slot).bus = ptr::null_mut();
    list_remove!(slots_next, slots_prev, (*bus).slots, slot);

    if !(*slot).floating {
        sd_bus_unref(bus);
    } else if unref {
        sd_bus_slot_unref(slot);
    }
}

unsafe fn bus_slot_free(slot: *mut sd_bus_slot) {
    bus_slot_disconnect(slot, false);
    if let Some(destroy) = (*slot).destroy_callback {
        destroy((*slot).userdata);
    }
    free((*slot).description);
    drop(Box::from_raw(slot));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_ref(slot: *mut sd_bus_slot) -> *mut sd_bus_slot {
    if !slot.is_null() {
        assert!((*slot).n_ref > 0, "a reference to a freed object");
        (*slot).n_ref += 1;
    }
    slot
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_unref(slot: *mut sd_bus_slot) -> *mut sd_bus_slot {
    if !slot.is_null() {
        assert!((*slot).n_ref > 0, "a reference to a freed object");
        (*slot).n_ref -= 1;
        if (*slot).n_ref == 0 {
            bus_slot_free(slot);
        }
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_get_bus(slot: *mut sd_bus_slot) -> *mut sd_bus {
    assert_return!(!slot.is_null(), ptr::null_mut());
    (*slot).bus
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_get_userdata(slot: *mut sd_bus_slot) -> *mut c_void {
    assert_return!(!slot.is_null(), ptr::null_mut());
    (*slot).userdata
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_set_userdata(
    slot: *mut sd_bus_slot,
    userdata: *mut c_void,
) -> *mut c_void {
    assert_return!(!slot.is_null(), ptr::null_mut());
    std::mem::replace(&mut (*slot).userdata, userdata)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_set_destroy_callback(
    slot: *mut sd_bus_slot,
    callback: sd_bus_destroy_t,
) -> c_int {
    assert_return!(!slot.is_null(), -EINVAL);
    (*slot).destroy_callback = callback;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_get_destroy_callback(
    slot: *mut sd_bus_slot,
    ret: *mut sd_bus_destroy_t,
) -> c_int {
    assert_return!(!slot.is_null(), -EINVAL);
    if !ret.is_null() {
        *ret = (*slot).destroy_callback;
    }
    (*slot).destroy_callback.is_some().into()
}

macro_rules! current {
    ($($name:ident $field:ident: $t:ty, $none:expr;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(slot: *mut sd_bus_slot) -> $t {
            assert_return!(!slot.is_null(), $none);
            assert_return!((*slot).type_ != BusSlotType::Invalid, $none);
            let bus = (*slot).bus;
            if (*bus).current_slot == slot { (*bus).$field } else { $none }
        }
    )*};
}

current! {
    sd_bus_slot_get_current_message current_message: *mut sd_bus_message, ptr::null_mut();
    sd_bus_slot_get_current_handler current_handler: sd_bus_message_handler_t, None;
    sd_bus_slot_get_current_userdata current_userdata: *mut c_void, ptr::null_mut();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_get_floating(slot: *mut sd_bus_slot) -> c_int {
    assert_return!(!slot.is_null(), -EINVAL);
    (*slot).floating.into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_set_floating(slot: *mut sd_bus_slot, b: c_int) -> c_int {
    assert_return!(!slot.is_null(), -EINVAL);
    if (*slot).floating == (b != 0) {
        return 0;
    }
    if (*slot).bus.is_null() {
        // A slot that was disconnected stays so.
        return -ESTALE;
    }
    (*slot).floating = b != 0;
    // Either the bus has a reference to the slot, or the slot one to the bus.
    if (*slot).floating {
        sd_bus_slot_ref(slot);
        sd_bus_unref((*slot).bus);
    } else {
        sd_bus_ref((*slot).bus);
        sd_bus_slot_unref(slot);
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_set_description(
    slot: *mut sd_bus_slot,
    description: *const c_char,
) -> c_int {
    assert_return!(!slot.is_null(), -EINVAL);
    free_and_strdup(&raw mut (*slot).description, description)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_slot_get_description(
    slot: *mut sd_bus_slot,
    ret: *mut *const c_char,
) -> c_int {
    assert_return!(!slot.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    if !(*slot).description.is_null() {
        *ret = (*slot).description;
    } else if (*slot).type_ == BusSlotType::MatchCallback {
        *ret = (*slot).match_callback.match_string;
    } else {
        return -ENXIO;
    }
    0
}
