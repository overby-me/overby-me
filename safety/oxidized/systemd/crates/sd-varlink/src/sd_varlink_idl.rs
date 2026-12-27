//! The Varlink interface definition language: static interface definitions, their textual form,
//! and the validation of messages against them.
//!
//! Everything a definition points to is `'static`. Interfaces built into a program are `static`
//! items made with the `const fn`s below; [`parse`] leaks what it allocates, because the few
//! programs that parse a description (varlinkctl, mostly) need it until they exit.

use crate::json::{self, Value};
use crate::{MethodFlags, ReplyFlags};
use sd_basic::ansi_color::{ANSI_NORMAL, ColorMode, colors_enabled, get_color_mode};
use sd_basic::log::LOG_DEBUG;
use sd_basic::strv::strv_rebreak_lines;
use sd_basic::utf8::{utf8_console_width, utf8_is_valid};
use sd_basic::{Errno, Result, log_full};
use std::collections::HashSet;

const DEPTH_MAX: u32 = 64;

const WHITESPACE: &[u8] = b" \t\n\r";
const NEWLINE: &[u8] = b"\n\r";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    /// An anonymous struct, only found in parsed descriptions.
    Struct(&'static Symbol),
    /// An anonymous enum, only found in parsed descriptions.
    Enum(&'static Symbol),
    /// A type of the same interface, by name.
    NamedType(&'static str),
    Bool,
    Int,
    Float,
    String,
    Object,
    EnumValue,
    /// Not a field, but a comment on the field that follows.
    Comment,
    Any,
}

pub const BOOL: FieldType = FieldType::Bool;
pub const INT: FieldType = FieldType::Int;
pub const FLOAT: FieldType = FieldType::Float;
pub const STRING: FieldType = FieldType::String;
pub const OBJECT: FieldType = FieldType::Object;
pub const ANY: FieldType = FieldType::Any;

/// Plain integers rather than `bitflags`, whose `|` is not usable in constants.
pub type FieldFlags = u8;
pub const ARRAY: FieldFlags = 1 << 0;
pub const MAP: FieldFlags = 1 << 1;
pub const NULLABLE: FieldFlags = 1 << 2;

pub type SymbolFlags = u8;
pub const SUPPORTS_MORE: SymbolFlags = 1 << 0;
pub const REQUIRES_MORE: SymbolFlags = 1 << 1;
pub const SUPPORTS_UPGRADE: SymbolFlags = 1 << 2;
pub const REQUIRES_UPGRADE: SymbolFlags = 1 << 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldDirection {
    Regular,
    Input,
    Output,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field {
    /// For [`FieldType::Comment`] the text of the comment.
    pub name: &'static str,
    pub field_type: FieldType,
    pub field_flags: FieldFlags,
    pub field_direction: FieldDirection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolType {
    EnumType,
    StructType,
    Method,
    Error,
    InterfaceComment,
    SymbolComment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Symbol {
    /// `None` for the anonymous types of fields. For comments the text of the comment.
    pub name: Option<&'static str>,
    pub symbol_type: SymbolType,
    pub symbol_flags: SymbolFlags,
    pub fields: &'static [Field],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interface {
    pub name: &'static str,
    pub symbols: &'static [Symbol],
}

pub const fn field(name: &'static str, field_type: FieldType, field_flags: FieldFlags) -> Field {
    Field {
        name,
        field_type,
        field_flags,
        field_direction: FieldDirection::Regular,
    }
}

pub const fn field_by_type(
    name: &'static str,
    named_type: &'static str,
    field_flags: FieldFlags,
) -> Field {
    field(name, FieldType::NamedType(named_type), field_flags)
}

pub const fn input(name: &'static str, field_type: FieldType, field_flags: FieldFlags) -> Field {
    Field {
        name,
        field_type,
        field_flags,
        field_direction: FieldDirection::Input,
    }
}

pub const fn input_by_type(
    name: &'static str,
    named_type: &'static str,
    field_flags: FieldFlags,
) -> Field {
    input(name, FieldType::NamedType(named_type), field_flags)
}

pub const fn output(name: &'static str, field_type: FieldType, field_flags: FieldFlags) -> Field {
    Field {
        name,
        field_type,
        field_flags,
        field_direction: FieldDirection::Output,
    }
}

pub const fn output_by_type(
    name: &'static str,
    named_type: &'static str,
    field_flags: FieldFlags,
) -> Field {
    output(name, FieldType::NamedType(named_type), field_flags)
}

pub const fn enum_value(name: &'static str) -> Field {
    field(name, FieldType::EnumValue, 0)
}

pub const fn comment(text: &'static str) -> Field {
    field(text, FieldType::Comment, 0)
}

const fn symbol(
    name: &'static str,
    symbol_type: SymbolType,
    symbol_flags: SymbolFlags,
    fields: &'static [Field],
) -> Symbol {
    Symbol {
        name: Some(name),
        symbol_type,
        symbol_flags,
        fields,
    }
}

pub const fn method(name: &'static str, fields: &'static [Field]) -> Symbol {
    symbol(name, SymbolType::Method, 0, fields)
}

pub const fn method_full(
    name: &'static str,
    flags: SymbolFlags,
    fields: &'static [Field],
) -> Symbol {
    symbol(name, SymbolType::Method, flags, fields)
}

pub const fn error(name: &'static str, fields: &'static [Field]) -> Symbol {
    symbol(name, SymbolType::Error, 0, fields)
}

pub const fn struct_type(name: &'static str, fields: &'static [Field]) -> Symbol {
    symbol(name, SymbolType::StructType, 0, fields)
}

pub const fn enum_type(name: &'static str, fields: &'static [Field]) -> Symbol {
    symbol(name, SymbolType::EnumType, 0, fields)
}

pub const fn symbol_comment(text: &'static str) -> Symbol {
    symbol(text, SymbolType::SymbolComment, 0, &[])
}

pub const fn interface_comment(text: &'static str) -> Symbol {
    symbol(text, SymbolType::InterfaceComment, 0, &[])
}

pub const fn interface(name: &'static str, symbols: &'static [Symbol]) -> Interface {
    Interface { name, symbols }
}

macro_rules! idl_log {
    ($level:expr, $errno:expr, $($arg:tt)*) => {{
        log_full!($level, "Varlink-IDL: {}", format_args!($($arg)*));
        $errno
    }};
}

struct Colors {
    symbol_type: &'static str,
    field_type: &'static str,
    identifier: &'static str,
    marks: &'static str,
    reset: &'static str,
    comment: &'static str,
}

static COLORS_16: Colors = Colors {
    comment: "\x1b[0;90m",
    ..COLORS
};

const COLORS: Colors = Colors {
    symbol_type: "\x1b[0;1;32m",
    field_type: "\x1b[0;1;34m",
    identifier: ANSI_NORMAL,
    marks: "\x1b[0;1;35m",
    reset: ANSI_NORMAL,
    comment: "\x1b[0;38:5:245m",
};

static COLORS_OFF: Colors = Colors {
    symbol_type: "",
    field_type: "",
    identifier: "",
    marks: "",
    reset: "",
    comment: "",
};

struct Formatter<'a> {
    out: String,
    colors: &'a Colors,
    cols: usize,
}

impl Formatter<'_> {
    fn put(&mut self, parts: &[&str]) {
        for p in parts {
            self.out.push_str(p);
        }
    }

    fn comment(&mut self, text: &str, indent: &str) {
        let c = self.colors;
        let lines: Vec<&str> = text.split(['\n', '\r']).filter(|l| !l.is_empty()).collect();

        let indent_width = utf8_console_width(indent).unwrap_or(usize::MAX);
        let max_width = self.cols.saturating_sub(indent_width).max(10);

        // Never fails, as the text is known to be UTF-8.
        for line in strv_rebreak_lines(&lines, max_width).unwrap_or_default() {
            self.put(&[indent, c.comment, "# ", &line, c.reset, "\n"]);
        }
    }

    /// The comments right in front of the field at `i`.
    fn field_comments(&mut self, fields: &[Field], i: usize, indent: &str) {
        let start = fields[..i]
            .iter()
            .rposition(|f| f.field_type != FieldType::Comment)
            .map_or(0, |n| n + 1);
        for f in &fields[start..i] {
            self.comment(f.name, indent);
        }
    }

    /// A parenthesized list, of the fields `filter` accepts, each formatted by `one`.
    fn list(
        &mut self,
        fields: &'static [Field],
        indent: &str,
        filter: impl Fn(&Field) -> bool,
        one: fn(&mut Self, &'static Field, &str),
    ) {
        let indent2 = format!("{indent}\t");
        let mut first = true;

        for (i, field) in fields.iter().enumerate() {
            if field.field_type == FieldType::Comment || !filter(field) {
                continue;
            }
            self.out.push_str(if first { "(\n" } else { ",\n" });
            first = false;

            self.field_comments(fields, i, &indent2);
            one(self, field, &indent2);
        }

        if first {
            self.out.push_str("()");
        } else {
            self.put(&["\n", indent, ")"]);
        }
    }

    fn enum_values(&mut self, symbol: &'static Symbol, indent: &str) {
        self.list(
            symbol.fields,
            indent,
            |_| true,
            |f, field, indent| {
                let c = f.colors;
                f.put(&[indent, c.identifier, field.name, c.reset]);
            },
        );
    }

    fn all_fields(&mut self, symbol: &'static Symbol, direction: FieldDirection, indent: &str) {
        self.list(
            symbol.fields,
            indent,
            |field| field.field_direction == direction,
            Self::field,
        );
    }

    fn field(&mut self, field: &'static Field, indent: &str) {
        let c = self.colors;

        self.put(&[indent, c.identifier, field.name, c.reset, ": "]);
        if field.field_flags & NULLABLE != 0 {
            self.put(&[c.marks, "?", c.reset]);
        }
        if field.field_flags & MAP != 0 {
            self.put(&[c.marks, "[", c.field_type, "string", c.marks, "]", c.reset]);
        } else if field.field_flags & ARRAY != 0 {
            self.put(&[c.marks, "[]", c.reset]);
        }

        let elementary = match field.field_type {
            FieldType::Bool => "bool",
            FieldType::Int => "int",
            FieldType::Float => "float",
            FieldType::String => "string",
            FieldType::Object => "object",
            FieldType::Any => "any",
            FieldType::NamedType(name) => {
                self.put(&[c.identifier, name, c.reset]);
                return;
            }
            FieldType::Struct(symbol) => {
                return self.all_fields(symbol, FieldDirection::Regular, indent);
            }
            FieldType::Enum(symbol) => return self.enum_values(symbol, indent),
            FieldType::EnumValue | FieldType::Comment => return,
        };
        self.put(&[c.field_type, elementary, c.reset]);
    }

    fn symbol(&mut self, symbol: &'static Symbol) {
        let c = self.colors;
        let name = symbol.name.unwrap_or_default();

        match symbol.symbol_type {
            SymbolType::EnumType => {
                self.put(&[c.symbol_type, "type ", c.identifier, name, c.reset]);
                self.enum_values(symbol, "");
            }
            SymbolType::StructType => {
                self.put(&[c.symbol_type, "type ", c.identifier, name, c.reset]);
                self.all_fields(symbol, FieldDirection::Regular, "");
            }
            SymbolType::Method => {
                // These comments are API: tools such as varlink-http-bridge parse them.
                if symbol.symbol_flags & REQUIRES_MORE != 0 {
                    self.comment("[Requires 'more' flag]", "");
                } else if symbol.symbol_flags & SUPPORTS_MORE != 0 {
                    self.comment("[Supports 'more' flag]", "");
                }
                if symbol.symbol_flags & REQUIRES_UPGRADE != 0 {
                    self.comment("[Requires 'upgrade' flag]", "");
                } else if symbol.symbol_flags & SUPPORTS_UPGRADE != 0 {
                    self.comment("[Supports 'upgrade' flag]", "");
                }

                self.put(&[c.symbol_type, "method ", c.identifier, name, c.reset]);
                self.all_fields(symbol, FieldDirection::Input, "");
                self.put(&[c.marks, " -> ", c.reset]);
                self.all_fields(symbol, FieldDirection::Output, "");
            }
            SymbolType::Error => {
                self.put(&[c.symbol_type, "error ", c.identifier, name, c.reset]);
                self.all_fields(symbol, FieldDirection::Regular, "");
            }
            SymbolType::InterfaceComment | SymbolType::SymbolComment => return,
        }
        self.out.push('\n');
    }

    fn interface(&mut self, interface: &'static Interface) {
        let c = self.colors;
        let symbols = interface.symbols;

        for s in symbols {
            if s.symbol_type == SymbolType::InterfaceComment {
                self.comment(s.name.unwrap_or_default(), "");
            }
        }
        self.put(&[
            c.symbol_type,
            "interface ",
            c.identifier,
            interface.name,
            c.reset,
            "\n",
        ]);

        for t in [
            SymbolType::EnumType,
            SymbolType::StructType,
            SymbolType::Method,
            SymbolType::Error,
        ] {
            for (i, s) in symbols.iter().enumerate() {
                if s.symbol_type != t {
                    continue;
                }
                self.out.push('\n');

                let start = symbols[..i]
                    .iter()
                    .rposition(|s| s.symbol_type != SymbolType::SymbolComment)
                    .map_or(0, |n| n + 1);
                for comment in &symbols[start..i] {
                    self.comment(comment.name.unwrap_or_default(), "");
                }
                self.symbol(s);
            }
        }
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct FormatFlags: u32 {
        const COLOR = 1 << 0;
        const COLOR_AUTO = 1 << 1;
    }
}

/// The textual form of an interface, comments broken to lines of at most `cols` columns
/// (`usize::MAX` for no breaking at all).
pub fn format_full(interface: &'static Interface, flags: FormatFlags, cols: usize) -> String {
    let use_colors = flags.contains(FormatFlags::COLOR)
        || (flags.contains(FormatFlags::COLOR_AUTO) && colors_enabled());

    let mut f = Formatter {
        out: String::new(),
        colors: if !use_colors {
            &COLORS_OFF
        } else if get_color_mode() == ColorMode::C16 {
            &COLORS_16
        } else {
            &COLORS
        },
        cols,
    };
    f.interface(interface);
    f.out
}

pub fn format(interface: &'static Interface) -> String {
    format_full(interface, FormatFlags::empty(), usize::MAX)
}

/// Where a description could not be parsed, and why: `EBADMSG` for bad syntax, `ENETUNREACH` for
/// a type that is not defined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub errno: Errno,
    pub line: u32,
    pub column: u32,
}

/// Fields under construction, before the parser knows how many there are.
struct FieldList {
    symbol_type: Option<SymbolType>,
    fields: Vec<Field>,
}

struct Parser<'a> {
    rest: &'a [u8],
    line: u32,
    column: u32,
}

fn is_identifier_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_interface_name_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'.' || c == b'-'
}

fn leak(s: &[u8]) -> &'static str {
    Box::leak(String::from_utf8_lossy(s).into_owned().into_boxed_str())
}

impl<'a> Parser<'a> {
    fn advance(&mut self, n: usize) -> &'a [u8] {
        let (taken, rest) = self.rest.split_at(n);
        for c in taken {
            if *c == b'\n' {
                self.line += 1;
                self.column = 1;
            } else {
                self.column += 1;
            }
        }
        self.rest = rest;
        taken
    }

    fn bad(&self, message: std::fmt::Arguments<'_>) -> Errno {
        idl_log!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "{}:{}: {}",
            self.line,
            self.column,
            message
        )
    }

    fn premature_eof(&self) -> Errno {
        self.bad(format_args!("Premature EOF."))
    }

    fn unexpected(&self, token: &[u8]) -> Errno {
        self.bad(format_args!(
            "Unexpected token '{}'.",
            String::from_utf8_lossy(token)
        ))
    }

    /// The next token, either one of `delimiters` or a run of characters `allowed` accepts.
    /// `None` at the end of the text.
    fn token(&mut self, delimiters: &[u8], allowed: fn(u8) -> bool) -> Result<Option<&'a [u8]>> {
        let token_match = |p: &[u8]| -> usize {
            if delimiters.contains(&p[0]) {
                return 1;
            }
            p.iter().take_while(|c| allowed(**c)).count()
        };

        if self.rest.is_empty() {
            return Ok(None);
        }
        let mut l = token_match(self.rest);
        if l == 0 {
            self.whitespace();
            if self.rest.is_empty() {
                return Ok(None);
            }
            l = token_match(self.rest);
            if l == 0 {
                return Err(self.bad(format_args!(
                    "Couldn't find token of allowed chars or allowed delimiters '{}'.",
                    String::from_utf8_lossy(delimiters)
                )));
            }
        }
        Ok(Some(self.advance(l)))
    }

    fn whitespace(&mut self) {
        let l = self
            .rest
            .iter()
            .take_while(|c| WHITESPACE.contains(c))
            .count();
        self.advance(l);
    }

    fn comment(&mut self) -> Result<&'static str> {
        let l = self
            .rest
            .iter()
            .take_while(|c| !NEWLINE.contains(c))
            .count();
        let text = &self.rest[..l];
        if !utf8_is_valid(text) {
            return Err(self.bad(format_args!("Comment is not valid UTF-8.")));
        }
        // One space only, so that indented blocks in comments keep their indentation.
        let comment = leak(text.strip_prefix(b" ").unwrap_or(text));
        self.advance(l);
        // Upstream counts the line break here and again when it skips whitespace, so a line it
        // reports is off by the number of comments before it.
        if self.rest.is_empty() {
            self.column += 1;
        } else {
            self.line += 1;
            self.column = 1;
        }
        Ok(comment)
    }

    fn field_type(&mut self, depth: u32) -> Result<(FieldType, FieldFlags)> {
        self.whitespace();

        let mut flags = 0;
        if self.rest.starts_with(b"?") {
            self.advance(1);
            flags |= NULLABLE;
        }
        if self.rest.starts_with(b"[]") {
            self.advance(2);
            flags |= ARRAY;
        } else if self.rest.starts_with(b"[string]") {
            self.advance(8);
            flags |= MAP;
        }

        for (name, t) in [
            ("bool", FieldType::Bool),
            ("int", FieldType::Int),
            ("float", FieldType::Float),
            ("string", FieldType::String),
            ("object", FieldType::Object),
            ("any", FieldType::Any),
        ] {
            if self.rest.starts_with(name.as_bytes()) {
                self.advance(name.len());
                return Ok((t, flags));
            }
        }

        if self.rest.starts_with(b"(") {
            let mut list = FieldList {
                symbol_type: None,
                fields: Vec::new(),
            };
            self.struct_or_enum(&mut list, FieldDirection::Regular, depth + 1)?;
            let symbol: &'static Symbol = Box::leak(Box::new(Symbol {
                name: None,
                symbol_type: list.symbol_type.unwrap_or(SymbolType::StructType),
                symbol_flags: 0,
                fields: list.fields.leak(),
            }));
            let t = if symbol.symbol_type == SymbolType::EnumType {
                FieldType::Enum(symbol)
            } else {
                FieldType::Struct(symbol)
            };
            return Ok((t, flags));
        }

        match self.token(b"", is_identifier_char)? {
            Some(token) => Ok((FieldType::NamedType(leak(token)), flags)),
            None => Err(self.premature_eof()),
        }
    }

    fn struct_or_enum(
        &mut self,
        list: &mut FieldList,
        direction: FieldDirection,
        depth: u32,
    ) -> Result {
        enum State {
            Open,
            Name,
            Colon(&'static str),
            Comma,
        }
        const NONE: fn(u8) -> bool = |_| false;

        if depth > DEPTH_MAX {
            return Err(self.bad(format_args!("Maximum nesting depth reached ({DEPTH_MAX}).")));
        }

        let mut state = State::Open;
        let mut delimiters: &[u8] = b"(";
        let mut allowed = NONE;

        loop {
            let Some(token) = self.token(delimiters, allowed)? else {
                return Err(self.premature_eof());
            };

            match state {
                State::Open => {
                    if token != b"(" {
                        return Err(self.unexpected(token));
                    }
                    state = State::Name;
                    delimiters = b")#";
                    allowed = is_identifier_char;
                }
                State::Name => match token {
                    b"#" => {
                        let text = self.comment()?;
                        list.fields.push(comment(text));
                        state = State::Name;
                    }
                    b")" => break,
                    _ => {
                        state = State::Colon(leak(token));
                        delimiters = b":,)";
                        allowed = NONE;
                    }
                },
                State::Colon(name) => match token {
                    b":" => {
                        if *list.symbol_type.get_or_insert(SymbolType::StructType)
                            == SymbolType::EnumType
                        {
                            return Err(
                                self.bad(format_args!("Enum with struct fields, refusing."))
                            );
                        }
                        let (field_type, field_flags) = self.field_type(depth)?;
                        list.fields.push(Field {
                            name,
                            field_type,
                            field_flags,
                            field_direction: direction,
                        });
                        state = State::Comma;
                        delimiters = b",)";
                        allowed = NONE;
                    }
                    b"," | b")" => {
                        if *list.symbol_type.get_or_insert(SymbolType::EnumType)
                            != SymbolType::EnumType
                        {
                            return Err(
                                self.bad(format_args!("Struct with enum fields, refusing."))
                            );
                        }
                        list.fields.push(enum_value(name));
                        if token == b")" {
                            break;
                        }
                        state = State::Name;
                        delimiters = b"#";
                        allowed = is_identifier_char;
                    }
                    _ => return Err(self.unexpected(token)),
                },
                State::Comma => match token {
                    b"," => {
                        state = State::Name;
                        delimiters = b"#";
                        allowed = is_identifier_char;
                    }
                    b")" => break,
                    _ => return Err(self.unexpected(token)),
                },
            }
        }

        if list.symbol_type.is_none() {
            return Err(self.bad(format_args!(
                "Ambiguous empty () enum/struct is not permitted."
            )));
        }
        Ok(())
    }

    fn named(&mut self) -> Result<&'static str> {
        match self.token(b"#", is_identifier_char)? {
            Some(token) => Ok(leak(token)),
            None => Err(self.premature_eof()),
        }
    }

    fn interface(&mut self) -> Result<Interface> {
        fn reserved(c: u8) -> bool {
            c.is_ascii_lowercase()
        }
        fn reserved_or_comment(c: u8) -> bool {
            c.is_ascii_lowercase() || c == b'#'
        }
        fn arrow(c: u8) -> bool {
            c == b'-' || c == b'>'
        }

        let mut symbols = Vec::new();

        loop {
            match self.token(b"#", reserved)? {
                None => return Err(self.premature_eof()),
                Some(b"#") => symbols.push(interface_comment(self.comment()?)),
                Some(b"interface") => break,
                Some(token) => return Err(self.unexpected(token)),
            }
        }

        let Some(name) = self.token(b"", is_interface_name_char)? else {
            return Err(self.premature_eof());
        };
        let name = leak(name);

        // Upstream's token class changes after the first symbol, and with it what a word glued to
        // a '#' is taken for.
        let mut allowed: fn(u8) -> bool = reserved;
        loop {
            match self.token(b"#", allowed)? {
                None => break,
                Some(b"#") => symbols.push(symbol_comment(self.comment()?)),
                Some(b"method") => {
                    let name = self.named()?;
                    let mut list = FieldList {
                        symbol_type: Some(SymbolType::Method),
                        fields: Vec::new(),
                    };
                    self.struct_or_enum(&mut list, FieldDirection::Input, 0)?;
                    match self.token(b"#", arrow)? {
                        None => return Err(self.premature_eof()),
                        Some(b"->") => {}
                        Some(token) => return Err(self.unexpected(token)),
                    }
                    self.struct_or_enum(&mut list, FieldDirection::Output, 0)?;
                    symbols.push(symbol(name, SymbolType::Method, 0, list.fields.leak()));
                    allowed = reserved_or_comment;
                }
                Some(b"type") => {
                    let name = self.named()?;
                    let mut list = FieldList {
                        symbol_type: None,
                        fields: Vec::new(),
                    };
                    self.struct_or_enum(&mut list, FieldDirection::Regular, 0)?;
                    let t = list.symbol_type.unwrap_or(SymbolType::StructType);
                    symbols.push(symbol(name, t, 0, list.fields.leak()));
                    allowed = reserved_or_comment;
                }
                Some(b"error") => {
                    let name = self.named()?;
                    let mut list = FieldList {
                        symbol_type: Some(SymbolType::Error),
                        fields: Vec::new(),
                    };
                    self.struct_or_enum(&mut list, FieldDirection::Regular, 0)?;
                    symbols.push(symbol(name, SymbolType::Error, 0, list.fields.leak()));
                    allowed = reserved_or_comment;
                }
                Some(token) => return Err(self.unexpected(token)),
            }
        }

        let interface = Interface {
            name,
            symbols: symbols.leak(),
        };
        for s in interface.symbols {
            resolve_symbol_types(&interface, s)?;
        }
        Ok(interface)
    }
}

fn resolve_symbol_types(interface: &Interface, symbol: &Symbol) -> Result {
    for field in symbol.fields {
        match field.field_type {
            FieldType::Struct(s) | FieldType::Enum(s) => resolve_symbol_types(interface, s)?,
            FieldType::NamedType(name) => {
                let Some(found) = find_symbol(interface, None, name) else {
                    return Err(idl_log!(
                        LOG_DEBUG,
                        Errno::ENETUNREACH,
                        "Failed to find type '{name}'."
                    ));
                };
                if !matches!(
                    found.symbol_type,
                    SymbolType::StructType | SymbolType::EnumType
                ) {
                    return Err(idl_log!(
                        LOG_DEBUG,
                        Errno::ENETUNREACH,
                        "Symbol '{name}' is referenced as type but is not a type."
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Parses the textual form. The result is never freed, see the module documentation.
///
/// `line` is what the caller's line counter starts from: varlinkctl counts from 1, but shows a
/// line counted from 0 for descriptions it got from a service, as upstream does.
pub fn parse_from(
    text: &[u8],
    line: u32,
    column: u32,
) -> std::result::Result<&'static Interface, ParseError> {
    // The text ends at a NUL byte, for upstream it is a C string.
    let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
    let mut p = Parser {
        rest: &text[..end],
        line,
        column,
    };
    match p.interface() {
        Ok(interface) => Ok(Box::leak(Box::new(interface))),
        Err(errno) => Err(ParseError {
            errno,
            line: p.line,
            column: p.column,
        }),
    }
}

pub fn parse(text: impl AsRef<[u8]>) -> std::result::Result<&'static Interface, ParseError> {
    parse_from(text.as_ref(), 1, 1)
}

pub fn varlink_idl_field_name_is_valid(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.iter().all(|c| is_identifier_char(*c))
        && !name.contains("__")
        && !name.ends_with('_')
}

pub fn varlink_idl_symbol_name_is_valid(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_uppercase) && bytes.iter().all(u8::is_ascii_alphanumeric)
}

pub fn varlink_idl_interface_name_is_valid(name: &str) -> bool {
    let bytes = name.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return false;
    }
    let mut separator = false;
    for c in &bytes[1..] {
        match c {
            b'.' | b'-' if separator => return false,
            b'.' | b'-' => separator = true,
            c if c.is_ascii_alphanumeric() => separator = false,
            _ => return false,
        }
    }
    !separator
}

/// Whether this is an interface name, a dot and a symbol name.
pub fn varlink_idl_qualified_symbol_name_is_valid(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(interface, symbol)| {
        varlink_idl_symbol_name_is_valid(symbol) && varlink_idl_interface_name_is_valid(interface)
    })
}

fn field_consistent(
    interface: &'static Interface,
    symbol: &'static Symbol,
    field: &'static Field,
    level: i32,
) -> Result {
    let symbol_name = symbol.name.unwrap_or("<anonymous>");
    let name = field.name;

    macro_rules! refuse {
        ($($arg:tt)*) => { return Err(idl_log!(level, Errno::EUCLEAN, $($arg)*)) };
    }

    if field.field_type == FieldType::EnumValue {
        if symbol.symbol_type != SymbolType::EnumType {
            refuse!("Enum field type for '{name}' in non-enum symbol '{symbol_name}', refusing.");
        }
        if field.field_flags != 0 {
            refuse!(
                "Enum field '{name}' in symbol '{symbol_name}' has non-zero flags set, refusing."
            );
        }
    } else {
        if symbol.symbol_type == SymbolType::EnumType {
            refuse!("Non-enum field type for '{name}' in enum symbol '{symbol_name}', refusing.");
        }
        if !matches!(field.field_flags & !NULLABLE, 0 | ARRAY | MAP) {
            refuse!("Flags of field '{name}' in symbol '{symbol_name}' is invalid, refusing.");
        }
    }

    if symbol.symbol_type != SymbolType::Method {
        if field.field_direction != FieldDirection::Regular {
            refuse!(
                "Direction of '{name}' in non-method symbol '{symbol_name}' not regular, refusing."
            );
        }
    } else if field.field_direction == FieldDirection::Regular {
        refuse!(
            "Direction of '{name}' in method symbol '{symbol_name}' is not input or output, refusing."
        );
    }

    match field.field_type {
        FieldType::NamedType(named) => match find_symbol(interface, None, named) {
            None => refuse!(
                "Resolved symbol of named type of field '{name}' in symbol '{symbol_name}' is not part of the interface, refusing."
            ),
            Some(found)
                if !matches!(
                    found.symbol_type,
                    SymbolType::EnumType | SymbolType::StructType
                ) =>
            {
                refuse!(
                    "Resolved symbol of named type of field '{name}' in symbol '{symbol_name}' is not a type, refusing."
                )
            }
            Some(_) => Ok(()),
        },
        FieldType::Struct(s) | FieldType::Enum(s) => symbol_consistent(interface, s, level),
        _ => Ok(()),
    }
}

fn symbol_consistent(interface: &'static Interface, symbol: &'static Symbol, level: i32) -> Result {
    let symbol_name = symbol.name.unwrap_or("<anonymous>");

    if matches!(
        symbol.symbol_type,
        SymbolType::StructType | SymbolType::EnumType
    ) && symbol.fields.is_empty()
    {
        return Err(idl_log!(
            level,
            Errno::EUCLEAN,
            "Symbol '{symbol_name}' is empty, refusing."
        ));
    }

    // Input and output arguments of a method may share names, all others may not.
    let mut names = HashSet::new();
    for field in symbol.fields {
        if field.field_type == FieldType::Comment {
            if !utf8_is_valid(field.name) {
                return Err(idl_log!(
                    level,
                    Errno::EUCLEAN,
                    "Comment in symbol '{symbol_name}' not valid, refusing."
                ));
            }
            continue;
        }
        if !varlink_idl_field_name_is_valid(field.name) {
            return Err(idl_log!(
                level,
                Errno::EUCLEAN,
                "Field name '{}' in symbol '{symbol_name}' not valid, refusing.",
                field.name
            ));
        }
        let is_output = field.field_direction == FieldDirection::Output;
        if !names.insert((is_output, field.name)) {
            return Err(idl_log!(
                level,
                Errno::ENOTUNIQ,
                "Field '{}' defined twice in symbol '{symbol_name}', refusing.",
                field.name
            ));
        }
        field_consistent(interface, symbol, field, level)?;
    }
    Ok(())
}

/// Checks a definition for what the types here cannot rule out: `EUCLEAN` for anything
/// inconsistent, `ENOTUNIQ` for a name used twice.
pub fn varlink_idl_consistent(interface: &'static Interface, level: i32) -> Result {
    if !varlink_idl_interface_name_is_valid(interface.name) {
        return Err(idl_log!(
            level,
            Errno::EUCLEAN,
            "Interface name '{}' is not valid, refusing.",
            interface.name
        ));
    }

    let mut names = HashSet::new();
    for symbol in interface.symbols {
        if matches!(
            symbol.symbol_type,
            SymbolType::SymbolComment | SymbolType::InterfaceComment
        ) {
            if !utf8_is_valid(symbol.name.unwrap_or_default()) {
                return Err(idl_log!(
                    level,
                    Errno::EUCLEAN,
                    "Comment in interface '{}' not valid, refusing.",
                    interface.name
                ));
            }
            continue;
        }
        let name = symbol.name.unwrap_or_default();
        if !varlink_idl_symbol_name_is_valid(name) {
            return Err(idl_log!(
                level,
                Errno::EUCLEAN,
                "Symbol name '{name}' is not valid, refusing."
            ));
        }
        if !names.insert(name) {
            return Err(idl_log!(
                level,
                Errno::ENOTUNIQ,
                "Symbol '{name}' defined twice in interface, refusing."
            ));
        }
        symbol_consistent(interface, symbol, level)?;
    }
    Ok(())
}

/// A value that does not fit its definition. `bad_field` is what InvalidParameter reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    pub errno: Errno,
    pub bad_field: Option<String>,
}

impl From<Errno> for ValidationError {
    fn from(errno: Errno) -> Self {
        ValidationError {
            errno,
            bad_field: None,
        }
    }
}

pub type ValidationResult = std::result::Result<(), ValidationError>;

fn validate_field_element_type(
    interface: &'static Interface,
    field: &'static Field,
    v: &Value,
) -> Result {
    let name = field.name;
    let expected = match field.field_type {
        _ if v.is_null() => {
            return Err(idl_log!(
                LOG_DEBUG,
                Errno::EMEDIUMTYPE,
                "Field '{name}' element is null, refusing."
            ));
        }
        FieldType::Struct(s) | FieldType::Enum(s) => {
            return validate_symbol(interface, s, v, FieldDirection::Regular).map_err(|e| e.errno);
        }
        FieldType::NamedType(named) => {
            let Some(s) = find_symbol(interface, None, named) else {
                return Err(idl_log!(
                    LOG_DEBUG,
                    Errno::ENETUNREACH,
                    "Failed to find type '{named}'."
                ));
            };
            return validate_symbol(interface, s, v, FieldDirection::Regular).map_err(|e| e.errno);
        }
        FieldType::Bool if !v.is_boolean() => "a bool",
        // Strings too, since integers beyond 53 bits are often passed that way.
        FieldType::Int if !json::is_integer(v) && !json::is_unsigned(v) && !v.is_string() => {
            "an int"
        }
        FieldType::Float if !v.is_number() => "a float",
        FieldType::String if !v.is_string() => "a string",
        FieldType::Object if !v.is_object() => "an object",
        _ => return Ok(()),
    };
    Err(idl_log!(
        LOG_DEBUG,
        Errno::EMEDIUMTYPE,
        "Field '{name}' should be {expected}, but it is of type '{}', refusing.",
        json::type_to_string(v)
    ))
}

fn validate_field(
    interface: &'static Interface,
    field: &'static Field,
    v: Option<&Value>,
) -> Result {
    let name = field.name;
    let Some(v) = v.filter(|v| !v.is_null()) else {
        if field.field_flags & NULLABLE == 0 {
            return Err(idl_log!(
                LOG_DEBUG,
                Errno::ENOANO,
                "Mandatory field '{name}' is null or missing on object, refusing."
            ));
        }
        return Ok(());
    };

    let wrong_type = |expected: &str| {
        idl_log!(
            LOG_DEBUG,
            Errno::EMEDIUMTYPE,
            "Field '{name}' should be an {expected}, but it is of type '{}', refusing.",
            json::type_to_string(v)
        )
    };

    if field.field_flags & ARRAY != 0 {
        let array = v.as_array().ok_or_else(|| wrong_type("array"))?;
        for i in array {
            validate_field_element_type(interface, field, i)?;
        }
    } else if field.field_flags & MAP != 0 {
        let object = v.as_object().ok_or_else(|| wrong_type("object"))?;
        for e in object.values() {
            validate_field_element_type(interface, field, e)?;
        }
    } else {
        validate_field_element_type(interface, field, v)?;
    }
    Ok(())
}

fn validate_symbol(
    interface: &'static Interface,
    symbol: &'static Symbol,
    v: &Value,
    direction: FieldDirection,
) -> ValidationResult {
    let symbol_name = symbol.name.unwrap_or("n/a");
    let bad = |errno, bad_field: Option<&str>| ValidationError {
        errno,
        bad_field: bad_field.map(str::to_owned),
    };

    match symbol.symbol_type {
        SymbolType::EnumType => {
            let Some(s) = v.as_str() else {
                return Err(bad(
                    idl_log!(
                        LOG_DEBUG,
                        Errno::EMEDIUMTYPE,
                        "Passed non-string to enum field '{symbol_name}', refusing."
                    ),
                    symbol.name,
                ));
            };
            if !symbol
                .fields
                .iter()
                .any(|f| f.field_type == FieldType::EnumValue && f.name == s)
            {
                return Err(bad(
                    idl_log!(
                        LOG_DEBUG,
                        Errno::EMEDIUMTYPE,
                        "Passed unrecognized string '{s}' to enum field '{symbol_name}', refusing."
                    ),
                    Some(s),
                ));
            }
        }
        SymbolType::StructType | SymbolType::Method | SymbolType::Error => {
            let Some(object) = v.as_object() else {
                return Err(bad(
                    idl_log!(
                        LOG_DEBUG,
                        Errno::EMEDIUMTYPE,
                        "Passed non-object to field '{symbol_name}', refusing."
                    ),
                    symbol.name,
                ));
            };
            for field in symbol.fields {
                if field.field_type == FieldType::Comment || field.field_direction != direction {
                    continue;
                }
                validate_field(interface, field, object.get(field.name))
                    .map_err(|e| bad(e, Some(field.name)))?;
            }
            for name in object.keys() {
                if find_field(symbol, name).is_none() {
                    return Err(bad(
                        idl_log!(
                            LOG_DEBUG,
                            Errno::EBUSY,
                            "Field '{name}' not defined for object, refusing."
                        ),
                        Some(name),
                    ));
                }
            }
        }
        SymbolType::SymbolComment | SymbolType::InterfaceComment => {}
    }
    Ok(())
}

/// Checks the parameters of a call. `EBADE` means that the method needs a flag ("more" or
/// "upgrade") the call did not have.
pub fn varlink_idl_validate_method_call(
    interface: &'static Interface,
    method: &'static Symbol,
    v: &Value,
    flags: MethodFlags,
) -> ValidationResult {
    if method.symbol_type != SymbolType::Method {
        return Err(Errno::EBADMSG.into());
    }
    if method.symbol_flags & REQUIRES_MORE != 0 && !flags.contains(MethodFlags::MORE) {
        return Err(Errno::EBADE.into());
    }
    if method.symbol_flags & REQUIRES_UPGRADE != 0 && !flags.contains(MethodFlags::UPGRADE) {
        return Err(Errno::EBADE.into());
    }
    validate_symbol(interface, method, v, FieldDirection::Input)
}

/// Checks the parameters of a reply. `EBADE` means that the method may not reply more than once.
pub fn varlink_idl_validate_method_reply(
    interface: &'static Interface,
    method: &'static Symbol,
    v: &Value,
    flags: ReplyFlags,
) -> ValidationResult {
    if method.symbol_type != SymbolType::Method {
        return Err(Errno::EBADMSG.into());
    }
    if flags.contains(ReplyFlags::CONTINUES)
        && method.symbol_flags & (SUPPORTS_MORE | REQUIRES_MORE) == 0
    {
        return Err(Errno::EBADE.into());
    }
    validate_symbol(interface, method, v, FieldDirection::Output)
}

pub fn varlink_idl_validate_error(
    interface: &'static Interface,
    error: &'static Symbol,
    v: &Value,
) -> ValidationResult {
    if error.symbol_type != SymbolType::Error {
        return Err(Errno::EBADMSG.into());
    }
    validate_symbol(interface, error, v, FieldDirection::Regular)
}

/// The symbol of that name, of any type if `symbol_type` is `None`. Never a comment.
pub fn find_symbol(
    interface: &Interface,
    symbol_type: Option<SymbolType>,
    name: &str,
) -> Option<&'static Symbol> {
    interface.symbols.iter().find(|s| {
        !matches!(
            s.symbol_type,
            SymbolType::SymbolComment | SymbolType::InterfaceComment
        ) && symbol_type.is_none_or(|t| s.symbol_type == t)
            && s.name == Some(name)
    })
}

pub fn find_field(symbol: &Symbol, name: &str) -> Option<&'static Field> {
    symbol
        .fields
        .iter()
        .find(|f| f.field_type != FieldType::Comment && f.name == name)
}
