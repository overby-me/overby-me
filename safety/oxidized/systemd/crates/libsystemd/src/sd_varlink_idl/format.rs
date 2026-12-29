//! The text of an interface.

use std::ffi::{CStr, c_char, c_int};

use sd_basic::ansi_color::{ColorMode, colors_enabled, get_color_mode};
use sd_basic::extract_word::ExtractFlags;
use sd_basic::string_util::NEWLINE;
use sd_basic::strv::{strv_rebreak_lines, strv_split_full};
use sd_basic::utf8::utf8_console_width;
use sd_basic::{Errno, log_error_errno};

use super::{
    ANY, BOOL, COMMENT, ENUM, ENUM_TYPE, ERROR, FLOAT, INPUT, INT, INTERFACE_COMMENT, IS_ARRAY,
    IS_MAP, METHOD, NAMED_TYPE, NULLABLE, OBJECT, OUTPUT, REGULAR, REQUIRES_MORE, REQUIRES_UPGRADE,
    STRING, STRUCT, STRUCT_TYPE, SUPPORTS_MORE, SUPPORTS_UPGRADE, SYMBOL_COMMENT, fields_of,
    sd_varlink_field, sd_varlink_interface, sd_varlink_symbol, symbols_of,
};
use crate::ffi::{array, assert_return, neg};
use crate::sd_json::{CResult, EINVAL, code, not_reached};

pub type sd_varlink_idl_format_flags_t = i64;

const COLOR: i64 = 1 << 0;
const COLOR_AUTO: i64 = 1 << 1;

unsafe extern "C" {
    static stdout: *mut libc::FILE;
}

struct Colors {
    symbol_type: &'static str,
    field_type: &'static str,
    identifier: &'static str,
    marks: &'static str,
    reset: &'static str,
    comment: &'static str,
}

const COLORS_OFF: Colors = Colors {
    symbol_type: "",
    field_type: "",
    identifier: "",
    marks: "",
    reset: "",
    comment: "",
};

const COLORS_16: Colors = Colors {
    symbol_type: "\x1b[0;1;32m",
    field_type: "\x1b[0;1;34m",
    identifier: "\x1b[0m",
    marks: "\x1b[0;1;35m",
    reset: "\x1b[0m",
    comment: "\x1b[0;90m",
};

const COLORS: Colors = Colors {
    comment: "\x1b[0;38:5:245m",
    ..COLORS_16
};

struct Printer {
    out: Vec<u8>,
    colors: Colors,
    cols: usize,
}

/// Lines of a comment, to fit a width.
fn comment_lines(text: &CStr, width: usize) -> CResult<Vec<Vec<u8>>> {
    let split = |s: &str| {
        strv_split_full(s, Some(NEWLINE), ExtractFlags::RELAX)
            .map_err(|e| neg(log_error_errno!(e, "Failed to split comment string")))
    };
    let broken = |l: &[String]| {
        strv_rebreak_lines(l, width)
            .map_err(|e| neg(log_error_errno!(e, "Failed to rebreak lines in comment")))
    };
    match text.to_str() {
        Ok(s) => Ok(broken(&split(s)?)?
            .into_iter()
            .map(String::into_bytes)
            .collect()),
        // It does not matter what is in a line that is not broken: one character for each byte, and back.
        Err(_) if width == usize::MAX => {
            let s: String = text.to_bytes().iter().map(|b| char::from(*b)).collect();
            Ok(split(&s)?
                .iter()
                .map(|l| l.chars().map(|c| c as u8).collect())
                .collect())
        }
        Err(_) => Err(neg(log_error_errno!(
            Errno::EINVAL,
            "Failed to rebreak lines in comment"
        ))),
    }
}

unsafe fn c_str<'a>(s: *const c_char) -> &'a CStr {
    if s.is_null() {
        not_reached();
    }
    CStr::from_ptr(s)
}

impl Printer {
    fn text(&mut self, s: &str) {
        self.out.extend_from_slice(s.as_bytes());
    }

    fn colored(&mut self, color: fn(&Colors) -> &'static str, text: &[u8]) {
        self.text(color(&self.colors));
        self.out.extend_from_slice(text);
        self.text(self.colors.reset);
    }

    fn comment(&mut self, text: &CStr, indent: &str) -> CResult {
        let indent_width = utf8_console_width(indent).unwrap_or(usize::MAX);
        let width = self.cols.saturating_sub(indent_width).max(10);
        for line in comment_lines(text, width)? {
            self.text(indent);
            self.text(self.colors.comment);
            self.text("# ");
            self.out.extend_from_slice(&line);
            self.text(self.colors.reset);
            self.text("\n");
        }
        Ok(())
    }

    /// The fields that `print` takes, each after the comments right before it.
    unsafe fn list(
        &mut self,
        symbol: *const sd_varlink_symbol,
        indent: &str,
        wanted: impl Fn(&sd_varlink_field) -> bool,
        print: unsafe fn(&mut Self, &sd_varlink_field, &str) -> CResult,
    ) -> CResult {
        let inner = format!("{indent}\t");
        let fields = fields_of(symbol);
        let mut first = true;
        for (i, field) in fields.iter().enumerate() {
            if field.field_type == COMMENT || !wanted(field) {
                continue;
            }
            self.text(if first { "(\n" } else { ",\n" });
            first = false;
            let start = fields[..i]
                .iter()
                .rposition(|f| f.field_type != COMMENT)
                .map_or(0, |before| before + 1);
            for comment in &fields[start..i] {
                self.comment(c_str(comment.name), &inner)?;
            }
            print(self, field, &inner)?;
        }
        if first {
            self.text("()");
        } else {
            self.text("\n");
            self.text(indent);
            self.text(")");
        }
        Ok(())
    }

    unsafe fn enum_values(&mut self, symbol: *const sd_varlink_symbol, indent: &str) -> CResult {
        unsafe fn print(f: &mut Printer, field: &sd_varlink_field, indent: &str) -> CResult {
            f.text(indent);
            f.colored(|c| c.identifier, c_str(field.name).to_bytes());
            Ok(())
        }
        if symbol.is_null() || (*symbol).symbol_type != ENUM_TYPE {
            not_reached();
        }
        self.list(symbol, indent, |_| true, print)
    }

    unsafe fn all_fields(
        &mut self,
        symbol: *const sd_varlink_symbol,
        direction: i64,
        indent: &str,
    ) -> CResult {
        if symbol.is_null() || !matches!((*symbol).symbol_type, STRUCT_TYPE | METHOD | ERROR) {
            not_reached();
        }
        self.list(
            symbol,
            indent,
            |f| f.field_direction == direction,
            Self::field,
        )
    }

    unsafe fn field(&mut self, field: &sd_varlink_field, indent: &str) -> CResult {
        self.text(indent);
        self.colored(|c| c.identifier, c_str(field.name).to_bytes());
        self.text(": ");
        if field.field_flags & NULLABLE != 0 {
            self.colored(|c| c.marks, b"?");
        }
        match field.field_flags & (IS_MAP | IS_ARRAY) {
            IS_MAP => {
                self.text(self.colors.marks);
                self.text("[");
                self.text(self.colors.field_type);
                self.text("string");
                self.colored(|c| c.marks, b"]");
            }
            IS_ARRAY => self.colored(|c| c.marks, b"[]"),
            0 => {}
            _ => not_reached(),
        }
        let name = match field.field_type {
            BOOL => "bool",
            INT => "int",
            FLOAT => "float",
            STRING => "string",
            OBJECT => "object",
            ANY => "any",
            NAMED_TYPE => {
                self.colored(|c| c.identifier, c_str(field.named_type).to_bytes());
                return Ok(());
            }
            STRUCT => return self.all_fields(field.symbol, REGULAR, indent),
            ENUM => return self.enum_values(field.symbol, indent),
            _ => not_reached(),
        };
        self.colored(|c| c.field_type, name.as_bytes());
        Ok(())
    }

    unsafe fn symbol(&mut self, symbol: *const sd_varlink_symbol) -> CResult {
        let (symbol_type, flags) = ((*symbol).symbol_type, (*symbol).symbol_flags);
        if symbol_type == METHOD {
            // The language has no words for this. Tools read these comments.
            for (required, supported, comments) in [
                (
                    REQUIRES_MORE,
                    SUPPORTS_MORE,
                    [c"[Requires 'more' flag]", c"[Supports 'more' flag]"],
                ),
                (
                    REQUIRES_UPGRADE,
                    SUPPORTS_UPGRADE,
                    [c"[Requires 'upgrade' flag]", c"[Supports 'upgrade' flag]"],
                ),
            ] {
                if flags & required != 0 {
                    self.comment(comments[0], "")?;
                } else if flags & supported != 0 {
                    self.comment(comments[1], "")?;
                }
            }
        }
        self.text(self.colors.symbol_type);
        self.text(match symbol_type {
            ENUM_TYPE | STRUCT_TYPE => "type ",
            METHOD => "method ",
            ERROR => "error ",
            _ => not_reached(),
        });
        self.colored(|c| c.identifier, c_str((*symbol).name).to_bytes());
        match symbol_type {
            ENUM_TYPE => self.enum_values(symbol, "")?,
            METHOD => {
                self.all_fields(symbol, INPUT, "")?;
                self.colored(|c| c.marks, b" -> ");
                self.all_fields(symbol, OUTPUT, "")?;
            }
            _ => self.all_fields(symbol, REGULAR, "")?,
        }
        self.text("\n");
        Ok(())
    }

    unsafe fn symbols(&mut self, symbols: &[*const sd_varlink_symbol], wanted: i64) -> CResult {
        for (i, symbol) in symbols.iter().enumerate() {
            if (**symbol).symbol_type != wanted {
                continue;
            }
            if wanted == INTERFACE_COMMENT {
                self.comment(c_str((**symbol).name), "")?;
                continue;
            }
            self.text("\n");
            let start = symbols[..i]
                .iter()
                .rposition(|s| (**s).symbol_type != SYMBOL_COMMENT)
                .map_or(0, |before| before + 1);
            for comment in &symbols[start..i] {
                self.comment(c_str((**comment).name), "")?;
            }
            self.symbol(*symbol)?;
        }
        Ok(())
    }

    unsafe fn interface(&mut self, interface: *const sd_varlink_interface) -> CResult {
        let symbols = symbols_of(interface);
        self.symbols(symbols, INTERFACE_COMMENT)?;
        self.text(self.colors.symbol_type);
        self.text("interface ");
        self.colored(|c| c.identifier, c_str((*interface).name).to_bytes());
        self.text("\n");
        for wanted in [ENUM_TYPE, STRUCT_TYPE, METHOD, ERROR] {
            self.symbols(symbols, wanted)?;
        }
        Ok(())
    }
}

/// The text, and whether something went wrong after that.
unsafe fn format(
    interface: *const sd_varlink_interface,
    flags: sd_varlink_idl_format_flags_t,
    cols: usize,
) -> (Vec<u8>, CResult) {
    let use_colors = flags & COLOR != 0 || (flags & COLOR_AUTO != 0 && colors_enabled());
    let mut f = Printer {
        out: Vec::new(),
        colors: match use_colors {
            false => COLORS_OFF,
            true if get_color_mode() == ColorMode::C16 => COLORS_16,
            true => COLORS,
        },
        cols,
    };
    let r = f.interface(interface);
    (f.out, r)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_idl_dump(
    f: *mut libc::FILE,
    interface: *const sd_varlink_interface,
    flags: sd_varlink_idl_format_flags_t,
    cols: usize,
) -> c_int {
    assert_return!(!interface.is_null(), EINVAL);
    let f = if f.is_null() { stdout } else { f };
    let (text, r) = format(interface, flags, cols);
    libc::fwrite(text.as_ptr().cast(), 1, text.len(), f);
    code(r.map(|()| 0))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_idl_format_full(
    interface: *const sd_varlink_interface,
    flags: sd_varlink_idl_format_flags_t,
    cols: usize,
    ret: *mut *mut c_char,
) -> c_int {
    assert_return!(!interface.is_null(), EINVAL);
    let (mut text, r) = format(interface, flags, cols);
    if ret.is_null() {
        not_reached();
    }
    text.push(0);
    code(r.and_then(|()| {
        ret.write(array(&text).map_err(neg)?.cast());
        Ok(0)
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_idl_format(
    interface: *const sd_varlink_interface,
    ret: *mut *mut c_char,
) -> c_int {
    sd_varlink_idl_format_full(interface, 0, usize::MAX, ret)
}
