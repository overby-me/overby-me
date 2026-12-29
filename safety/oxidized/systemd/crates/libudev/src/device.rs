use std::ffi::{CStr, c_char, c_int, c_ulonglong};
use std::ptr;

use sd_basic::Errno;
use systemd_c::sd_device::{
    device_action_to_string, device_get_devlinks_generation, device_get_properties_generation,
    device_get_tags_generation, device_new_from_strv, sd_device, sd_device_get_action,
    sd_device_get_current_tag_first, sd_device_get_current_tag_next, sd_device_get_devlink_first,
    sd_device_get_devlink_next, sd_device_get_devname, sd_device_get_devnum, sd_device_get_devpath,
    sd_device_get_devtype, sd_device_get_driver, sd_device_get_is_initialized,
    sd_device_get_parent, sd_device_get_parent_with_subsystem_devtype,
    sd_device_get_property_first, sd_device_get_property_next, sd_device_get_property_value,
    sd_device_get_seqnum, sd_device_get_subsystem, sd_device_get_sysattr_first,
    sd_device_get_sysattr_next, sd_device_get_sysattr_value, sd_device_get_sysname,
    sd_device_get_sysnum, sd_device_get_syspath, sd_device_get_tag_first, sd_device_get_tag_next,
    sd_device_get_usec_since_initialized, sd_device_has_current_tag, sd_device_has_tag,
    sd_device_new_from_device_id, sd_device_new_from_devnum, sd_device_new_from_subsystem_sysname,
    sd_device_new_from_syspath, sd_device_ref, sd_device_set_sysattr_value, sd_device_unref,
};

use crate::list::{udev_list, udev_list_entry};
use crate::{failed, no, udev};

const ENOENT: c_int = -(Errno::ENOENT as c_int);
const EINVAL: c_int = -(Errno::EINVAL as c_int);

/// A copy of something of the device, for programs, as of a generation of it.
struct List {
    list: Box<udev_list>,
    /// `None` until somebody asked.
    generation: Option<u64>,
}

impl List {
    fn new() -> Self {
        Self {
            list: udev_list::new(true),
            generation: None,
        }
    }
}

pub struct udev_device {
    udev: *mut udev,
    pub(crate) device: *mut sd_device,
    n_ref: u32,

    parent: *mut Self,
    parent_set: bool,
    parent_errno: c_int,

    properties: List,
    all_tags: List,
    current_tags: List,
    devlinks: List,
    sysattrs: List,
}

impl Drop for udev_device {
    fn drop(&mut self) {
        // SAFETY: references of our own, or NULL.
        unsafe {
            sd_device_unref(self.device);
            udev_device_unref(self.parent);
        }
    }
}

ref_unref!(udev_device, udev_device_ref, udev_device_unref);

/// Takes over the reference to `device`.
pub fn udev_device_new(udev: *mut udev, device: *mut sd_device) -> *mut udev_device {
    Box::into_raw(Box::new(udev_device {
        udev,
        device,
        n_ref: 1,
        parent: ptr::null_mut(),
        parent_set: false,
        parent_errno: 0,
        properties: List::new(),
        all_tags: List::new(),
        current_tags: List::new(),
        devlinks: List::new(),
        sysattrs: List::new(),
    }))
}

// Creation

macro_rules! new_from {
    ($($name:ident: $new:ident($($arg:ident: $t:ty),*);)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(udev: *mut udev, $($arg: $t),*) -> *mut udev_device {
            let mut device = ptr::null_mut();
            // SAFETY: the same arguments, and a place for the result.
            let r = unsafe { $new(&raw mut device, $($arg),*) };
            if r < 0 {
                return failed(r);
            }
            udev_device_new(udev, device)
        }
    )*};
}

new_from! {
    udev_device_new_from_syspath: sd_device_new_from_syspath(syspath: *const c_char);
    udev_device_new_from_devnum: sd_device_new_from_devnum(type_: c_char, devnum: libc::dev_t);
    udev_device_new_from_device_id: sd_device_new_from_device_id(id: *const c_char);
    udev_device_new_from_subsystem_sysname:
        sd_device_new_from_subsystem_sysname(subsystem: *const c_char, sysname: *const c_char);
}

unsafe extern "C" {
    static environ: *const *const c_char;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_new_from_environment(udev: *mut udev) -> *mut udev_device {
    let mut variables = Vec::new();
    // SAFETY: NULL, or a list of C strings that ends with NULL. The caller sees to it that nobody changes it in the meantime.
    unsafe {
        let mut p = environ;
        while !p.is_null() && !(*p).is_null() {
            variables.push(CStr::from_ptr(*p).to_bytes());
            p = p.add(1);
        }
    }
    match device_new_from_strv(&variables) {
        Ok(device) => udev_device_new(udev, device),
        Err(e) => no(e),
    }
}

// Relatives

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_parent(udev_device: *mut udev_device) -> *mut udev_device {
    assert_return_errno!(!udev_device.is_null(), ptr::null_mut());
    // SAFETY: a device.
    unsafe {
        let d = &mut *udev_device;
        if !d.parent_set {
            d.parent_set = true;
            let mut parent = ptr::null_mut();
            let r = sd_device_get_parent(d.device, &raw mut parent);
            if r < 0 {
                d.parent_errno = -r;
            } else {
                d.parent = udev_device_new(d.udev, sd_device_ref(parent));
            }
        }
        if d.parent.is_null() {
            return failed(-d.parent_errno);
        }
        d.parent
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_parent_with_subsystem_devtype(
    udev_device: *mut udev_device,
    subsystem: *const c_char,
    devtype: *const c_char,
) -> *mut udev_device {
    assert_return_errno!(!udev_device.is_null(), ptr::null_mut());
    // SAFETY: a device, and C strings or NULL.
    unsafe {
        let mut parent = ptr::null_mut();
        let r = sd_device_get_parent_with_subsystem_devtype(
            (*udev_device).device,
            subsystem,
            devtype,
            &raw mut parent,
        );
        if r < 0 {
            return failed(r);
        }
        // The object of ours that belongs to it.
        let mut p = udev_device_get_parent(udev_device);
        while !p.is_null() && (*p).device != parent {
            p = udev_device_get_parent(p);
        }
        if p.is_null() { no(Errno::ENOENT) } else { p }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_udev(udev_device: *mut udev_device) -> *mut udev {
    assert_return_errno!(!udev_device.is_null(), ptr::null_mut());
    // SAFETY: a device.
    unsafe { (*udev_device).udev }
}

// Texts

macro_rules! texts {
    // With a second name `errno` stays as it is if there is no such text.
    ($($name:ident: $get:ident $(, $absent:ident)?;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(udev_device: *mut udev_device) -> *const c_char {
            assert_return_errno!(!udev_device.is_null(), ptr::null());
            let mut text = ptr::null();
            // SAFETY: a device, and a place for the result.
            let r = unsafe { $get((*udev_device).device, &raw mut text) };
            $(if r == $absent {
                return ptr::null();
            })?
            if r < 0 {
                return failed(r);
            }
            text
        }
    )*};
}

texts! {
    udev_device_get_driver: sd_device_get_driver;
    udev_device_get_devtype: sd_device_get_devtype, ENOENT;
    udev_device_get_subsystem: sd_device_get_subsystem;
    udev_device_get_devpath: sd_device_get_devpath;
    udev_device_get_syspath: sd_device_get_syspath;
    udev_device_get_sysname: sd_device_get_sysname;
    udev_device_get_sysnum: sd_device_get_sysnum, ENOENT;
    udev_device_get_devnode: sd_device_get_devname;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_property_value(
    udev_device: *mut udev_device,
    key: *const c_char,
) -> *const c_char {
    assert_return_errno!(!udev_device.is_null() && !key.is_null(), ptr::null());
    let mut value = ptr::null();
    // SAFETY: a device, a C string, and a place for the result.
    let r = unsafe { sd_device_get_property_value((*udev_device).device, key, &raw mut value) };
    if r < 0 {
        return failed(r);
    }
    value
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_sysattr_value(
    udev_device: *mut udev_device,
    sysattr: *const c_char,
) -> *const c_char {
    assert_return_errno!(!udev_device.is_null(), ptr::null());
    let mut value = ptr::null();
    // SAFETY: a device, a C string or NULL, and a place for the result.
    let r = unsafe { sd_device_get_sysattr_value((*udev_device).device, sysattr, &raw mut value) };
    if r < 0 {
        return failed(r);
    }
    value
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_action(udev_device: *mut udev_device) -> *const c_char {
    assert_return_errno!(!udev_device.is_null(), ptr::null());
    let mut action = 0;
    // SAFETY: a device, and a place for the result.
    if unsafe { sd_device_get_action((*udev_device).device, &raw mut action) } < 0 {
        return ptr::null();
    }
    device_action_to_string(action)
}

// Numbers

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_seqnum(udev_device: *mut udev_device) -> c_ulonglong {
    assert_return_errno!(!udev_device.is_null(), 0);
    let mut seqnum = 0;
    // SAFETY: a device, and a place for the result, which stays 0 if there is none.
    unsafe { sd_device_get_seqnum((*udev_device).device, &raw mut seqnum) };
    seqnum
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_devnum(udev_device: *mut udev_device) -> libc::dev_t {
    assert_return_errno!(!udev_device.is_null(), 0);
    let mut devnum = 0;
    // SAFETY: a device, and a place for the result, which stays 0 if there is none.
    let r = unsafe { sd_device_get_devnum((*udev_device).device, &raw mut devnum) };
    if r < 0 && r != ENOENT {
        Errno::from_raw(-r).set();
    }
    devnum
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_usec_since_initialized(
    udev_device: *mut udev_device,
) -> c_ulonglong {
    // The error is a very large number, as in C.
    assert_return!(
        !udev_device.is_null(),
        c_ulonglong::MAX - (Errno::EINVAL as c_ulonglong - 1)
    );
    let mut ts = 0;
    // SAFETY: a device, and a place for the result, which stays 0 if there is none.
    let r = unsafe { sd_device_get_usec_since_initialized((*udev_device).device, &raw mut ts) };
    if r < 0 {
        Errno::from_raw(-r).set();
    }
    ts
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_is_initialized(udev_device: *mut udev_device) -> c_int {
    assert_return!(!udev_device.is_null(), EINVAL);
    // SAFETY: a device.
    let r = unsafe { sd_device_get_is_initialized((*udev_device).device) };
    if r < 0 {
        Errno::from_raw(-r).set();
        return 0;
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_has_tag(
    udev_device: *mut udev_device,
    tag: *const c_char,
) -> c_int {
    assert_return!(!udev_device.is_null(), 0);
    // SAFETY: a device, and a C string or NULL.
    (unsafe { sd_device_has_tag((*udev_device).device, tag) } > 0).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_has_current_tag(
    udev_device: *mut udev_device,
    tag: *const c_char,
) -> c_int {
    assert_return!(!udev_device.is_null(), 0);
    // SAFETY: a device, and a C string or NULL.
    (unsafe { sd_device_has_current_tag((*udev_device).device, tag) } > 0).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_set_sysattr_value(
    udev_device: *mut udev_device,
    sysattr: *const c_char,
    value: *const c_char,
) -> c_int {
    assert_return!(!udev_device.is_null(), EINVAL);
    // SAFETY: a device, and C strings or NULL.
    unsafe { sd_device_set_sysattr_value((*udev_device).device, sysattr, value) }.min(0)
}

// Lists

macro_rules! lists {
    ($($name:ident: $list:ident, $first:ident $next:ident, $generation:expr;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(udev_device: *mut udev_device) -> *mut udev_list_entry {
            assert_return_errno!(!udev_device.is_null(), ptr::null_mut());
            // SAFETY: a device, and what it returns are C strings.
            unsafe {
                let List { list, generation } = &mut (*udev_device).$list;
                let device = (*udev_device).device;
                if *generation != Some($generation(device)) {
                    list.cleanup();
                    let mut name = $first(device);
                    while !name.is_null() {
                        list.add(CStr::from_ptr(name), None);
                        name = $next(device);
                    }
                    // What was asked for may just have been read.
                    *generation = Some($generation(device));
                }
                list.first()
            }
        }
    )*};
}

/// Attributes are looked up once.
unsafe fn no_generation(_device: *const sd_device) -> u64 {
    0
}

lists! {
    udev_device_get_devlinks_list_entry:
        devlinks, sd_device_get_devlink_first sd_device_get_devlink_next, device_get_devlinks_generation;
    udev_device_get_tags_list_entry:
        all_tags, sd_device_get_tag_first sd_device_get_tag_next, device_get_tags_generation;
    udev_device_get_current_tags_list_entry:
        current_tags, sd_device_get_current_tag_first sd_device_get_current_tag_next, device_get_tags_generation;
    udev_device_get_sysattr_list_entry:
        sysattrs, sd_device_get_sysattr_first sd_device_get_sysattr_next, no_generation;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_device_get_properties_list_entry(
    udev_device: *mut udev_device,
) -> *mut udev_list_entry {
    assert_return_errno!(!udev_device.is_null(), ptr::null_mut());
    // SAFETY: a device, and what it returns are C strings.
    unsafe {
        let List { list, generation } = &mut (*udev_device).properties;
        let device = (*udev_device).device;
        if *generation != Some(device_get_properties_generation(device)) {
            list.cleanup();
            let mut value = ptr::null();
            let mut key = sd_device_get_property_first(device, &raw mut value);
            while !key.is_null() {
                list.add(CStr::from_ptr(key), Some(CStr::from_ptr(value)));
                key = sd_device_get_property_next(device, &raw mut value);
            }
            *generation = Some(device_get_properties_generation(device));
        }
        list.first()
    }
}
