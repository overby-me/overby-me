//! Interfaces from text.

use std::ffi::{CStr, c_char, c_int, c_uint};
use std::mem::offset_of;
use std::ptr;

use sd_basic::Errno;
use sd_basic::string_util::{NEWLINE, WHITESPACE};
use sd_basic::utf8::utf8_is_valid;

use super::{
    ANY, BOOL, COMMENT, END, ENUM, ENUM_TYPE, ENUM_VALUE, ERROR, FLOAT, INPUT, INT,
    INTERFACE_COMMENT, IS_ARRAY, IS_MAP, METHOD, NAMED_TYPE, NULLABLE, OBJECT, OUTPUT, REGULAR,
    STRING, STRUCT, STRUCT_TYPE, SYMBOL_COMMENT, TYPE_INVALID, field_at, find_symbol,
    sd_varlink_field, sd_varlink_interface, sd_varlink_symbol, symbol_at,
};
use crate::ffi::{neg, strdup};
use crate::sd_json::{CResult, ENOMEM, code, not_reached};

/// Of structs in structs, or of enums.
const DEPTH_MAX: u32 = 64;

const IDENTIFIER: fn(u8) -> bool = |c| c.is_ascii_alphanumeric() || c == b'_';
const RESERVED: fn(u8) -> bool = |c| c.is_ascii_lowercase();
const INTERFACE_NAME: fn(u8) -> bool = |c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-');

const fn ebadmsg<T>() -> CResult<T> {
    Err(-libc::EBADMSG)
}

unsafe fn symbol_free(symbol: *mut sd_varlink_symbol) {
    if symbol.is_null() {
        return;
    }
    libc::free((*symbol).name.cast_mut().cast());
    for i in 0.. {
        let field = field_at(symbol, i).read();
        if field.field_type == END {
            break;
        }
        libc::free(field.name.cast_mut().cast());
        libc::free(field.named_type.cast_mut().cast());
        // Those with a name belong to the interface.
        if field.field_type != NAMED_TYPE {
            symbol_free(field.symbol.cast_mut());
        }
    }
    libc::free(symbol.cast());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_interface_free(
    interface: *mut sd_varlink_interface,
) -> *mut sd_varlink_interface {
    if !interface.is_null() {
        libc::free((*interface).name.cast_mut().cast());
        for i in 0.. {
            let symbol = symbol_at(interface, i).read();
            if symbol.is_null() {
                break;
            }
            symbol_free(symbol.cast_mut());
        }
        libc::free(interface.cast());
    }
    ptr::null_mut()
}

/// One that is under construction, always with an end marker.
struct Symbol {
    p: *mut sd_varlink_symbol,
    n_fields: usize,
}

impl Drop for Symbol {
    fn drop(&mut self) {
        // SAFETY: all of it is from malloc(), and nobody else has it.
        unsafe { symbol_free(self.p) };
    }
}

impl Symbol {
    fn new(symbol_type: i64, name: Option<&[u8]>) -> CResult<Self> {
        let size = offset_of!(sd_varlink_symbol, fields) + size_of::<sd_varlink_field>();
        // SAFETY: zeros are a symbol without fields.
        let symbol = unsafe {
            let p: *mut sd_varlink_symbol = libc::calloc(1, size).cast();
            if p.is_null() {
                return Err(ENOMEM);
            }
            (*p).symbol_type = symbol_type;
            Self { p, n_fields: 0 }
        };
        if let Some(name) = name {
            // SAFETY: as above.
            unsafe { (*symbol.p).name = strdup(name).map_err(neg)? };
        }
        Ok(symbol)
    }

    fn into_raw(mut self) -> *mut sd_varlink_symbol {
        std::mem::replace(&mut self.p, ptr::null_mut())
    }

    unsafe fn symbol_type(&self) -> i64 {
        (*self.p).symbol_type
    }

    unsafe fn push(&mut self, field: sd_varlink_field) -> CResult<*mut sd_varlink_field> {
        let n = self.n_fields;
        let size = offset_of!(sd_varlink_symbol, fields) + (n + 2) * size_of::<sd_varlink_field>();
        let p: *mut sd_varlink_symbol = libc::realloc(self.p.cast(), size).cast();
        if p.is_null() {
            libc::free(field.name.cast_mut().cast());
            return Err(ENOMEM);
        }
        self.p = p;
        field_at(p, n + 1).cast_mut().write_bytes(0, 1);
        let place = field_at(p, n).cast_mut();
        place.write(field);
        self.n_fields += 1;
        Ok(place)
    }
}

/// Likewise.
struct Interface {
    p: *mut sd_varlink_interface,
    n_symbols: usize,
}

impl Drop for Interface {
    fn drop(&mut self) {
        // SAFETY: all of it is from malloc(), and nobody else has it.
        unsafe { sd_varlink_interface_free(self.p) };
    }
}

impl Interface {
    fn new() -> CResult<Self> {
        let size = offset_of!(sd_varlink_interface, symbols) + size_of::<*mut sd_varlink_symbol>();
        // SAFETY: zeros are an interface without symbols.
        let p: *mut sd_varlink_interface = unsafe { libc::calloc(1, size) }.cast();
        if p.is_null() {
            return Err(ENOMEM);
        }
        Ok(Self { p, n_symbols: 0 })
    }

    unsafe fn push(&mut self, symbol: Symbol) -> CResult {
        let n = self.n_symbols;
        let size = offset_of!(sd_varlink_interface, symbols)
            + (n + 2) * size_of::<*mut sd_varlink_symbol>();
        let p: *mut sd_varlink_interface = libc::realloc(self.p.cast(), size).cast();
        if p.is_null() {
            return Err(ENOMEM);
        }
        self.p = p;
        symbol_at(p, n + 1).cast_mut().write(ptr::null());
        symbol_at(p, n).cast_mut().write(symbol.into_raw());
        self.n_symbols += 1;
        Ok(())
    }

    unsafe fn resolve_symbol(&self, symbol: *mut sd_varlink_symbol) -> CResult {
        for i in 0.. {
            let field = field_at(symbol, i).cast_mut();
            match (*field).field_type {
                END => break,
                STRUCT | ENUM => self.resolve_symbol((*field).symbol.cast_mut())?,
                NAMED_TYPE if (*field).symbol.is_null() => {
                    let found = find_symbol(self.p, (*field).named_type)
                        .filter(|s| matches!((**s).symbol_type, STRUCT_TYPE | ENUM_TYPE))
                        .ok_or_else(|| neg(Errno::ENETUNREACH))?;
                    (*field).symbol = found;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Reads byte by byte, and nothing after the first mistake.
struct Parser {
    p: *const u8,
    line: c_uint,
    column: c_uint,
}

impl Parser {
    /// How many of the next bytes are like that. It has to be false for NUL.
    unsafe fn span(&self, f: impl Fn(u8) -> bool) -> usize {
        (0..)
            .find(|i| !f(self.p.add(*i).read()))
            .unwrap_or_default()
    }

    unsafe fn count(&mut self, n: usize) {
        for i in 0..n {
            if self.p.add(i).read() == b'\n' {
                self.line = self.line.wrapping_add(1);
                self.column = 1;
            } else {
                self.column = self.column.wrapping_add(1);
            }
        }
    }

    unsafe fn advance(&mut self, n: usize) {
        self.count(n);
        self.p = self.p.add(n);
    }

    unsafe fn whitespace(&mut self) {
        self.advance(self.span(|c| WHITESPACE.as_bytes().contains(&c)));
    }

    unsafe fn starts_with(&self, s: &CStr) -> bool {
        libc::strncmp(self.p.cast(), s.as_ptr(), s.count_bytes()) == 0
    }

    /// The first of these that comes next.
    unsafe fn skip_one_of<T>(
        &mut self,
        l: impl IntoIterator<Item = (&'static CStr, T)>,
    ) -> Option<T> {
        let (s, value) = l.into_iter().find(|(s, _)| self.starts_with(s))?;
        self.advance(s.count_bytes());
        Some(value)
    }

    /// One of the delimiters or as many of the characters as there are, `None` at the end.
    unsafe fn token(
        &mut self,
        delimiters: &str,
        chars: Option<fn(u8) -> bool>,
    ) -> CResult<Option<Vec<u8>>> {
        for round in 0..2 {
            if self.p.read() == 0 {
                return Ok(None);
            }
            let n = if delimiters.as_bytes().contains(&self.p.read()) {
                1
            } else {
                chars.map_or(0, |f| self.span(f))
            };
            if n > 0 {
                let token = std::slice::from_raw_parts(self.p, n).to_vec();
                self.advance(n);
                return Ok(Some(token));
            }
            if round == 0 {
                self.whitespace();
            }
        }
        ebadmsg()
    }

    /// Like [`Self::token`], but the end is a mistake.
    unsafe fn some_token(
        &mut self,
        delimiters: &str,
        chars: Option<fn(u8) -> bool>,
    ) -> CResult<Vec<u8>> {
        self.token(delimiters, chars)?.ok_or(-libc::EBADMSG)
    }

    /// The rest of the line, without a space before it.
    unsafe fn comment(&mut self) -> CResult<Vec<u8>> {
        let n = self.span(|c| c != 0 && !NEWLINE.as_bytes().contains(&c));
        let text = std::slice::from_raw_parts(self.p, n);
        if !utf8_is_valid(text) {
            return ebadmsg();
        }
        // The newline is counted here, and once more with the whitespace after this.
        self.count(n + 1);
        self.p = self.p.add(n);
        Ok(text.strip_prefix(b" ").unwrap_or(text).to_vec())
    }

    unsafe fn field_type(&mut self, field: *mut sd_varlink_field, depth: u32) -> CResult {
        self.whitespace();
        let nullable = self.skip_one_of([(c"?", NULLABLE)]).unwrap_or(0);
        let container = self
            .skip_one_of([(c"[]", IS_ARRAY), (c"[string]", IS_MAP)])
            .unwrap_or(0);
        (*field).field_flags = nullable | container;

        let elemental = self.skip_one_of([
            (c"bool", BOOL),
            (c"int", INT),
            (c"float", FLOAT),
            (c"string", STRING),
            (c"object", OBJECT),
            (c"any", ANY),
        ]);
        if let Some(t) = elemental {
            (*field).field_type = t;
        } else if self.p.read() == b'(' {
            let mut symbol = Symbol::new(TYPE_INVALID, None)?;
            self.struct_or_enum(&mut symbol, REGULAR, depth + 1)?;
            (*field).field_type = if symbol.symbol_type() == STRUCT_TYPE {
                STRUCT
            } else {
                ENUM
            };
            (*field).symbol = symbol.into_raw();
        } else {
            let name = self.some_token("", Some(IDENTIFIER))?;
            (*field).named_type = strdup(name).map_err(neg)?;
            (*field).field_type = NAMED_TYPE;
        }
        Ok(())
    }

    /// Fields in parentheses. What they are determines the type of a symbol that has none yet.
    unsafe fn struct_or_enum(
        &mut self,
        symbol: &mut Symbol,
        direction: i64,
        depth: u32,
    ) -> CResult {
        if depth > DEPTH_MAX {
            return ebadmsg();
        }
        self.some_token("(", None)?;
        // Only at the start: a comma has to be followed by another field.
        let mut delimiters = ")#";
        loop {
            let name = self.some_token(delimiters, Some(IDENTIFIER))?;
            match name.as_slice() {
                b"#" => {
                    let text = strdup(self.comment()?).map_err(neg)?;
                    symbol.push(sd_varlink_field::new(text, COMMENT, REGULAR))?;
                    continue;
                }
                b")" => break,
                _ => {}
            }

            let delimiter = self.some_token(":,)", None)?;
            let is_struct = delimiter == b":";
            let expected = if is_struct { STRUCT_TYPE } else { ENUM_TYPE };
            if symbol.symbol_type() < 0 {
                (*symbol.p).symbol_type = expected;
            }
            if (symbol.symbol_type() == ENUM_TYPE) == is_struct {
                return ebadmsg();
            }
            let name = strdup(name).map_err(neg)?;
            let end = if is_struct {
                let field = symbol.push(sd_varlink_field::new(name, TYPE_INVALID, direction))?;
                self.field_type(field, depth)?;
                self.some_token(",)", None)?
            } else {
                symbol.push(sd_varlink_field::new(name, ENUM_VALUE, REGULAR))?;
                delimiter
            };
            if end == b")" {
                break;
            }
            delimiters = "#";
        }
        if symbol.symbol_type() < 0 {
            // Nothing in it, so it could be either.
            return ebadmsg();
        }
        Ok(())
    }

    unsafe fn comment_symbol(&mut self, symbol_type: i64) -> CResult<Symbol> {
        let text = self.comment()?;
        Symbol::new(symbol_type, Some(&text))
    }

    unsafe fn method(&mut self) -> CResult<Symbol> {
        let mut symbol = Symbol::new(METHOD, Some(&self.some_token("#", Some(IDENTIFIER))?))?;
        self.struct_or_enum(&mut symbol, INPUT, 0)?;
        if self.some_token("#", Some(|c| matches!(c, b'-' | b'>')))? != b"->" {
            return ebadmsg();
        }
        self.struct_or_enum(&mut symbol, OUTPUT, 0)?;
        Ok(symbol)
    }

    unsafe fn type_or_error(&mut self, symbol_type: i64) -> CResult<Symbol> {
        let mut symbol = Symbol::new(symbol_type, Some(&self.some_token("#", Some(IDENTIFIER))?))?;
        self.struct_or_enum(&mut symbol, REGULAR, 0)?;
        Ok(symbol)
    }

    unsafe fn interface(&mut self) -> CResult<Interface> {
        let mut interface = Interface::new()?;
        loop {
            match self.some_token("#", Some(RESERVED))?.as_slice() {
                b"#" => interface.push(self.comment_symbol(INTERFACE_COMMENT)?)?,
                b"interface" => break,
                _ => return ebadmsg(),
            }
        }
        let name = self.some_token("", Some(INTERFACE_NAME))?;
        (*interface.p).name = strdup(name).map_err(neg)?;

        // From the second symbol on "#" is one of the characters of a word.
        let mut chars = RESERVED;
        while let Some(token) = self.token("#", Some(chars))? {
            let symbol = match token.as_slice() {
                b"#" => {
                    interface.push(self.comment_symbol(SYMBOL_COMMENT)?)?;
                    continue;
                }
                b"method" => self.method()?,
                b"type" => self.type_or_error(TYPE_INVALID)?,
                b"error" => self.type_or_error(ERROR)?,
                _ => return ebadmsg(),
            };
            interface.push(symbol)?;
            chars = |c| c.is_ascii_lowercase() || c == b'#';
        }
        for i in 0..interface.n_symbols {
            interface.resolve_symbol(symbol_at(interface.p, i).read().cast_mut())?;
        }
        Ok(interface)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_idl_parse(
    text: *const c_char,
    reterr_line: *mut c_uint,
    reterr_column: *mut c_uint,
    ret: *mut *mut sd_varlink_interface,
) -> c_int {
    if text.is_null() {
        not_reached();
    }
    // They count on from where the caller says that the text starts.
    let mut parser = Parser {
        p: text.cast(),
        line: reterr_line.as_ref().copied().unwrap_or(0),
        column: reterr_column.as_ref().copied().unwrap_or(1),
    };
    let r = parser.interface();
    crate::ffi::put(reterr_line, parser.line);
    crate::ffi::put(reterr_column, parser.column);
    code(r.map(|mut interface| {
        if !ret.is_null() {
            ret.write(std::mem::replace(&mut interface.p, ptr::null_mut()));
        }
        0
    }))
}
