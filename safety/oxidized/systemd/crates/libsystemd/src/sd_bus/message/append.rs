//! Putting data into messages.

use std::ffi::{VaList, c_char, c_int, c_uint, c_void};
use std::ptr;

use sd_basic::fd_util::borrow_fd;
use sd_basic::memfd_util::{memfd_get_size, memfd_set_sealed_gracefully};
use sd_basic::utf8::utf8_is_valid;

use super::*;

unsafe fn message_append_part(m: *mut sd_bus_message) -> *mut BusMessageBodyPart {
    let part = if (*m).n_body_parts == 0 {
        (*m).body = BusMessageBodyPart::EMPTY;
        &raw mut (*m).body
    } else {
        let part = Box::into_raw(Box::new(BusMessageBodyPart::EMPTY));
        (*(*m).body_end).next = part;
        part
    };
    (*m).body_end = part;
    (*m).n_body_parts += 1;
    part
}

/// Makes the part `size` bytes long, and returns where it ended before.
unsafe fn part_make_space(
    m: *mut sd_bus_message,
    part: *mut BusMessageBodyPart,
    size: usize,
) -> *mut u8 {
    if (*part).allocated == 0 || size > (*part).allocated {
        let new_allocated = if size > 0 { size.saturating_mul(2) } else { 64 };
        let new = libc::realloc((*part).data.cast(), new_allocated);
        if new.is_null() {
            (*m).poisoned = true;
            return ptr::null_mut();
        }
        (*part).data = new.cast();
        (*part).allocated = new_allocated;
        (*part).free_this = true;
    }
    let end = (*part).data.add((*part).size);
    (*part).size = size;
    end
}

/// All arrays that are open have more in them now.
unsafe fn message_extend_containers(m: *mut sd_bus_message, expand: usize) {
    for c in &(*m).containers {
        if !c.array_size.is_null() {
            *c.array_size = (*c.array_size).wrapping_add(expand as u32);
        }
    }
}

/// Room for `size` more bytes of the body, after padding. NULL if there is none.
unsafe fn message_extend_body(m: *mut sd_bus_message, align: usize, size: usize) -> *mut u8 {
    assert!(!(*m).sealed, "checked by all callers");
    if (*m).poisoned {
        return ptr::null_mut();
    }
    let start_body = align_to((*m).body_size, align);
    let padding = start_body - (*m).body_size;
    let end_body = start_body
        .checked_add(size)
        .filter(|n| u32::try_from(*n).is_ok());
    let Some(end_body) = end_body else {
        (*m).poisoned = true;
        return ptr::null_mut();
    };
    let added = padding + size;

    // Not NULL, and aligned.
    let mut p: *mut u8 = ptr::without_provenance_mut(align);
    if added > 0 {
        let end = (*m).body_end;
        // What a part has may only be aligned like the body, so another alignment needs a new part.
        if (*m).n_body_parts == 0
            || (*end).sealed
            || padding != align_to((*end).size, align) - (*end).size
        {
            if padding > 0 {
                let part = message_append_part(m);
                (*part).size = padding;
                (*part).is_zero = true;
                (*part).sealed = true;
            }
            p = part_make_space(m, message_append_part(m), size);
            if p.is_null() {
                return p;
            }
        } else {
            let (old, old_size) = ((*end).data, (*end).size);
            p = part_make_space(m, end, align_to(old_size, align) + size);
            if p.is_null() {
                return p;
            }
            ptr::write_bytes(p, 0, padding);
            p = p.add(padding);

            for c in &mut (*m).containers {
                c.array_size = adjust_pointer(c.array_size, old, old_size, (*end).data).cast_mut();
            }
            (*m).error.message = adjust_pointer((*m).error.message, old, old_size, (*end).data);
        }
    }
    (*m).body_size = end_body;
    message_extend_containers(m, added);
    p
}

unsafe fn message_push_fd(m: *mut sd_bus_message, fd: c_int) -> c_int {
    if fd < 0 {
        return -EINVAL;
    }
    if !(*m).allow_fds {
        return -EOPNOTSUPP;
    }
    let copy = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
    if copy < 0 {
        return -errno();
    }
    let new = libc::realloc((*m).fds.cast(), ((*m).n_fds + 1) * size_of::<c_int>());
    if new.is_null() {
        (*m).poisoned = true;
        libc::close(copy);
        return -ENOMEM;
    }
    (*m).fds = new.cast();
    // The caller counts it when nothing can fail any more.
    (*m).fds.add((*m).n_fds).write(copy);
    (*m).free_fds = true;
    copy
}

/// The next type in the signature of the container, 0 if there is none.
unsafe fn next_type(c: *const BusMessageContainer) -> u8 {
    if (*c).signature.is_null() {
        0
    } else {
        *(*c).signature.add((*c).index) as u8
    }
}

/// Whether the signature of the container goes on with these types. The one of the message itself is extended by them.
unsafe fn expect_or_extend(
    m: *mut sd_bus_message,
    c: *mut BusMessageContainer,
    types: &[&[u8]],
) -> c_int {
    if next_type(c) != 0 {
        let mut rest = cs((*c).signature.add((*c).index));
        for part in types {
            let Some(r) = rest.strip_prefix(*part) else {
                return -ENXIO;
            };
            rest = r;
        }
        return 0;
    }
    if (*c).enclosing != 0 {
        return -ENXIO;
    }
    if !strextend(&raw mut (*c).signature, types) {
        (*m).poisoned = true;
        return -ENOMEM;
    }
    0
}

/// The elements of an array all have the same signature, everywhere else the next one is next.
unsafe fn advance(c: *mut BusMessageContainer, n: usize) {
    if (*c).enclosing != SD_BUS_TYPE_ARRAY {
        (*c).index += n;
    }
}

/// `stored` is where a string is from now on.
pub(super) unsafe fn message_append_basic(
    m: *mut sd_bus_message,
    type_: u8,
    p: *const c_void,
    stored: *mut *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(bus_type_is_basic(type_), -EINVAL);
    assert_return!(!(*m).poisoned, -ESTALE);

    let c = message_get_last_container(m);
    check!(expect_or_extend(m, c, &[&[type_]]));

    let mut fd = Fd(-EBADF);
    let word: u32;
    // What to write, and how long the length before it is.
    let (p, align, prefix, l): (*const u8, _, _, _) = match type_ {
        SD_BUS_TYPE_STRING => {
            // There is no NULL on the wire.
            let s = strempty(p.cast());
            if !utf8_is_valid(cs(s)) {
                return -EINVAL;
            }
            (s.cast(), 4, 4, libc::strlen(s))
        }
        SD_BUS_TYPE_OBJECT_PATH => {
            if !object_path_is_valid(p.cast()) {
                return -EINVAL;
            }
            (p.cast(), 4, 4, libc::strlen(p.cast()))
        }
        SD_BUS_TYPE_SIGNATURE => {
            let s = strempty(p.cast());
            if !signature_is_valid(s, true) {
                return -EINVAL;
            }
            (s.cast(), 1, 1, libc::strlen(s))
        }
        SD_BUS_TYPE_BOOLEAN => {
            word = (!p.is_null() && p.cast::<c_int>().read_unaligned() != 0).into();
            ((&raw const word).cast(), 4, 0, 4)
        }
        SD_BUS_TYPE_UNIX_FD => {
            if p.is_null() {
                return -EINVAL;
            }
            fd.0 = check!(message_push_fd(m, p.cast::<c_int>().read_unaligned()));
            word = (*m).n_fds as u32;
            ((&raw const word).cast(), 4, 0, 4)
        }
        _ => (p.cast(), alignment_of(type_), 0, size_of_type(type_)),
    };

    let size = if prefix > 0 {
        prefix + l.saturating_add(1)
    } else {
        l
    };
    let a = message_extend_body(m, align, size);
    if a.is_null() {
        return -ENOMEM;
    }
    match prefix {
        0 => ptr::copy_nonoverlapping(p, a, l),
        _ => {
            if prefix == 4 {
                a.cast::<u32>().write_unaligned(l as u32);
            } else {
                a.write(l as u8);
            }
            ptr::copy_nonoverlapping(p, a.add(prefix), l + 1);
            if !stored.is_null() {
                *stored = a.add(prefix).cast();
            }
        }
    }

    if type_ == SD_BUS_TYPE_UNIX_FD {
        fd.take();
        (*m).n_fds += 1;
    }
    advance(c, 1);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_append_basic(
    m: *mut sd_bus_message,
    type_: c_char,
    p: *const c_void,
) -> c_int {
    message_append_basic(m, type_ as u8, p, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_append_string_space(
    m: *mut sd_bus_message,
    size: usize,
    ret: *mut *mut c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(!(*m).poisoned, -ESTALE);
    assert_return!(!ret.is_null(), -EINVAL);

    let c = message_get_last_container(m);
    check!(expect_or_extend(m, c, &[&[SD_BUS_TYPE_STRING]]));
    let a = message_extend_body(m, 4, size.saturating_add(4 + 1));
    if a.is_null() {
        return -ENOMEM;
    }
    a.cast::<u32>().write_unaligned(size as u32);
    a.add(4 + size).write(0);
    *ret = a.add(4).cast();
    advance(c, 1);
    0
}

/// `None` if the sum overflows.
unsafe fn iovec_total_size(iov: *const libc::iovec, n: c_uint) -> Option<usize> {
    (0..n as usize).try_fold(0usize, |sum, i| sum.checked_add((*iov.add(i)).iov_len))
}

/// Copies all of them to `p`. Where one is NULL there is `fill`.
unsafe fn write_iovec(mut p: *mut u8, iov: *const libc::iovec, n: c_uint, fill: u8) {
    for i in 0..n as usize {
        let iov = *iov.add(i);
        if iov.iov_base.is_null() {
            ptr::write_bytes(p, fill, iov.iov_len);
        } else {
            ptr::copy_nonoverlapping(iov.iov_base.cast(), p, iov.iov_len);
        }
        p = p.add(iov.iov_len);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_append_string_iovec(
    m: *mut sd_bus_message,
    iov: *const libc::iovec,
    n: c_uint,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(!iov.is_null() || n == 0, -EINVAL);
    assert_return!(!(*m).poisoned, -ESTALE);
    let Some(size) = iovec_total_size(iov, n) else {
        return -ENOBUFS;
    };
    let mut p = ptr::null_mut();
    check!(sd_bus_message_append_string_space(m, size, &raw mut p));
    write_iovec(p.cast(), iov, n, b' ');
    0
}

unsafe fn bus_message_open_array(
    m: *mut sd_bus_message,
    c: *mut BusMessageContainer,
    contents: *const c_char,
    ret_array_size: &mut *mut u32,
) -> c_int {
    if !signature_is_single(contents, true) {
        return -EINVAL;
    }
    check!(expect_or_extend(
        m,
        c,
        &[&[SD_BUS_TYPE_ARRAY], cs(contents)]
    ));

    let mut a = message_extend_body(m, 4, 4);
    if a.is_null() {
        return -ENOMEM;
    }
    let part = (*m).body_end;
    let (old, old_size) = ((*part).data, (*part).size);
    // The padding before the first element does not count.
    if message_extend_body(m, alignment_of(*contents as u8), 0).is_null() {
        return -ENOMEM;
    }
    if part == (*m).body_end {
        a = adjust_pointer(a, old, old_size, (*part).data).cast_mut();
    }
    a.cast::<u32>().write_unaligned(0);
    *ret_array_size = a.cast();
    advance(c, 1 + libc::strlen(contents));
    0
}

unsafe fn bus_message_open_variant(
    m: *mut sd_bus_message,
    c: *mut BusMessageContainer,
    contents: *const c_char,
) -> c_int {
    if !signature_is_single(contents, false) {
        return -EINVAL;
    }
    check!(expect_or_extend(m, c, &[&[SD_BUS_TYPE_VARIANT]]));
    let l = libc::strlen(contents);
    let a = message_extend_body(m, 1, 1 + l + 1);
    if a.is_null() {
        return -ENOMEM;
    }
    a.write(l as u8);
    ptr::copy_nonoverlapping(contents.cast(), a.add(1), l + 1);
    advance(c, 1);
    0
}

unsafe fn bus_message_open_struct(
    m: *mut sd_bus_message,
    c: *mut BusMessageContainer,
    contents: *const c_char,
) -> c_int {
    if !signature_is_valid(contents, false) {
        return -EINVAL;
    }
    check!(expect_or_extend(
        m,
        c,
        &[
            &[SD_BUS_TYPE_STRUCT_BEGIN],
            cs(contents),
            &[SD_BUS_TYPE_STRUCT_END]
        ]
    ));
    if message_extend_body(m, 8, 0).is_null() {
        return -ENOMEM;
    }
    advance(c, 1 + libc::strlen(contents) + 1);
    0
}

unsafe fn bus_message_open_dict_entry(
    m: *mut sd_bus_message,
    c: *mut BusMessageContainer,
    contents: *const c_char,
) -> c_int {
    if !signature_is_pair(contents) {
        return -EINVAL;
    }
    if (*c).enclosing != SD_BUS_TYPE_ARRAY {
        return -ENXIO;
    }
    check!(expect_or_extend(
        m,
        c,
        &[
            &[SD_BUS_TYPE_DICT_ENTRY_BEGIN],
            cs(contents),
            &[SD_BUS_TYPE_DICT_ENTRY_END]
        ]
    ));
    if message_extend_body(m, 8, 0).is_null() {
        return -ENOMEM;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_open_container(
    m: *mut sd_bus_message,
    type_: c_char,
    contents: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(!contents.is_null(), -EINVAL);
    assert_return!(!(*m).poisoned, -ESTALE);

    let c = message_get_last_container(m);
    let mut signature = Owned::<c_char>(strdup(contents));
    if signature.0.is_null() {
        (*m).poisoned = true;
        return -ENOMEM;
    }
    (*c).saved_index = (*c).index;
    let before = (*m).body_size;
    let mut array_size = ptr::null_mut();
    let type_ = type_ as u8;
    check!(match type_ {
        SD_BUS_TYPE_ARRAY => bus_message_open_array(m, c, signature.0, &mut array_size),
        SD_BUS_TYPE_VARIANT => bus_message_open_variant(m, c, signature.0),
        SD_BUS_TYPE_STRUCT => bus_message_open_struct(m, c, signature.0),
        SD_BUS_TYPE_DICT_ENTRY => bus_message_open_dict_entry(m, c, signature.0),
        _ => -EINVAL,
    });
    (*m).containers.push(BusMessageContainer {
        enclosing: type_,
        signature: signature.take(),
        array_size,
        before,
        ..BusMessageContainer::ZERO
    });
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_close_container(m: *mut sd_bus_message) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(!(*m).containers.is_empty(), -EINVAL);
    assert_return!(!(*m).poisoned, -ESTALE);
    let c = message_get_last_container(m);
    if (*c).enclosing != SD_BUS_TYPE_ARRAY && next_type(c) != 0 {
        return -EINVAL;
    }
    message_free_last_container(m);
    0
}

/// Types that are still to come, with the number of array elements that have them. `c_uint::MAX` is for whatever is no array.
#[derive(Clone, Copy)]
pub(super) struct Types {
    pub types: *const c_char,
    pub n_struct: usize,
    pub n_array: c_uint,
}

impl Types {
    pub(super) const fn at_end(self) -> bool {
        self.n_array == 0 || (self.n_array == c_uint::MAX && self.n_struct == 0)
    }

    /// The next type. In an array the same one comes again.
    pub(super) unsafe fn next(&mut self) -> *const c_char {
        let t = self.types;
        if self.n_array == c_uint::MAX {
            self.skip(1);
        } else {
            self.n_array -= 1;
        }
        t
    }

    pub(super) unsafe fn skip(&mut self, n: usize) {
        self.types = self.types.add(n);
        self.n_struct -= n;
    }

    /// Goes on with the contents of a container, and later with the rest.
    pub(super) fn push(&mut self, stack: &mut Vec<Self>, contents: Self) -> c_int {
        if stack.len() >= BUS_CONTAINER_DEPTH {
            return -EINVAL;
        }
        stack.push(std::mem::replace(self, contents));
        0
    }
}

/// A container in the types of a variadic function: its type, its contents, and how long it is in the signature.
pub(super) struct Container {
    pub type_: u8,
    pub contents: Box<std::ffi::CStr>,
    pub length: usize,
}

/// `t` is where an array, a struct or an entry of a dictionary begins.
pub(super) unsafe fn container_at(t: *const c_char) -> Result<Container, c_int> {
    let mut k = 0;
    let (type_, begin, contents_length) = if *t as u8 == SD_BUS_TYPE_ARRAY {
        let r = signature_element_length(t.add(1), &mut k);
        if r < 0 {
            return Err(r);
        }
        (SD_BUS_TYPE_ARRAY, 1, k)
    } else {
        let r = signature_element_length(t, &mut k);
        if r < 0 {
            return Err(r);
        }
        let type_ = if *t as u8 == SD_BUS_TYPE_STRUCT_BEGIN {
            SD_BUS_TYPE_STRUCT
        } else {
            SD_BUS_TYPE_DICT_ENTRY
        };
        (type_, 1, k - 2)
    };
    let contents = std::slice::from_raw_parts(t.add(begin).cast::<u8>(), contents_length);
    Ok(Container {
        type_,
        contents: cstring(contents).unwrap_or_default().into_boxed_c_str(),
        length: if type_ == SD_BUS_TYPE_ARRAY { 1 + k } else { k },
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_appendv(
    m: *mut sd_bus_message,
    types: *const c_char,
    mut ap: VaList<'_>,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!types.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(!(*m).poisoned, -ESTALE);

    let mut stack = Vec::new();
    let mut at = Types {
        types,
        n_struct: libc::strlen(types),
        n_array: c_uint::MAX,
    };
    loop {
        if at.at_end() {
            let Some(outer) = stack.pop() else {
                return 1;
            };
            at = outer;
            check!(sd_bus_message_close_container(m));
            continue;
        }

        let t = at.next();
        match *t as u8 {
            SD_BUS_TYPE_BYTE => {
                let x = ap.next_arg::<c_int>() as u8;
                check!(sd_bus_message_append_basic(m, *t, (&raw const x).cast()));
            }
            SD_BUS_TYPE_BOOLEAN | SD_BUS_TYPE_INT32 | SD_BUS_TYPE_UINT32 | SD_BUS_TYPE_UNIX_FD => {
                let x = ap.next_arg::<u32>();
                check!(sd_bus_message_append_basic(m, *t, (&raw const x).cast()));
            }
            SD_BUS_TYPE_INT16 | SD_BUS_TYPE_UINT16 => {
                let x = ap.next_arg::<c_int>() as u16;
                check!(sd_bus_message_append_basic(m, *t, (&raw const x).cast()));
            }
            SD_BUS_TYPE_INT64 | SD_BUS_TYPE_UINT64 => {
                let x = ap.next_arg::<u64>();
                check!(sd_bus_message_append_basic(m, *t, (&raw const x).cast()));
            }
            SD_BUS_TYPE_DOUBLE => {
                let x = ap.next_arg::<f64>();
                check!(sd_bus_message_append_basic(m, *t, (&raw const x).cast()));
            }
            SD_BUS_TYPE_STRING | SD_BUS_TYPE_OBJECT_PATH | SD_BUS_TYPE_SIGNATURE => {
                let x = ap.next_arg::<*const c_char>();
                check!(sd_bus_message_append_basic(m, *t, x.cast()));
            }
            SD_BUS_TYPE_VARIANT => {
                let s = ap.next_arg::<*const c_char>();
                if s.is_null() {
                    return -EINVAL;
                }
                check!(sd_bus_message_open_container(m, *t, s));
                check!(at.push(
                    &mut stack,
                    Types {
                        types: s,
                        n_struct: libc::strlen(s),
                        n_array: c_uint::MAX,
                    }
                ));
            }
            SD_BUS_TYPE_ARRAY | SD_BUS_TYPE_STRUCT_BEGIN | SD_BUS_TYPE_DICT_ENTRY_BEGIN => {
                let c = match container_at(t) {
                    Ok(c) => c,
                    Err(r) => return r,
                };
                check!(sd_bus_message_open_container(
                    m,
                    c.type_ as c_char,
                    c.contents.as_ptr()
                ));
                if at.n_array == c_uint::MAX {
                    at.skip(c.length - 1);
                }
                let contents = Types {
                    types: t.add(1),
                    n_struct: c.contents.count_bytes(),
                    n_array: c_uint::MAX,
                };
                check!(at.push(&mut stack, contents));
                if c.type_ == SD_BUS_TYPE_ARRAY {
                    at.n_array = ap.next_arg::<c_uint>();
                }
            }
            _ => return -EINVAL,
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_append(
    m: *mut sd_bus_message,
    types: *const c_char,
    args: ...
) -> c_int {
    sd_bus_message_appendv(m, types, args)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_append_array_space(
    m: *mut sd_bus_message,
    type_: c_char,
    size: usize,
    ret: *mut *mut c_void,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(
        bus_type_is_trivial(type_ as u8) && type_ as u8 != SD_BUS_TYPE_BOOLEAN,
        -EINVAL
    );
    assert_return!(!ret.is_null() || size == 0, -EINVAL);
    assert_return!(!(*m).poisoned, -ESTALE);

    if !size.is_multiple_of(size_of_type(type_ as u8)) {
        return -EINVAL;
    }
    let contents = [type_, 0];
    check!(sd_bus_message_open_container(
        m,
        SD_BUS_TYPE_ARRAY as c_char,
        contents.as_ptr()
    ));
    let a = message_extend_body(m, alignment_of(type_ as u8), size);
    if a.is_null() {
        return -ENOMEM;
    }
    check!(sd_bus_message_close_container(m));
    crate::ffi::put(ret, a.cast());
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_append_array(
    m: *mut sd_bus_message,
    type_: c_char,
    ptr: *const c_void,
    size: usize,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(bus_type_is_trivial(type_ as u8), -EINVAL);
    assert_return!(!ptr.is_null() || size == 0, -EINVAL);
    assert_return!(!(*m).poisoned, -ESTALE);
    let mut p = ptr::null_mut();
    check!(sd_bus_message_append_array_space(
        m, type_, size, &raw mut p
    ));
    if size > 0 {
        ptr::copy_nonoverlapping(ptr.cast::<u8>(), p.cast(), size);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_append_array_iovec(
    m: *mut sd_bus_message,
    type_: c_char,
    iov: *const libc::iovec,
    n: c_uint,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(bus_type_is_trivial(type_ as u8), -EINVAL);
    assert_return!(!iov.is_null() || n == 0, -EINVAL);
    assert_return!(!(*m).poisoned, -ESTALE);
    let Some(size) = iovec_total_size(iov, n) else {
        return -ENOBUFS;
    };
    let mut p = ptr::null_mut();
    check!(sd_bus_message_append_array_space(
        m, type_, size, &raw mut p
    ));
    write_iovec(p.cast(), iov, n, 0);
    0
}

/// A sealed copy of the descriptor, and how much of it there is if the caller did not say.
unsafe fn take_memfd(memfd: c_int, offset: u64, size: &mut u64) -> Result<Fd, c_int> {
    let fd = borrow_fd(memfd);
    memfd_set_sealed_gracefully(fd).map_err(crate::ffi::neg)?;
    let copy = Fd(libc::fcntl(memfd, libc::F_DUPFD_CLOEXEC, 3));
    if copy.0 < 0 {
        return Err(-errno());
    }
    let real_size = memfd_get_size(fd).map_err(crate::ffi::neg)?;
    if offset == 0 && *size == u64::MAX {
        *size = real_size;
    } else if *size > real_size || offset > real_size - *size {
        return Err(-EMSGSIZE);
    }
    Ok(copy)
}

unsafe fn append_memfd(m: *mut sd_bus_message, mut memfd: Fd, offset: u64, size: u64) -> c_int {
    let part = message_append_part(m);
    let size = size as usize;
    if (*m).body_size > u32::MAX as usize - size {
        return -EMSGSIZE;
    }
    (*part).memfd = memfd.take();
    (*part).memfd_offset = offset;
    (*part).sealed = true;
    (*part).size = size;
    (*m).body_size += size;
    message_extend_containers(m, size);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_append_array_memfd(
    m: *mut sd_bus_message,
    type_: c_char,
    memfd: c_int,
    offset: u64,
    mut size: u64,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(memfd >= 0, -EBADF);
    assert_return!(bus_type_is_trivial(type_ as u8), -EINVAL);
    assert_return!(size > 0, -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(!(*m).poisoned, -ESTALE);
    let copy = match take_memfd(memfd, offset, &mut size) {
        Ok(copy) => copy,
        Err(r) => return r,
    };
    let align = alignment_of(type_ as u8);
    if !offset.is_multiple_of(align as u64)
        || !size.is_multiple_of(size_of_type(type_ as u8) as u64)
        || size == 0
        || size > u32::MAX.into()
    {
        return -EINVAL;
    }
    let contents = [type_, 0];
    check!(sd_bus_message_open_container(
        m,
        SD_BUS_TYPE_ARRAY as c_char,
        contents.as_ptr()
    ));
    if message_extend_body(m, align, 0).is_null() {
        return -ENOMEM;
    }
    check!(append_memfd(m, copy, offset, size));
    sd_bus_message_close_container(m)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_append_string_memfd(
    m: *mut sd_bus_message,
    memfd: c_int,
    offset: u64,
    mut size: u64,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(memfd >= 0, -EBADF);
    assert_return!(size > 0, -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(!(*m).poisoned, -ESTALE);
    let copy = match take_memfd(memfd, offset, &mut size) {
        Ok(copy) => copy,
        Err(r) => return r,
    };
    // There has to be a NUL byte at the end at least, but nobody checks that.
    if size == 0 || size > u32::MAX.into() {
        return -EINVAL;
    }
    let c = message_get_last_container(m);
    check!(expect_or_extend(m, c, &[&[SD_BUS_TYPE_STRING]]));
    let a = message_extend_body(m, 4, 4);
    if a.is_null() {
        return -ENOMEM;
    }
    a.cast::<u32>().write_unaligned(size as u32 - 1);
    check!(append_memfd(m, copy, offset, size));
    advance(c, 1);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_append_strv(
    m: *mut sd_bus_message,
    l: *mut *mut c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!(!(*m).poisoned, -ESTALE);
    check!(sd_bus_message_open_container(
        m,
        SD_BUS_TYPE_ARRAY as c_char,
        c"s".as_ptr()
    ));
    for s in strv_iter(l) {
        check!(sd_bus_message_append_basic(
            m,
            SD_BUS_TYPE_STRING as c_char,
            s.cast()
        ));
    }
    sd_bus_message_close_container(m)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_seal(
    m: *mut sd_bus_message,
    cookie: u64,
    timeout_usec: u64,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    if (*m).sealed {
        return -EPERM;
    }
    if !(*m).containers.is_empty() {
        return -EBADMSG;
    }
    if (*m).poisoned {
        return -ESTALE;
    }
    let Ok(serial) = u32::try_from(cookie) else {
        return -EOPNOTSUPP;
    };
    let signature = strempty((*m).root_container.signature);
    // Otherwise a mistake of a method would only be noticed by those who call it.
    if (*(*m).header).type_ == SD_BUS_MESSAGE_METHOD_RETURN
        && !(*m).enforced_reply_signature.is_null()
        && !streq(signature, (*m).enforced_reply_signature)
    {
        return -ENOMSG;
    }
    if *signature != 0 {
        check!(message_append_field_signature(
            m,
            BUS_MESSAGE_HEADER_SIGNATURE,
            signature
        ));
    }
    if (*m).n_fds > 0 {
        check!(message_append_field_uint32(
            m,
            BUS_MESSAGE_HEADER_UNIX_FDS,
            (*m).n_fds as u32
        ));
    }

    let h = (*m).header;
    (*h).fields_size = (*m).fields_size as u32;
    (*h).body_size = (*m).body_size as u32;
    (*h).serial = serial;
    (*m).timeout = if (*h).flags & BUS_MESSAGE_NO_REPLY_EXPECTED == 0 {
        timeout_usec
    } else {
        0
    };
    // message_extend_fields() has allocated the padding before the body, but not written it.
    ptr::write_bytes(
        h.cast::<u8>().add(HEADER_SIZE + (*m).fields_size),
        0,
        align8((*m).fields_size) - (*m).fields_size,
    );

    (*m).user_body_size = (*m).body_size;
    (*m).root_container.end = (*m).user_body_size;
    (*m).root_container.index = 0;
    (*m).sealed = true;
    0
}
