//! Messages from the wire.

use std::ffi::{CStr, c_char, c_int, c_void};

use sd_basic::log_debug;

use super::read::{is_object_path, is_signature, is_utf8, validate};
use super::*;

/// The next `n` bytes of the fields, and `rindex` behind them.
unsafe fn message_peek_fields(
    m: *mut sd_bus_message,
    rindex: &mut usize,
    align: usize,
    n: usize,
) -> Result<*const u8, c_int> {
    let start = align_to(*rindex, align);
    let end = start.checked_add(n).ok_or(-EBADMSG)?;
    if start > (*m).fields_size || end > (*m).fields_size {
        return Err(-EBADMSG);
    }
    let fields = (*m).header.cast::<u8>().add(HEADER_SIZE);
    if (*rindex..start).any(|k| *fields.add(k) != 0) {
        return Err(-EBADMSG);
    }
    *rindex = end;
    Ok(fields.add(start))
}

unsafe fn message_peek_field_uint32(
    m: *mut sd_bus_message,
    rindex: &mut usize,
) -> Result<u32, c_int> {
    let q = message_peek_fields(m, rindex, 4, 4)?;
    Ok(u32_of(m, q.cast::<u32>().read_unaligned()))
}

unsafe fn message_peek_field_string(
    m: *mut sd_bus_message,
    rindex: &mut usize,
    is_valid: impl Fn(&CStr) -> bool,
) -> Result<*const c_char, c_int> {
    let l = message_peek_field_uint32(m, rindex)?;
    if l == u32::MAX {
        return Err(-EBADMSG);
    }
    let l = l as usize;
    let q = message_peek_fields(m, rindex, 1, l + 1)?;
    if !validate(q, l, is_valid) {
        return Err(-EBADMSG);
    }
    Ok(q.cast())
}

unsafe fn message_peek_field_signature(
    m: *mut sd_bus_message,
    rindex: &mut usize,
) -> Result<*const c_char, c_int> {
    let l = *message_peek_fields(m, rindex, 1, 1)?;
    if l == u8::MAX {
        return Err(-EBADMSG);
    }
    let l = usize::from(l);
    let q = message_peek_fields(m, rindex, 1, l + 1)?;
    if !validate(q, l, is_signature) {
        return Err(-EBADMSG);
    }
    Ok(q.cast())
}

/// Skips a field that nobody knows. As in C it is an error if there is a struct in it: of dictionaries only empty ones pass.
unsafe fn message_skip_fields(
    m: *mut sd_bus_message,
    rindex: &mut usize,
    array_size: Option<u32>,
    mut signature: *const c_char,
    depth: usize,
) -> Result<(), c_int> {
    if depth >= BUS_CONTAINER_DEPTH {
        log_debug!("Maximum container nesting depth reached, refusing.");
        return Err(-EBADMSG);
    }
    let original_index = *rindex;
    // Of an array only the first element is read, since that is where the signature ends.
    while array_size.is_none_or(|n| n as usize > *rindex - original_index) {
        let t = *signature as u8;
        match t {
            0 => break,
            SD_BUS_TYPE_STRING => {
                message_peek_field_string(m, rindex, is_utf8)?;
            }
            SD_BUS_TYPE_OBJECT_PATH => {
                message_peek_field_string(m, rindex, is_object_path)?;
            }
            SD_BUS_TYPE_SIGNATURE => {
                message_peek_field_signature(m, rindex)?;
            }
            SD_BUS_TYPE_ARRAY => {
                let element = append::container_at(signature)?;
                let n = message_peek_field_uint32(m, rindex)?;
                if n > BUS_ARRAY_MAX_SIZE {
                    return Err(-EBADMSG);
                }
                let contents = element.contents.as_ptr();
                message_peek_fields(m, rindex, alignment_of(*contents as u8), 0)?;
                message_skip_fields(m, rindex, Some(n), contents, depth + 1)?;
                signature = signature.add(element.length);
                continue;
            }
            SD_BUS_TYPE_VARIANT => {
                let s = message_peek_field_signature(m, rindex)?;
                message_skip_fields(m, rindex, None, s, depth + 1)?;
            }
            t if bus_type_is_basic(t) => {
                message_peek_fields(m, rindex, alignment_of(t), size_of_type(t))?;
            }
            _ => return Err(-EBADMSG),
        }
        signature = signature.add(1);
    }
    Ok(())
}

/// A field that may be there once, with this signature.
unsafe fn once(condition: bool, signature: *const c_char, expected: &CStr) -> Result<(), c_int> {
    if condition && is(signature, expected) {
        Ok(())
    } else {
        Err(-EBADMSG)
    }
}

unsafe fn message_parse_field(
    m: *mut sd_bus_message,
    ri: &mut usize,
    n_fds: &mut Option<u32>,
) -> Result<(), c_int> {
    let field_type = *message_peek_fields(m, ri, 8, 1)?;
    let signature = message_peek_field_signature(m, ri)?;
    match field_type {
        BUS_MESSAGE_HEADER_INVALID => return Err(-EBADMSG),
        BUS_MESSAGE_HEADER_PATH => {
            once((*m).path.is_null(), signature, c"o")?;
            (*m).path = message_peek_field_string(m, ri, is_object_path)?;
        }
        BUS_MESSAGE_HEADER_INTERFACE => {
            once((*m).interface.is_null(), signature, c"s")?;
            (*m).interface =
                message_peek_field_string(m, ri, |s| interface_name_is_valid(s.as_ptr()))?;
        }
        BUS_MESSAGE_HEADER_MEMBER => {
            once((*m).member.is_null(), signature, c"s")?;
            (*m).member = message_peek_field_string(m, ri, |s| member_name_is_valid(s.as_ptr()))?;
        }
        BUS_MESSAGE_HEADER_ERROR_NAME => {
            once((*m).error.name.is_null(), signature, c"s")?;
            (*m).error.name =
                message_peek_field_string(m, ri, |s| interface_name_is_valid(s.as_ptr()))?;
            (*m).error._need_free = -1;
        }
        BUS_MESSAGE_HEADER_DESTINATION => {
            once((*m).destination.is_null(), signature, c"s")?;
            (*m).destination =
                message_peek_field_string(m, ri, |s| service_name_is_valid(s.as_ptr()))?;
        }
        BUS_MESSAGE_HEADER_SENDER => {
            once((*m).sender.is_null(), signature, c"s")?;
            (*m).sender = message_peek_field_string(m, ri, |s| service_name_is_valid(s.as_ptr()))?;
            let bus = (*m).bus;
            if *(*m).sender as u8 == b':' && (*bus).bus_client {
                (*m).creds.unique_name = (*m).sender.cast_mut();
                (*m).creds.mask |= SD_BUS_CREDS_UNIQUE_NAME & (*bus).creds_mask;
            }
        }
        BUS_MESSAGE_HEADER_SIGNATURE => {
            once((*m).root_container.signature.is_null(), signature, c"g")?;
            let s = message_peek_field_signature(m, ri)?;
            (*m).root_container.signature = strdup(s);
            if (*m).root_container.signature.is_null() {
                return Err(-ENOMEM);
            }
        }
        BUS_MESSAGE_HEADER_REPLY_SERIAL => {
            once((*m).reply_cookie == 0, signature, c"u")?;
            (*m).reply_cookie = message_peek_field_uint32(m, ri)?.into();
            if (*m).reply_cookie == 0 {
                return Err(-EBADMSG);
            }
        }
        BUS_MESSAGE_HEADER_UNIX_FDS => {
            once(n_fds.is_none(), signature, c"u")?;
            *n_fds = Some(message_peek_field_uint32(m, ri)?);
        }
        _ => message_skip_fields(m, ri, None, signature, 0)?,
    }
    Ok(())
}

/// Whether as many descriptors came as the message says. There may be fewer if the kernel says that it left some out, which it does if a
/// security module forbids to pass them. Whoever reads one of those gets an error then.
unsafe fn message_check_fds(
    m: *mut sd_bus_message,
    declared: u32,
    got_ctrunc: bool,
) -> Result<(), c_int> {
    let (received, declared) = ((*m).n_fds, declared as usize);
    if received > declared {
        log_debug!(
            "Received a bus message with too many fds: {received} received vs. {declared} declared."
        );
        return Err(-EBADMSG);
    }
    if received < declared {
        if !got_ctrunc {
            log_debug!(
                "Received a bus message with too few fds: {received} received vs. {declared} declared."
            );
            return Err(-EBADMSG);
        }
        log_debug!(
            "Received a bus message with MSG_CTRUNC set with {received} fds received vs. {declared} declared."
        );
    } else if got_ctrunc {
        log_debug!("Received a bus message with truncated control data, refusing.");
        return Err(-EBADMSG);
    }
    Ok(())
}

unsafe fn message_parse_fields(m: *mut sd_bus_message, got_ctrunc: bool) -> Result<(), c_int> {
    (*m).user_body_size = (*m).body_size;
    let mut ri = 0;
    let mut n_fds = None;
    while ri < (*m).fields_size {
        message_parse_field(m, &mut ri, &mut n_fds)?;
    }
    message_check_fds(m, n_fds.unwrap_or(0), got_ctrunc)?;

    let type_ = (*(*m).header).type_;
    let complete = match type_ {
        SD_BUS_MESSAGE_SIGNAL => {
            !(*m).path.is_null()
                && !(*m).interface.is_null()
                && !(*m).member.is_null()
                && (*m).reply_cookie == 0
        }
        SD_BUS_MESSAGE_METHOD_CALL => {
            !(*m).path.is_null() && !(*m).member.is_null() && (*m).reply_cookie == 0
        }
        SD_BUS_MESSAGE_METHOD_RETURN => (*m).reply_cookie != 0,
        SD_BUS_MESSAGE_METHOD_ERROR => (*m).reply_cookie != 0 && !(*m).error.name.is_null(),
        _ => true,
    };
    // Only this library itself sends messages with these.
    if !complete
        || is((*m).path, c"/org/freedesktop/DBus/Local")
        || is((*m).interface, c"org.freedesktop.DBus.Local")
        || is((*m).sender, c"org.freedesktop.DBus.Local")
    {
        return Err(-EBADMSG);
    }
    (*m).root_container.end = (*m).user_body_size;
    if type_ == SD_BUS_MESSAGE_METHOD_ERROR {
        // Not every error has a text.
        sd_bus_message_read(m, c"s".as_ptr(), &raw mut (*m).error.message);
    }
    Ok(())
}

unsafe fn message_from_header(
    bus: *mut sd_bus,
    buffer: *mut c_void,
    length: usize,
    label: *const c_char,
    ret: &mut Owned<sd_bus_message>,
) -> c_int {
    if length < HEADER_SIZE {
        return -EBADMSG;
    }
    let h = buffer.cast::<BusMessageHeader>();
    // Flags that nobody knows are fine.
    if !matches!((*h).version, 1 | 2)
        || (*h).type_ == SD_BUS_MESSAGE_TYPE_INVALID
        || !matches!((*h).endian, b'l' | b'B')
        || (*h).serial == 0
    {
        return -EBADMSG;
    }

    let m = message_allocate(bus);
    ret.0 = m;
    (*m).sealed = true;
    (*m).header = h;
    (*m).fields_size = u32_of(m, (*h).fields_size) as usize;
    (*m).body_size = u32_of(m, (*h).body_size) as usize;
    let rest = length - HEADER_SIZE;
    if align8((*m).fields_size) > rest || (*m).body_size != rest - align8((*m).fields_size) {
        return -EBADMSG;
    }
    if !label.is_null() {
        (*m).label = strdup(label);
        if (*m).label.is_null() {
            return -ENOMEM;
        }
        (*m).creds.label = (*m).label;
        (*m).creds.mask |= SD_BUS_CREDS_SELINUX_CONTEXT;
    }
    0
}

/// The message takes the buffer and the array of descriptors, both from `malloc()`, but only if there is no error.
pub(in super::super) unsafe fn bus_message_from_malloc(
    bus: *mut sd_bus,
    buffer: *mut c_void,
    length: usize,
    fds: *mut c_int,
    n_fds: usize,
    got_ctrunc: bool,
    label: *const c_char,
    ret: *mut *mut sd_bus_message,
) -> c_int {
    let mut owned = Owned::NULL;
    check!(message_from_header(bus, buffer, length, label, &mut owned));
    let m = owned.0;
    (*m).fds = fds;
    (*m).n_fds = n_fds;
    if (*m).body_size > 0 {
        (*m).n_body_parts = 1;
        (*m).body.data = buffer.cast::<u8>().add(bus_message_body_begin(m));
        (*m).body.size = (*m).body_size;
        (*m).body.sealed = true;
    }
    (*m).iovec = vec![libc::iovec {
        iov_base: buffer,
        iov_len: length,
    }];
    if let Err(r) = message_parse_fields(m, got_ctrunc) {
        return r;
    }
    (*m).free_header = true;
    (*m).free_fds = true;
    *ret = owned.take();
    0
}
