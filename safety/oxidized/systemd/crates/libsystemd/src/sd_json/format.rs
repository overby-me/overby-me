//! Text from variants.

use std::ffi::{CStr, c_char, c_int};
use std::io::Write as _;

use sd_basic::Errno;
use sd_basic::ansi_color::{ansi_green, ansi_highlight_blue, ansi_red, colors_enabled, on_tty};

use super::{
    ARRAY, BOOLEAN, CResult, EINVAL, INTEGER, MAGIC_EMPTY_ARRAY, MAGIC_EMPTY_OBJECT, NULL, OBJECT,
    Ptr, REAL, STRING, UNSIGNED, code, is_regular, is_sensitive, not_reached,
    sd_json_variant_boolean, sd_json_variant_by_index, sd_json_variant_elements,
    sd_json_variant_integer, sd_json_variant_real, sd_json_variant_string, sd_json_variant_type,
    sd_json_variant_unsigned, source_name,
};
use crate::ffi::{array, assert_return, neg};

pub type sd_json_format_flags_t = i64;

const OFF: i64 = 1 << 0;
const NEWLINE: i64 = 1 << 1;
const PRETTY: i64 = 1 << 2;
const PRETTY_AUTO: i64 = 1 << 3;
const COLOR: i64 = 1 << 4;
const COLOR_AUTO: i64 = 1 << 5;
const SOURCE: i64 = 1 << 6;
const SSE: i64 = 1 << 7;
const SEQ: i64 = 1 << 8;
const FLUSH: i64 = 1 << 9;
const EMPTY_ARRAY: i64 = 1 << 10;
pub(crate) const CENSOR_SENSITIVE: i64 = 1 << 11;
const EMPTY_OBJECT: i64 = 1 << 12;

const ANSI_NORMAL: &str = "\x1b[0m";
const ANSI_HIGHLIGHT: &str = "\x1b[0;1;39m";

/// Of `long double`: enough digits that reading it gives the same number.
const DECIMAL_DIG: usize = if cfg!(target_arch = "x86_64") { 21 } else { 36 };

unsafe extern "C" {
    static stdout: *mut libc::FILE;
}

struct Formatter {
    out: Vec<u8>,
    flags: sd_json_format_flags_t,
    /// At the start of each line, before the tabs.
    prefix: Vec<u8>,
}

/// How wide the column for these numbers is. Without a maximum it has room for any.
fn width(max: Option<u32>) -> usize {
    match max {
        Some(max) if max > 0 => max.ilog10() as usize + 1,
        _ => 10,
    }
}

impl Formatter {
    const fn is(&self, flag: i64) -> bool {
        self.flags & flag != 0
    }

    fn text(&mut self, s: &str) {
        self.out.extend_from_slice(s.as_bytes());
    }

    fn colored(&mut self, on: &str, text: &str) {
        if self.is(COLOR) {
            self.text(on);
        }
        self.text(text);
        if self.is(COLOR) {
            self.text(ANSI_NORMAL);
        }
    }

    /// Where the variant comes from, or as much space.
    unsafe fn source(&mut self, v: Ptr, whitespace: bool) {
        if !self.is(SOURCE) || !self.is(PRETTY) || !is_regular(v) {
            return;
        }
        let source = (*v).source.as_ref();
        let (line, column) = ((*v).line, (*v).column);
        if source.is_none() && line == 0 && column == 0 {
            return;
        }
        let name = source.map_or(&[][..], |_| {
            CStr::from_ptr(source_name((*v).source)).to_bytes()
        });
        let w = width(source.map(|s| s.max_line));
        let k = width(source.map(|s| s.max_column));

        if whitespace {
            let n = 1
                + name.len()
                + usize::from(source.is_some() && (line > 0 || column > 0))
                + if line > 0 { w } else { 0 }
                + usize::from((source.is_some() || line > 0) && column > 0)
                + if column > 0 { k } else { 0 }
                + 2;
            self.out.resize(self.out.len() + n, b' ');
            return;
        }
        self.out.push(b'[');
        self.out.extend_from_slice(name);
        if source.is_some() && (line > 0 || column > 0) {
            self.out.push(b':');
        }
        if line > 0 {
            let _ = write!(self.out, "{line:w$}");
        }
        self.out.push(b':');
        if column > 0 {
            let _ = write!(self.out, "{column:k$}");
        }
        self.text("] ");
    }

    fn string(&mut self, s: &[u8]) {
        self.out.push(b'"');
        if self.is(COLOR) {
            self.text(ansi_green());
        }
        for c in s {
            match c {
                b'"' => self.text("\\\""),
                b'\\' => self.text("\\\\"),
                0x08 => self.text("\\b"),
                0x0c => self.text("\\f"),
                b'\n' => self.text("\\n"),
                b'\r' => self.text("\\r"),
                b'\t' => self.text("\\t"),
                0..b' ' => {
                    let _ = write!(self.out, "\\u{c:04x}");
                }
                _ => self.out.push(*c),
            }
        }
        if self.is(COLOR) {
            self.text(ANSI_NORMAL);
        }
        self.out.push(b'"');
    }

    /// `%.*e`, which has a sign and at least two digits in the exponent.
    fn real(&mut self, d: f64) {
        let s = format!("{d:.DECIMAL_DIG$e}");
        let (mantissa, exponent) = s.split_once('e').unwrap_or((&s, "0"));
        let (sign, digits) = match exponent.strip_prefix('-') {
            Some(digits) => ('-', digits),
            None => ('+', exponent),
        };
        self.colored(
            ansi_highlight_blue(),
            &format!("{mantissa}e{sign}{digits:0>2}"),
        );
    }

    unsafe fn compound(&mut self, v: Ptr, is_object: bool) {
        let n = sd_json_variant_elements(v);
        let (open, close) = if is_object { ('{', '}') } else { ('[', ']') };
        let _ = write!(self.out, "{open}");
        if n > 0 {
            let pretty = self.is(PRETTY);
            if pretty {
                self.out.push(b'\n');
                self.prefix.push(b'\t');
            }
            for i in (0..n).step_by(if is_object { 2 } else { 1 }) {
                if i > 0 {
                    self.text(if pretty { ",\n" } else { "," });
                }
                let e = sd_json_variant_by_index(v, i);
                if pretty {
                    self.source(e, false);
                    self.out.extend_from_slice(&self.prefix);
                }
                self.variant(e);
                if is_object {
                    self.text(if pretty { " : " } else { ":" });
                    self.variant(sd_json_variant_by_index(v, i + 1));
                }
            }
            if pretty {
                self.prefix.pop();
                self.out.push(b'\n');
                self.source(v, true);
                self.out.extend_from_slice(&self.prefix);
            }
        }
        let _ = write!(self.out, "{close}");
    }

    unsafe fn variant(&mut self, v: Ptr) {
        if self.is(CENSOR_SENSITIVE) && is_sensitive(v) {
            self.colored(ansi_red(), "\"<sensitive data>\"");
            return;
        }
        match sd_json_variant_type(v) {
            REAL => self.real(sd_json_variant_real(v)),
            INTEGER => self.colored(
                ansi_highlight_blue(),
                &sd_json_variant_integer(v).to_string(),
            ),
            UNSIGNED => self.colored(
                ansi_highlight_blue(),
                &sd_json_variant_unsigned(v).to_string(),
            ),
            BOOLEAN if sd_json_variant_boolean(v) != 0 => self.colored(ANSI_HIGHLIGHT, "true"),
            BOOLEAN => self.colored(ANSI_HIGHLIGHT, "false"),
            NULL => self.colored(ANSI_HIGHLIGHT, "null"),
            STRING => self.string(CStr::from_ptr(sd_json_variant_string(v)).to_bytes()),
            ARRAY => self.compound(v, false),
            OBJECT => self.compound(v, true),
            _ => not_reached(),
        }
    }
}

unsafe fn format(v: Ptr, flags: sd_json_format_flags_t, prefix: *const c_char) -> Vec<u8> {
    let v = match v {
        _ if !v.is_null() => v,
        _ if flags & EMPTY_ARRAY != 0 => MAGIC_EMPTY_ARRAY,
        _ if flags & EMPTY_OBJECT != 0 => MAGIC_EMPTY_OBJECT,
        _ => return Vec::new(),
    };
    let mut f = Formatter {
        out: Vec::new(),
        flags,
        prefix: if prefix.is_null() {
            Vec::new()
        } else {
            CStr::from_ptr(prefix).to_bytes().to_vec()
        },
    };
    f.source(v, false);
    if f.is(COLOR_AUTO) && !f.is(COLOR) && colors_enabled() {
        f.flags |= COLOR;
    }
    if f.is(PRETTY_AUTO) && !f.is(PRETTY) {
        f.flags |= if on_tty() { PRETTY } else { NEWLINE };
    }
    if f.is(SSE) {
        f.text("data: ");
    }
    if f.is(SEQ) {
        // ASCII's record separator
        f.out.push(0x1e);
    }
    f.variant(v);
    if f.is(PRETTY | SEQ | SSE | NEWLINE) {
        f.out.push(b'\n');
    }
    if f.is(SSE) {
        f.out.push(b'\n');
    }
    f.out
}

/// What `sd_json_variant_format()` returns, and how long it is.
pub(crate) unsafe fn format_to_malloc(
    v: Ptr,
    flags: sd_json_format_flags_t,
) -> CResult<(*mut c_char, usize)> {
    let mut text = format(v, flags, std::ptr::null());
    let n = text.len();
    text.push(0);
    let p = array(&text).map_err(neg)?;
    Ok((p.cast(), n))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_format(
    v: Ptr,
    flags: sd_json_format_flags_t,
    ret: *mut *mut c_char,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    if flags & OFF != 0 {
        return neg(Errno::ENOEXEC);
    }
    code(format_to_malloc(v, flags).map(|(text, n)| {
        ret.write(text);
        n as c_int
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_variant_dump(
    v: Ptr,
    flags: sd_json_format_flags_t,
    f: *mut libc::FILE,
    prefix: *const c_char,
) -> c_int {
    if v.is_null() && flags & (EMPTY_ARRAY | EMPTY_OBJECT) == 0 {
        return 0;
    }
    let f = if f.is_null() { stdout } else { f };
    let text = format(v, flags, prefix);
    libc::fwrite(text.as_ptr().cast(), 1, text.len(), f);
    if flags & FLUSH != 0 {
        return fflush_and_check(f);
    }
    0
}

unsafe fn fflush_and_check(f: *mut libc::FILE) -> c_int {
    Errno::clear();
    libc::fflush(f);
    if libc::ferror(f) == 0 {
        return 0;
    }
    match Errno::last_raw() {
        e if e > 0 => -e,
        _ => neg(Errno::EIO),
    }
}
