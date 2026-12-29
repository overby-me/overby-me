//! `bus-dump.c`: a message as text, for humans.

use std::ffi::{CStr, c_char, c_int};
use std::ptr;

use sd_basic::ansi_color::{ansi_highlight, ansi_highlight_green, ansi_highlight_red, ansi_normal};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::string_util::true_false;
use sd_basic::time::{TimestampStyle, format_timestamp_style, now};

use super::creds::*;
use super::internal::message_type_str;
use super::message::*;
use super::signature::*;
use super::types::*;
use super::util::*;

pub(super) const DUMP_KNOWN_FLAGS: u64 =
    SD_BUS_MESSAGE_DUMP_WITH_HEADER | SD_BUS_MESSAGE_DUMP_SUBTREE_ONLY;

unsafe extern "C" {
    static stdout: *mut libc::FILE;
}

/// The caller's stream, or standard output.
struct Output(*mut libc::FILE);

impl Output {
    /// Whoever wants to know about errors asks the stream, as in C.
    unsafe fn put(&self, s: impl AsRef<[u8]>) {
        let s = s.as_ref();
        libc::fwrite(s.as_ptr().cast(), 1, s.len(), self.0);
    }

    /// Strings are written as they are, whatever is in them.
    unsafe fn put_all(&self, parts: &[&[u8]]) {
        self.put(parts.concat());
    }
}

fn indent(level: usize, flags: u64) -> String {
    let level = if flags & SD_BUS_MESSAGE_DUMP_SUBTREE_ONLY != 0 {
        level.saturating_sub(1)
    } else {
        level
    };
    let more = if flags & SD_BUS_MESSAGE_DUMP_WITH_HEADER != 0 {
        2
    } else {
        0
    };
    " ".repeat(level * 8 + more)
}

unsafe fn na<'a>(s: *const c_char) -> &'a [u8] {
    opt_cs(s).unwrap_or(b"n/a")
}

unsafe fn dump_header(m: *mut sd_bus_message, f: &Output) {
    let h = *(*m).header;
    let color = match h.type_ {
        SD_BUS_MESSAGE_METHOD_ERROR => ansi_highlight_red(),
        SD_BUS_MESSAGE_METHOD_RETURN => ansi_highlight_green(),
        SD_BUS_MESSAGE_SIGNAL => "",
        _ => ansi_highlight(),
    };
    let (highlight, normal) = (ansi_highlight(), ansi_normal());
    let type_ = match message_type_str(h.type_) {
        "(null)" => "(unknown)",
        type_ => type_,
    };
    let cookie = match bus_message_cookie(m) {
        // Of a message that this library made up.
        0xFFFF_FFFF => "-1".into(),
        cookie => cookie.to_string(),
    };
    let ts = if (*m).realtime == 0 {
        now(libc::CLOCK_REALTIME)
    } else {
        (*m).realtime
    };
    let mut s = format!(
        "{color}{}{normal} Type={highlight}{type_}{normal}  Endian={}  Flags={}  Version={} Cookie={cookie}",
        glyph(Glyph::TriangularBullet),
        char::from(h.endian),
        h.flags,
        h.version,
    );
    if (*m).reply_cookie != 0 {
        s += &format!("  ReplyCookie={}", (*m).reply_cookie);
    }
    let timestamp = format_timestamp_style(ts, TimestampStyle::UsUtc);
    s += &format!(
        "  Timestamp=\"{}\"\n",
        timestamp.as_deref().unwrap_or("n/a")
    );
    f.put(s);

    let (highlight, normal) = (highlight.as_bytes(), normal.as_bytes());
    let mut any = false;
    for (name, value) in [
        ("  Sender=", (*m).sender),
        ("  Destination=", (*m).destination),
        ("  Path=", (*m).path),
        ("  Interface=", (*m).interface),
        ("  Member=", (*m).member),
    ] {
        if let Some(value) = opt_cs(value) {
            f.put_all(&[name.as_bytes(), highlight, value, normal]);
            any = true;
        }
    }
    if any {
        f.put("\n");
    }
    if !(*m).error.name.is_null() {
        let red = ansi_highlight_red().as_bytes();
        f.put_all(&[
            b"  ErrorName=",
            red,
            na((*m).error.name),
            normal,
            b"  ErrorMessage=",
            red,
            b"\"",
            na((*m).error.message),
            b"\"",
            normal,
            b"\n",
        ]);
    }

    let mut s = String::new();
    for (name, value) in [
        ("Monotonic", (*m).monotonic),
        ("Realtime", (*m).realtime),
        ("SequenceNumber", (*m).seqnum),
    ] {
        if value != 0 {
            s += &format!("  {name}={value}");
        }
    }
    if !s.is_empty() {
        s.push('\n');
        f.put(s);
    }
    dump_creds(&raw mut (*m).creds, f);
}

/// All that a message can have.
unsafe fn dump_creds(c: *mut sd_bus_creds, f: &Output) {
    if (*c).mask & SD_BUS_CREDS_SELINUX_CONTEXT != 0 {
        f.put_all(&[b"  Label=", na((*c).label), b"\n"]);
    }
    let has_unique_name = (*c).mask & SD_BUS_CREDS_UNIQUE_NAME != 0;
    if has_unique_name {
        f.put_all(&[b"  UniqueName=", na((*c).unique_name)]);
    }
    let mut well_known: *mut *mut c_char = ptr::null_mut();
    if sd_bus_creds_get_well_known_names(c, &raw mut well_known) >= 0 {
        let names: Vec<_> = strv_iter(well_known).map(|name| cs(name)).collect();
        f.put_all(&[b"  WellKnownNames=", &names.join(&b" "[..])]);
    }
    if has_unique_name || !well_known.is_null() {
        f.put("\n");
    }
}

/// `%g`
unsafe fn format_g(d: f64) -> Vec<u8> {
    let mut buf = [0u8; 64];
    let n = libc::snprintf(buf.as_mut_ptr().cast(), buf.len(), c"%g".as_ptr(), d);
    let n = usize::try_from(n).unwrap_or(0);
    buf[..n.min(buf.len() - 1)].to_vec()
}

unsafe fn dump_basic(m: *mut sd_bus_message, type_: c_char, prefix: &str, f: &Output) -> c_int {
    let mut basic = 0u64;
    let p = &raw mut basic;
    check!(sd_bus_message_read_basic(m, type_, p.cast()));
    let string = || cs(p.cast::<*const c_char>().read()).to_vec();
    let quoted = |name| (name, true, string());
    let number = |name, value: String| (name, false, value.into_bytes());
    let (name, is_string, value) = match type_ as u8 {
        SD_BUS_TYPE_BYTE => number("BYTE", p.cast::<u8>().read().to_string()),
        SD_BUS_TYPE_BOOLEAN => {
            let b = p.cast::<c_int>().read() != 0;
            number("BOOLEAN", true_false(b).to_owned())
        }
        SD_BUS_TYPE_INT16 => number("INT16", p.cast::<i16>().read().to_string()),
        SD_BUS_TYPE_UINT16 => number("UINT16", p.cast::<u16>().read().to_string()),
        SD_BUS_TYPE_INT32 => number("INT32", p.cast::<i32>().read().to_string()),
        SD_BUS_TYPE_UINT32 => number("UINT32", p.cast::<u32>().read().to_string()),
        SD_BUS_TYPE_INT64 => number("INT64", p.cast::<i64>().read().to_string()),
        SD_BUS_TYPE_UINT64 => number("UINT64", basic.to_string()),
        SD_BUS_TYPE_DOUBLE => ("DOUBLE", false, format_g(p.cast::<f64>().read())),
        SD_BUS_TYPE_STRING => quoted("STRING"),
        SD_BUS_TYPE_OBJECT_PATH => quoted("OBJECT_PATH"),
        SD_BUS_TYPE_SIGNATURE => quoted("SIGNATURE"),
        _ => number("UNIX_FD", p.cast::<c_int>().read().to_string()),
    };
    let quote: &[u8] = if is_string { b"\"" } else { b"" };
    f.put_all(&[
        prefix.as_bytes(),
        name.as_bytes(),
        b" ",
        quote,
        ansi_highlight().as_bytes(),
        &value,
        ansi_normal().as_bytes(),
        quote,
        b";\n",
    ]);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_message_dump(
    m: *mut sd_bus_message,
    f: *mut libc::FILE,
    flags: u64,
) -> c_int {
    assert_return!(!m.is_null(), -EINVAL);
    assert_return!(flags & !DUMP_KNOWN_FLAGS == 0, -EINVAL);
    let f = Output(if f.is_null() { stdout } else { f });
    if flags & SD_BUS_MESSAGE_DUMP_WITH_HEADER != 0 {
        dump_header(m, &f);
    }

    let all = flags & SD_BUS_MESSAGE_DUMP_SUBTREE_ONLY == 0;
    check!(sd_bus_message_rewind(m, all.into()));
    if all {
        f.put_all(&[
            indent(0, flags).as_bytes(),
            b"MESSAGE \"",
            cs(strempty((*m).root_container.signature)),
            b"\" {\n",
        ]);
    }
    let mut level = 1;
    loop {
        let (mut type_, mut contents) = (0, ptr::null());
        if check!(sd_bus_message_peek_type(
            m,
            &raw mut type_,
            &raw mut contents
        )) == 0
        {
            if level <= 1 {
                break;
            }
            check!(sd_bus_message_exit_container(m));
            level -= 1;
            f.put(format!("{}}};\n", indent(level, flags)));
            continue;
        }
        let prefix = indent(level, flags);
        let name = match type_ as u8 {
            SD_BUS_TYPE_ARRAY => "ARRAY",
            SD_BUS_TYPE_VARIANT => "VARIANT",
            SD_BUS_TYPE_STRUCT => "STRUCT",
            SD_BUS_TYPE_DICT_ENTRY => "DICT_ENTRY",
            _ => {
                check!(dump_basic(m, type_, &prefix, &f));
                continue;
            }
        };
        // Before the next peek, which frees it.
        let contents: Box<CStr> = boxed(contents);
        check!(sd_bus_message_enter_container(m, type_, contents.as_ptr()));
        f.put_all(&[
            prefix.as_bytes(),
            name.as_bytes(),
            b" \"",
            contents.to_bytes(),
            b"\" {\n",
        ]);
        level += 1;
    }
    if all {
        f.put(format!("{}}};\n\n", indent(0, flags)));
    }
    0
}
