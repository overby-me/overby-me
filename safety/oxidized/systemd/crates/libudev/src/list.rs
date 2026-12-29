use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char};
use std::ptr;

pub struct udev_list_entry {
    list: *mut udev_list,
    name: CString,
    value: Option<CString>,
    next: *mut Self,
}

/// Always in a `Box` that does not move: the entries point to it.
pub struct udev_list {
    /// Sorted by name, if each name can occur only once.
    unique_entries: Option<BTreeMap<CString, *mut udev_list_entry>>,
    /// In the order in which they were added, if not.
    entries: Vec<*mut udev_list_entry>,
    /// Whether the unique ones are linked to each other. Without that C code gets nowhere from an entry.
    uptodate: bool,
}

impl Drop for udev_list {
    fn drop(&mut self) {
        self.cleanup();
    }
}

impl udev_list {
    pub(crate) fn new(unique: bool) -> Box<Self> {
        Box::new(Self {
            unique_entries: unique.then(BTreeMap::new),
            entries: Vec::new(),
            uptodate: false,
        })
    }

    pub(crate) fn add(&mut self, name: &CStr, value: Option<&CStr>) {
        let entry = Box::into_raw(Box::new(udev_list_entry {
            list: ptr::from_mut(self),
            name: name.to_owned(),
            value: value.map(CStr::to_owned),
            next: ptr::null_mut(),
        }));
        if let Some(entries) = &mut self.unique_entries {
            if let Some(old) = entries.insert(name.to_owned(), entry) {
                // SAFETY: made in here, and not in the list any more.
                drop(unsafe { Box::from_raw(old) });
            }
            self.uptodate = false;
        } else {
            if let Some(last) = self.entries.last() {
                // SAFETY: made in here, and in the list, so it was not freed.
                unsafe { (**last).next = entry };
            }
            self.entries.push(entry);
        }
    }

    pub(crate) fn cleanup(&mut self) {
        self.uptodate = false;
        let unique = self.unique_entries.iter_mut().flat_map(std::mem::take);
        for entry in unique.map(|(_, e)| e).chain(self.entries.drain(..)) {
            // SAFETY: made in here, and not in the list any more.
            drop(unsafe { Box::from_raw(entry) });
        }
    }

    pub(crate) fn first(&mut self) -> *mut udev_list_entry {
        let Some(unique) = &self.unique_entries else {
            return self.entries.first().copied().unwrap_or(ptr::null_mut());
        };
        if !self.uptodate {
            let mut next = ptr::null_mut();
            for entry in unique.values().rev() {
                // SAFETY: in the list, so it was not freed.
                unsafe { (**entry).next = next };
                next = *entry;
            }
            self.uptodate = true;
        }
        unique.values().next().copied().unwrap_or(ptr::null_mut())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_list_entry_get_next(
    list_entry: *mut udev_list_entry,
) -> *mut udev_list_entry {
    if list_entry.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: an entry, whose list is there as long as it is.
    unsafe {
        let list = &*(*list_entry).list;
        if list.unique_entries.is_some() && !list.uptodate {
            return ptr::null_mut();
        }
        (*list_entry).next
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_list_entry_get_by_name(
    list_entry: *mut udev_list_entry,
    name: *const c_char,
) -> *mut udev_list_entry {
    if list_entry.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: likewise, and a C string.
    unsafe {
        let list = &*(*list_entry).list;
        let Some(entries) = list.unique_entries.as_ref().filter(|_| list.uptodate) else {
            return ptr::null_mut();
        };
        let found = entries.get(CStr::from_ptr(name)).copied();
        found.unwrap_or(ptr::null_mut())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_list_entry_get_name(
    list_entry: *mut udev_list_entry,
) -> *const c_char {
    if list_entry.is_null() {
        return ptr::null();
    }
    // SAFETY: an entry.
    unsafe { (*list_entry).name.as_ptr() }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_list_entry_get_value(
    list_entry: *mut udev_list_entry,
) -> *const c_char {
    if list_entry.is_null() {
        return ptr::null();
    }
    // SAFETY: an entry.
    let value = unsafe { (*list_entry).value.as_deref() };
    value.map_or(ptr::null(), CStr::as_ptr)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Name and value of each entry.
    fn entries(list: &mut udev_list) -> Vec<(&str, Option<&str>)> {
        let mut l = Vec::new();
        let mut e = list.first();
        while !e.is_null() {
            // SAFETY: entries of a list that nobody changes.
            unsafe {
                let value = udev_list_entry_get_value(e);
                let value = (!value.is_null()).then(|| CStr::from_ptr(value).to_str().unwrap());
                let name = CStr::from_ptr(udev_list_entry_get_name(e));
                l.push((name.to_str().unwrap(), value));
                e = udev_list_entry_get_next(e);
            }
        }
        l
    }

    fn fill(unique: bool) -> Box<udev_list> {
        let mut list = udev_list::new(unique);
        assert!(list.first().is_null());
        list.add(c"aaa", Some(c"hoge"));
        list.add(c"aaa", Some(c"hogehoge"));
        list.add(c"bbb", Some(c"foo"));
        list
    }

    // test_list() of test-libudev.c.
    #[test]
    fn list() {
        let mut list = fill(false);
        assert_eq!(
            entries(&mut list),
            [
                ("aaa", Some("hoge")),
                ("aaa", Some("hogehoge")),
                ("bbb", Some("foo"))
            ]
        );
        // SAFETY: an entry and C strings.
        unsafe {
            for name in [c"aaa", c"bbb", c"ccc"] {
                assert!(udev_list_entry_get_by_name(list.first(), name.as_ptr()).is_null());
            }
        }

        let mut list = fill(true);
        assert_eq!(
            entries(&mut list),
            [("aaa", Some("hogehoge")), ("bbb", Some("foo"))]
        );
        let first = list.first();
        // SAFETY: likewise.
        unsafe {
            let e = udev_list_entry_get_by_name(first, c"bbb".as_ptr());
            assert_eq!(e, udev_list_entry_get_next(first));
            assert_eq!(udev_list_entry_get_by_name(e, c"aaa".as_ptr()), first);
            assert!(udev_list_entry_get_by_name(e, c"ccc".as_ptr()).is_null());
        }
    }

    #[test]
    fn unique_list_is_sorted_and_stands_still_after_a_change() {
        let mut list = udev_list::new(true);
        for name in [c"b", c"c", c"a"] {
            list.add(name, None);
        }
        assert_eq!(entries(&mut list), [("a", None), ("b", None), ("c", None)]);
        let first = list.first();
        list.add(c"d", None);
        // SAFETY: still there.
        unsafe {
            assert!(udev_list_entry_get_next(first).is_null());
            assert!(udev_list_entry_get_by_name(first, c"a".as_ptr()).is_null());
        }
        assert_eq!(entries(&mut list).len(), 4);
        list.cleanup();
        assert!(list.first().is_null());
    }
}
