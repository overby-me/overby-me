use crate::util::bytes;
use core::ffi::{c_char, c_int, c_void};
use core::ptr::null_mut;
use libc::{dirent, stat};

const FNM_LEADING_DIR: c_int = 8;

/// One character of a string, and how many bytes it has. In the locale `C`, and where the text is not UTF-8, that is a byte, with a number
/// that no character has.
fn character(s: &[u8], wide: bool) -> (u32, usize) {
    let first = s[0];
    if first < 0x80 {
        return (u32::from(first), 1);
    }
    if !wide {
        return (0x11_0000 + u32::from(first), 1);
    }
    let n = match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    match s
        .get(..n)
        .and_then(|c| core::str::from_utf8(c).ok())
        .and_then(|c| c.chars().next())
    {
        Some(c) => (c as u32, n),
        None => (0x11_0000 + u32::from(first), 1),
    }
}

fn fold(c: u32) -> u32 {
    match char::from_u32(c) {
        Some(c) => c.to_lowercase().next().map_or(c as u32, |l| l as u32),
        None => c,
    }
}

fn in_class(name: &[u8], c: u32) -> Option<bool> {
    let wide = char::from_u32(c).filter(|c| !c.is_ascii());
    let b = u8::try_from(c).ok().filter(u8::is_ascii);
    let is = |ascii: fn(&u8) -> bool, unicode: fn(char) -> bool| {
        b.is_some_and(|b| ascii(&b)) || wide.is_some_and(unicode)
    };
    Some(match name {
        b"alpha" => is(u8::is_ascii_alphabetic, char::is_alphabetic),
        b"digit" => is(u8::is_ascii_digit, |_| false),
        b"alnum" => is(u8::is_ascii_alphanumeric, char::is_alphanumeric),
        b"upper" => is(u8::is_ascii_uppercase, char::is_uppercase),
        b"lower" => is(u8::is_ascii_lowercase, char::is_lowercase),
        b"space" => is(|b| b.is_ascii_whitespace() || *b == 11, char::is_whitespace),
        b"blank" => is(|b| matches!(b, b' ' | b'\t'), |_| false),
        b"punct" => is(u8::is_ascii_punctuation, |c| {
            !c.is_alphanumeric() && !c.is_whitespace() && !c.is_control()
        }),
        b"print" => is(|b| (32..127).contains(b), |c| !c.is_control()),
        b"graph" => is(u8::is_ascii_graphic, |c| {
            !c.is_control() && !c.is_whitespace()
        }),
        b"cntrl" => is(u8::is_ascii_control, char::is_control),
        b"xdigit" => is(u8::is_ascii_hexdigit, |_| false),
        _ => return None,
    })
}

/// A set in brackets, without the first one: whether the character is in it, and how long it is. `None` if it does not end.
fn set(p: &[u8], c: u32, flags: c_int, wide: bool) -> Option<(bool, usize)> {
    let character = |s| character(s, wide);
    let ignore_case = flags & libc::FNM_CASEFOLD != 0;
    let (given, c) = (c, if ignore_case { fold(c) } else { c });
    let negated = matches!(p.first(), Some(b'!' | b'^'));
    let first = usize::from(negated);
    let (mut i, mut found) = (first, false);
    enum One {
        Character(u32),
        /// Whether what is given is in it.
        Class(bool),
    }
    /// What two characters or more are in `[.name.]`, which no language here has. Then nothing matches, not even without the set.
    struct Never;
    let one = |i: usize| -> Option<(Result<One, Never>, usize)> {
        let rest = p.get(i..).filter(|r| !r.is_empty())?;
        if let [b'[', kind @ (b':' | b'.' | b'='), inner @ ..] = rest {
            if let Some(n) = inner.windows(2).position(|w| w == [*kind, b']']) {
                let name = &inner[..n];
                if *kind == b':' {
                    // These two regard the case also if nothing else does, as with glibc.
                    return Some((Ok(One::Class(in_class(name, given)?)), n + 4));
                }
                let (c, len) = if name.is_empty() {
                    return None;
                } else {
                    character(name)
                };
                return Some((
                    match (kind, len == name.len()) {
                        (_, false) => Err(Never),
                        // As with glibc, a name alone never ignores the case, only at the end of a range.
                        (b'.', _) if inner.get(n + 2) == Some(&b'-') => Ok(One::Character(c)),
                        _ => Ok(One::Class(c == given)),
                    },
                    n + 4,
                ));
            }
        }
        if rest[0] == b'\\' && flags & libc::FNM_NOESCAPE == 0 && rest.len() > 1 {
            let (c, n) = character(&rest[1..]);
            return Some((Ok(One::Character(c)), n + 1));
        }
        let (c, n) = character(rest);
        Some((Ok(One::Character(c)), n))
    };
    loop {
        if *p.get(i)? == b']' && i > first {
            return Some((found != negated, i + 1));
        }
        // A slash is never in a set, so there is none.
        if p[i] == b'/' && flags & libc::FNM_PATHNAME != 0 {
            return None;
        }
        let (from, n) = one(i)?;
        i += n;
        let from = match from {
            Err(Never) if found => continue,
            Err(Never) => return Some((false, 0)),
            Ok(One::Class(yes)) => {
                found |= yes;
                continue;
            }
            Ok(One::Character(from)) => from,
        };
        let mut to = from;
        if p.get(i) == Some(&b'-') && p.get(i + 1).is_some_and(|c| *c != b']') {
            if let (Ok(One::Character(end)), n) = one(i + 1)? {
                to = end;
                i += 1 + n;
            }
        }
        found |= if ignore_case {
            (from..=to).contains(&c) || (fold(from)..=fold(to)).contains(&c)
        } else {
            (from..=to).contains(&c)
        };
    }
}

/// The part of a pattern in front of the first `*`, or all of it. How far it reached in the pattern and the string.
fn piece(p: &[u8], s: &[u8], start: usize, flags: c_int, wide: bool) -> Option<(usize, usize)> {
    let character = |s| character(s, wide);
    let (mut i, mut k) = (0, 0);
    let path = flags & libc::FNM_PATHNAME != 0;
    let hidden = |k: usize| {
        flags & libc::FNM_PERIOD != 0
            && s.get(k) == Some(&b'.')
            && (start + k == 0 || (path && k > 0 && s[k - 1] == b'/'))
    };
    while i < p.len() && p[i] != b'*' {
        let next = s.get(k..).filter(|s| !s.is_empty()).map(character);
        match p[i] {
            b'?' => {
                let (c, n) = next?;
                if (path && c == u32::from(b'/')) || hidden(k) {
                    return None;
                }
                (i, k) = (i + 1, k + n);
            }
            b'[' => {
                let (c, n) = next?;
                match set(&p[i + 1..], c, flags, wide) {
                    Some((yes, len)) => {
                        if !yes || (path && c == u32::from(b'/')) || hidden(k) {
                            return None;
                        }
                        (i, k) = (i + 1 + len, k + n);
                    }
                    None if c == u32::from(b'[') => (i, k) = (i + 1, k + 1),
                    None => return None,
                }
            }
            _ => {
                if p[i] == b'\\' && flags & libc::FNM_NOESCAPE == 0 {
                    i += 1;
                    if i == p.len() {
                        return None;
                    }
                }
                let ((a, n), (b, m)) = (character(&p[i..]), next?);
                if a != b && (flags & libc::FNM_CASEFOLD == 0 || fold(a) != fold(b)) {
                    return None;
                }
                (i, k) = (i + n, k + m);
            }
        }
    }
    Some((i, k))
}

/// In time that grows with the product of both lengths, whatever the pattern: only the last `*` is ever tried again.
fn matches_as(mut p: &[u8], s: &[u8], flags: c_int, wide: bool) -> bool {
    let path = flags & libc::FNM_PATHNAME != 0;
    let mut at = 0;
    // What follows the last star, and where in the string it was tried last.
    let mut again: Option<(&[u8], usize)> = None;
    loop {
        let ok = match piece(p, &s[at..], at, flags, wide) {
            Some((i, k)) if i == p.len() => {
                at + k == s.len() || (flags & FNM_LEADING_DIR != 0 && s[at + k] == b'/')
            }
            Some((i, k)) => {
                at += k;
                p = &p[i..];
                while let [b'*', rest @ ..] = p {
                    p = rest;
                }
                let first = at == 0 || (path && s[at - 1] == b'/');
                if flags & libc::FNM_PERIOD != 0 && first && s.get(at) == Some(&b'.') {
                    return false;
                }
                again = Some((p, at));
                continue;
            }
            None => false,
        };
        if ok {
            return true;
        }
        let Some((rest, from)) = again else {
            return false;
        };
        if from >= s.len() || (path && s[from] == b'/') {
            return false;
        }
        at = from + character(&s[from..], wide).1;
        p = rest;
        again = Some((p, at));
    }
}

/// In UTF-8 first by characters, and then by bytes, as glibc does it: `??` stands for one character with two bytes as well.
pub fn matches(p: &[u8], s: &[u8], flags: c_int) -> bool {
    (crate::locale::is_utf8() && matches_as(p, s, flags, true)) || matches_as(p, s, flags, false)
}

#[no_mangle]
pub unsafe extern "C" fn fnmatch(pattern: *const c_char, s: *const c_char, flags: c_int) -> c_int {
    if matches(bytes(pattern), bytes(s), flags) {
        0
    } else {
        libc::FNM_NOMATCH
    }
}

/// `glob_t`
#[repr(C)]
pub struct Glob {
    count: usize,
    paths: *mut *mut c_char,
    offset: usize,
    flags: c_int,
    closedir: Option<unsafe extern "C" fn(*mut c_void)>,
    readdir: Option<unsafe extern "C" fn(*mut c_void) -> *mut dirent>,
    opendir: Option<unsafe extern "C" fn(*const c_char) -> *mut c_void>,
    lstat: Option<unsafe extern "C" fn(*const c_char, *mut stat) -> c_int>,
    stat: Option<unsafe extern "C" fn(*const c_char, *mut stat) -> c_int>,
}

type OnError = Option<unsafe extern "C" fn(*const c_char, c_int) -> c_int>;

const PATH: usize = libc::PATH_MAX as usize;

/// A path that is being put together, always with a NUL behind it.
#[derive(Clone, Copy)]
struct Path {
    b: [u8; PATH],
    len: usize,
}

impl Path {
    fn push(&mut self, s: &[u8]) -> bool {
        if self.len + s.len() >= PATH {
            return false;
        }
        self.b[self.len..self.len + s.len()].copy_from_slice(s);
        self.len += s.len();
        self.b[self.len] = 0;
        true
    }

    fn cut(&mut self, len: usize) {
        self.len = len;
        self.b[len] = 0;
    }
}

fn is_magic(p: &[u8], flags: c_int) -> bool {
    let mut i = 0;
    let mut open = false;
    while i < p.len() {
        match p[i] {
            b'*' | b'?' => return true,
            b'[' => open = true,
            b']' if open => return true,
            b'\\' if flags & libc::GLOB_NOESCAPE == 0 => i += 1,
            _ => {}
        }
        i += 1;
    }
    false
}

struct Walk {
    g: *mut Glob,
    flags: c_int,
    on_error: OnError,
}

impl Walk {
    unsafe fn add(&self, path: &[u8]) -> c_int {
        let g = self.g;
        let all = (*g).offset + (*g).count;
        let list = crate::malloc::realloc((*g).paths.cast(), (all + 2) * size_of::<*mut c_char>())
            .cast::<*mut c_char>();
        if list.is_null() {
            return libc::GLOB_NOSPACE;
        }
        (*g).paths = list;
        let s = crate::mem::strndup(path.as_ptr().cast(), path.len());
        if s.is_null() {
            return libc::GLOB_NOSPACE;
        }
        *list.add(all) = s;
        *list.add(all + 1) = null_mut();
        (*g).count += 1;
        0
    }

    unsafe fn stat(&self, path: &Path, follow: bool) -> Option<stat> {
        let mut st: stat = core::mem::zeroed();
        let own = self.flags & libc::GLOB_ALTDIRFUNC != 0;
        let p = path.b.as_ptr().cast();
        let r = match (own, follow, (*self.g).stat, (*self.g).lstat) {
            (true, true, Some(f), _) | (true, false, _, Some(f)) => f(p, &raw mut st),
            (_, true, ..) => crate::calls::stat(p, &raw mut st),
            _ => crate::calls::lstat(p, &raw mut st),
        };
        (r == 0).then_some(st)
    }

    /// Everything below `at` that the rest of the pattern stands for.
    unsafe fn walk(&self, at: &mut Path, rest: &[u8]) -> c_int {
        let before = at.len;
        let slashes = rest.iter().take_while(|c| **c == b'/').count();
        let name = &rest[slashes..];
        let end = name.iter().position(|c| *c == b'/').unwrap_or(name.len());
        let (name, rest) = name.split_at(end);
        if !at.push(&[b'/'; PATH][..slashes.min(PATH)]) {
            return 0;
        }
        if name.is_empty() {
            // The pattern ends with a slash, or is empty.
            let r = match self.stat(at, true) {
                Some(st) if slashes == 0 || st.st_mode & libc::S_IFMT == libc::S_IFDIR => {
                    self.add(&at.b[..at.len])
                }
                _ => 0,
            };
            at.cut(before);
            return r;
        }
        let r = if is_magic(name, self.flags) {
            self.list(at, name, rest)
        } else {
            self.plain(at, name, rest)
        };
        at.cut(before);
        r
    }

    unsafe fn plain(&self, at: &mut Path, name: &[u8], rest: &[u8]) -> c_int {
        let mut i = 0;
        while i < name.len() {
            if name[i] == b'\\' && self.flags & libc::GLOB_NOESCAPE == 0 && i + 1 < name.len() {
                i += 1;
            }
            if !at.push(&name[i..=i]) {
                return 0;
            }
            i += 1;
        }
        self.descend(at, rest, 0)
    }

    /// `kind` is what the directory says about the entry, 0 if nothing.
    unsafe fn descend(&self, at: &mut Path, rest: &[u8], kind: u8) -> c_int {
        if !rest.is_empty() {
            if kind != 0 && kind != libc::DT_DIR && kind != libc::DT_LNK {
                return 0;
            }
            return self.walk(at, rest);
        }
        if kind == 0 && self.stat(at, false).is_none() {
            return 0;
        }
        if self.flags & libc::GLOB_ONLYDIR != 0
            && kind != libc::DT_DIR
            && self
                .stat(at, true)
                .is_none_or(|s| s.st_mode & libc::S_IFMT != libc::S_IFDIR)
        {
            return 0;
        }
        let before = at.len;
        if self.flags & libc::GLOB_MARK != 0
            && self
                .stat(at, true)
                .is_some_and(|s| s.st_mode & libc::S_IFMT == libc::S_IFDIR)
        {
            at.push(b"/");
        }
        let r = self.add(&at.b[..at.len]);
        at.cut(before);
        r
    }

    unsafe fn list(&self, at: &mut Path, name: &[u8], rest: &[u8]) -> c_int {
        let own = self.flags & libc::GLOB_ALTDIRFUNC != 0;
        let g = &*self.g;
        let path = if at.len == 0 {
            c".".as_ptr()
        } else {
            at.b.as_ptr().cast()
        };
        let dir = match g.opendir {
            Some(f) if own => f(path),
            _ => crate::fs::opendir(path).cast(),
        };
        if dir.is_null() {
            let e = crate::errno::get();
            if e == libc::ENOTDIR || e == libc::ENOENT {
                return 0;
            }
            let stop = self.on_error.is_some_and(|f| f(path, e) != 0);
            return if stop || self.flags & libc::GLOB_ERR != 0 {
                libc::GLOB_ABORTED
            } else {
                0
            };
        }
        let mut flags = 0;
        if self.flags & libc::GLOB_PERIOD == 0 {
            flags |= libc::FNM_PERIOD;
        }
        if self.flags & libc::GLOB_NOESCAPE != 0 {
            flags |= libc::FNM_NOESCAPE;
        }
        let before = at.len;
        let mut r = 0;
        while r == 0 {
            let e = match g.readdir {
                Some(f) if own => f(dir),
                _ => crate::fs::readdir(dir.cast()),
            };
            if e.is_null() {
                break;
            }
            let entry = bytes((*e).d_name.as_ptr());
            if matches(name, entry, flags) && at.push(entry) {
                r = self.descend(at, rest, (*e).d_type);
                at.cut(before);
            }
        }
        match g.closedir {
            Some(f) if own => f(dir),
            _ => {
                crate::fs::closedir(dir.cast());
            }
        }
        r
    }

    /// `{a,b}` first, each alternative as a pattern of its own, in their order.
    unsafe fn braces(&self, pattern: &Path) -> c_int {
        let p = &pattern.b[..pattern.len];
        let mut i = 0;
        while i < p.len() && self.flags & libc::GLOB_BRACE != 0 {
            if p[i] == b'\\' && self.flags & libc::GLOB_NOESCAPE == 0 {
                i += 2;
                continue;
            }
            if p[i] == b'{' && p.get(i + 1) != Some(&b'}') {
                if let Some(r) = self.alternatives(p, i) {
                    return r;
                }
            }
            i += 1;
        }
        let first = (*self.g).offset + (*self.g).count;
        let mut at = Path {
            b: [0; PATH],
            len: 0,
        };
        let r = self.walk(&mut at, p);
        if self.flags & libc::GLOB_NOSORT == 0 {
            sort((*self.g).paths, first, (*self.g).offset + (*self.g).count);
        }
        r
    }

    unsafe fn alternatives(&self, p: &[u8], open: usize) -> Option<c_int> {
        let (mut depth, mut close) = (0, None);
        for (i, c) in p.iter().enumerate().skip(open) {
            match c {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let close = close?;
        let mut from = open + 1;
        depth = 0;
        for i in open + 1..=close {
            match p[i] {
                b'{' => depth += 1,
                b'}' if i != close => depth -= 1,
                b',' if depth > 0 => {}
                b',' | b'}' => {
                    let mut one = Path {
                        b: [0; PATH],
                        len: 0,
                    };
                    if one.push(&p[..open]) && one.push(&p[from..i]) && one.push(&p[close + 1..]) {
                        let r = self.braces(&one);
                        if r != 0 {
                            return Some(r);
                        }
                    }
                    from = i + 1;
                }
                _ => {}
            }
        }
        Some(0)
    }
}

/// By bytes, as in the locale `C`.
unsafe fn sort(list: *mut *mut c_char, from: usize, to: usize) {
    if to > from {
        core::slice::from_raw_parts_mut(list.add(from), to - from)
            .sort_unstable_by(|a, b| bytes(*a).cmp(bytes(*b)));
    }
}

#[no_mangle]
pub unsafe extern "C" fn glob(
    pattern: *const c_char,
    flags: c_int,
    on_error: OnError,
    g: *mut Glob,
) -> c_int {
    if flags & libc::GLOB_DOOFFS == 0 {
        (*g).offset = 0;
    }
    if flags & libc::GLOB_APPEND == 0 {
        ((*g).count, (*g).paths) = (0, null_mut());
        if (*g).offset > 0 {
            (*g).paths = crate::malloc::calloc((*g).offset + 1, size_of::<*mut c_char>()).cast();
        }
    }
    let pattern = bytes(pattern);
    let mut path = Path {
        b: [0; PATH],
        len: 0,
    };
    let before = (*g).count;
    let w = Walk { g, flags, on_error };
    let r = if path.push(pattern) {
        w.braces(&path)
    } else {
        0
    };
    if r != 0 {
        return r;
    }
    if (*g).count == before {
        if flags & libc::GLOB_NOCHECK != 0
            || (flags & libc::GLOB_NOMAGIC != 0 && !is_magic(pattern, flags))
        {
            return w.add(pattern);
        }
        return libc::GLOB_NOMATCH;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn globfree(g: *mut Glob) {
    if (*g).paths.is_null() {
        return;
    }
    for i in 0..(*g).count {
        crate::malloc::free((*(*g).paths.add((*g).offset + i)).cast());
    }
    crate::malloc::free((*g).paths.cast());
    ((*g).paths, (*g).count) = (null_mut(), 0);
}
