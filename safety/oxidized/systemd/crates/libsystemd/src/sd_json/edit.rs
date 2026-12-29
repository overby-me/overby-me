//! What replaces the caller's variant by a changed one. Variants themselves only change if nobody else can see it.

use std::cmp::Ordering;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::slice;

use sd_basic::Errno;

use super::{
    ARRAY, CResult, DEPTH_MAX, EINVAL, EMBEDDED, NORMALIZED, NULL, OBJECT, Ptr, SORTED, STRING,
    Variant, build, code, depth, dereference, greedy_realloc, has, has_type, is_blank,
    is_normalized, is_regular, new_array, new_array_strv, new_boolean, new_integer, new_object,
    new_stringn, new_text, new_unsigned, propagate_sensitive, put_element, replace,
    sd_json_variant_by_index, sd_json_variant_by_key, sd_json_variant_elements,
    sd_json_variant_equal, sd_json_variant_is_sorted, sd_json_variant_string, set_flag,
    strv_length,
};
use crate::ffi::{assert_return, neg};
use crate::sd_id128::sd_id128_t;
use sd_basic::id128::Id128;

/// The elements, borrowed from `v`.
unsafe fn elements(v: Ptr) -> Vec<Ptr> {
    (0..sd_json_variant_elements(v))
        .map(|i| sd_json_variant_by_index(v, i))
        .collect()
}

/// Keys and values, borrowed from `v`, without the pairs whose key is to be dropped.
unsafe fn pairs_without(v: Ptr, mut drop: impl FnMut(*const c_char) -> bool) -> CResult<Vec<Ptr>> {
    let mut l = Vec::with_capacity(sd_json_variant_elements(v) + 2);
    for pair in elements(v).as_chunks::<2>().0 {
        if !has_type(pair[0], STRING) {
            return Err(EINVAL);
        }
        if !drop(sd_json_variant_string(pair[0])) {
            l.extend_from_slice(pair);
        }
    }
    Ok(l)
}

/// An object of these replaces `*v`, and is as secret as that.
unsafe fn replace_object(v: *mut Ptr, elements: &[Ptr]) -> CResult {
    let w = new_object(elements.as_ptr(), elements.len())?;
    propagate_sensitive(*v, w.as_ptr());
    replace(v, w);
    Ok(())
}

unsafe fn filter(v: *mut Ptr, to_remove: *const *mut c_char) -> CResult<c_int> {
    if is_blank(*v, OBJECT) {
        return Ok(0);
    }
    if !has_type(*v, OBJECT) {
        return Err(EINVAL);
    }
    let n = strv_length(to_remove);
    if n == 0 {
        return Ok(0);
    }
    let to_remove = slice::from_raw_parts(to_remove, n);
    let mut removed = 0;
    let l = pairs_without(*v, |key| {
        let found = to_remove.iter().any(|s| libc::strcmp(*s, key) == 0);
        removed += c_int::from(found);
        found
    })?;
    if removed > 0 {
        replace_object(v, &l)?;
    }
    Ok(removed)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_filter(v: *mut Ptr, to_remove: *mut *mut c_char) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(filter(v, to_remove))
}

unsafe fn set_field(v: *mut Ptr, field: *const c_char, value: Ptr) -> CResult<c_int> {
    assert_return!(!v.is_null(), Err(EINVAL));
    assert_return!(!field.is_null(), Err(EINVAL));
    let mut l = if is_blank(*v, OBJECT) {
        Vec::with_capacity(2)
    } else if has_type(*v, OBJECT) {
        pairs_without(*v, |key| libc::strcmp(key, field) == 0)?
    } else {
        return Err(EINVAL);
    };
    let key = Variant::string(CStr::from_ptr(field))?;
    l.extend([key.as_ptr(), value]);
    replace_object(v, &l)?;
    Ok(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_set_field(
    v: *mut Ptr,
    field: *const c_char,
    value: Ptr,
) -> c_int {
    code(set_field(v, field, value))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_set_fieldb(
    v: *mut Ptr,
    field: *const c_char,
    mut args: ...
) -> c_int {
    code(build(&mut args).and_then(|w| set_field(v, field, w.as_ptr())))
}

unsafe fn set_field_new(v: *mut Ptr, field: *const c_char, value: CResult<Variant>) -> c_int {
    code(value.and_then(|value| set_field(v, field, value.as_ptr())))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_set_field_string(
    v: *mut Ptr,
    field: *const c_char,
    value: *const c_char,
) -> c_int {
    set_field_new(v, field, new_stringn(value, usize::MAX))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_set_field_id128(
    v: *mut Ptr,
    field: *const c_char,
    value: sd_id128_t,
) -> c_int {
    set_field_new(v, field, new_text(&Id128::from(value).to_string()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_set_field_uuid(
    v: *mut Ptr,
    field: *const c_char,
    value: sd_id128_t,
) -> c_int {
    set_field_new(v, field, new_text(&Id128::from(value).to_uuid_string()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_set_field_integer(
    v: *mut Ptr,
    field: *const c_char,
    value: i64,
) -> c_int {
    set_field_new(v, field, new_integer(value))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_set_field_unsigned(
    v: *mut Ptr,
    field: *const c_char,
    value: u64,
) -> c_int {
    set_field_new(v, field, new_unsigned(value))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_set_field_boolean(
    v: *mut Ptr,
    field: *const c_char,
    b: c_int,
) -> c_int {
    set_field_new(v, field, Ok(new_boolean(b != 0)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_set_field_strv(
    v: *mut Ptr,
    field: *const c_char,
    l: *mut *mut c_char,
) -> c_int {
    set_field_new(v, field, new_array_strv(l))
}

unsafe fn merge_object(v: *mut Ptr, m: Ptr) -> CResult<c_int> {
    let m = dereference(m);
    let v_blank = is_blank(*v, OBJECT);
    let m_blank = is_blank(m, OBJECT);
    if (!v_blank && !has_type(*v, OBJECT)) || (!m_blank && !has_type(m, OBJECT)) {
        return Err(EINVAL);
    }
    if m_blank {
        return Ok(0);
    }
    if v_blank {
        replace(v, Variant::new_ref(m));
        return Ok(1);
    }
    let mut l = pairs_without(*v, |key| !sd_json_variant_by_key(m, key).is_null())?;
    l.extend(elements(m));
    let w = new_object(l.as_ptr(), l.len())?;
    propagate_sensitive(*v, w.as_ptr());
    propagate_sensitive(m, w.as_ptr());
    replace(v, w);
    Ok(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_merge_object(v: *mut Ptr, m: Ptr) -> c_int {
    code(merge_object(v, m))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_merge_objectb(v: *mut Ptr, mut args: ...) -> c_int {
    code(build(&mut args).and_then(|w| merge_object(v, w.as_ptr())))
}

/// 0 for what is not reference counted itself.
unsafe fn n_ref(v: Ptr) -> u32 {
    if !is_regular(v) || has(v, EMBEDDED) {
        return 0;
    }
    (*v).head.n_ref
}

/// Without copying the array, for one that nobody else has.
unsafe fn append_in_place(v: *mut Ptr, element: Ptr) -> CResult {
    // Before anything moves: this can still fail.
    if depth(element) >= DEPTH_MAX {
        return Err(-libc::ELNRNG);
    }
    let n = sd_json_variant_elements(*v);
    let old = (*v).addr();
    greedy_realloc(v, n + 2)?;
    if (*v).addr() != old {
        for i in 0..n {
            (*(*v).add(1 + i)).head.parent = *v;
        }
    }
    put_element(*v, element)?;
    if !is_normalized(element) {
        set_flag(*v, NORMALIZED, false);
    }
    Ok(())
}

pub(crate) unsafe fn append_array(v: *mut Ptr, element: Ptr) -> CResult {
    assert_return!(!v.is_null(), Err(EINVAL));
    assert_return!(!element.is_null(), Err(EINVAL));
    if !(*v).is_null() && !has_type(*v, NULL) && !has_type(*v, ARRAY) {
        return Err(EINVAL);
    }
    if sd_json_variant_elements(*v) > 0 && n_ref(*v) == 1 {
        // This increases the count if the element is the array or a part of it. Then it has to stay where it is.
        let _element = Variant::new_ref(element);
        if n_ref(*v) == 1 {
            return append_in_place(v, element);
        }
    }
    let mut l = elements(*v);
    l.push(element);
    let w = new_array(l.as_ptr(), l.len())?;
    propagate_sensitive(*v, w.as_ptr());
    replace(v, w);
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_append_array(v: *mut Ptr, element: Ptr) -> c_int {
    code(append_array(v, element).map(|()| 0))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_append_arrayb(v: *mut Ptr, mut args: ...) -> c_int {
    code(
        build(&mut args)
            .and_then(|w| append_array(v, w.as_ptr()))
            .map(|()| 0),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_find(haystack: Ptr, needle: Ptr) -> Ptr {
    if !has_type(haystack, ARRAY) {
        return std::ptr::null_mut();
    }
    (0..sd_json_variant_elements(haystack))
        .map(|i| sd_json_variant_by_index(haystack, i))
        .find(|i| sd_json_variant_equal(*i, needle) != 0)
        .unwrap_or_default()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_append_array_nodup(v: *mut Ptr, element: Ptr) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    if !sd_json_variant_find(*v, element).is_null() {
        return 0;
    }
    sd_json_variant_append_array(v, element)
}

unsafe extern "C" fn compare_keys(x: *const c_void, y: *const c_void) -> c_int {
    let (a, b) = (x.cast::<Ptr>().read(), y.cast::<Ptr>().read());
    if !has_type(a, STRING) || !has_type(b, STRING) {
        return match a.cmp(&b) {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        };
    }
    libc::strcmp(sd_json_variant_string(a), sd_json_variant_string(b))
}

/// With libc's algorithm, since [`sd_json_variant_normalize`] can show the order of those that are equal.
unsafe fn sort_pairs(l: &mut [Ptr]) {
    libc::qsort(
        l.as_mut_ptr().cast(),
        l.len() / 2,
        2 * size_of::<Ptr>(),
        Some(compare_keys),
    );
}

unsafe fn sort(v: *mut Ptr) -> CResult<c_int> {
    if sd_json_variant_is_sorted(*v) != 0 {
        return Ok(0);
    }
    let mut l = elements(*v);
    sort_pairs(&mut l);
    let n = new_object(l.as_ptr(), l.len())?;
    propagate_sensitive(*v, n.as_ptr());
    if !has(n.as_ptr(), SORTED) {
        // The same key twice.
        return Err(neg(Errno::ENOTUNIQ));
    }
    replace(v, n);
    Ok(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_sort(v: *mut Ptr) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(sort(v))
}

unsafe fn normalize(v: *mut Ptr) -> CResult<c_int> {
    if is_normalized(*v) {
        return Ok(0);
    }
    if !has_type(*v, OBJECT) && !has_type(*v, ARRAY) {
        return Err(neg(Errno::EMEDIUMTYPE));
    }
    let mut held = Vec::new();
    for e in elements(*v) {
        let mut e = Variant::new_ref(e);
        normalize(e.as_mut_ptr())?;
        held.push(e);
    }
    let mut l: Vec<Ptr> = held.iter().map(Variant::as_ptr).collect();
    // Also those of an array, two by two. That is a mistake of upstream, but the order of the result is part of what programs hash.
    sort_pairs(&mut l);
    let n = if has_type(*v, OBJECT) {
        new_object(l.as_ptr(), l.len())?
    } else {
        new_array(l.as_ptr(), l.len())?
    };
    propagate_sensitive(*v, n.as_ptr());
    if !is_normalized(n.as_ptr()) {
        // The same key twice, or a real, somewhere in it.
        return Err(neg(Errno::ENOTUNIQ));
    }
    replace(v, n);
    Ok(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_normalize(v: *mut Ptr) -> c_int {
    assert_return!(!v.is_null(), EINVAL);
    code(normalize(v))
}
