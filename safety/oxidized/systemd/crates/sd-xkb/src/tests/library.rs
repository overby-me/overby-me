//! Compares with libxkbcommon: `$LIBXKBCOMMON` is the path of libxkbcommon.so.0, and `$XKB_CONFIG_ROOT` the directory of
//! xkeyboard-config with `rules`, `symbols` and so on. `$N` is how many random cases there are.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sd_basic::dlfcn_util::Library;
use sd_basic::log::LOG_ERR;
use sd_basic::tmpfile_util::mkdtemp_malloc;

use crate::cases::{CHANGES, NAMES, write};
use crate::tests::paths;
use crate::{Names, check_names};

type Log = unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *mut c_void);

macro_rules! functions {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)+) => {
        struct LibXkbCommon { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?),+ }

        impl LibXkbCommon {
            /// Panics instead of skipping, since the test is only run on demand.
            fn load() -> Self {
                let path = std::env::var("LIBXKBCOMMON").expect("$LIBXKBCOMMON is not set");
                let library = Library::open_verbose(&path, LOG_ERR).unwrap();
                Self { $($name: {
                    let p = library.symbol(stringify!($name), LOG_ERR).unwrap();
                    // SAFETY: the declarations are those of the headers.
                    unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p) }
                }),+ }
            }
        }
    };
}

/// `struct xkb_rule_names`
#[repr(C)]
struct XkbRuleNames {
    rules: *const c_char,
    model: *const c_char,
    layout: *const c_char,
    variant: *const c_char,
    options: *const c_char,
}

functions! {
    xkb_context_include_path_append: fn(*mut c_void, *const c_char) -> c_int;
    xkb_context_new: fn(c_int) -> *mut c_void;
    xkb_context_set_log_fn: fn(*mut c_void, Log);
    xkb_context_unref: fn(*mut c_void);
    xkb_keymap_new_from_names: fn(*mut c_void, *const XkbRuleNames, c_int) -> *mut c_void;
    xkb_keymap_unref: fn(*mut c_void);
}

const NO_DEFAULT_INCLUDES: c_int = 1;
const NO_ENVIRONMENT_NAMES: c_int = 2;

thread_local! {
    static MESSAGES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// `args` is a `va_list`, which on the architectures we support is passed as a pointer.
unsafe extern "C" fn log(_: *mut c_void, _: c_int, format: *const c_char, args: *mut c_void) {
    unsafe extern "C" {
        fn vsnprintf(s: *mut c_char, n: usize, format: *const c_char, args: *mut c_void) -> c_int;
    }
    let mut buffer = vec![0u8; 8192];
    // SAFETY: the buffer is as large as said, and format and arguments are the library's.
    let n = unsafe { vsnprintf(buffer.as_mut_ptr().cast(), buffer.len(), format, args) };
    buffer.truncate(usize::try_from(n).unwrap().min(8191));
    let text = String::from_utf8_lossy(&buffer);
    MESSAGES.with_borrow_mut(|m| m.push(text.trim_end_matches('\n').into()));
}

type Answer = (bool, Vec<String>);

impl LibXkbCommon {
    fn check(&self, names: &Names<'_>, root: &Path) -> Answer {
        let c = |s: &str| CString::new(s).unwrap();
        let strings = [
            c(names.rules),
            c(names.model),
            c(names.layout),
            c(names.variant),
            c(names.options),
        ];
        let [rules, model, layout, variant, options] = strings.each_ref().map(|s| s.as_ptr());
        let names = XkbRuleNames {
            rules,
            model,
            layout,
            variant,
            options,
        };
        MESSAGES.with_borrow_mut(Vec::clear);
        // SAFETY: only takes flags.
        let ctx = unsafe { (self.xkb_context_new)(NO_DEFAULT_INCLUDES | NO_ENVIRONMENT_NAMES) };
        // SAFETY: a new context, and a function as in the header.
        unsafe { (self.xkb_context_set_log_fn)(ctx, log) };
        let root = c(root.to_str().unwrap());
        // SAFETY: the context and a string.
        assert_eq!(1, unsafe {
            (self.xkb_context_include_path_append)(ctx, root.as_ptr())
        });
        // SAFETY: the strings live as long as the names.
        let keymap = unsafe { (self.xkb_keymap_new_from_names)(ctx, &raw const names, 0) };
        if !keymap.is_null() {
            // SAFETY: ours, and not used any more.
            unsafe { (self.xkb_keymap_unref)(keymap) };
        }
        // SAFETY: as above.
        unsafe { (self.xkb_context_unref)(ctx) };
        (!keymap.is_null(), MESSAGES.take())
    }
}

fn ours(names: &Names<'_>, root: &Path) -> Answer {
    let messages = RefCell::new(Vec::new());
    let r = check_names(names, paths(root), &|m| messages.borrow_mut().push(m));
    (r.is_ok(), messages.into_inner())
}

/// Without the directories, which are others here, and what the parser would have expected. The order may be another
/// one, since our parser is a token ahead. C calls the rules `evdev.pre`, because it uses one buffer for both names.
fn comparable((is_good, messages): Answer) -> Answer {
    let messages = messages
        .into_iter()
        .filter(|m| !m.starts_with("[XKB-338] ") || m.contains("Couldn't find"))
        .map(|m| match m.find(", expecting ") {
            Some(end) if m.contains("syntax error") => m[..end].into(),
            _ => m
                .replace("evdev.pre", "evdev")
                // How it is spelled there.
                .replace("ubstraction", "ubtraction"),
        })
        .map(without_details)
        .collect::<BTreeSet<_>>();
    (is_good, messages.into_iter().collect())
}

/// Which interpretation a mistake is in, and the modifiers in brackets, are missing in our messages.
fn without_details(message: String) -> String {
    if let Some((what, rest)) = message.split_once("; Ignoring") {
        if let Some((what, _)) = what
            .split_once("\" in ")
            .filter(|(what, _)| what.contains("interpretation"))
        {
            return format!("{what}\"");
        }
        if what.contains("interpretation") {
            return what.into();
        }
        if let Some((start, end)) = rest
            .split_once(" preserve[")
            .and_then(|(start, end)| Some((start, end.split_once(']')?.1)))
        {
            return format!("{what}; Ignoring{start} preserve{end}");
        }
    }
    message
}

struct Compare {
    lib: LibXkbCommon,
    root: PathBuf,
    /// Of ours and of the library.
    time: [Duration; 2],
    /// With other messages.
    different: usize,
    good: usize,
    bad: usize,
    /// How often there was each message, without names and numbers.
    messages: BTreeMap<String, usize>,
}

impl Compare {
    fn new() -> Self {
        Self {
            lib: LibXkbCommon::load(),
            root: std::env::var("XKB_CONFIG_ROOT")
                .expect("$XKB_CONFIG_ROOT is not set")
                .into(),
            time: [Duration::ZERO; 2],
            different: 0,
            good: 0,
            bad: 0,
            messages: BTreeMap::new(),
        }
    }

    fn check(&mut self, names: &Names<'_>) {
        let start = Instant::now();
        let ours = ours(names, &self.root);
        self.time[0] += start.elapsed();
        let start = Instant::now();
        let theirs = self.lib.check(names, &self.root);
        self.time[1] += start.elapsed();
        let ((is_good, messages), theirs) = (comparable(ours), comparable(theirs));
        assert_eq!(is_good, theirs.0, "{names:?}: {messages:#?} {theirs:#?}");
        if messages != theirs.1 {
            self.different += 1;
            if self.different <= 20 {
                println!("{names:?}: {messages:#?} {:#?}", theirs.1);
            }
        }
        if is_good {
            self.good += 1;
        } else {
            self.bad += 1;
        }
        for message in messages {
            let words: Vec<_> = message
                .split_whitespace()
                .filter(|w| !w.contains(|c: char| !c.is_ascii_alphabetic()))
                .take(9)
                .collect();
            *self.messages.entry(words.join(" ")).or_default() += 1;
        }
    }

    fn report(&self) {
        println!(
            "{} compile, {} do not, in {:?} (libxkbcommon {:?})",
            self.good, self.bad, self.time[0], self.time[1]
        );
        println!("{:#?}", self.messages);
        assert_eq!(self.different, 0);
    }
}

/// What `rules/evdev.lst` lists: models, layouts, variants with their layout, options.
struct Lists {
    models: Vec<String>,
    layouts: Vec<String>,
    variants: Vec<(String, String)>,
    options: Vec<String>,
}

impl Lists {
    fn read(root: &Path) -> Self {
        let mut lists = Self {
            models: Vec::new(),
            layouts: Vec::new(),
            variants: Vec::new(),
            options: Vec::new(),
        };
        let text = std::fs::read_to_string(root.join("rules/evdev.lst")).unwrap();
        let mut section = "";
        for line in text.lines() {
            if let Some(name) = line.strip_prefix("! ") {
                section = name.trim();
                continue;
            }
            let mut words = line.split_whitespace();
            let Some(name) = words.next().map(String::from) else {
                continue;
            };
            match section {
                "model" => lists.models.push(name),
                "layout" => lists.layouts.push(name),
                "option" => lists.options.push(name),
                _ => {
                    let layout = words.next().unwrap().trim_end_matches(':');
                    lists.variants.push((layout.into(), name));
                }
            }
        }
        lists
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }

    /// Changes a character or two.
    fn damage(&mut self, text: &mut String) {
        for _ in 0..=self.below(2) {
            let at = self.below(text.len() + 1);
            if self.chance(3) && at < text.len() {
                text.remove(at);
            } else {
                let c = *self.pick(b",,!:()+|^%-_ 0123456789abz\"/.[]*=\\");
                text.insert(at, c.into());
            }
        }
    }
}

fn cases(default: usize) -> usize {
    std::env::var("N").map_or(default, |n| n.parse().unwrap())
}

/// Those of the other tests, whose expectations are ours otherwise.
#[test]
#[ignore = "needs $LIBXKBCOMMON"]
fn cases_of_other_tests() {
    let mut compare = Compare::new();
    let dir = mkdtemp_malloc(None).unwrap();
    compare.root = PathBuf::from(&dir);
    write(&compare.root, &[]);
    for (layout, variant, options, message) in NAMES {
        let good = compare.good;
        compare.check(&Names {
            layout,
            variant,
            options,
            ..Names::default()
        });
        assert_eq!(compare.good > good, message.is_none());
    }
    let mut unexpected = 0;
    for (name, text, message) in CHANGES {
        write(&compare.root, &[(name, text)]);
        let good = compare.good;
        compare.check(&Names {
            layout: "de",
            ..Names::default()
        });
        if (compare.good > good) != message.is_none() {
            println!("not as expected: {name}: {text}");
            unexpected += 1;
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
    compare.report();
    assert_eq!(unexpected, 0);
}

#[test]
#[ignore = "needs $LIBXKBCOMMON and $XKB_CONFIG_ROOT"]
fn each_alone() {
    let mut compare = Compare::new();
    let lists = Lists::read(&compare.root);
    let names = Names::default();
    for model in &lists.models {
        compare.check(&Names { model, ..names });
    }
    for layout in &lists.layouts {
        compare.check(&Names { layout, ..names });
    }
    for (layout, variant) in &lists.variants {
        compare.check(&Names {
            layout,
            variant,
            ..names
        });
    }
    for options in &lists.options {
        compare.check(&Names { options, ..names });
        compare.check(&Names {
            options,
            layout: "de,us,fr,ru",
            ..names
        });
    }
    println!(
        "{} models, {} layouts, {} variants, {} options",
        lists.models.len(),
        lists.layouts.len(),
        lists.variants.len(),
        lists.options.len()
    );
    compare.report();
}

#[test]
#[ignore = "needs $LIBXKBCOMMON and $XKB_CONFIG_ROOT"]
fn random_names() {
    let mut compare = Compare::new();
    let lists = Lists::read(&compare.root);
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    for _ in 0..cases(3000) {
        let mut layouts = Vec::new();
        let mut variants = Vec::new();
        for _ in 0..=random.below(if random.0 % 10 == 0 { 8 } else { 4 }) {
            if random.chance(2) {
                let (layout, variant) = random.pick(&lists.variants).clone();
                layouts.push(layout);
                variants.push(variant);
            } else {
                layouts.push(random.pick(&lists.layouts).clone());
                variants.push(String::new());
            }
        }
        if random.chance(4) {
            variants.truncate(random.below(3));
        }
        let mut options = Vec::new();
        for _ in 0..random.below(4) {
            let mut option = random.pick(&lists.options).clone();
            if random.chance(6) {
                option += &format!("!{}", random.below(6));
            }
            options.push(option);
        }
        let mut all = [
            random.pick(&lists.models).clone(),
            layouts.join(","),
            variants.join(","),
            options.join(","),
        ];
        if random.chance(3) {
            let i = random.below(all.len());
            random.damage(&mut all[i]);
        }
        let [model, layout, variant, options] = &all;
        compare.check(&Names {
            rules: "",
            model,
            layout,
            variant,
            options,
        });
    }
    compare.report();
}

/// All files that `check()` reads, some of them with a mistake in it.
#[test]
#[ignore = "needs $LIBXKBCOMMON and $XKB_CONFIG_ROOT"]
fn damaged_files() {
    let mut compare = Compare::new();
    let dir = mkdtemp_malloc(None).unwrap();
    let root = compare.root.clone();
    for name in ["keycodes", "types", "compat", "symbols", "rules"] {
        copy(&root.join(name), &Path::new(&dir).join(name));
    }
    compare.root = PathBuf::from(&dir);
    let lists = Lists::read(&root);
    let mut random = Random(5);
    for _ in 0..cases(3000) {
        let layout = random.pick(&lists.layouts).clone();
        if !root.join(format!("symbols/{layout}")).exists() {
            continue;
        }
        let mut files: Vec<_> = [
            "keycodes/evdev",
            "types/basic",
            "types/complete",
            "types/level5",
            "types/extra",
            "compat/basic",
            "compat/complete",
            "compat/misc",
            "compat/ledcaps",
            "compat/mousekeys",
            "compat/accessx",
            "symbols/pc",
            "symbols/inet",
            "symbols/latin",
            "symbols/us",
            "symbols/srvr_ctrl",
            "symbols/altwin",
            "symbols/ctrl",
            "rules/evdev",
        ]
        .map(String::from)
        .into();
        for _ in 0..12 {
            files.push(format!("symbols/{layout}"));
        }
        let file = random.pick(&files).clone();
        let (from, to) = (root.join(&file), Path::new(&dir).join(&file));
        let good = std::fs::read(&from).unwrap();
        std::fs::write(&to, random.damage_file(&good)).unwrap();
        let options = random.pick(&["", "", "ctrl:nocaps", "lv3:ralt_switch,altwin:menu"]);
        compare.check(&Names {
            rules: "",
            model: "",
            layout: &layout,
            variant: "",
            options,
        });
        std::fs::write(&to, good).unwrap();
    }
    std::fs::remove_dir_all(&dir).unwrap();
    compare.report();
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &to);
        } else {
            std::fs::write(to, std::fs::read(entry.path()).unwrap()).unwrap();
        }
    }
}

impl Random {
    /// Exchanges a word or a sign, mostly by one from somewhere else in the file, or for something that is close.
    fn damage_file(&mut self, text: &[u8]) -> Vec<u8> {
        const WORDS: &[&str] = &[
            "Group1",
            "Group2",
            "Group33",
            "Level1",
            "Level9",
            "0x20",
            "1.5",
            "-1",
            "+1",
            "~3",
            "!x",
            "all",
            "none",
            "any",
            "true",
            "false",
            "\"abc\"",
            "\"\\u{41}\"",
            "<AB01>",
            "<X>",
            "key",
            "type",
            "action",
            "actions",
            "symbols",
            "virtualMods",
            "virtual_modifiers",
            "include",
            "override",
            "replace",
            "augment",
            "alternate",
            "{",
            "}",
            "[",
            "]",
            "(",
            ")",
            ";",
            ",",
            "=",
            ".",
            "+",
            "*",
            "/",
            "SetMods(modifiers=Shift)",
            "SetGroup(group=+1)",
            "LockGroup(group=33)",
            "MovePtr(x=+10)",
            "PtrBtn(button=9)",
            "Private(type=0x87,data[0]=1)",
            "NoAction(x)",
            "SwitchScreen(screen=1,!same)",
            "SetMods",
            "Shift",
            "Mod5",
            "LevelThree",
            "NumLock+Shift",
            "Foo",
            "99999999999999999999",
            "0xffffffffffffffff",
            "name[Group2]=\"x\";",
            "xkb_symbols",
            "xkb_types",
            "default",
            "partial",
            "interpret",
            "indicator",
            "group",
            "alias",
            "modifier_map",
            "#",
            "//",
            "\\",
            "\"",
            "<",
            "%",
            "$x",
            "*",
            "!",
            "\u{e9}",
            "\0",
        ];
        let mut text = text.to_vec();
        for _ in 0..=self.below(3) {
            // The end of what the lexer takes for a word.
            let is_word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
            let mut start = self.below(text.len());
            while start > 0 && is_word(&text[start]) && is_word(&text[start - 1]) {
                start -= 1;
            }
            let end = start + text[start..].iter().take_while(|b| is_word(b)).count();
            let end = end.max(start + 1);
            let new = match self.below(6) {
                0 => Vec::new(),
                1 | 2 => {
                    let mut from = self.below(text.len());
                    while from > 0 && is_word(&text[from]) && is_word(&text[from - 1]) {
                        from -= 1;
                    }
                    let len = text[from..].iter().take_while(|b| is_word(b)).count();
                    text[from..from + len.max(1)].to_vec()
                }
                _ => format!(" {} ", self.pick(WORDS)).into_bytes(),
            };
            text.splice(start..end, new);
        }
        if self.chance(40) {
            text.truncate(self.below(text.len() + 1));
        }
        text
    }
}
