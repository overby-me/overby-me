//! Preloaded into libxkbcommon's own test programs, see `tests/upstream.rs`. What ours finds out takes the place of what the library says: the
//! directories of the files, the components that the rules name, and whether a keymap comes out of names or a text. The keymap itself is the
//! library's, since ours has none. Never installed.
//!
//! systemd only knows the second format of keymaps. What a test has in the first one is compared with what the library says of the same text in the
//! second.
//!
//! `$XKB_VERDICT_TRACE` is a file that gets a line for each of these.

#![allow(clippy::missing_safety_doc)]

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ffi::{CStr, CString, OsString, c_char, c_int, c_uint, c_void};
use std::io::{Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::ffi::OsStringExt;
use std::ptr::{null, null_mut};

use sd_xkb::{Names, Paths, for_tests};

type P = *mut c_void;
type Str = *const c_char;

const V1: c_int = 1;
const V2: c_int = 2;
const NO_DEFAULT_INCLUDES: c_int = 1;

#[repr(C)]
pub struct RuleNames {
    rules: Str,
    model: Str,
    layout: Str,
    variant: Str,
    options: Str,
}

#[repr(C)]
pub struct ComponentNames {
    keycodes: *mut c_char,
    compatibility: *mut c_char,
    geometry: *mut c_char,
    symbols: *mut c_char,
    types: *mut c_char,
}

/// The library's function with this name. `F` has to be its type.
fn original<F: Copy>(name: &CStr) -> F {
    assert_eq!(size_of::<F>(), size_of::<P>());
    // SAFETY: the name is a string.
    let p = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
    assert!(!p.is_null(), "{name:?} is not in the library");
    // SAFETY: the declarations are those of the headers, and a pointer to a function is as large as this one.
    unsafe { std::mem::transmute_copy(&p) }
}

/// For [`original`]
macro_rules! function {
    ($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?) => {
        original::<unsafe extern "C" fn($($arg),*) $(-> $ret)?>(
            CStr::from_bytes_with_nul(concat!(stringify!($name), "\0").as_bytes()).unwrap(),
        )
    };
}

thread_local! {
    /// The library calls its own functions, which may lead to those in here again.
    static IS_INSIDE: Cell<bool> = const { Cell::new(false) };
    /// Those that will look for the default directories when somebody asks for them.
    static CONTEXTS: RefCell<HashSet<usize>> = RefCell::default();
}

/// Without anything in here that would be called from it.
fn inside<T>(f: impl FnOnce() -> T) -> T {
    let before = IS_INSIDE.replace(true);
    let result = f();
    IS_INSIDE.set(before);
    result
}

fn is_inside() -> bool {
    IS_INSIDE.get()
}

fn trace(what: &str) {
    if let Some(path) = std::env::var_os("XKB_VERDICT_TRACE") {
        let mut file = std::fs::File::options()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        writeln!(file, "{what}").unwrap();
    }
}

fn log(message: String) {
    eprintln!("ours: {message}");
}

/// # Safety
///
/// A string, or NULL.
unsafe fn string<'a>(s: Str) -> &'a [u8] {
    if s.is_null() {
        return b"";
    }
    // SAFETY: up to the caller.
    unsafe { CStr::from_ptr(s) }.to_bytes()
}

/// # Safety
///
/// Strings, or NULL. `None` if they are something that systemd has refused before.
unsafe fn names<'a>(names: &RuleNames) -> Option<Names<'a>> {
    // SAFETY: up to the caller.
    let text = |s| str::from_utf8(unsafe { string(s) }).ok();
    Some(Names {
        rules: text(names.rules)?,
        model: text(names.model)?,
        layout: text(names.layout)?,
        variant: text(names.variant)?,
        options: text(names.options)?,
    })
}

/// # Safety
///
/// A context of the library.
unsafe fn includes(context: P) -> Vec<OsString> {
    let count = function!(xkb_context_num_include_paths: fn(P) -> c_uint);
    let get = function!(xkb_context_include_path_get: fn(P, c_uint) -> Str);
    // SAFETY: up to the caller.
    let path = |i| OsString::from_vec(unsafe { string(get(context, i)) }.to_vec());
    // SAFETY: up to the caller.
    (0..inside(|| unsafe { count(context) }))
        .map(path)
        .collect()
}

/// The tests ask for the library's list. It has just got the default directories, behind the first `before`, and ours have to be the same ones.
unsafe fn compare_includes(context: P, before: usize) {
    // SAFETY: up to the caller.
    let theirs = unsafe { includes(context) }.split_off(before);
    assert_eq!(for_tests::includes(Paths::default()), theirs);
    trace("includes");
}

/// The library only looks for them when somebody asks, which `ask` does.
unsafe fn compare_lazy_includes<T>(context: P, ask: impl FnOnce() -> T) -> T {
    if is_inside() {
        return ask();
    }
    let is_first = CONTEXTS.with_borrow_mut(|c| c.remove(&context.addr()));
    let ours = is_first.then(|| for_tests::includes(Paths::default()));
    if let Some(ours) = ours {
        // SAFETY: up to the caller.
        assert_eq!(ours, unsafe { includes(context) });
        trace("includes");
    }
    ask()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_context_new(flags: c_int) -> P {
    let original = function!(xkb_context_new: fn(c_int) -> P);
    // SAFETY: up to the caller.
    let context = unsafe { original(flags) };
    CONTEXTS.with_borrow_mut(|c| {
        c.remove(&context.addr());
        if flags & NO_DEFAULT_INCLUDES == 0 {
            c.insert(context.addr());
        }
    });
    context
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_context_num_include_paths(context: P) -> c_uint {
    let original = function!(xkb_context_num_include_paths: fn(P) -> c_uint);
    // SAFETY: up to the caller.
    unsafe { compare_lazy_includes(context, || original(context)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_context_include_path_append(context: P, path: Str) -> c_int {
    let original = function!(xkb_context_include_path_append: fn(P, Str) -> c_int);
    // SAFETY: up to the caller.
    unsafe { compare_lazy_includes(context, || original(context, path)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_context_include_path_append_default(context: P) -> c_int {
    let original = function!(xkb_context_include_path_append_default: fn(P) -> c_int);
    if is_inside() {
        // SAFETY: up to the caller.
        return unsafe { original(context) };
    }
    CONTEXTS.with_borrow_mut(|c| c.remove(&context.addr()));
    // SAFETY: up to the caller.
    unsafe {
        let before = includes(context).len();
        let result = inside(|| original(context));
        compare_includes(context, before);
        result
    }
}

/// What the library says about the names stays in place only where ours has nothing: for the geometry.
unsafe fn components(
    original: impl FnOnce(*mut ComponentNames) -> bool,
    context: P,
    c_names: &RuleNames,
    out: *mut ComponentNames,
    layouts: *mut c_uint,
) -> bool {
    // SAFETY: strings of the caller.
    let Some(names) = (unsafe { names(c_names) }) else {
        return original(out);
    };
    let mut theirs = ComponentNames {
        keycodes: null_mut(),
        compatibility: null_mut(),
        geometry: null_mut(),
        symbols: null_mut(),
        types: null_mut(),
    };
    let c_result = inside(|| original(&raw mut theirs));
    // SAFETY: a context of the library.
    let ours = for_tests::components(&names, unsafe { includes(context) }, &log);
    trace("components");
    if ours.is_some() != c_result {
        eprintln!("ours says {ours:?} about {names:?}");
    }
    let Some(([keycodes, types, compat, symbols], n)) = ours else {
        return false;
    };
    let copy = |s: Vec<u8>| CString::new(s).unwrap().into_raw();
    // SAFETY: memory of the caller, and strings of the library that nobody has any more. The caller frees with C's function what comes from
    // Rust's, so it has to be C's memory.
    unsafe {
        for s in [
            theirs.keycodes,
            theirs.compatibility,
            theirs.symbols,
            theirs.types,
        ] {
            libc::free(s.cast());
        }
        let copy = |s| {
            let s = copy(s);
            let copy = libc::strdup(s);
            drop(CString::from_raw(s));
            copy
        };
        *out = ComponentNames {
            keycodes: copy(keycodes),
            compatibility: copy(compat),
            geometry: theirs.geometry,
            symbols: copy(symbols),
            types: copy(types),
        };
        if !layouts.is_null() {
            *layouts = n as c_uint;
        }
    }
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_components_from_rules_names(
    context: P,
    names: *const RuleNames,
    out: *mut ComponentNames,
    layouts: *mut c_uint,
) -> bool {
    let original = function!(xkb_components_from_rules_names: fn(P, *const RuleNames, *mut ComponentNames, *mut c_uint) -> bool);
    // SAFETY: up to the caller.
    unsafe {
        if is_inside() {
            return original(context, names, out, layouts);
        }
        let original = |out| original(context, names, out, layouts);
        components(original, context, &*names, out, layouts)
    }
}

/// The names with the defaults of the context
unsafe fn sanitized(context: P, names: *const RuleNames) -> RuleNames {
    let empty = RuleNames {
        rules: null(),
        model: null(),
        layout: null(),
        variant: null(),
        options: null(),
    };
    let names = if names.is_null() {
        &raw const empty
    } else {
        names
    };
    let mut out = RuleNames { ..empty };
    let sanitize = function!(xkb_components_names_from_rules: fn(P, *const RuleNames, *mut RuleNames, *mut ComponentNames) -> bool);
    // SAFETY: up to the caller.
    assert!(inside(|| unsafe {
        sanitize(context, names, &raw mut out, null_mut())
    }));
    out
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_components_names_from_rules(
    context: P,
    names: *const RuleNames,
    names_out: *mut RuleNames,
    out: *mut ComponentNames,
) -> bool {
    let original = function!(xkb_components_names_from_rules: fn(P, *const RuleNames, *mut RuleNames, *mut ComponentNames) -> bool);
    // SAFETY: up to the caller.
    unsafe {
        if is_inside() || out.is_null() {
            return original(context, names, names_out, out);
        }
        let sanitized = sanitized(context, names);
        let original = |out| original(context, names, names_out, out);
        components(original, context, &sanitized, out, null_mut())
    }
}

/// A keymap of the library, or NULL if ours says that there is none.
unsafe fn verdict(keymap: P, ours: bool, format: c_int, what: impl FnOnce() -> String) -> P {
    trace(if format == V2 {
        "keymap"
    } else {
        "keymap of the first format"
    });
    if ours == !keymap.is_null() {
        return keymap;
    }
    eprintln!("ours says {ours} about {}", what());
    if ours || format != V2 {
        // There is nothing that could be given to the test, or it asks for something else.
        std::process::abort();
    }
    let unref = function!(xkb_keymap_unref: fn(P));
    // SAFETY: nobody else has it.
    unsafe { unref(keymap) };
    null_mut()
}

/// Compares, and returns what the test gets. `make` is the original with a format.
unsafe fn compare(
    context: P,
    format: c_int,
    make: impl Fn(c_int) -> P,
    ours: impl FnOnce() -> bool,
    what: impl FnOnce() -> String,
) -> P {
    if format == V2 {
        // SAFETY: from the library.
        return unsafe { verdict(inside(|| make(V2)), ours(), format, what) };
    }
    let get_level = function!(xkb_context_get_log_level: fn(P) -> c_int);
    let set_level = function!(xkb_context_set_log_level: fn(P, c_int));
    let unref = function!(xkb_keymap_unref: fn(P));
    // SAFETY: a context and a keymap of the library. The test does not know of this run, and must not see its messages.
    unsafe {
        let level = get_level(context);
        set_level(context, 0);
        let keymap = inside(|| make(V2));
        set_level(context, level);
        let keymap = verdict(keymap, ours(), format, what);
        if !keymap.is_null() {
            unref(keymap);
        }
    }
    inside(|| make(format))
}

/// Everything else is refused before anything is compiled.
fn is_ours(format: c_int, flags: c_int) -> bool {
    !is_inside() && flags == 0 && matches!(format, V1 | V2)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_keymap_new_from_names2(
    context: P,
    names: *const RuleNames,
    format: c_int,
    flags: c_int,
) -> P {
    let original =
        function!(xkb_keymap_new_from_names2: fn(P, *const RuleNames, c_int, c_int) -> P);
    // SAFETY: up to the caller.
    unsafe {
        let make = |format| original(context, names, format, flags);
        if !is_ours(format, flags) {
            return make(format);
        }
        let sanitized = sanitized(context, names);
        let Some(ours) = self::names(&sanitized) else {
            return make(format);
        };
        compare(
            context,
            format,
            make,
            || for_tests::check_names(&ours, includes(context), &log),
            || format!("{ours:?}"),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_keymap_new_from_names(
    context: P,
    names: *const RuleNames,
    flags: c_int,
) -> P {
    // SAFETY: up to the caller.
    unsafe { xkb_keymap_new_from_names2(context, names, V2, flags) }
}

unsafe fn from_text(context: P, text: &[u8], format: c_int, make: impl Fn(c_int) -> P) -> P {
    // SAFETY: up to the caller.
    unsafe {
        compare(
            context,
            format,
            make,
            || for_tests::check_keymap(text, includes(context), &log),
            || String::from_utf8_lossy(text).into_owned(),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_keymap_new_from_buffer(
    context: P,
    buffer: Str,
    len: usize,
    format: c_int,
    flags: c_int,
) -> P {
    let original = function!(xkb_keymap_new_from_buffer: fn(P, Str, usize, c_int, c_int) -> P);
    // SAFETY: up to the caller.
    unsafe {
        let make = |format| original(context, buffer, len, format, flags);
        if buffer.is_null() || !is_ours(format, flags) {
            return make(format);
        }
        let text = std::slice::from_raw_parts(buffer.cast(), len);
        // The end of a string may belong to it.
        let text = text.strip_suffix(b"\0").unwrap_or(text);
        from_text(context, text, format, make)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_keymap_new_from_string(
    context: P,
    text: Str,
    format: c_int,
    flags: c_int,
) -> P {
    let original = function!(xkb_keymap_new_from_string: fn(P, Str, c_int, c_int) -> P);
    // SAFETY: up to the caller.
    unsafe {
        let make = |format| original(context, text, format, flags);
        if text.is_null() || !is_ours(format, flags) {
            return make(format);
        }
        from_text(context, string(text), format, make)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn xkb_keymap_new_from_file(
    context: P,
    file: *mut libc::FILE,
    format: c_int,
    flags: c_int,
) -> P {
    let original = function!(xkb_keymap_new_from_file: fn(P, *mut libc::FILE, c_int, c_int) -> P);
    // SAFETY: up to the caller.
    unsafe {
        let make = |format| original(context, file, format, flags);
        if file.is_null() || !is_ours(format, flags) {
            return make(format);
        }
        // The library maps all of the file, wherever its offset is.
        let fd = BorrowedFd::borrow_raw(libc::fileno(file));
        let path = format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&fd));
        let mut text = Vec::new();
        std::fs::File::open(path)
            .unwrap()
            .read_to_end(&mut text)
            .unwrap();
        from_text(context, &text, format, make)
    }
}
