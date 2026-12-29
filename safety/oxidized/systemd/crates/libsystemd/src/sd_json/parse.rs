//! Variants from text.

use std::ffi::{c_char, c_int, c_uint};
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::{ptr, slice};

use nix::fcntl::OFlag;
use sd_basic::Errno;
use sd_basic::fd_util::{borrow_fd, fd_reopen};
use sd_basic::hexdecoct::unhexchar;
use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::utf8::utf8_encoded_valid_unichar;

use super::{
    BOOLEAN, CResult, DEPTH_MAX, EINVAL, EMBEDDED, INLINE_STRING_MAX, INTEGER, JsonSource,
    MAGIC_NULL, NULL, Ptr, REAL, REFERENCE, STRING, Source, UNSIGNED, Variant, code, formalize,
    has, is_regular, json_source_new, new_array, new_boolean, new_integer, new_object, new_real,
    new_stringn, new_unsigned, not_reached, propagate_sensitive, replace, sd_json_variant_boolean,
    sd_json_variant_integer, sd_json_variant_real, sd_json_variant_ref, sd_json_variant_sensitive,
    sd_json_variant_string, sd_json_variant_type, sd_json_variant_unsigned, source_name,
    source_ref, source_unref, string_of, variant_new,
};
use crate::ffi::{assert_return, neg, put};

pub type sd_json_parse_flags_t = i64;

const SENSITIVE: i64 = 1 << 0;
pub(crate) const MUST_BE_OBJECT: i64 = 1 << 1;
const MUST_BE_ARRAY: i64 = 1 << 2;
const SEEK0: i64 = 1 << 3;
const DONATE_FD: i64 = 1 << 4;
const REOPEN_FD: i64 = 1 << 5;

enum Token {
    End,
    Colon,
    Comma,
    ObjectOpen,
    ObjectClose,
    ArrayOpen,
    ArrayClose,
    /// It is in [`Tokenizer::string`].
    String,
    Scalar(Variant),
}

/// Reads byte by byte and stops at the first mistake: the text may be a small part of a large buffer.
struct Tokenizer {
    p: *const u8,
    line: u32,
    column: u32,
    /// Whether a value ended here, so only `:`, `,`, `}` or `]` can follow.
    after_value: bool,
    string: Vec<u8>,
}

impl Tokenizer {
    const fn new(p: *const c_char) -> Self {
        Self {
            p: p.cast(),
            line: 1,
            column: 1,
            after_value: false,
            string: Vec::new(),
        }
    }

    /// The length of the character, of which nothing after a NUL byte is read.
    unsafe fn character(p: *const u8) -> CResult<usize> {
        let mut c = [0; 6];
        for (i, b) in c.iter_mut().enumerate() {
            *b = p.add(i).read();
            if *b < 0x80 {
                break;
            }
        }
        utf8_encoded_valid_unichar(&c).map_err(neg)
    }

    /// Moves on to `end`, counting lines and characters.
    unsafe fn advance(&mut self, end: *const u8) {
        while self.p < end {
            let c = self.p.read();
            let mut n = 1;
            if c == b'\n' {
                self.line = self.line.wrapping_add(1);
                self.column = 1;
            } else {
                if c >= 0x80 {
                    // Whatever is invalid counts as one character as well.
                    n = Self::character(self.p).unwrap_or(1);
                }
                self.column = self.column.wrapping_add(1);
            }
            self.p = self.p.add(n);
        }
    }

    unsafe fn hex4(p: *const u8) -> CResult<u32> {
        let mut x = 0;
        for i in 0..4 {
            x = x << 4 | u32::from(unhexchar(p.add(i).read()).ok_or(EINVAL)?);
        }
        if x == 0 { Err(EINVAL) } else { Ok(x) }
    }

    /// Appends the character that the digits after `\u` at `c` stand for, and returns the end of it.
    unsafe fn unicode_escape(&mut self, mut c: *const u8) -> CResult<*const u8> {
        let mut x = Self::hex4(c)?;
        c = c.add(4);
        if (0xdc00..0xe000).contains(&x) {
            return Err(EINVAL);
        }
        if (0xd800..0xdc00).contains(&x) {
            if c.read() != b'\\' || c.add(1).read() != b'u' {
                return Err(EINVAL);
            }
            let y = Self::hex4(c.add(2))?;
            if !(0xdc00..0xe000).contains(&y) {
                return Err(EINVAL);
            }
            c = c.add(6);
            x = 0x10000 + ((x - 0xd800) << 10 | (y - 0xdc00));
        }
        let x = char::from_u32(x).ok_or(EINVAL)?;
        self.string
            .extend_from_slice(x.encode_utf8(&mut [0; 4]).as_bytes());
        Ok(c)
    }

    /// The string that starts before `c`, and its end.
    unsafe fn parse_string(&mut self, mut c: *const u8) -> CResult<*const u8> {
        self.string.clear();
        loop {
            match c.read() {
                0..b' ' | 0x7f => return Err(EINVAL),
                b'"' => return Ok(c.add(1)),
                b'\\' => {
                    c = c.add(1);
                    let escaped = match c.read() {
                        e @ (b'"' | b'\\' | b'/') => e,
                        b'b' => 0x08,
                        b'f' => 0x0c,
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'u' => {
                            c = self.unicode_escape(c.add(1))?;
                            continue;
                        }
                        _ => return Err(EINVAL),
                    };
                    self.string.push(escaped);
                    c = c.add(1);
                }
                _ => {
                    let n = Self::character(c)?;
                    self.string.extend_from_slice(slice::from_raw_parts(c, n));
                    c = c.add(n);
                }
            }
        }
    }

    unsafe fn token(&mut self) -> CResult<(Token, *const u8)> {
        let c = self.p;
        let one = |token, after_value| Ok((token, c.add(1), after_value));
        let (token, end, after_value) = match (c.read(), self.after_value) {
            (0, _) => return Ok((Token::End, c)),
            (b'}', _) => one(Token::ObjectClose, true),
            (b']', _) => one(Token::ArrayClose, true),
            (b':', true) => one(Token::Colon, false),
            (b',', true) => one(Token::Comma, false),
            (_, true) => Err(EINVAL),
            (b'{', _) => one(Token::ObjectOpen, false),
            (b'[', _) => one(Token::ArrayOpen, false),
            (b'"', _) => Ok((Token::String, self.parse_string(c.add(1))?, true)),
            (b'-' | b'0'..=b'9', _) => parse_number(c).map(|(token, end)| (token, end, true)),
            _ => [
                (c"true", Token::Scalar(new_boolean(true))),
                (c"false", Token::Scalar(new_boolean(false))),
                (c"null", Token::Scalar(Variant(MAGIC_NULL))),
            ]
            .into_iter()
            .find(|(s, _)| libc::strncmp(c.cast(), s.as_ptr(), s.count_bytes()) == 0)
            .map(|(s, token)| (token, c.add(s.count_bytes()), true))
            .ok_or(EINVAL),
        }?;
        self.after_value = after_value;
        Ok((token, end))
    }

    /// The next token, and where it starts. After a mistake the position is that of the token that has it.
    unsafe fn next(&mut self) -> CResult<(Token, c_uint, c_uint)> {
        let mut c = self.p;
        while matches!(c.read(), b' ' | b'\t' | b'\n' | b'\r') {
            c = c.add(1);
        }
        self.advance(c);
        let start = (self.line, self.column);
        let (token, end) = self.token()?;
        self.advance(end);
        Ok((token, start.0, start.1))
    }
}

/// `10^n`, 0 or infinite for numbers that are too large.
fn xexp10i(n: i32) -> f64 {
    let k = n.unsigned_abs().min(309);
    // Exact up to 10^22.
    let mut r = (0..k.min(22)).fold(1.0, |r, _| r * 10.0);
    for _ in 22..k {
        r *= 10.0;
    }
    if n < 0 { 1.0 / r } else { r }
}

unsafe fn parse_number(mut c: *const u8) -> CResult<(Token, *const u8)> {
    unsafe fn digits(c: &mut *const u8, mut f: impl FnMut(u8)) -> CResult {
        if !(*c).read().is_ascii_digit() {
            return Err(EINVAL);
        }
        while (*c).read().is_ascii_digit() {
            f((*c).read() - b'0');
            *c = (*c).add(1);
        }
        Ok(())
    }

    let negative = c.read() == b'-';
    if negative {
        c = c.add(1);
    }
    // As exact as they fit, None if they do not.
    let (mut i, mut u) = (Some(0i64), Some(0u64));
    let mut x = 0.0;
    if c.read() == b'0' {
        c = c.add(1);
    } else {
        digits(&mut c, |d| {
            i = i.and_then(|i| i.checked_mul(10)?.checked_sub(d.into()));
            u = u.and_then(|u| u.checked_mul(10)?.checked_add(d.into()));
            x = 10.0 * x + f64::from(d);
        })?;
    }
    let mut is_real = if negative { i.is_none() } else { u.is_none() };

    let (mut y, mut shift) = (0.0, 1.0);
    if c.read() == b'.' {
        is_real = true;
        c = c.add(1);
        digits(&mut c, |d| {
            y = 10.0 * y + f64::from(d);
            shift *= 10.0;
        })?;
    }

    let (mut exponent, mut exponent_negative) = (0.0, false);
    if matches!(c.read(), b'e' | b'E') {
        is_real = true;
        c = c.add(1);
        exponent_negative = c.read() == b'-';
        if exponent_negative || c.read() == b'+' {
            c = c.add(1);
        }
        digits(&mut c, |d| exponent = 10.0 * exponent + f64::from(d))?;
    }

    let v = if is_real {
        // Saturates.
        let e = exponent as i32;
        let sign = if negative { -1.0 } else { 1.0 };
        new_real((sign * (x + y / shift)) * xexp10i(if exponent_negative { -e } else { e }))
    } else if negative {
        new_integer(i.unwrap_or_default())
    } else {
        new_unsigned(u.unwrap_or_default())
    };
    Ok((Token::Scalar(v?), c))
}

#[derive(Clone, Copy, PartialEq)]
enum Expect {
    TopLevel,
    End,
    ObjectFirstKey,
    ObjectNextKey,
    ObjectColon,
    ObjectValue,
    ObjectComma,
    ArrayFirstElement,
    ArrayNextElement,
    ArrayComma,
}

/// An array or object that is not closed yet.
struct Level {
    expect: Expect,
    elements: Vec<Variant>,
    line: c_uint,
    column: c_uint,
}

impl Level {
    const fn new(expect: Expect, line: c_uint, column: c_uint) -> Self {
        Self {
            expect,
            elements: Vec::new(),
            line,
            column,
        }
    }
}

unsafe fn close(
    level: &Level,
    constructor: unsafe fn(*const Ptr, usize) -> CResult<Variant>,
) -> CResult<(Variant, c_uint, c_uint)> {
    let l = &level.elements;
    Ok((
        constructor(l.as_ptr().cast(), l.len())?,
        level.line,
        level.column,
    ))
}

struct Parser {
    tokenizer: Tokenizer,
    flags: sd_json_parse_flags_t,
    source: Source,
    /// The last one is where we are.
    levels: Vec<Level>,
}

impl Parser {
    /// What is allowed at the top depends on the flags. A value that is neither an array nor an object is, if there are none.
    fn check_top(&self, unless: i64) -> CResult {
        let wanted = self.flags & (MUST_BE_OBJECT | MUST_BE_ARRAY);
        if self.levels.len() == 1 && wanted != 0 && wanted & unless == 0 {
            return Err(EINVAL);
        }
        Ok(())
    }

    fn open(&mut self, expect: Expect, unless: i64, line: c_uint, column: c_uint) -> CResult {
        self.value(unless)?;
        if self.levels.len() > usize::from(DEPTH_MAX) {
            return Err(-libc::ELNRNG);
        }
        self.levels.push(Level::new(expect, line, column));
        Ok(())
    }

    /// Takes note that there is a value here.
    fn value(&mut self, unless: i64) -> CResult {
        self.check_top(unless)?;
        let current = self.levels.last_mut().ok_or(EINVAL)?;
        current.expect = match current.expect {
            Expect::TopLevel => Expect::End,
            Expect::ObjectValue => Expect::ObjectComma,
            Expect::ArrayFirstElement | Expect::ArrayNextElement => Expect::ArrayComma,
            _ => return Err(EINVAL),
        };
        Ok(())
    }

    /// The value that ends with the next token, and where it started.
    unsafe fn step(&mut self) -> CResult<Option<(Variant, c_uint, c_uint)>> {
        let (token, line, column) = self.tokenizer.next()?;
        let current = self.levels.last_mut().ok_or(EINVAL)?;
        match (&token, current.expect) {
            (Token::Colon, Expect::ObjectColon) => current.expect = Expect::ObjectValue,
            (Token::Comma, Expect::ObjectComma) => current.expect = Expect::ObjectNextKey,
            (Token::Comma, Expect::ArrayComma) => current.expect = Expect::ArrayNextElement,
            (Token::End | Token::Colon | Token::Comma, _) => return Err(EINVAL),
            (Token::ObjectOpen, _) => {
                self.open(Expect::ObjectFirstKey, MUST_BE_OBJECT, line, column)?;
            }
            (Token::ArrayOpen, _) => {
                self.open(Expect::ArrayFirstElement, MUST_BE_ARRAY, line, column)?;
            }
            (Token::ObjectClose, Expect::ObjectFirstKey | Expect::ObjectComma) => {
                let v = close(current, new_object)?;
                self.levels.pop();
                return Ok(Some(v));
            }
            (Token::ArrayClose, Expect::ArrayFirstElement | Expect::ArrayComma) => {
                let v = close(current, new_array)?;
                self.levels.pop();
                return Ok(Some(v));
            }
            (Token::ObjectClose | Token::ArrayClose, _) => return Err(EINVAL),
            (Token::Scalar(_), _) => self.value(0)?,
            (Token::String, Expect::ObjectFirstKey | Expect::ObjectNextKey) => {
                current.expect = Expect::ObjectColon;
            }
            (Token::String, _) => self.value(0)?,
        }
        let v = match token {
            Token::Scalar(v) => v,
            Token::String => {
                let s = &self.tokenizer.string;
                new_stringn(s.as_ptr().cast(), s.len())?
            }
            _ => return Ok(None),
        };
        Ok(Some((v, line, column)))
    }

    unsafe fn run(&mut self, continue_end: bool) -> CResult<Variant> {
        loop {
            let at_end = self.levels.last().is_some_and(|l| l.expect == Expect::End);
            if at_end {
                if !continue_end && !matches!(self.tokenizer.next()?.0, Token::End) {
                    return Err(EINVAL);
                }
                return self.levels[0].elements.pop().ok_or(EINVAL);
            }
            let Some((mut v, line, column)) = self.step()? else {
                continue;
            };
            // At once, so that also what a later mistake leaves behind is erased.
            if self.flags & SENSITIVE != 0 {
                sd_json_variant_sensitive(v.as_ptr());
            }
            // Without memory for it nobody will know where it came from.
            let _ = set_source(v.as_mut_ptr(), self.source.0, line, column);
            if let Some(current) = self.levels.last_mut() {
                current.elements.push(v);
            }
        }
    }
}

/// A new variant with that value, or that stands for it.
unsafe fn variant_copy(v: Ptr) -> CResult<Variant> {
    let type_ = sd_json_variant_type(v);
    let w = match type_ {
        INTEGER => {
            variant_new(type_, 8).inspect(|w| (*w.0).body.integer = sd_json_variant_integer(v))
        }
        UNSIGNED => {
            variant_new(type_, 8).inspect(|w| (*w.0).body.unsig = sd_json_variant_unsigned(v))
        }
        REAL => variant_new(type_, 8).inspect(|w| (*w.0).body.real = sd_json_variant_real(v)),
        BOOLEAN => {
            variant_new(type_, 1).inspect(|w| (*w.0).body.boolean = sd_json_variant_boolean(v) != 0)
        }
        NULL => variant_new(type_, 0),
        _ => {
            if type_ == STRING {
                let s = sd_json_variant_string(v);
                let n = libc::strnlen(s, INLINE_STRING_MAX + 1);
                if n <= INLINE_STRING_MAX {
                    let w = variant_new(type_, n + 1)?;
                    ptr::copy_nonoverlapping(s, string_of(w.0), n + 1);
                    propagate_sensitive(v, w.0);
                    return Ok(w);
                }
            }
            let w = variant_new(type_, 8)?;
            (*w.0).flags |= REFERENCE;
            (*w.0).body.reference = sd_json_variant_ref(formalize(v));
            return Ok(w);
        }
    }?;
    propagate_sensitive(v, w.0);
    Ok(w)
}

unsafe fn sources_equal(a: *mut JsonSource, b: *mut JsonSource) -> bool {
    a == b || (!a.is_null() && !b.is_null() && libc::strcmp(source_name(a), source_name(b)) == 0)
}

/// Whether the caller is the only one who has it, and may change it.
unsafe fn single_ref(mut v: Ptr) -> bool {
    while has(v, EMBEDDED) {
        v = (*v).head.parent;
    }
    (*v).head.n_ref == 1
}

unsafe fn set_source(
    v: *mut Ptr,
    source: *mut JsonSource,
    line: c_uint,
    column: c_uint,
) -> CResult {
    if let Some(s) = source.as_mut() {
        s.max_line = s.max_line.max(line);
        s.max_column = s.max_column.max(column);
    }
    if is_regular(*v) {
        let p = *v;
        if sources_equal((*p).source, source) && (*p).line == line && (*p).column == column {
            return Ok(());
        }
        if single_ref(p) {
            source_unref((*p).source);
            (*p).source = source_ref(source);
            (*p).line = line;
            (*p).column = column;
            return Ok(());
        }
    } else if source.is_null() && line == 0 && column == 0 {
        return Ok(());
    }
    let w = variant_copy(*v)?;
    let p = w.as_ptr();
    (*p).source = source_ref(source);
    (*p).line = line;
    (*p).column = column;
    replace(v, w);
    Ok(())
}

unsafe fn parse_internal(
    input: *mut *const c_char,
    source: *const c_char,
    flags: sd_json_parse_flags_t,
    ret: *mut Ptr,
    (reterr_line, reterr_column): (*mut c_uint, *mut c_uint),
    continue_end: bool,
) -> CResult<c_int> {
    let source = if source.is_null() {
        Source(ptr::null_mut())
    } else {
        json_source_new(source)?
    };
    assert_return!(!input.is_null(), Err(EINVAL));
    if (*input).is_null() {
        not_reached();
    }
    let mut parser = Parser {
        tokenizer: Tokenizer::new(*input),
        flags,
        source,
        levels: vec![Level::new(Expect::TopLevel, 0, 0)],
    };
    let r = parser.run(continue_end);
    put(reterr_line, parser.tokenizer.line);
    put(reterr_column, parser.tokenizer.column);
    if flags & SENSITIVE != 0 {
        explicit_bzero_safe(&mut parser.tokenizer.string);
    }
    let v = r?;
    if !ret.is_null() {
        ret.write(v.into_raw());
    }
    input.write(parser.tokenizer.p.cast());
    Ok(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_parse_with_source(
    string: *const c_char,
    source: *const c_char,
    flags: sd_json_parse_flags_t,
    ret: *mut Ptr,
    reterr_line: *mut c_uint,
    reterr_column: *mut c_uint,
) -> c_int {
    if string.is_null() || string.read() == 0 {
        return neg(Errno::ENODATA);
    }
    let mut p = string;
    code(parse_internal(
        &raw mut p,
        source,
        flags,
        ret,
        (reterr_line, reterr_column),
        false,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_parse_with_source_continue(
    p: *mut *const c_char,
    source: *const c_char,
    flags: sd_json_parse_flags_t,
    ret: *mut Ptr,
    reterr_line: *mut c_uint,
    reterr_column: *mut c_uint,
) -> c_int {
    code(parse_internal(
        p,
        source,
        flags,
        ret,
        (reterr_line, reterr_column),
        true,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_parse(
    string: *const c_char,
    flags: sd_json_parse_flags_t,
    ret: *mut Ptr,
    reterr_line: *mut c_uint,
    reterr_column: *mut c_uint,
) -> c_int {
    sd_json_parse_with_source(string, ptr::null(), flags, ret, reterr_line, reterr_column)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_parse_continue(
    p: *mut *const c_char,
    flags: sd_json_parse_flags_t,
    ret: *mut Ptr,
    reterr_line: *mut c_uint,
    reterr_column: *mut c_uint,
) -> c_int {
    sd_json_parse_with_source_continue(p, ptr::null(), flags, ret, reterr_line, reterr_column)
}

/// Closes the stream at the end of the scope.
struct File(*mut libc::FILE);

impl Drop for File {
    fn drop(&mut self) {
        // SAFETY: opened here, and used by nobody else.
        unsafe { libc::fclose(self.0) };
    }
}

impl File {
    fn new(fd: OwnedFd) -> CResult<Self> {
        let fd = fd.into_raw_fd();
        // SAFETY: our own descriptor and a C string.
        let f = unsafe { libc::fdopen(fd, c"r".as_ptr()) };
        if f.is_null() {
            let e = Errno::last();
            // SAFETY: fdopen() leaves it alone if it fails.
            unsafe { libc::close(fd) };
            return Err(neg(e));
        }
        Ok(Self(f))
    }
}

/// All that is left in the stream, with a NUL byte after it.
unsafe fn read_full_stream(f: *mut libc::FILE) -> CResult<Vec<u8>> {
    const READ_FULL_BYTES_MAX: usize = 64 * 1024 * 1024 - 1;
    let mut text = Vec::<u8>::new();
    let mut size = 4096;
    loop {
        text.reserve(size);
        Errno::clear();
        let n = libc::fread(text.as_mut_ptr().add(text.len()).cast(), 1, size, f);
        text.set_len(text.len() + n);
        if libc::ferror(f) != 0 {
            return Err(match Errno::last_raw() {
                e if e > 0 => -e,
                _ => neg(Errno::EIO),
            });
        }
        if text.len() > READ_FULL_BYTES_MAX {
            return Err(neg(Errno::E2BIG));
        }
        if libc::feof(f) != 0 {
            break;
        }
        size = text.len().max(4096);
    }
    if text.contains(&0) {
        return Err(neg(Errno::EBADMSG));
    }
    text.push(0);
    Ok(text)
}

unsafe fn open_file(dir_fd: RawFd, path: *const c_char) -> CResult<File> {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let fd = if !path.is_null() {
        Errno::result(libc::openat(dir_fd, path, flags.bits())).map(|fd| OwnedFd::from_raw_fd(fd))
    } else if dir_fd == libc::AT_FDCWD {
        Err(Errno::EBADF)
    } else {
        fd_reopen(borrow_fd(dir_fd), flags)
    };
    fd.map_err(neg).and_then(File::new)
}

unsafe fn read_file(
    f: *mut libc::FILE,
    dir_fd: RawFd,
    path: *const c_char,
    flags: sd_json_parse_flags_t,
) -> CResult<Vec<u8>> {
    if f.is_null() {
        return read_full_stream(open_file(dir_fd, path)?.0);
    }
    if flags & SEEK0 != 0 && libc::fseek(f, 0, libc::SEEK_SET) < 0 {
        return Err(neg(Errno::last()));
    }
    read_full_stream(f)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_parse_file_at(
    f: *mut libc::FILE,
    dir_fd: c_int,
    path: *const c_char,
    flags: sd_json_parse_flags_t,
    ret: *mut Ptr,
    reterr_line: *mut c_uint,
    reterr_column: *mut c_uint,
) -> c_int {
    match read_file(f, dir_fd, path, flags) {
        Ok(text) => sd_json_parse_with_source(
            text.as_ptr().cast(),
            path,
            flags,
            ret,
            reterr_line,
            reterr_column,
        ),
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_parse_file(
    f: *mut libc::FILE,
    path: *const c_char,
    flags: sd_json_parse_flags_t,
    ret: *mut Ptr,
    reterr_line: *mut c_uint,
    reterr_column: *mut c_uint,
) -> c_int {
    sd_json_parse_file_at(
        f,
        libc::AT_FDCWD,
        path,
        flags,
        ret,
        reterr_line,
        reterr_column,
    )
}

/// A descriptor of our own for the one that the caller has.
unsafe fn own_fd(fd: RawFd, flags: sd_json_parse_flags_t) -> CResult<OwnedFd> {
    if flags & REOPEN_FD != 0 {
        assert_return!(flags & DONATE_FD == 0, Err(EINVAL));
        return fd_reopen(borrow_fd(fd), OFlag::O_RDONLY | OFlag::O_CLOEXEC).map_err(neg);
    }
    if flags & DONATE_FD != 0 {
        return Ok(OwnedFd::from_raw_fd(fd));
    }
    let fd = Errno::result(libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3)).map_err(neg)?;
    Ok(OwnedFd::from_raw_fd(fd))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_parse_fd(
    path: *const c_char,
    fd: c_int,
    mut flags: sd_json_parse_flags_t,
    ret: *mut Ptr,
    reterr_line: *mut c_uint,
    reterr_column: *mut c_uint,
) -> c_int {
    assert_return!(fd >= 0, neg(Errno::EBADF));
    match own_fd(fd, flags).and_then(File::new) {
        Ok(f) => {
            if flags & REOPEN_FD != 0 {
                // It is at the start, and may not be able to seek.
                flags &= !SEEK0;
            }
            sd_json_parse_file(f.0, path, flags, ret, reterr_line, reterr_column)
        }
        Err(e) => e,
    }
}
