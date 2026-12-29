//! Getting data out of messages.

use std::ffi::{VaList, c_char, c_int, c_uint, c_void};
use std::ptr;

use sd_basic::utf8::utf8_is_valid;

use super::append::{Container, Types, container_at};
use super::*;

/// Up to seven bytes of padding.
static ZEROES: [u8; 8] = [0; 8];

pub(in super::super) unsafe fn bus_body_part_map(part: *mut BusMessageBodyPart) -> c_int {
    if !(*part).data.is_null() || (*part).size == 0 {
        return 0;
    }
    if (*part).memfd < 0 {
        if !(*part).is_zero {
            return -EINVAL;
        }
        assert!(
            (*part).size < ZEROES.len(),
            "padding for eight bytes at most"
        );
        (*part).data = ZEROES.as_ptr().cast_mut();
        return 0;
    }
    let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
    let shift = (*part).memfd_offset as usize % page;
    let size = align_to((*part).size + shift, page);
    let p = libc::mmap(
        ptr::null_mut(),
        size,
        libc::PROT_READ,
        libc::MAP_PRIVATE,
        (*part).memfd,
        ((*part).memfd_offset as usize - shift) as libc::off_t,
    );
    if p == libc::MAP_FAILED {
        return -errno();
    }
    (*part).mapped = size;
    (*part).mmap_begin = p;
    (*part).data = p.cast::<u8>().add(shift);
    (*part).munmap_this = true;
    0
}

unsafe fn next_type(c: *const BusMessageContainer) -> u8 {
    if (*c).signature.is_null() {
        0
    } else {
        *(*c).signature.add((*c).index) as u8
    }
}

unsafe fn message_end_of_signature(m: *mut sd_bus_message) -> bool {
    next_type(message_get_last_container(m)) == 0
}

unsafe fn array_size(m: *mut sd_bus_message, c: *const BusMessageContainer) -> usize {
    assert!(!(*c).array_size.is_null(), "every array has a size");
    u32_of(m, (*c).array_size.read_unaligned()) as usize
}

unsafe fn message_end_of_array(m: *mut sd_bus_message, index: usize) -> bool {
    let c = message_get_last_container(m);
    (*c).enclosing == SD_BUS_TYPE_ARRAY && index >= (*c).begin + array_size(m, c)
}

unsafe fn at_end(m: *mut sd_bus_message) -> bool {
    message_end_of_signature(m) || message_end_of_array(m, (*m).rindex)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_at_end(m: *mut sd_bus_message, complete: c_int) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    ((complete == 0 || (*m).containers.is_empty()) && at_end(m)).into()
}

/// Where `size` bytes of the body are, all in one part. `None` if there is no such part, and NULL if there is nothing to map.
unsafe fn find_part(m: *mut sd_bus_message, index: usize, size: usize) -> Option<*mut u8> {
    let cached = (*m).cached_rindex_part;
    let (mut part, mut begin) = if !cached.is_null() && index >= (*m).cached_rindex_part_begin {
        (cached, (*m).cached_rindex_part_begin)
    } else {
        (&raw mut (*m).body, 0)
    };
    while !part.is_null() {
        if index < begin {
            return None;
        }
        if index + size <= begin + (*part).size {
            if bus_body_part_map(part) < 0 {
                return None;
            }
            (*m).cached_rindex_part = part;
            (*m).cached_rindex_part_begin = begin;
            return Some(if (*part).data.is_null() {
                ptr::null_mut()
            } else {
                (*part).data.add(index - begin)
            });
        }
        begin += (*part).size;
        part = (*part).next;
    }
    None
}

/// The next `n` bytes of the body, and `rindex` behind them.
unsafe fn message_peek_body(
    m: *mut sd_bus_message,
    rindex: &mut usize,
    align: usize,
    n: usize,
) -> Result<*mut u8, c_int> {
    let start = align_to(*rindex, align);
    let end = start.checked_add(n).ok_or(-EBADMSG)?;
    if start > (*m).user_body_size || end > (*m).user_body_size {
        return Err(-EBADMSG);
    }
    let padding = start - *rindex;
    let q = find_part(m, *rindex, padding).ok_or(-EBADMSG)?;
    if !q.is_null()
        && std::slice::from_raw_parts(q, padding)
            .iter()
            .any(|b| *b != 0)
    {
        return Err(-EBADMSG);
    }
    let q = find_part(m, start, n).ok_or(-EBADMSG)?;
    if n > 0 && q.is_null() {
        return Err(-EBADMSG);
    }
    *rindex = end;
    Ok(q)
}

macro_rules! peek {
    ($m:expr, $rindex:expr, $align:expr, $n:expr) => {
        match message_peek_body($m, $rindex, $align, $n) {
            Ok(q) => q,
            Err(r) => return r,
        }
    };
}

/// Whether there is a string of this length, which may have to be more than a string.
pub(super) unsafe fn validate(
    s: *const u8,
    l: usize,
    is_valid: impl Fn(*const c_char) -> bool,
) -> bool {
    let s = std::slice::from_raw_parts(s, l + 1);
    s.iter().position(|b| *b == 0) == Some(l) && is_valid(s.as_ptr().cast())
}

pub(super) fn is_utf8(s: *const c_char) -> bool {
    // SAFETY: validate() has checked the end.
    utf8_is_valid(unsafe { cs(s) })
}

pub(super) fn is_signature(s: *const c_char) -> bool {
    // SAFETY: likewise.
    unsafe { signature_is_valid(s, true) }
}

pub(super) fn is_object_path(s: *const c_char) -> bool {
    // SAFETY: likewise.
    unsafe { object_path_is_valid(s) }
}

/// The signature at `rindex`: of a variant, or as a value.
unsafe fn message_peek_signature(
    m: *mut sd_bus_message,
    rindex: &mut usize,
) -> Result<*const c_char, c_int> {
    let l = *message_peek_body(m, rindex, 1, 1)?;
    if l == u8::MAX {
        return Err(-EBADMSG);
    }
    let l = usize::from(l);
    let q = message_peek_body(m, rindex, 1, l + 1)?;
    if !validate(q, l, is_signature) {
        return Err(-EBADMSG);
    }
    Ok(q.cast())
}

unsafe fn message_peek_string(
    m: *mut sd_bus_message,
    rindex: &mut usize,
    is_valid: impl Fn(*const c_char) -> bool,
) -> Result<*const c_char, c_int> {
    let l = message_peek_body(m, rindex, 4, 4)?;
    let l = u32_of(m, l.cast::<u32>().read_unaligned());
    if l == u32::MAX {
        return Err(-EBADMSG);
    }
    let l = l as usize;
    let q = message_peek_body(m, rindex, 1, l + 1)?;
    if !validate(q, l, is_valid) {
        return Err(-EBADMSG);
    }
    Ok(q.cast())
}

unsafe fn put<T>(ret: *mut c_void, value: T) {
    if !ret.is_null() {
        ret.cast::<T>().write_unaligned(value);
    }
}

unsafe fn advance(c: *mut BusMessageContainer, n: usize) {
    if (*c).enclosing != SD_BUS_TYPE_ARRAY {
        (*c).index += n;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_read_basic(
    m: *mut sd_bus_message,
    type_: c_char,
    ret: *mut c_void,
) -> c_int {
    let type_ = type_ as u8;
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    assert_return!(bus_type_is_basic(type_), -EINVAL);

    if message_end_of_signature(m) {
        return -ENXIO;
    }
    if message_end_of_array(m, (*m).rindex) {
        return 0;
    }
    let c = message_get_last_container(m);
    if next_type(c) != type_ {
        return -ENXIO;
    }

    let mut rindex = (*m).rindex;
    match type_ {
        SD_BUS_TYPE_STRING | SD_BUS_TYPE_OBJECT_PATH | SD_BUS_TYPE_SIGNATURE => {
            let s = match type_ {
                SD_BUS_TYPE_STRING => message_peek_string(m, &mut rindex, is_utf8),
                SD_BUS_TYPE_OBJECT_PATH => message_peek_string(m, &mut rindex, is_object_path),
                _ => message_peek_signature(m, &mut rindex),
            };
            match s {
                Ok(s) => put(ret, s),
                Err(r) => return r,
            }
        }
        _ => {
            let q = peek!(m, &mut rindex, alignment_of(type_), size_of_type(type_));
            let u32_at = || q.cast::<u32>().read_unaligned();
            match type_ {
                SD_BUS_TYPE_BYTE => put(ret, *q),
                SD_BUS_TYPE_BOOLEAN => put(ret, c_int::from(u32_at() != 0)),
                SD_BUS_TYPE_INT16 | SD_BUS_TYPE_UINT16 => {
                    put(ret, u16_of(m, q.cast::<u16>().read_unaligned()));
                }
                SD_BUS_TYPE_INT32 | SD_BUS_TYPE_UINT32 => put(ret, u32_of(m, u32_at())),
                SD_BUS_TYPE_UNIX_FD => {
                    let j = u32_of(m, u32_at()) as usize;
                    if j >= (*m).n_fds {
                        return -EBADMSG;
                    }
                    put(ret, *(*m).fds.add(j));
                }
                _ => put(ret, u64_of(m, q.cast::<u64>().read_unaligned())),
            }
        }
    }

    (*m).rindex = rindex;
    advance(c, 1);
    1
}

/// Whether the next type is this container.
unsafe fn container_is_next(
    c: *const BusMessageContainer,
    begin: u8,
    contents: &[u8],
    end: &[u8],
) -> bool {
    if (*c).signature.is_null() {
        return false;
    }
    cs((*c).signature.add((*c).index))
        .strip_prefix(&[begin])
        .and_then(|s| s.strip_prefix(contents))
        .is_some_and(|s| s.starts_with(end))
}

unsafe fn bus_message_enter_array(
    m: *mut sd_bus_message,
    c: *mut BusMessageContainer,
    contents: *const c_char,
    ret_array_size: &mut *mut u32,
) -> c_int {
    if !signature_is_single(contents, true) {
        return -EINVAL;
    }
    if !container_is_next(c, SD_BUS_TYPE_ARRAY, cs(contents), b"") {
        return -ENXIO;
    }
    let mut rindex = (*m).rindex;
    let q = peek!(m, &mut rindex, 4, 4);
    if u32_of(m, q.cast::<u32>().read_unaligned()) > BUS_ARRAY_MAX_SIZE {
        return -EBADMSG;
    }
    peek!(m, &mut rindex, alignment_of(*contents as u8), 0);
    *ret_array_size = q.cast();
    (*m).rindex = rindex;
    advance(c, 1 + libc::strlen(contents));
    1
}

unsafe fn bus_message_enter_variant(
    m: *mut sd_bus_message,
    c: *mut BusMessageContainer,
    contents: *const c_char,
) -> c_int {
    if !signature_is_single(contents, false) {
        return -EINVAL;
    }
    if next_type(c) != SD_BUS_TYPE_VARIANT {
        return -ENXIO;
    }
    let mut rindex = (*m).rindex;
    let s = match message_peek_signature(m, &mut rindex) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !streq(s, contents) {
        return -ENXIO;
    }
    (*m).rindex = rindex;
    advance(c, 1);
    1
}

/// Structs, and entries of dictionaries if `dict_entry`.
unsafe fn bus_message_enter_struct(
    m: *mut sd_bus_message,
    c: *mut BusMessageContainer,
    contents: *const c_char,
    dict_entry: bool,
) -> c_int {
    let (begin, end) = if dict_entry {
        if !signature_is_pair(contents) {
            return -EINVAL;
        }
        if (*c).enclosing != SD_BUS_TYPE_ARRAY {
            return -ENXIO;
        }
        if next_type(c) == 0 {
            return 0;
        }
        (SD_BUS_TYPE_DICT_ENTRY_BEGIN, SD_BUS_TYPE_DICT_ENTRY_END)
    } else {
        if !signature_is_valid(contents, false) {
            return -EINVAL;
        }
        (SD_BUS_TYPE_STRUCT_BEGIN, SD_BUS_TYPE_STRUCT_END)
    };
    if !container_is_next(c, begin, cs(contents), &[end]) {
        return -ENXIO;
    }
    peek!(m, &mut (*m).rindex, 8, 0);
    advance(c, 1 + libc::strlen(contents) + 1);
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_enter_container(
    m: *mut sd_bus_message,
    type_: c_char,
    contents: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    assert_return!(type_ != 0 || contents.is_null(), -EINVAL);

    let (mut type_, mut contents) = (type_, contents);
    if type_ == 0 || contents.is_null() {
        let (mut next, mut its_contents) = (0, ptr::null());
        check!(sd_bus_message_peek_type(
            m,
            &raw mut next,
            &raw mut its_contents
        ));
        if type_ != 0 && type_ != next {
            return -ENXIO;
        }
        (type_, contents) = (next, its_contents);
    }

    // The specification allows 32 structs and 32 arrays, which is checked for each signature, and has no limit for variants in
    // variants. This is one for all of them together, so that nobody can make us use all memory.
    if (*m).containers.len() >= BUS_CONTAINER_DEPTH {
        return -EBADMSG;
    }
    if message_end_of_signature(m) {
        return -ENXIO;
    }
    if message_end_of_array(m, (*m).rindex) {
        return 0;
    }

    let c = message_get_last_container(m);
    let type_ = type_ as u8;
    let mut signature = Owned::<c_char>::NULL;
    if contents.is_null() {
        // No container is next. Nothing below accepts its type, but C passes NULL to strdup() first.
        return -EINVAL;
    }
    signature.0 = strdup(contents);
    if signature.0.is_null() {
        return -ENOMEM;
    }
    (*c).saved_index = (*c).index;
    let before = (*m).rindex;
    let mut array_size = ptr::null_mut();
    let r = match type_ {
        SD_BUS_TYPE_ARRAY => bus_message_enter_array(m, c, signature.0, &mut array_size),
        SD_BUS_TYPE_VARIANT => bus_message_enter_variant(m, c, signature.0),
        SD_BUS_TYPE_STRUCT => bus_message_enter_struct(m, c, signature.0, false),
        SD_BUS_TYPE_DICT_ENTRY => bus_message_enter_struct(m, c, signature.0, true),
        _ => -EINVAL,
    };
    if r <= 0 {
        return r;
    }
    (*m).containers.push(BusMessageContainer {
        enclosing: type_,
        signature: signature.take(),
        before,
        begin: (*m).rindex,
        end: (*m).rindex,
        array_size,
        ..BusMessageContainer::ZERO
    });
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_exit_container(m: *mut sd_bus_message) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    assert_return!(!(*m).containers.is_empty(), -ENXIO);
    let c = message_get_last_container(m);
    let at_end = if (*c).enclosing == SD_BUS_TYPE_ARRAY {
        (*c).begin + array_size(m, c) == (*m).rindex
    } else {
        next_type(c) == 0
    };
    if !at_end {
        return -EBUSY;
    }
    message_free_last_container(m);
    1
}

/// Back to where the container begins, as if nobody had entered it.
unsafe fn message_quit_container(m: *mut sd_bus_message) {
    let c = message_get_last_container(m);
    (*m).rindex = (*c).before;
    message_free_last_container(m);
    let c = message_get_last_container(m);
    (*c).index = (*c).saved_index;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_peek_type(
    m: *mut sd_bus_message,
    ret_type: *mut c_char,
    ret_contents: *mut *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);

    let ret = |type_: u8, contents: *const c_char| {
        crate::ffi::put(ret_contents, contents);
        crate::ffi::put(ret_type, type_ as c_char);
    };
    if at_end(m) {
        ret(0, ptr::null());
        return 0;
    }
    let c = message_get_last_container(m);
    let t = next_type(c);
    if bus_type_is_basic(t) {
        ret(t, ptr::null());
        return 1;
    }

    let mut contents = ptr::null();
    let type_ = match t {
        SD_BUS_TYPE_ARRAY | SD_BUS_TYPE_STRUCT_BEGIN | SD_BUS_TYPE_DICT_ENTRY_BEGIN => {
            let s = (*c).signature.add((*c).index);
            if !ret_contents.is_null() {
                let Container {
                    contents: inner, ..
                } = match container_at(s) {
                    Ok(container) => container,
                    Err(r) => return r,
                };
                if free_and_strdup(&raw mut (*c).peeked_signature, inner.as_ptr()) < 0 {
                    return -ENOMEM;
                }
                contents = (*c).peeked_signature;
            }
            match t {
                SD_BUS_TYPE_ARRAY => SD_BUS_TYPE_ARRAY,
                SD_BUS_TYPE_STRUCT_BEGIN => SD_BUS_TYPE_STRUCT,
                _ => SD_BUS_TYPE_DICT_ENTRY,
            }
        }
        SD_BUS_TYPE_VARIANT => {
            if !ret_contents.is_null() {
                let mut rindex = (*m).rindex;
                contents = match message_peek_signature(m, &mut rindex) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
            }
            SD_BUS_TYPE_VARIANT
        }
        _ => return -EINVAL,
    };
    ret(type_, contents);
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_rewind(m: *mut sd_bus_message, complete: c_int) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    let c;
    if complete != 0 {
        message_reset_containers(m);
        (*m).rindex = 0;
        c = message_get_last_container(m);
    } else {
        c = message_get_last_container(m);
        (*c).index = 0;
        (*m).rindex = (*c).begin;
    }
    (!isempty((*c).signature)).into()
}

/// A container cannot be entered if the array around it has ended. That is fine only if it is the first thing to read.
macro_rules! check_read {
    ($first:expr, $call:expr) => {
        if check!($call) == 0 {
            return if $first { 0 } else { -ENXIO };
        }
    };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_readv(
    m: *mut sd_bus_message,
    types: *const c_char,
    mut ap: VaList<'_>,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    assert_return!(!types.is_null(), -EINVAL);
    if *types == 0 {
        return 0;
    }

    let mut stack = Vec::new();
    let mut at = Types {
        types,
        n_struct: libc::strlen(types),
        n_array: c_uint::MAX,
    };
    let mut first = true;
    loop {
        if at.at_end() {
            let Some(outer) = stack.pop() else {
                return 1;
            };
            at = outer;
            check!(sd_bus_message_exit_container(m));
            first = false;
            continue;
        }

        let t = at.next();
        match *t as u8 {
            SD_BUS_TYPE_VARIANT => {
                let s = ap.next_arg::<*const c_char>();
                if s.is_null() {
                    return -EINVAL;
                }
                check_read!(first, sd_bus_message_enter_container(m, *t, s));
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
                check_read!(
                    first,
                    sd_bus_message_enter_container(m, c.type_ as c_char, c.contents.as_ptr())
                );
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
            type_ if bus_type_is_basic(type_) => {
                let p = ap.next_arg::<*mut c_void>();
                check_read!(first, sd_bus_message_read_basic(m, *t, p));
            }
            _ => return -EINVAL,
        }
        first = false;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_read(
    m: *mut sd_bus_message,
    types: *const c_char,
    args: ...
) -> c_int {
    sd_bus_message_readv(m, types, args)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_skip(
    m: *mut sd_bus_message,
    types: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);

    if types.is_null() {
        // Exactly one element.
        if message_end_of_signature(m) {
            return -ENXIO;
        }
        if message_end_of_array(m, (*m).rindex) {
            return 0;
        }
        let c = message_get_last_container(m);
        let s = (*c).signature.add((*c).index);
        let mut l = 0;
        check!(signature_element_length(s, &mut l));
        let element = Owned::<c_char>(strndup(s, l));
        return if element.0.is_null() {
            -ENOMEM
        } else {
            sd_bus_message_skip(m, element.0)
        };
    }

    let t = *types as u8;
    let rest = match t {
        0 => return 0,
        SD_BUS_TYPE_ARRAY | SD_BUS_TYPE_STRUCT_BEGIN | SD_BUS_TYPE_DICT_ENTRY_BEGIN => {
            let c = match container_at(types) {
                Ok(c) => c,
                Err(r) => return r,
            };
            let contents = c.contents.as_ptr();
            if check!(sd_bus_message_enter_container(
                m,
                c.type_ as c_char,
                contents
            )) == 0
            {
                return 0;
            }
            // An array goes on until nothing is left.
            while check!(sd_bus_message_skip(m, contents)) > 0 && t == SD_BUS_TYPE_ARRAY {}
            check!(sd_bus_message_exit_container(m));
            c.length
        }
        SD_BUS_TYPE_VARIANT => {
            let (mut x, mut contents) = (0, ptr::null());
            if check!(sd_bus_message_peek_type(m, &raw mut x, &raw mut contents)) == 0 {
                return 0;
            }
            if x as u8 != SD_BUS_TYPE_VARIANT {
                return -ENXIO;
            }
            if check!(sd_bus_message_enter_container(m, x, contents)) == 0 {
                return 0;
            }
            let r = check!(sd_bus_message_skip(m, contents));
            assert!(r != 0, "a variant is never empty");
            check!(sd_bus_message_exit_container(m));
            1
        }
        t if bus_type_is_basic(t) => {
            if check!(sd_bus_message_read_basic(m, *types, ptr::null_mut())) == 0 {
                return 0;
            }
            1
        }
        _ => return -EINVAL,
    };
    check!(sd_bus_message_skip(m, types.add(rest)));
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_read_array(
    m: *mut sd_bus_message,
    type_: c_char,
    ret_ptr: *mut *const c_void,
    ret_size: *mut usize,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    assert_return!(bus_type_is_trivial(type_ as u8), -EINVAL);
    assert_return!(!ret_ptr.is_null(), -EINVAL);
    assert_return!(!ret_size.is_null(), -EINVAL);
    assert_return!(!bus_message_need_bswap(m), -EOPNOTSUPP);

    let contents = [type_, 0];
    if check!(sd_bus_message_enter_container(
        m,
        SD_BUS_TYPE_ARRAY as c_char,
        contents.as_ptr()
    )) == 0
    {
        *ret_ptr = ptr::null();
        *ret_size = 0;
        return 0;
    }
    let align = alignment_of(type_ as u8);
    let size = array_size(m, message_get_last_container(m));
    // Not NULL, and aligned.
    let mut p: *const u8 = ptr::without_provenance(align);
    let mut r = 0;
    if size > 0 {
        match message_peek_body(m, &mut (*m).rindex, align, size) {
            Ok(q) => p = q,
            Err(e) => r = e,
        }
    }
    if r >= 0 {
        r = sd_bus_message_exit_container(m);
    }
    if r < 0 {
        message_quit_container(m);
        return r;
    }
    *ret_ptr = p.cast();
    *ret_size = size;
    1
}

/// Whether this is an array of strings of any kind.
unsafe fn is_strv(type_: c_char, contents: *const c_char) -> bool {
    type_ as u8 == SD_BUS_TYPE_ARRAY && matches!(opt_cs(contents), Some(b"s" | b"o" | b"g"))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_read_strv_extend(
    m: *mut sd_bus_message,
    l: *mut *mut *mut c_char,
) -> c_int {
    assert!(!m.is_null() && !l.is_null(), "C has an assertion here too");
    let (mut type_, mut contents) = (0, ptr::null());
    check!(sd_bus_message_peek_type(
        m,
        &raw mut type_,
        &raw mut contents
    ));
    if !is_strv(type_, contents) {
        return -ENXIO;
    }
    // The next peek frees the string.
    let element = *contents;
    if check!(sd_bus_message_enter_container(m, type_, ptr::null())) == 0 {
        return 0;
    }
    let mut n = strv_length(*l);
    let mut s: *const c_char = ptr::null();
    while check!(sd_bus_message_read_basic(m, element, (&raw mut s).cast())) > 0 {
        check!(strv_extend_with_size(l, &mut n, s));
    }
    check!(sd_bus_message_exit_container(m));
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_read_strv(
    m: *mut sd_bus_message,
    ret: *mut *mut *mut c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    assert_return!(!ret.is_null(), -EINVAL);
    let mut l = Owned::NULL;
    let r = sd_bus_message_read_strv_extend(m, l.out());
    if r > 0 {
        *ret = l.take();
    }
    r
}

/// Rewinds, and goes to the argument with this number if everything before it is a string or a list of them.
unsafe fn bus_message_get_arg_skip(
    m: *mut sd_bus_message,
    i: usize,
) -> Result<(c_char, *const c_char), c_int> {
    let r = sd_bus_message_rewind(m, 1);
    if r < 0 {
        return Err(r);
    }
    let mut j = 0;
    loop {
        let (mut type_, mut contents) = (0, ptr::null());
        let r = sd_bus_message_peek_type(m, &raw mut type_, &raw mut contents);
        if r <= 0 {
            return Err(if r < 0 { r } else { -ENXIO });
        }
        if !is_string(type_) && !is_strv(type_, contents) {
            return Err(-ENXIO);
        }
        if j >= i {
            return Ok((type_, contents));
        }
        let r = sd_bus_message_skip(m, ptr::null());
        if r < 0 {
            return Err(r);
        }
        j += 1;
    }
}

fn is_string(type_: c_char) -> bool {
    matches!(
        type_ as u8,
        SD_BUS_TYPE_STRING | SD_BUS_TYPE_OBJECT_PATH | SD_BUS_TYPE_SIGNATURE
    )
}

pub(in super::super) unsafe fn bus_message_get_arg(
    m: *mut sd_bus_message,
    i: usize,
) -> Result<*const c_char, c_int> {
    let (type_, _) = bus_message_get_arg_skip(m, i)?;
    if !is_string(type_) {
        return Err(-ENXIO);
    }
    let mut s: *const c_char = ptr::null();
    let r = sd_bus_message_read_basic(m, type_, (&raw mut s).cast());
    if r < 0 { Err(r) } else { Ok(s) }
}

pub(in super::super) unsafe fn bus_message_get_arg_strv(
    m: *mut sd_bus_message,
    i: usize,
    ret: *mut *mut *mut c_char,
) -> c_int {
    match bus_message_get_arg_skip(m, i) {
        Ok((type_, contents)) if is_strv(type_, contents) => sd_bus_message_read_strv(m, ret),
        Ok(_) => -ENXIO,
        Err(r) => r,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_get_signature(
    m: *mut sd_bus_message,
    complete: c_int,
) -> *const c_char {
    assert_return!(!m.is_null(), ptr::null());
    let c = if complete == 0 {
        message_get_last_container(m)
    } else {
        &raw mut (*m).root_container
    };
    strempty((*c).signature)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_is_empty(m: *mut sd_bus_message) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    isempty((*m).root_container.signature).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_has_signature(
    m: *mut sd_bus_message,
    signature: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    streq(strempty((*m).root_container.signature), strempty(signature)).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_copy(
    m: *mut sd_bus_message,
    source: *mut sd_bus_message,
    all: c_int,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(!source.is_null(), -EINVAL);
    assert_return!(!(*m).sealed, -EPERM);
    assert_return!((*source).sealed, -EPERM);

    let mut done_something = 0;
    loop {
        let (mut type_, mut contents) = (0, ptr::null());
        if check!(sd_bus_message_peek_type(
            source,
            &raw mut type_,
            &raw mut contents
        )) == 0
        {
            return done_something;
        }
        done_something = 1;
        if bus_type_is_container(type_ as u8) {
            check!(sd_bus_message_enter_container(source, type_, contents));
            check!(sd_bus_message_open_container(m, type_, contents));
            check!(sd_bus_message_copy(m, source, 1));
            check!(sd_bus_message_close_container(m));
            check!(sd_bus_message_exit_container(source));
            continue;
        }
        let mut basic = 0u64;
        let r = check!(sd_bus_message_read_basic(
            source,
            type_,
            (&raw mut basic).cast()
        ));
        assert!(r > 0, "peeked at right before");
        let p = if is_string(type_) {
            (&raw const basic).cast::<*const c_void>().read()
        } else {
            (&raw const basic).cast()
        };
        check!(sd_bus_message_append_basic(m, type_, p));
        if all == 0 {
            return done_something;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_verify_type(
    m: *mut sd_bus_message,
    type_: c_char,
    contents: *const c_char,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!((*m).sealed, -EPERM);
    assert_return!(type_ == 0 || bus_type_is_valid(type_ as u8), -EINVAL);
    assert_return!(
        contents.is_null() || signature_is_valid(contents, true),
        -EINVAL
    );
    assert_return!(type_ != 0 || !contents.is_null(), -EINVAL);
    assert_return!(
        contents.is_null() || type_ == 0 || bus_type_is_container(type_ as u8),
        -EINVAL
    );
    let (mut t, mut c) = (0, ptr::null());
    if check!(sd_bus_message_peek_type(m, &raw mut t, &raw mut c)) == 0 {
        return 0;
    }
    ((type_ == 0 || type_ == t) && (contents.is_null() || streq_ptr(contents, c))).into()
}
