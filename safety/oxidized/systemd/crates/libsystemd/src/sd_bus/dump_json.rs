//! `bus-dump-json.c`: a message as JSON, for programs.

use std::ffi::{CStr, CString, c_char, c_int};
use std::os::fd::BorrowedFd;
use std::ptr;

use nix::sys::stat::{FileStat, fstat};
use sd_basic::fd_util::fd_get_path;
use sd_basic::mountpoint_util::{
    MountId, is_name_to_handle_at_fatal_error, name_to_handle_at_try_fid,
};
use sd_basic::stat_util::{inode_type_to_string, stat_is_set};
use sd_basic::time::now;

use super::dump::DUMP_KNOWN_FLAGS;
use super::internal::bus_message_type_to_string;
use super::message::*;
use super::signature::*;
use super::types::*;
use super::util::*;
use crate::sd_json::{
    CResult, Variant, object, sd_json_variant, sd_json_variant_append_array,
    sd_json_variant_format, sd_json_variant_is_boolean, sd_json_variant_is_number,
    sd_json_variant_is_string, sd_json_variant_new_array, sd_json_variant_new_base64,
    sd_json_variant_new_boolean, sd_json_variant_new_integer, sd_json_variant_new_null,
    sd_json_variant_new_object, sd_json_variant_new_real, sd_json_variant_new_string,
    sd_json_variant_new_unsigned,
};

/// What a function returned, and the variant that it wrote if there was no error.
unsafe fn new(f: impl FnOnce(*mut *mut sd_json_variant) -> c_int) -> CResult<Variant> {
    let mut v = Variant::NULL;
    ok(f(v.as_mut_ptr()))?;
    Ok(v)
}

const fn ok(r: c_int) -> CResult<c_int> {
    if r < 0 { Err(r) } else { Ok(r) }
}

unsafe fn unsigned(u: u64) -> CResult<Variant> {
    new(|v| sd_json_variant_new_unsigned(v, u))
}

/// C passes unsigned numbers here as well.
unsafe fn integer(u: u64) -> CResult<Variant> {
    new(|v| sd_json_variant_new_integer(v, u.cast_signed()))
}

/// Null for NULL.
unsafe fn string(s: *const c_char) -> CResult<Variant> {
    new(|v| sd_json_variant_new_string(v, s))
}

unsafe fn null() -> CResult<Variant> {
    new(|v| sd_json_variant_new_null(v))
}

type Pairs = Vec<(&'static CStr, Variant)>;

unsafe fn build(pairs: &[(&'static CStr, Variant)]) -> CResult<Variant> {
    let pointers: Vec<_> = pairs.iter().map(|(k, v)| (*k, v.as_ptr())).collect();
    object(&pointers)
}

unsafe fn devnum(dev: libc::dev_t) -> CResult<Variant> {
    if dev == 0 {
        return null();
    }
    build(&[
        (c"major", unsigned(libc::major(dev).into())?),
        (c"minor", unsigned(libc::minor(dev).into())?),
    ])
}

unsafe fn stat(st: &FileStat) -> CResult<Variant> {
    if !stat_is_set(st) {
        return null();
    }
    let mut l: Pairs = vec![
        (c"dev", devnum(st.st_dev)?),
        (c"inode", unsigned(st.st_ino)?),
    ];
    // Anonymous inodes have none.
    if let Some(type_) = inode_type_to_string(st.st_mode).and_then(cstring) {
        l.push((c"type", string(type_.as_ptr())?));
    }
    let mode = cstring(format!("{:04o}", st.st_mode & !libc::S_IFMT)).unwrap_or_default();
    l.push((c"mode", string(mode.as_ptr())?));
    l.push((c"linkCount", unsigned(st.st_nlink)?));
    l.push((c"uid", unsigned(st.st_uid.into())?));
    l.push((c"gid", unsigned(st.st_gid.into())?));
    if matches!(st.st_mode & libc::S_IFMT, libc::S_IFCHR | libc::S_IFBLK) {
        l.push((c"rdev", devnum(st.st_rdev)?));
    }
    l.push((c"size", unsigned(st.st_size.cast_unsigned())?));
    l.push((c"blockSize", unsigned(st.st_blksize.cast_unsigned())?));
    l.push((c"blocks", unsigned(st.st_blocks.cast_unsigned())?));
    build(&l)
}

unsafe fn fd_info(fd: c_int) -> CResult<Variant> {
    let borrowed = BorrowedFd::borrow_raw(fd);
    let path = fd_get_path(borrowed).map_err(|e| match e {
        // Of sd-json, which does not take text that is no UTF-8 either.
        nix::errno::Errno::EILSEQ => -libc::EUCLEAN,
        e => -(e as c_int),
    })?;
    let path = cstring(path).unwrap_or_default();
    let st = stat(&fstat(borrowed).map_err(|e| -(e as c_int))?)?;
    let (mount_id, handle) =
        match name_to_handle_at_try_fid(borrowed, "", MountId::Old, libc::AT_EMPTY_PATH) {
            Ok(h) => {
                let bytes = &h.handle.bytes;
                let handle = build(&[
                    (
                        c"type",
                        new(|v| sd_json_variant_new_integer(v, h.handle.handle_type.into()))?,
                    ),
                    (
                        c"handle",
                        new(|v| sd_json_variant_new_base64(v, bytes.as_ptr().cast(), bytes.len()))?,
                    ),
                ])?;
                (h.mnt_id, handle)
            }
            Err(e) if is_name_to_handle_at_fatal_error(e) => return Err(-(e as c_int)),
            Err(_) => (None, null()?),
        };

    let mut l: Pairs = vec![
        (c"fd", new(|v| sd_json_variant_new_integer(v, fd.into()))?),
        (c"path", string(path.as_ptr())?),
        (c"stat", st),
    ];
    if let Some(id) = mount_id.filter(|id| *id >= 0) {
        l.push((
            c"mountId",
            new(|v| sd_json_variant_new_integer(v, id.into()))?,
        ));
    }
    l.push((c"fileHandle", handle));
    build(&l)
}

unsafe fn array_or_struct(m: *mut sd_bus_message) -> CResult<Variant> {
    let mut array = new(|v| sd_json_variant_new_array(v, ptr::null_mut(), 0))?;
    while ok(sd_bus_message_at_end(m, 0))? == 0 {
        let v = one(m)?;
        ok(sd_json_variant_append_array(array.as_mut_ptr(), v.as_ptr()))?;
    }
    Ok(array)
}

/// What a variant contains, or the whole message, with the signature of it.
unsafe fn typed(type_: *const c_char, value: Variant) -> CResult<Variant> {
    build(&[(c"type", string(type_)?), (c"data", value)])
}

unsafe fn dict_array(m: *mut sd_bus_message) -> CResult<Variant> {
    let mut elements: Vec<Variant> = Vec::new();
    while ok(sd_bus_message_at_end(m, 0))? == 0 {
        let (mut type_, mut contents) = (0, ptr::null());
        ok(sd_bus_message_peek_type(
            m,
            &raw mut type_,
            &raw mut contents,
        ))?;
        ok(sd_bus_message_enter_container(m, type_, contents))?;

        // Keys can be of any basic type on the bus.
        let mut key = one(m)?;
        if sd_json_variant_is_string(key.as_ptr()) == 0 {
            if sd_json_variant_is_number(key.as_ptr()) == 0
                && sd_json_variant_is_boolean(key.as_ptr()) == 0
            {
                return Err(-EINVAL);
            }
            let mut s = Malloced(ptr::null_mut());
            ok(sd_json_variant_format(key.as_ptr(), 0, &raw mut s.0))?;
            key = string(s.0)?;
        }
        elements.push(key);
        elements.push(one(m)?);
        ok(sd_bus_message_exit_container(m))?;
    }
    let mut pointers: Vec<_> = elements.iter().map(Variant::as_ptr).collect();
    new(|v| sd_json_variant_new_object(v, pointers.as_mut_ptr(), pointers.len()))
}

struct Malloced(*mut c_char);

impl Drop for Malloced {
    fn drop(&mut self) {
        // SAFETY: from `malloc()`, or NULL.
        unsafe { libc::free(self.0.cast()) };
    }
}

unsafe fn one(m: *mut sd_bus_message) -> CResult<Variant> {
    let (mut type_, mut contents) = (0, ptr::null());
    ok(sd_bus_message_peek_type(
        m,
        &raw mut type_,
        &raw mut contents,
    ))?;
    if matches!(
        type_ as u8,
        SD_BUS_TYPE_ARRAY | SD_BUS_TYPE_VARIANT | SD_BUS_TYPE_STRUCT
    ) {
        // The container owns it, and what follows may change that.
        let contents: CString = CStr::from_ptr(contents).into();
        ok(sd_bus_message_enter_container(m, type_, contents.as_ptr()))?;
        let v = match type_ as u8 {
            SD_BUS_TYPE_VARIANT => typed(contents.as_ptr(), one(m)?),
            SD_BUS_TYPE_ARRAY if contents.as_bytes().first() == Some(&b'{') => dict_array(m),
            _ => array_or_struct(m),
        }?;
        ok(sd_bus_message_exit_container(m))?;
        return Ok(v);
    }
    // Before anything is read, since that would be the end of a container or an entry of a dictionary.
    if !bus_type_is_basic(type_ as u8) {
        return Err(-EINVAL);
    }
    let mut basic = 0u64;
    let p = &raw mut basic;
    ok(sd_bus_message_read_basic(m, type_, p.cast()))?;
    match type_ as u8 {
        SD_BUS_TYPE_BYTE => unsigned(p.cast::<u8>().read().into()),
        SD_BUS_TYPE_BOOLEAN => new(|v| sd_json_variant_new_boolean(v, p.cast::<c_int>().read())),
        SD_BUS_TYPE_INT16 => new(|v| sd_json_variant_new_integer(v, p.cast::<i16>().read().into())),
        SD_BUS_TYPE_UINT16 => unsigned(p.cast::<u16>().read().into()),
        SD_BUS_TYPE_INT32 => new(|v| sd_json_variant_new_integer(v, p.cast::<i32>().read().into())),
        SD_BUS_TYPE_UINT32 => unsigned(p.cast::<u32>().read().into()),
        SD_BUS_TYPE_INT64 => integer(basic),
        SD_BUS_TYPE_UINT64 => unsigned(basic),
        SD_BUS_TYPE_DOUBLE => new(|v| sd_json_variant_new_real(v, p.cast::<f64>().read())),
        SD_BUS_TYPE_UNIX_FD => fd_info(p.cast::<c_int>().read()),
        _ => string(p.cast::<*const c_char>().read()),
    }
}

unsafe fn with_header(m: *mut sd_bus_message, payload: Variant) -> CResult<Variant> {
    let h = *(*m).header;
    let ts = if (*m).realtime == 0 {
        now(libc::CLOCK_REALTIME)
    } else {
        (*m).realtime
    };
    let type_ = bus_message_type_to_string(h.type_).map_or(ptr::null(), CStr::as_ptr);
    let endian = [h.endian as c_char, 0];
    let mut l: Pairs = vec![
        (c"type", string(type_)?),
        (c"endian", string(endian.as_ptr())?),
        (c"flags", integer(h.flags.into())?),
        (c"version", integer(h.version.into())?),
        (c"cookie", integer(bus_message_cookie(m))?),
    ];
    if (*m).reply_cookie != 0 {
        l.push((c"reply_cookie", integer((*m).reply_cookie)?));
    }
    l.push((c"timestamp-realtime", unsigned(ts)?));
    for (name, s) in [
        (c"sender", (*m).sender),
        (c"destination", (*m).destination),
        (c"path", (*m).path),
        (c"interface", (*m).interface),
        (c"member", (*m).member),
    ] {
        if !s.is_null() {
            l.push((name, string(s)?));
        }
    }
    for (name, u) in [
        (c"monotonic", (*m).monotonic),
        (c"realtime", (*m).realtime),
        (c"seqnum", (*m).seqnum),
    ] {
        if u != 0 {
            l.push((name, integer(u)?));
        }
    }
    if !(*m).error.name.is_null() {
        l.push((c"error_name", string((*m).error.name)?));
    }
    l.push((c"payload", payload));
    build(&l)
}

unsafe fn dump_json(m: *mut sd_bus_message, flags: u64) -> CResult<Variant> {
    let subtree = flags & SD_BUS_MESSAGE_DUMP_SUBTREE_ONLY != 0;
    ok(sd_bus_message_rewind(m, (!subtree).into()))?;
    let type_ = sd_bus_message_get_signature(m, (!subtree).into());
    if type_.is_null() {
        return Err(-EINVAL);
    }
    let v = typed(
        type_,
        if subtree {
            one(m)?
        } else {
            array_or_struct(m)?
        },
    )?;
    if flags & SD_BUS_MESSAGE_DUMP_WITH_HEADER == 0 {
        return Ok(v);
    }
    with_header(m, v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_dump_json(
    m: *mut sd_bus_message,
    flags: u64,
    ret: *mut *mut sd_json_variant,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(flags & !DUMP_KNOWN_FLAGS == 0, -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    match dump_json(m, flags) {
        Ok(v) => {
            ret.write(v.into_raw());
            0
        }
        Err(e) => e,
    }
}
