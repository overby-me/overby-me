//! `sd-device.h`

mod enumerator;
mod monitor;

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int};
use std::os::fd::IntoRawFd;
use std::ptr;

// The struct below has the name of the crate.
use ::sd_device::{Device, DeviceAction};
use indexmap::IndexMap;
use nix::fcntl::OFlag;
use sd_basic::path_util::path_simplify;
use sd_basic::string_util::NEWLINE;
use sd_basic::{Errno, Result, log_debug_errno};

use crate::ffi::{Formatted, IntoC, assert_return, neg, put, ref_unref, text};
use crate::sd_id128::sd_id128_t;

pub use enumerator::*;
pub use monitor::*;

/// A list whose texts were handed out, as of a generation of the device's list, and the position of `..._next()` in it.
#[derive(Default)]
struct TextList {
    texts: Vec<CString>,
    generation: u64,
    position: usize,
    position_generation: u64,
}

impl TextList {
    /// Texts that are still in the list stay where they are.
    fn update(&mut self, generation: u64, get: impl FnOnce() -> Vec<String>) {
        if self.generation == generation {
            return;
        }
        let mut old: HashMap<Vec<u8>, CString> = std::mem::take(&mut self.texts)
            .into_iter()
            .map(|t| (t.to_bytes().to_vec(), t))
            .collect();
        self.texts = get()
            .into_iter()
            .map(|t| old.remove(t.as_bytes()).unwrap_or_else(|| cstring(t)))
            .collect();
        self.generation = generation;
    }

    fn at_position(&self) -> *const c_char {
        self.texts
            .get(self.position)
            .map_or(ptr::null(), |t| t.as_ptr())
    }

    fn first(&mut self) -> *const c_char {
        self.position = 0;
        self.position_generation = self.generation;
        self.at_position()
    }

    fn next(&mut self) -> *const c_char {
        if self.position_generation != self.generation {
            return ptr::null();
        }
        self.position = self.position.saturating_add(1);
        self.at_position()
    }
}

/// An attribute as it is, with a NUL byte after it, and as text.
struct SysattrTexts {
    value: Vec<u8>,
    stripped: CString,
}

struct Property {
    key: CString,
    value: CString,
}

/// A [`Device`], and all that C code has a pointer to. C may keep such a pointer until the device is freed or what it points to is
/// replaced, so nothing here goes away before that.
pub struct sd_device {
    n_ref: u32,
    device: Device,

    // These do not change any more once they were read.
    syspath: CString,
    sysname: Option<CString>,
    subsystem: Option<CString>,
    driver_subsystem: Option<CString>,
    devtype: Option<CString>,
    driver: Option<CString>,
    devname: Option<CString>,
    device_id: Option<CString>,

    sysattr_values: HashMap<String, SysattrTexts>,
    sysattrs: Option<TextList>,

    properties: IndexMap<String, Property>,
    properties_generation: u64,
    properties_position: usize,
    properties_position_generation: u64,

    all_tags: TextList,
    current_tags: TextList,
    devlinks: TextList,

    parent: *mut Self,
    children: Vec<(CString, *mut Self)>,
    children_position: usize,
}

impl Drop for sd_device {
    fn drop(&mut self) {
        // SAFETY: NULL, or a reference of our own.
        unsafe {
            sd_device_unref(self.parent);
            for (_, child) in &self.children {
                sd_device_unref(*child);
            }
        }
    }
}

ref_unref!(sd_device, sd_device_ref, sd_device_unref);

/// Text of a device never contains a NUL byte, as it was read from C strings.
fn cstring(text: impl Into<Vec<u8>>) -> CString {
    let mut text = text.into();
    text.truncate(text.iter().position(|b| *b == 0).unwrap_or(text.len()));
    CString::new(text).unwrap_or_default()
}

/// The caller has the only reference.
fn wrap(device: Device) -> *mut sd_device {
    Box::into_raw(Box::new(sd_device {
        n_ref: 1,
        syspath: cstring(device.syspath()),
        device,
        sysname: None,
        subsystem: None,
        driver_subsystem: None,
        devtype: None,
        driver: None,
        devname: None,
        device_id: None,
        sysattr_values: HashMap::new(),
        sysattrs: None,
        properties: IndexMap::new(),
        properties_generation: 0,
        properties_position: 0,
        properties_position_generation: 0,
        all_tags: TextList::default(),
        current_tags: TextList::default(),
        devlinks: TextList::default(),
        parent: ptr::null_mut(),
        children: Vec::new(),
        children_position: 0,
    }))
}

impl sd_device {
    /// Reads the database unless that was done before.
    fn read_db(&self) {
        let _ = self.device.read_db_internal(false);
    }

    fn all_tags(&mut self) -> &mut TextList {
        self.read_db();
        let generation = self.device.tags_generation();
        self.all_tags.update(generation, || self.device.tags());
        &mut self.all_tags
    }

    fn current_tags(&mut self) -> &mut TextList {
        self.read_db();
        let generation = self.device.tags_generation();
        self.current_tags
            .update(generation, || self.device.current_tags());
        &mut self.current_tags
    }

    fn devlinks(&mut self) -> &mut TextList {
        self.read_db();
        let generation = self.device.devlinks_generation();
        self.devlinks.update(generation, || self.device.devlinks());
        &mut self.devlinks
    }

    fn properties(&mut self) -> Result<&IndexMap<String, Property>> {
        self.device.properties_prepare()?;
        let generation = self.device.properties_generation();
        if self.properties_generation != generation {
            let mut old = std::mem::take(&mut self.properties);
            for (key, value) in self.device.properties() {
                let same = old
                    .swap_remove(&key)
                    .filter(|p| p.value.to_bytes() == value.as_bytes());
                let property = same.unwrap_or_else(|| Property {
                    key: cstring(key.as_str()),
                    value: cstring(value),
                });
                self.properties.insert(key, property);
            }
            self.properties_generation = generation;
        }
        Ok(&self.properties)
    }

    /// # Safety
    ///
    /// `ret_value` is NULL or valid for writes.
    unsafe fn property_at_position(&self, ret_value: *mut *const c_char) -> *const c_char {
        let property = self.properties.get_index(self.properties_position);
        let (key, value) = property.map_or((ptr::null(), ptr::null()), |(_, p)| {
            (p.key.as_ptr(), p.value.as_ptr())
        });
        // SAFETY: see above.
        unsafe { put(ret_value, value) };
        key
    }

    fn sysattr(&mut self, name: &str) -> Result<&SysattrTexts> {
        let value = self.device.sysattr_value_with_size(name)?;
        let key = path_simplify(name);
        if self
            .sysattr_values
            .get(&key)
            .is_none_or(|t| t.value[..t.value.len() - 1] != value[..])
        {
            let end = value.iter().position(|b| *b == 0).unwrap_or(value.len());
            let newlines = value[..end]
                .iter()
                .rev()
                .take_while(|b| NEWLINE.as_bytes().contains(b))
                .count();
            let stripped = cstring(&value[..end - newlines]);
            let value = value.into_iter().chain([0]).collect();
            self.sysattr_values
                .insert(key.clone(), SysattrTexts { value, stripped });
        }
        self.sysattr_values.get(&key).ok_or(Errno::ENOENT)
    }

    fn parent(&mut self) -> Result<*mut Self> {
        if self.parent.is_null() {
            self.parent = wrap(self.device.parent()?);
        }
        Ok(self.parent)
    }

    /// # Safety
    ///
    /// `ret_suffix` is NULL or valid for writes.
    unsafe fn child_at_position(&self, ret_suffix: *mut *const c_char) -> *mut Self {
        let child = self.children.get(self.children_position);
        let (suffix, child) = child.map_or((ptr::null(), ptr::null_mut()), |(suffix, child)| {
            (suffix.as_ptr(), *child)
        });
        // SAFETY: see above.
        unsafe { put(ret_suffix, suffix) };
        child
    }
}

/// Text that is read once and then stays. NULL if there is none is never stored: the error comes again.
fn keep(slot: &mut Option<CString>, get: impl FnOnce() -> Result<String>) -> Result<*const c_char> {
    if slot.is_none() {
        *slot = Some(cstring(get()?));
    }
    Ok(slot.as_ref().map_or(ptr::null(), |t| t.as_ptr()))
}

// What only libudev uses, which is linked to these in upstream as well.

pub fn device_new_from_strv(strv: &[&[u8]]) -> Result<*mut sd_device> {
    Device::new_from_strv(strv).map(wrap)
}

/// # Safety
///
/// `device` is a device.
pub unsafe fn device_get_properties_generation(device: *const sd_device) -> u64 {
    // SAFETY: see above.
    unsafe { (*device).device.properties_generation() }
}

/// # Safety
///
/// `device` is a device.
pub unsafe fn device_get_tags_generation(device: *const sd_device) -> u64 {
    // SAFETY: see above.
    unsafe { (*device).device.tags_generation() }
}

/// # Safety
///
/// `device` is a device.
pub unsafe fn device_get_devlinks_generation(device: *const sd_device) -> u64 {
    // SAFETY: see above.
    unsafe { (*device).device.devlinks_generation() }
}

// Creation

/// # Safety
///
/// `ret` is valid for writes.
unsafe fn put_new(ret: *mut *mut sd_device, device: Result<Device>) -> c_int {
    // SAFETY: see above.
    device
        .map(|device| unsafe { ret.write(wrap(device)) })
        .into_c()
}

macro_rules! new_from_text {
    ($($name:ident: $new:expr;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(ret: *mut *mut sd_device, from: *const c_char) -> c_int {
            assert_return!(!ret.is_null(), neg(Errno::EINVAL));
            assert_return!(!from.is_null(), neg(Errno::EINVAL));
            // SAFETY: a C string, and a place for the result.
            unsafe { put_new(ret, $new(&text(from))) }
        }
    )*};
}

new_from_text! {
    sd_device_new_from_syspath: Device::new_from_syspath;
    sd_device_new_from_device_id: Device::new_from_device_id;
    sd_device_new_from_devname: Device::new_from_devname;
    sd_device_new_from_path: Device::new_from_path;
    sd_device_new_from_ifname: Device::new_from_ifname;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_new_from_devnum(
    ret: *mut *mut sd_device,
    type_: c_char,
    devnum: libc::dev_t,
) -> c_int {
    let type_ = char::from(type_.cast_unsigned());
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_return!(matches!(type_, 'b' | 'c'), neg(Errno::EINVAL));
    // SAFETY: a place for the result.
    unsafe { put_new(ret, Device::new_from_devnum(type_, devnum)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_new_from_ifindex(
    ret: *mut *mut sd_device,
    ifindex: c_int,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_return!(ifindex > 0, neg(Errno::EINVAL));
    // SAFETY: a place for the result.
    unsafe { put_new(ret, Device::new_from_ifindex(ifindex)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_new_from_subsystem_sysname(
    ret: *mut *mut sd_device,
    subsystem: *const c_char,
    sysname: *const c_char,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_return!(!subsystem.is_null(), neg(Errno::EINVAL));
    assert_return!(!sysname.is_null(), neg(Errno::EINVAL));
    // SAFETY: C strings, and a place for the result.
    unsafe {
        put_new(
            ret,
            Device::new_from_subsystem_sysname(&text(subsystem), &text(sysname)),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_new_from_stat_rdev(
    ret: *mut *mut sd_device,
    st: *const libc::stat,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_return!(!st.is_null(), neg(Errno::EINVAL));
    // SAFETY: what stat() has written, and a place for the result.
    unsafe {
        put_new(
            ret,
            Device::new_from_mode_and_devnum((*st).st_mode, (*st).st_rdev),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_new_child(
    ret: *mut *mut sd_device,
    device: *mut sd_device,
    suffix: *const c_char,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    assert_return!(!suffix.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device, a C string, and a place for the result.
    unsafe {
        let new = match (*device).device.new_child(&text(suffix)) {
            Ok(new) => new,
            Err(e) => return neg(e),
        };
        // If it is one of those that were enumerated the caller gets that very object.
        let known = (*device)
            .children
            .iter()
            .find(|(_, child)| (**child).device.as_ptr() == new.as_ptr());
        ret.write(known.map_or_else(|| wrap(new), |(_, child)| sd_device_ref(*child)));
    }
    0
}

// Relatives

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_child_first(
    device: *mut sd_device,
    ret_suffix: *mut *const c_char,
) -> *mut sd_device {
    assert!(!device.is_null(), "a device");
    // SAFETY: a device, and a place for the result or NULL.
    unsafe {
        let d = &mut *device;
        if d.children.is_empty() {
            match d.device.children() {
                Ok(children) => {
                    d.children = children
                        .into_iter()
                        .map(|(suffix, child)| (cstring(suffix), wrap(child)))
                        .collect();
                }
                Err(e) => {
                    log_debug_errno!(e, "sd-device: failed to enumerate child devices");
                    put(ret_suffix, ptr::null());
                    return ptr::null_mut();
                }
            }
        }
        d.children_position = 0;
        d.child_at_position(ret_suffix)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_child_next(
    device: *mut sd_device,
    ret_suffix: *mut *const c_char,
) -> *mut sd_device {
    assert!(!device.is_null(), "a device");
    // SAFETY: a device, and a place for the result or NULL.
    unsafe {
        let d = &mut *device;
        d.children_position = d.children_position.saturating_add(1);
        d.child_at_position(ret_suffix)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_parent(
    device: *mut sd_device,
    ret: *mut *mut sd_device,
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device, and a place for the result or NULL.
    unsafe { (*device).parent().map(|parent| put(ret, parent)) }.into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_parent_with_subsystem_devtype(
    device: *mut sd_device,
    subsystem: *const c_char,
    devtype: *const c_char,
    ret: *mut *mut sd_device,
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    assert_return!(!subsystem.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device, whose parents live as long as it does, C strings of which only the second may be NULL, and a place for the
    // result or NULL.
    unsafe {
        let subsystem = text(subsystem);
        let devtype = (!devtype.is_null()).then(|| text(devtype));
        let find = || {
            let mut device = device;
            loop {
                device = (*device).parent()?;
                if (*device)
                    .device
                    .is_subsystem_devtype(Some(&subsystem), devtype.as_deref())?
                {
                    return Ok(device);
                }
            }
        };
        find().map(|parent| put(ret, parent)).into_c()
    }
}

// What the kernel says

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_syspath(
    device: *mut sd_device,
    ret: *mut *const c_char,
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device, and a place for the result or NULL.
    unsafe { put(ret, (*device).syspath.as_ptr()) };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_devpath(
    device: *mut sd_device,
    ret: *mut *const c_char,
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device, whose path starts with /sys, and a place for the result or NULL.
    unsafe { put(ret, (*device).syspath.as_ptr().add("/sys".len())) };
    0
}

macro_rules! texts {
    ($($name:ident: $what:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(device: *mut sd_device, ret: *mut *const c_char) -> c_int {
            assert_return!(!device.is_null(), neg(Errno::EINVAL));
            // SAFETY: a device, and a place for the result or NULL.
            unsafe {
                let d = &mut *device;
                keep(&mut d.$what, || d.device.$what()).map(|t| put(ret, t)).into_c()
            }
        }
    )*};
}

texts! {
    sd_device_get_subsystem: subsystem;
    sd_device_get_driver_subsystem: driver_subsystem;
    sd_device_get_devtype: devtype;
    sd_device_get_driver: driver;
    sd_device_get_devname: devname;
    sd_device_get_sysname: sysname;
    sd_device_get_device_id: device_id;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_sysnum(
    device: *mut sd_device,
    ret: *mut *const c_char,
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device, and a place for the result or NULL. The number is the end of the name.
    unsafe {
        let d = &mut *device;
        keep(&mut d.sysname, || d.device.sysname())
            .and_then(|sysname| {
                let l = d.sysname.as_deref().map_or(0, CStr::count_bytes);
                let sysnum = d.device.sysnum()?;
                put(ret, sysname.add(l - sysnum.len()));
                Ok(())
            })
            .into_c()
    }
}

macro_rules! values {
    ($($name:ident: $t:ty, $get:expr;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(device: *mut sd_device, ret: *mut $t) -> c_int {
            assert_return!(!device.is_null(), neg(Errno::EINVAL));
            // SAFETY: a device, and a place for the result or NULL.
            unsafe { $get(&(*device).device).map(|v| put(ret, v)) }.into_c()
        }
    )*};
}

values! {
    sd_device_get_devnum: libc::dev_t, Device::devnum;
    sd_device_get_ifindex: c_int, Device::ifindex;
    // The enum has a value that makes it 64 bits wide.
    sd_device_get_action: i64, |d: &Device| d.action().map(|a| a as i64);
    sd_device_get_seqnum: u64, Device::seqnum;
    sd_device_get_diskseq: u64, Device::diskseq;
    sd_device_get_usec_initialized: u64, Device::usec_initialized;
    sd_device_get_usec_since_initialized: u64, Device::usec_since_initialized;
    sd_device_get_trigger_uuid: sd_id128_t, |d: &Device| d.trigger_uuid().map(sd_id128_t::from);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_is_initialized(device: *mut sd_device) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device.
    unsafe { (*device).device.is_initialized() }.into_c()
}

// What udev knows

macro_rules! lists {
    ($($first:ident $next:ident: $list:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $first(device: *mut sd_device) -> *const c_char {
            assert_return!(!device.is_null(), ptr::null());
            // SAFETY: a device.
            unsafe { (*device).$list().first() }
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $next(device: *mut sd_device) -> *const c_char {
            assert_return!(!device.is_null(), ptr::null());
            // SAFETY: a device.
            unsafe { (*device).$list().next() }
        }
    )*};
}

lists! {
    sd_device_get_tag_first sd_device_get_tag_next: all_tags;
    sd_device_get_current_tag_first sd_device_get_current_tag_next: current_tags;
    sd_device_get_devlink_first sd_device_get_devlink_next: devlinks;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_has_tag(device: *mut sd_device, tag: *const c_char) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    assert_return!(!tag.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device and a C string.
    unsafe { (*device).device.has_tag(&text(tag)) }.into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_has_current_tag(
    device: *mut sd_device,
    tag: *const c_char,
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    assert_return!(!tag.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device and a C string.
    unsafe { (*device).device.has_current_tag(&text(tag)) }.into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_property_first(
    device: *mut sd_device,
    value: *mut *const c_char,
) -> *const c_char {
    assert_return!(!device.is_null(), ptr::null());
    // SAFETY: a device, and a place for the result or NULL.
    unsafe {
        let d = &mut *device;
        if d.properties().is_err() {
            return ptr::null();
        }
        d.properties_position = 0;
        d.properties_position_generation = d.properties_generation;
        d.property_at_position(value)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_property_next(
    device: *mut sd_device,
    value: *mut *const c_char,
) -> *const c_char {
    assert_return!(!device.is_null(), ptr::null());
    // SAFETY: a device, and a place for the result or NULL.
    unsafe {
        let d = &mut *device;
        if d.properties().is_err() || d.properties_position_generation != d.properties_generation {
            return ptr::null();
        }
        d.properties_position = d.properties_position.saturating_add(1);
        d.property_at_position(value)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_property_value(
    device: *mut sd_device,
    key: *const c_char,
    ret: *mut *const c_char,
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    assert_return!(!key.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device, a C string, and a place for the result or NULL.
    unsafe {
        (*device)
            .properties()
            .and_then(|properties| properties.get(&*text(key)).ok_or(Errno::ENOENT))
            .map(|property| put(ret, property.value.as_ptr()))
            .into_c()
    }
}

// Attributes

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_sysattr_first(device: *mut sd_device) -> *const c_char {
    assert_return!(!device.is_null(), ptr::null());
    // SAFETY: a device.
    let d = unsafe { &mut *device };
    if d.sysattrs.is_none() {
        let names = d.device.sysattrs();
        // Either there are none, or they could not be read, and may be the next time.
        if names.is_empty() {
            return ptr::null();
        }
        d.sysattrs = Some(TextList {
            texts: names.into_iter().map(cstring).collect(),
            ..TextList::default()
        });
    }
    d.sysattrs.as_mut().map_or(ptr::null(), TextList::first)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_sysattr_next(device: *mut sd_device) -> *const c_char {
    assert_return!(!device.is_null(), ptr::null());
    // SAFETY: a device.
    let sysattrs = unsafe { &mut (*device).sysattrs };
    sysattrs.as_mut().map_or(ptr::null(), TextList::next)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_sysattr_value_with_size(
    device: *mut sd_device,
    sysattr: *const c_char,
    ret_value: *mut *const c_char,
    ret_size: *mut usize,
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    assert_return!(!sysattr.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device, a C string, and places for the results or NULL.
    unsafe {
        (*device)
            .sysattr(&text(sysattr))
            .map(|texts| {
                if ret_size.is_null() {
                    put(ret_value, texts.stripped.as_ptr());
                } else {
                    put(ret_value, texts.value.as_ptr().cast());
                    ret_size.write(texts.value.len() - 1);
                }
            })
            .into_c()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_get_sysattr_value(
    device: *mut sd_device,
    sysattr: *const c_char,
    ret: *mut *const c_char,
) -> c_int {
    // SAFETY: the same arguments.
    unsafe { sd_device_get_sysattr_value_with_size(device, sysattr, ret, ptr::null_mut()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_set_sysattr_value(
    device: *mut sd_device,
    sysattr: *const c_char,
    value: *const c_char,
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    assert_return!(!sysattr.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device and C strings, of which only the value may be NULL.
    unsafe {
        let value = (!value.is_null()).then(|| CStr::from_ptr(value).to_bytes());
        (*device)
            .device
            .set_sysattr_value(&text(sysattr), value)
            .into_c()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_set_sysattr_valuef(
    device: *mut sd_device,
    sysattr: *const c_char,
    format: *const c_char,
    args: ...
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    assert_return!(!sysattr.is_null(), neg(Errno::EINVAL));
    // SAFETY: the arguments fit the format, and the rest is as in the function above. Without a format there is no value either.
    unsafe {
        match Formatted::new(format, args) {
            Ok(value) => sd_device_set_sysattr_value(device, sysattr, value.as_ptr()),
            Err(e) => neg(e),
        }
    }
}

fn action(action: i64) -> Result<DeviceAction> {
    let action = usize::try_from(action)
        .ok()
        .and_then(|a| DeviceAction::ALL.get(a));
    action.copied().ok_or(Errno::EINVAL)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_trigger(device: *mut sd_device, action: i64) -> c_int {
    // SAFETY: the same arguments.
    unsafe { sd_device_trigger_with_uuid(device, action, ptr::null_mut()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_trigger_with_uuid(
    device: *mut sd_device,
    action_: i64,
    ret_uuid: *mut sd_id128_t,
) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    // SAFETY: a device, and a place for the result or NULL.
    unsafe {
        action(action_)
            .and_then(|action| (*device).device.trigger_with_uuid(action))
            .map(|id| put(ret_uuid, id.into()))
            .into_c()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_device_open(device: *mut sd_device, flags: c_int) -> c_int {
    assert_return!(!device.is_null(), neg(Errno::EINVAL));
    assert_return!(
        flags & libc::O_PATH != 0 || flags & libc::O_NOFOLLOW == 0,
        neg(Errno::EINVAL)
    );
    // SAFETY: a device.
    unsafe { (*device).device.open(OFlag::from_bits_retain(flags)) }
        .map(IntoRawFd::into_raw_fd)
        .into_c()
}

pub fn device_action_to_string(action_: i64) -> *const c_char {
    const NAMES: [&CStr; 8] = [
        c"add", c"remove", c"change", c"move", c"online", c"offline", c"bind", c"unbind",
    ];
    usize::try_from(action_)
        .ok()
        .and_then(|a| NAMES.get(a))
        .map_or(ptr::null(), |name| name.as_ptr())
}
