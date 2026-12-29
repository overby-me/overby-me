//! Compares with the C libraries: `$LIBPWQUALITY` is the path of libpwquality.so.1, `$LIBCRACK` that of libcrack.so.2,
//! and `$CRACKLIB_DICT` that of its dictionary without the ending. `$N` is how many random cases there are.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};

use sd_basic::dlfcn_util::Library;
use sd_basic::log::LOG_ERR;
use sd_basic::tmpfile_util::mkdtemp_malloc;

use crate::cracklib::tests::answers::ANSWERS;
use crate::cracklib::{User, fascist_check};
use crate::dictionary::tests::pack;
use crate::settings::Settings;

type Str = *const c_char;

macro_rules! functions {
    ($type:ident, $variable:literal: $($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)+) => {
        #[allow(non_snake_case)]
        struct $type { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?),+ }

        impl $type {
            /// Panics instead of skipping, since the test is only run on demand.
            fn load() -> Self {
                let path = std::env::var($variable).expect(concat!("$", $variable, " is not set"));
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

functions! { LibPwquality, "LIBPWQUALITY":
    pwquality_check: fn(*mut c_void, Str, Str, Str, *mut *mut c_void) -> c_int;
    pwquality_default_settings: fn() -> *mut c_void;
    pwquality_free_settings: fn(*mut c_void);
    pwquality_generate: fn(*mut c_void, c_int, *mut *mut c_char) -> c_int;
    pwquality_get_int_value: fn(*mut c_void, c_int, *mut c_int) -> c_int;
    pwquality_get_str_value: fn(*mut c_void, c_int, *mut Str) -> c_int;
    pwquality_read_config: fn(*mut c_void, Str, *mut *mut c_void) -> c_int;
    pwquality_strerror: fn(*mut c_char, usize, c_int, *mut c_void) -> Str;
}

functions! { LibCrack, "LIBCRACK":
    FascistCheckUser: fn(Str, Str, Str, Str) -> Str;
}

fn text(p: Str) -> Option<Vec<u8>> {
    // SAFETY: a string from the library.
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_bytes().to_vec())
}

struct Theirs<'a>(&'a LibPwquality, *mut c_void);

impl Drop for Theirs<'_> {
    fn drop(&mut self) {
        // SAFETY: from the library, and not used after this.
        unsafe { (self.0.pwquality_free_settings)(self.1) }
    }
}

impl<'a> Theirs<'a> {
    fn new(lib: &'a LibPwquality) -> Self {
        // SAFETY: has no arguments.
        Self(lib, unsafe { (lib.pwquality_default_settings)() })
    }

    fn result(&self, r: c_int, auxerror: *mut c_void) -> Result<c_int, String> {
        if r >= 0 {
            return Ok(r);
        }
        let mut buffer: [c_char; 256] = [0; _];
        // SAFETY: a buffer with its size, and what came with the error.
        let p =
            unsafe { (self.0.pwquality_strerror)(buffer.as_mut_ptr(), buffer.len(), r, auxerror) };
        Err(String::from_utf8_lossy(&text(p).unwrap()).into_owned())
    }

    fn read_config(&self, path: &str) -> Result<c_int, String> {
        let path = CString::new(path).unwrap();
        let mut auxerror = null_mut();
        // SAFETY: valid settings and a string.
        let r = unsafe { (self.0.pwquality_read_config)(self.1, path.as_ptr(), &raw mut auxerror) };
        self.result(r, auxerror)
    }

    fn check(
        &self,
        password: &str,
        old: Option<&str>,
        user: Option<&str>,
    ) -> Result<c_int, String> {
        let c = |s: &str| CString::new(s).unwrap();
        let (password, old, user) = (c(password), old.map(c), user.map(c));
        let or_null = |s: &Option<CString>| s.as_ref().map_or(null(), |s| s.as_ptr());
        let mut auxerror = null_mut();
        // SAFETY: valid settings and strings.
        let r = unsafe {
            (self.0.pwquality_check)(
                self.1,
                password.as_ptr(),
                or_null(&old),
                or_null(&user),
                &raw mut auxerror,
            )
        };
        self.result(r, auxerror)
    }

    fn int(&self, setting: c_int) -> c_int {
        let mut value = 0;
        // SAFETY: valid settings and our variable.
        assert_eq!(0, unsafe {
            (self.0.pwquality_get_int_value)(self.1, setting, &raw mut value)
        });
        value
    }

    fn string(&self, setting: c_int) -> Vec<u8> {
        let mut value = null();
        // SAFETY: as above.
        assert_eq!(0, unsafe {
            (self.0.pwquality_get_str_value)(self.1, setting, &raw mut value)
        });
        text(value).unwrap_or_default()
    }

    /// Our settings from theirs. The numbers are those of pwquality.h.
    fn settings(&self, ours: &Settings) -> Settings {
        let mut settings = ours.clone();
        settings.diff_ok = self.int(1);
        settings.min_length = self.int(3);
        settings.dig_credit = self.int(4);
        settings.up_credit = self.int(5);
        settings.low_credit = self.int(6);
        settings.oth_credit = self.int(7);
        settings.min_class = self.int(8);
        settings.max_repeat = self.int(9);
        settings.max_class_repeat = self.int(11);
        settings.gecos_check = self.int(12) != 0;
        settings.bad_words = self.string(13);
        settings.max_sequence = self.int(14);
        settings.dict_check = self.int(15) != 0;
        settings.user_check = self.int(16) != 0;
        settings.user_substr = self.int(21);
        settings
    }

    fn generate(&self) -> String {
        let mut p = null_mut();
        // SAFETY: valid settings and our variable.
        assert_eq!(0, unsafe {
            (self.0.pwquality_generate)(self.1, 64, &raw mut p)
        });
        let password = String::from_utf8(text(p).unwrap()).unwrap();
        // SAFETY: from malloc().
        unsafe { nix::libc::free(p.cast()) };
        password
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

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }

    fn word(&mut self, max: usize) -> String {
        let n = 1 + self.below(max);
        (0..n)
            .map(|_| {
                if self.chance(6) {
                    char::from(b"aeiou0123456789"[self.below(15)])
                } else {
                    char::from(b"zkqjvwbgxrpmlnts"[self.below(16)])
                }
            })
            .collect()
    }

    fn case(&mut self, word: &str) -> String {
        match self.below(10) {
            0..3 => word.to_uppercase(),
            3..7 => word.into(),
            _ => word
                .chars()
                .map(|c| {
                    if self.chance(3) {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
                .collect(),
        }
    }

    fn disguise(&mut self, word: String) -> String {
        const LETTERS: &[(char, &str)] = &[
            ('s', "$5"),
            ('o', "0"),
            ('i', "1"),
            ('l', "1"),
            ('a', "24@"),
            ('e', "3"),
            ('h', "4"),
        ];
        let mut word = word;
        for (letter, disguises) in LETTERS {
            if self.chance(4) {
                let to = &disguises[self.below(disguises.len())..][..1];
                word = word.replacen(*letter, to, if self.chance(8) { 1 } else { 99 });
            }
        }
        for _ in 0..self.pick(&[0, 0, 1, 1, 2, 3, 4]) {
            let at = self.below(word.len() + 1);
            if !word.is_char_boundary(at) {
                continue;
            }
            match self.below(6) {
                0 | 1 => word.insert(at, char::from(1 + self.below(127) as u8)),
                2 => word.insert(at, self.pick(&['\u{e9}', 'ß', '.', '$', '-', ' ', '1'])),
                3 => word += self.pick(&["1", "12", "!", "..", "123", "  "]),
                4 => word.insert_str(0, self.pick(&["1", "x", "ab", "..", "123", " "])),
                _ => {
                    if at < word.len() && word.is_ascii() {
                        word.remove(at);
                    }
                }
            }
        }
        if self.chance(6) {
            word = word.chars().rev().collect();
        }
        word
    }

    /// Characters that follow each other, or repeat.
    fn pattern(&mut self) -> String {
        let mut c = 33 + self.below(94) as u8;
        let mut out = String::new();
        for _ in 0..self.pick(&[3, 6, 7, 8, 9, 12, 20, 40, 300]) {
            c = match self.below(5) {
                0 => c,
                1 | 2 => c.saturating_add(1).min(126),
                3 => c.saturating_sub(1).max(33),
                _ => 33 + self.below(94) as u8,
            };
            out.push(c.into());
        }
        out
    }

    fn config(&mut self) -> String {
        const NAMES: &[&str] = &[
            "difok",
            "minlen",
            "dcredit",
            "ucredit",
            "lcredit",
            "ocredit",
            "minclass",
            "maxrepeat",
            "maxclassrepeat",
            "maxsequence",
            "gecoscheck",
            "dictcheck",
            "usercheck",
            "usersubstr",
            "enforcing",
            "retry",
            "badwords",
            "enforce_for_root",
            "local_users_only",
            "DifOK",
        ];
        let mut out = String::new();
        for _ in 0..self.below(8) {
            let name = self.pick(NAMES);
            let value = match self.below(12) {
                0 => self
                    .pick(&[
                        "",
                        "x",
                        "1x",
                        "0x3",
                        " ",
                        "2147483647",
                        "2147483646",
                        "-2147483648",
                        "-2147483647",
                        "9999999999999999999999",
                        "+3",
                        "--3",
                        "\u{e9}",
                        "3 4",
                        "=3",
                    ])
                    .to_string(),
                _ if name == "badwords" => format!("{} Foo {}", self.word(8), self.word(5)),
                _ => (self.below(16) as i32 - self.pick(&[0, 0, 3, 5, 15])).to_string(),
            };
            let equals = self.pick(&["=", " = ", " ", "\t=", "= ", "= = ", "\x0b"]);
            let end = self.pick(&["", "", "", " ", "  # x", "\t", "#", "\r"]);
            out += &format!(
                "{}{name}{equals}{value}{end}\n",
                self.pick(&["", "", "  ", "\t"])
            );
            if self.chance(10) {
                out += self.pick(&[
                    "\n",
                    "# x\n",
                    "  \n",
                    "foo = 1\n",
                    "= 3\n",
                    "a\0b\n",
                    "\0\n",
                    "minlen",
                ]);
            }
            if self.chance(100) {
                let len = 1010 + self.below(20);
                out += &format!("badwords={}{}", "x".repeat(len - 9), self.pick(&["\n", ""]));
            }
        }
        if self.chance(4) {
            out.pop();
        }
        out
    }
}

fn cases(default: usize) -> usize {
    std::env::var("N").map_or(default, |n| n.parse().unwrap())
}

#[test]
#[ignore = "needs $LIBPWQUALITY"]
fn random_settings() {
    let lib = LibPwquality::load();
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/pwquality.conf");
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let mut results = std::collections::BTreeMap::<String, usize>::new();
    let mut count = |r: &Result<c_int, String>| {
        let mut text = match r {
            Ok(_) => "good".to_string(),
            Err(e) => e
                .split(" - ")
                .next()
                .unwrap()
                .replace(|c: char| c.is_ascii_digit(), ""),
        };
        text.truncate(60);
        *results.entry(text).or_default() += 1;
    };
    for i in 0..cases(20_000) {
        let config = random.config();
        std::fs::write(&path, &config).unwrap();
        let theirs = Theirs::new(&lib);
        let mut ours = Settings::default();
        let expected = theirs.read_config(&path);
        let r = ours
            .read_config(Some(&path))
            .map(|()| 0)
            .map_err(|e| e.to_string());
        assert_eq!(r, expected, "{i}: {config:?}");
        count(&r);
        assert_eq!(ours, theirs.settings(&ours), "{i}: {config:?}");
        // That is what random_dictionary() is about.
        if ours.dict_check {
            std::fs::write(&path, config + "\ndictcheck=0").unwrap();
            if theirs.read_config(&path).is_err() || ours.read_config(Some(&path)).is_err() {
                continue;
            }
        }
        for _ in 0..20 {
            let user = random.pick(&["root", "nobody", "zkqjvwbg", "Waldo", ""]);
            let old = random.word(14);
            let (old, base) = (
                random.case(&old),
                if random.chance(2) { user } else { &old },
            );
            let mut password = match random.below(6) {
                0 => random.pattern(),
                1 => random.word(20),
                2 => format!("{}{base}", random.word(4)),
                3 => format!("{base}{}", random.word(4)),
                4 => format!("{}{}", &old[old.len() / 2..], &old[..old.len() / 2]),
                _ => base.repeat(1 + random.below(2)),
            };
            password = random.disguise(password);
            password = random.case(&password);
            let old = random.chance(2).then_some(old.as_str());
            let user = random.chance(2).then_some(user);
            let r = ours
                .check(password.as_bytes(), old.map(str::as_bytes), user)
                .map_err(|e| e.to_string());
            let expected = theirs.check(&password, old, user);
            assert_eq!(r, expected, "{ours:?}\n{password:?} {old:?} {user:?}");
            count(&r);
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
    println!("{results:#?}");
}

impl LibCrack {
    fn check(
        &self,
        password: &[u8],
        dictionary: &str,
        name: &[u8],
        gecos: &[u8],
    ) -> Option<String> {
        let c = |s: &[u8]| CString::new(s).unwrap();
        let (password, dictionary) = (c(password), c(dictionary.as_bytes()));
        let (name, gecos) = (c(name), c(gecos));
        // SAFETY: strings.
        let p = unsafe {
            (self.FascistCheckUser)(
                password.as_ptr(),
                dictionary.as_ptr(),
                name.as_ptr(),
                gecos.as_ptr(),
            )
        };
        text(p).map(|t| String::from_utf8(t).unwrap())
    }
}

/// The questions of `cracklib_answers.rs`, each with a dictionary of its own.
#[test]
#[ignore = "needs $LIBCRACK"]
fn recorded_answers() {
    let lib = LibCrack::load();
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/dict");
    for (password, name, gecos, word, answer) in ANSWERS {
        let word = str::from_utf8(word).unwrap();
        let (words, index) = pack(&[word], cfg!(target_endian = "big"));
        std::fs::write(format!("{path}.pwd"), words).unwrap();
        std::fs::write(format!("{path}.pwi"), index).unwrap();
        let r = lib.check(password, &path, name, gecos);
        assert_eq!(r.as_deref(), *answer, "{}", password.escape_ascii());
    }
    std::fs::remove_dir_all(&dir).unwrap();
    println!("{} recorded answers", ANSWERS.len());
}

#[test]
#[ignore = "needs $LIBCRACK and $CRACKLIB_DICT"]
fn random_dictionary() {
    let lib = LibCrack::load();
    let path = std::env::var("CRACKLIB_DICT").expect("$CRACKLIB_DICT is not set");
    let words: Vec<String> = std::fs::read(format!(
        "{}/cracklib-small",
        path.rsplit_once('/').unwrap().0
    ))
    .unwrap()
    .split(|b| *b == b'\n')
    .filter(|w| w.len() > 2 && w.is_ascii())
    .map(|w| String::from_utf8(w.to_vec()).unwrap())
    .collect();
    let mut random = Random(3);
    let mut results = std::collections::BTreeMap::<&str, usize>::new();
    for i in 0..cases(20_000) {
        let name = random.word(10);
        let name = if random.chance(10) {
            random.case(&name)
        } else {
            name
        };
        let parts: Vec<_> = (0..random.below(6)).map(|_| random.word(8)).collect();
        let mut gecos = String::new();
        for part in &parts {
            gecos += &random.case(part);
            gecos += random.pick(&[
                " ", " ", " ", ",", ", ", ".", "-", "&", "'", "\t", "\u{e9}", "_", "<", "\x01",
            ]);
        }
        if random.chance(500) {
            gecos.insert_str(0, &"a ".repeat(500 + random.below(20)));
        }
        let mut password = match random.below(8) {
            0 => random.pattern(),
            1 => random.word(20),
            k @ 2..5 => {
                let mut parts = parts.clone();
                parts.push(name.clone());
                let (a, b) = (random.below(parts.len()), random.below(parts.len()));
                let (a, b) = (&parts[a], &parts[b]);
                match k {
                    2 => a.clone(),
                    3 => format!("{a}{b}"),
                    _ => format!("{}{b}", &a[..1]),
                }
            }
            _ => words[random.below(words.len())].clone(),
        };
        password = random.disguise(password);
        password = random.case(&password);
        if password.contains('\0') {
            continue;
        }
        let expected = lib.check(
            password.as_bytes(),
            &path,
            name.as_bytes(),
            gecos.as_bytes(),
        );
        let user = User {
            name: name.clone().into(),
            gecos: gecos.clone().into(),
        };
        let r = fascist_check(password.as_bytes(), path.as_bytes(), Some(&user));
        assert_eq!(
            r,
            expected.as_deref(),
            "{i}: {password:?} {name:?} {gecos:?}"
        );
        *results.entry(r.unwrap_or("good")).or_default() += 1;
    }
    println!("{results:#?}");
}

/// The same number of passwords of each length, and of each character at each place, within what is likely.
#[test]
#[ignore = "needs $LIBPWQUALITY"]
fn random_passwords() {
    let lib = LibPwquality::load();
    let theirs = Theirs::new(&lib);
    let mut ours = Settings::default();
    // The dictionary is not the same.
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/pwquality.conf");
    std::fs::write(&path, "dictcheck=0").unwrap();
    theirs.read_config(&path).unwrap();
    ours.read_config(Some(&path)).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let n = cases(20_000);
    let mut counts = std::collections::BTreeMap::<(usize, char), [f64; 2]>::new();
    for _ in 0..n {
        for (i, password) in [ours.generate(64).unwrap(), theirs.generate()]
            .iter()
            .enumerate()
        {
            counts.entry((password.len(), ' ')).or_default()[i] += 1.0;
            for (place, c) in password.chars().take(12).enumerate() {
                counts.entry((100 + place, c)).or_default()[i] += 1.0;
            }
        }
    }
    let far = counts
        .iter()
        .map(|(key, [a, b])| (((a - b).powi(2) / (a + b)), key))
        .filter(|(distance, _)| *distance > 9.0)
        .count();
    println!(
        "{n} passwords, {} counts, {far} differ by more than three deviations",
        counts.len()
    );
    // One of 370 is expected.
    assert!(far <= 3 + counts.len() / 100);
}
