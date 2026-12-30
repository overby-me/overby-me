use std::path::{Path, PathBuf};
use std::{env, fs};

use super::*;

struct Policy(PathBuf);

impl Policy {
    fn new() -> Self {
        let name = format!("contexts-{:x}", crate::random_util::random_u64());
        let root = env::temp_dir().join(name);
        fs::create_dir_all(root.join("contexts/files")).unwrap();
        Self(root)
    }

    fn file(&self, suffix: &str) -> PathBuf {
        self.0.join(format!("contexts/files/file_contexts{suffix}"))
    }

    fn write(&self, suffix: &str, contents: impl AsRef<[u8]>) {
        fs::write(self.file(suffix), contents).unwrap();
    }

    fn open(&self) -> Result<FileContexts> {
        FileContexts::open(self.0.to_str().unwrap())
    }
}

impl Drop for Policy {
    fn drop(&mut self) {
        // Somebody wants to know what was in there if a test fails.
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn labels(contents: &str, paths: &[(&str, libc::mode_t)]) -> Vec<Result<String>> {
    let policy = Policy::new();
    policy.write("", contents);
    let db = policy.open().unwrap();
    paths.iter().map(|(p, mode)| db.lookup(p, *mode)).collect()
}

#[test]
fn the_last_pattern_wins_but_not_against_a_plain_path() {
    let found = labels(
        "/usr/bin/x a\n\
         /usr/.* b\n\
         /usr/bin(/.*)? c\n\
         /usr/bin/y.* -d d\n\
         /.*/bin/z e\n",
        &[
            ("/usr/bin/x", libc::S_IFREG),
            ("/usr/lib", libc::S_IFREG),
            ("/usr/bin", libc::S_IFREG),
            ("/usr/bin/y", libc::S_IFREG),
            ("/usr/bin/y", libc::S_IFDIR),
            ("/usr/bin/z", 0),
            ("/home", 0),
        ],
    );
    let expected = ["a", "b", "c", "c", "d", "e"].map(|l| Ok(l.to_owned()));
    assert_eq!(found[..6], expected);
    assert_eq!(found[6], Err(Errno::ENOENT));
}

#[test]
fn none_is_no_label() {
    let found = labels(
        "/a(/.*)? x\n/a/b(/.*)? <<none>>\n/a/b/c <<none>>\n/a/b/.*/e y\n",
        &[("/a/c", 0), ("/a/b/d", 0), ("/a/b/c", 0), ("/a/b/d/e", 0)],
    );
    assert_eq!(
        found,
        [
            Ok("x".into()),
            Err(Errno::ENOENT),
            Err(Errno::ENOENT),
            Ok("y".into())
        ]
    );
}

#[test]
fn paths_are_cleaned() {
    let found = labels(
        "/etc/passwd x\n/ y\n",
        &[("//etc///passwd//", 0), ("/", 0), ("", 0)],
    );
    // One slash at the end goes away, not what two leave.
    assert_eq!(found, [Ok("x".into()), Ok("y".into()), Err(Errno::EINVAL)]);
}

#[test]
fn escaped_characters_are_plain() {
    let found = labels(
        "/lost\\+found x\n/a\\.b/c y\n/a\\.b/d.* z\n/\\x41 w\n",
        &[("/lost+found", 0), ("/a.b/c", 0), ("/a.b/dd", 0), ("/A", 0)],
    );
    assert_eq!(found, ["x", "y", "z", "w"].map(|l| Ok(l.to_owned())));
}

#[test]
fn alternatives_without_a_group() {
    // Anchored as a whole, so the first one may go on, and the second may begin anywhere.
    let found = labels(
        "/a/x|y z\n",
        &[("/a/xx", 0), ("/a/y", 0), ("/b/y", 0), ("/a/z", 0)],
    );
    assert_eq!(found[0], Ok("z".into()));
    assert_eq!(found[1], Ok("z".into()));
    assert_eq!(found[2], Err(Errno::ENOENT));
    assert_eq!(found[3], Err(Errno::ENOENT));
}

#[test]
fn substitutions() {
    let policy = Policy::new();
    policy.write("", "/usr/lib/x a\n/var/y b\n/z c\n");
    policy.write(".subs_dist", "# comment\n/lib64 /usr/lib\n/run/z /\n");
    policy.write(".subs", "/lib /lib64\n/srv /var\n/srv /none\n");
    let db = policy.open().unwrap();
    let lookup = |p| db.lookup(p, 0);
    assert_eq!(lookup("/lib64/x"), Ok("a".into()));
    assert_eq!(lookup("/lib/x"), Ok("a".into()));
    assert_eq!(lookup("/lib6/x"), Err(Errno::ENOENT));
    assert_eq!(lookup("/run/z/z"), Ok("c".into()));
    // The last one counts.
    assert_eq!(lookup("/srv/y"), Err(Errno::ENOENT));
}

#[test]
fn files_have_an_order() {
    let policy = Policy::new();
    policy.write("", "/a a1\n/b.* b1\n/c.* c1\n\n\n/d.* d1\n");
    policy.write(".homedirs", "/a a2\n/b.* b2\n/d+ d2\n");
    policy.write(".local", "/c+ c3\n");
    let db = policy.open().unwrap();
    for (path, label) in [("/a", "a2"), ("/b", "b2"), ("/c", "c3"), ("/d", "d2")] {
        assert_eq!(db.lookup(path, 0), Ok(label.into()));
    }
}

#[test]
fn what_is_refused() {
    for contents in [
        "/a\n",
        "/a -x b\n",
        "/a --- b\n",
        "/\u{e4} b\n",
        "/a \u{e4}\n",
    ] {
        let policy = Policy::new();
        policy.write("", contents);
        assert_eq!(policy.open().err(), Some(Errno::EINVAL), "{contents:?}");
    }
    let policy = Policy::new();
    assert_eq!(policy.open().err(), Some(Errno::ENOENT));
    policy.write("", "# \u{e4}\n \t\n/a -- b \u{e4}\n/b\tc  \n/c[ d");
    let db = policy.open().unwrap();
    assert_eq!(db.lookup("/a", libc::S_IFREG), Ok("b".into()));
    assert_eq!(db.lookup("/b", 0), Ok("c".into()));
    // A pattern is only looked at when it is needed.
    assert_eq!(db.lookup("/c", 0), Err(Errno::EINVAL));
    policy.write(".homedirs", "/a\n");
    assert_eq!(policy.open().err(), Some(Errno::EINVAL));
}

#[test]
fn prefixes() {
    let prefix = |r: &str| {
        let mut db = FileContexts::empty();
        let context = db.store(b"x").unwrap();
        let r = db
            .new_regex(r.as_bytes(), Kind::All, context, 0, 1)
            .unwrap();
        String::from_utf8(db.get(r.prefix).to_vec()).unwrap()
    };
    assert_eq!(prefix("/usr/lib(/.*)?"), "/usr/lib");
    assert_eq!(prefix("/usr/libx?"), "/usr/lib");
    assert_eq!(prefix("/a\\.b{0}"), "/a.");
    assert_eq!(prefix("/a[|)]b(c|d)"), "/a");
    assert_eq!(prefix("/a.*|/b"), "");
    assert_eq!(prefix("/a(?i)b"), "");
    assert_eq!(prefix("/a.\\Q(\\E"), "");
}

/// A compiled file by hand: the format is that of libselinux 3.11.
fn compiled() -> Vec<u8> {
    let s = |s: &str| {
        let n = u16::try_from(s.len() + 1).unwrap();
        [&n.to_be_bytes()[..], s.as_bytes(), b"\0"].concat()
    };
    let n = |n: u32| n.to_be_bytes().to_vec();
    [
        n(MAGIC_COMPILED_FCONTEXT),
        n(COMPILED_FCONTEXT_TREE_LAYOUT),
        [n(5), b"10.49".to_vec()].concat(),
        [n(8), b"8-8-el64".to_vec()].concat(),
        3_u64.to_be_bytes().to_vec(),
        // Contexts
        n(2),
        [&[0, 1], &b"x"[..]].concat(),
        [&[0, 1], &b"y"[..]].concat(),
        // The root, with one plain path and no pattern
        s(""),
        n(1),
        [n(1), s("/a\\.b"), s("/a.b"), vec![7]].concat(),
        n(0),
        n(1),
        // Its child
        s("usr"),
        n(0),
        n(2),
        [
            n(2),
            n(4),
            s("/usr/.*"),
            vec![0, 5],
            vec![0],
            n(3),
            vec![1, 2, 3],
        ]
        .concat(),
        [n(1), n(5), s("/usr/l+"), vec![0, 6], vec![1], n(0)].concat(),
        n(0),
    ]
    .concat()
}

#[test]
fn compiled_files() {
    let policy = Policy::new();
    policy.write(".bin", compiled());
    let db = policy.open().unwrap();
    assert_eq!(db.lookup("/a.b", libc::S_IFREG), Ok("x".into()));
    assert_eq!(db.lookup("/a.b", libc::S_IFDIR), Err(Errno::ENOENT));
    assert_eq!(db.lookup("/usr/l", libc::S_IFDIR), Ok("x".into()));
    assert_eq!(db.lookup("/usr/l", libc::S_IFREG), Ok("y".into()));

    // The file that it was made from is newer, unless there is something wrong with it.
    let old = fs::File::options()
        .write(true)
        .open(policy.file(".bin"))
        .unwrap();
    old.set_modified(std::time::UNIX_EPOCH).unwrap();
    policy.write("", "/a\\.b z\n");
    let db = policy.open().unwrap();
    assert_eq!(db.lookup("/a.b", 0), Ok("z".into()));
    policy.write("", "/x z\n/y\n");
    let db = policy.open().unwrap();
    assert_eq!(db.lookup("/a.b", libc::S_IFREG), Ok("x".into()));
    assert_eq!(db.lookup("/x", 0), Ok("z".into()));
}

#[test]
fn damaged_compiled_files() {
    let policy = Policy::new();
    let whole = compiled();
    for n in 4..whole.len() {
        policy.write(".bin", &whole[..n]);
        assert_eq!(policy.open().err(), Some(Errno::EINVAL), "{n}");
    }
    for n in 4..whole.len() {
        for value in [0, 1, 0x7f, 0xff] {
            let mut damaged = whole.clone();
            damaged[n] = value;
            policy.write(".bin", &damaged);
            if let Ok(db) = policy.open() {
                let _ = db.lookup("/usr/l", 0);
            }
        }
    }
}

/// Files of labels, and in the end a path, with this between them. The first byte says what kind of file there is at the path.
const SEPARATOR: &[u8] = b"\xde\xad\xbe\xef";

fn fuzz_labels(name: &'static str, suffixes: &[&str], seeds: Vec<Vec<u8>>) {
    let policy = Policy::new();
    fuzz_harness::Target::without_corpus(name)
        .seeds(seeds)
        .words([SEPARATOR])
        .run(|data| {
            let Some((kind, mut data)) = data.split_first() else {
                return;
            };
            for suffix in suffixes {
                let at = data.windows(4).position(|w| w == SEPARATOR);
                let (file, rest) = at.map_or((&[][..], data), |i| (&data[..i], &data[i + 4..]));
                policy.write(suffix, file);
                data = rest;
            }
            let path = String::from_utf8_lossy(data);
            let mode = [0, libc::S_IFSOCK][usize::from(*kind & 1)];
            if let Ok(db) = policy.open()
                && let Ok(label) = db.lookup(&path, mode)
            {
                // An empty one is for the validation to find, which systemd does not ask for.
                assert_ne!(label, "<<none>>");
            }
        });
}

/// `selabel_file_text-fuzzer.c` of libselinux
#[test]
#[ignore = "takes long"]
fn fuzz_selabel_file_text() {
    let file = "\x01/usr/.* a:b:c\n/usr/x(/.*)? -s d # y\n/y -- <<none>>\n";
    let seed = [file.as_bytes(), SEPARATOR, b"/usr/x/y"].concat();
    fuzz_labels("fuzz-selabel-file-text", &[""], vec![seed]);
}

/// `selabel_file_compiled-fuzzer.c` of libselinux
#[test]
#[ignore = "takes long"]
fn fuzz_selabel_file_compiled() {
    let suffixes = [".bin", ".homedirs.bin", ".local.bin"];
    let files = compiled();
    let seed = [
        b"\0",
        &files[..],
        SEPARATOR,
        &files,
        SEPARATOR,
        &files,
        SEPARATOR,
        b"/a.b",
    ]
    .concat();
    fuzz_labels("fuzz-selabel-file-compiled", &suffixes, vec![seed]);
}

mod oracle {
    //! The same files and paths for libselinux and for ours. `$LIBSELINUX` is the path of libselinux.so.1. `$SELINUX_POLICIES` has directories
    //! such as `/etc/selinux/targeted`, `$SEFCONTEXT_COMPILE` is the program of that name, which makes compiled files.

    use std::ffi::{CString, c_char, c_int, c_uint, c_void};
    use std::process::Command;
    use std::ptr::{null, null_mut};

    use super::*;
    use crate::dlfcn_util::{Library, take_string};
    use crate::dlsym_table;
    use crate::log::LOG_ERR;

    dlsym_table! {
        struct LibSelinux("libselinux.so.1", without note) {
            selabel_close: fn(*mut c_void),
            selabel_lookup_raw: fn(*mut c_void, *mut *mut c_char, *const c_char, c_int) -> c_int,
            selabel_open: fn(c_uint, *const c_void, c_uint) -> *mut c_void,
            selinux_set_callback: fn(c_int, *const c_void),
            selinux_set_policy_root: fn(*const c_char) -> c_int,
        }
    }

    unsafe extern "C" fn silent(_kind: c_int, _format: *const c_char, _args: ...) -> c_int {
        0
    }

    struct Theirs(&'static LibSelinux, *mut c_void);

    impl Theirs {
        fn open(lib: &'static LibSelinux, root: &Path) -> Result<Self> {
            let root = CString::new(root.to_str().unwrap()).unwrap();
            // SAFETY: a string.
            assert_eq!(unsafe { (lib.selinux_set_policy_root)(root.as_ptr()) }, 0);
            // SAFETY: no options.
            let hnd = unsafe { (lib.selabel_open)(0, null(), 0) };
            if hnd.is_null() {
                return Err(Errno::last());
            }
            Ok(Self(lib, hnd))
        }

        fn lookup(&self, path: &str, mode: libc::mode_t) -> Result<String> {
            let path = CString::new(path).unwrap();
            let mut con = null_mut();
            // SAFETY: the handle is open, and the pointers are valid for the call.
            let r = unsafe {
                (self.0.selabel_lookup_raw)(self.1, &raw mut con, path.as_ptr(), mode as c_int)
            };
            Errno::result(r)?;
            // SAFETY: from malloc(), and ours.
            Ok(unsafe { take_string(con) }.unwrap())
        }
    }

    impl Drop for Theirs {
        fn drop(&mut self) {
            // SAFETY: nobody has the handle after this.
            unsafe { (self.0.selabel_close)(self.1) };
        }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        fn pick<'a, T: ?Sized>(&mut self, of: &[&'a T]) -> &'a T {
            of[self.below(of.len())]
        }
    }

    const KINDS: [libc::mode_t; 8] = [
        0,
        libc::S_IFREG,
        libc::S_IFDIR,
        libc::S_IFLNK,
        libc::S_IFCHR,
        libc::S_IFBLK,
        libc::S_IFIFO,
        libc::S_IFSOCK,
    ];

    /// Something that the pattern may match: what is in it, with its wildcards replaced
    fn path_for(random: &mut Random, regex: &str) -> String {
        let mut path = String::new();
        let mut chars = regex.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' => path.extend(chars.next()),
                '.' => {
                    if matches!(chars.peek(), Some('*' | '+')) {
                        chars.next();
                        path.push_str(random.pick(&["", "x", "a/b", "lib", "0", "/"]));
                    } else {
                        path.push_str(random.pick(&["x", ".", "/"]));
                    }
                }
                '[' => {
                    let class: String = chars.by_ref().take_while(|c| *c != ']').collect();
                    path.extend(class.trim_start_matches('^').chars().next());
                }
                '(' | ')' | '?' | '+' | '*' => {}
                '|' if random.below(2) == 0 => {
                    for c in chars.by_ref() {
                        if c == ')' {
                            break;
                        }
                    }
                }
                '|' => {
                    while path.pop().is_some_and(|c| c != '/') {}
                    path.push('/');
                }
                c => path.push(c),
            }
        }
        match random.below(12) {
            0 => path.push('/'),
            1 => path.push_str("//x"),
            2 => {
                path.pop();
            }
            3 => path.insert(0, '/'),
            _ => {}
        }
        path
    }

    #[derive(Default)]
    struct Count {
        policies: usize,
        refused: usize,
        lookups: usize,
        labels: usize,
        invalid: usize,
    }

    fn compare(
        lib: &'static LibSelinux,
        random: &mut Random,
        root: &Path,
        regexes: &[String],
        rounds: usize,
        count: &mut Count,
    ) {
        count.policies += 1;
        let theirs = Theirs::open(lib, root);
        let ours = FileContexts::open(root.to_str().unwrap());
        let (theirs, ours) = match (theirs, ours) {
            (Ok(t), Ok(o)) => (t, o),
            (t, o) => {
                count.refused += 1;
                assert_eq!(o.err(), t.err(), "{}", root.display());
                return;
            }
        };
        let broken = regexes
            .iter()
            .any(|r| Pattern::new(format!("(?s)^{r}$").as_bytes(), false).is_err());
        for regex in regexes {
            for _ in 0..rounds {
                let path = path_for(random, regex);
                let mode = KINDS[random.below(KINDS.len())];
                let (t, o) = (theirs.lookup(&path, mode), ours.lookup(&path, mode));
                count.lookups += 1;
                count.labels += usize::from(t.is_ok());
                // An invalid pattern stops the library at any path, ours only at those that begin like it.
                if t == Err(Errno::EINVAL) && o != t && broken {
                    count.invalid += 1;
                    continue;
                }
                assert_eq!(o, t, "{path:?} {mode:o} in {}, {regexes:?}", root.display());
            }
        }
    }

    fn regexes_of(root: &Path) -> Vec<String> {
        ["", ".homedirs", ".local"]
            .iter()
            .filter_map(|s| {
                fs::read_to_string(root.join(format!("contexts/files/file_contexts{s}"))).ok()
            })
            .flat_map(|s| {
                s.lines()
                    .filter_map(|l| l.split_whitespace().next())
                    .filter(|l| !l.starts_with('#'))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    const PARTS: [&str; 34] = [
        "/", "/", "/", "/usr", "/lib", "/a", "/b", "/etc", "x", "a", "b", ".*", ".*", ".",
        "(/.*)?", "[^/]*", "[^/]+", "\\.", "\\+", "\\-", "\\/", "(a|b)", "(/usr)?", "?", "*", "+",
        "|", "[ab]", "{2}", "$", "^", "\\d", "(", "[",
    ];

    fn random_file(random: &mut Random) -> String {
        let mut file = String::new();
        for _ in 0..random.below(12) {
            if random.below(20) > 0 {
                file.push('/');
            }
            // Those in brackets are often wrong, which only matters when they are used.
            let max = PARTS.len() - if random.below(8) > 0 { 2 } else { 0 };
            let regex: String = (0..=random.below(6))
                .map(|_| random.pick(&PARTS[..max]))
                .collect();
            // PCRE2 has a mistake with atomic groups that can be empty, which is not what this is about.
            file.push_str(
                &regex
                    .replace("?+", "?")
                    .replace("*+", "*")
                    .replace("}+", "}"),
            );
            let kind = ["", "", "--", "-d", "-l", "-s", "-p", "-c", "-b"];
            let context = ["x:y:z", "a:b:c:s0", "<<none>>", "u:r:t:s0:c1,c2"];
            file.push_str(random.pick(&[" ", "\t", "  \t"]));
            file.push_str(random.pick(&kind));
            file.push(' ');
            file.push_str(random.pick(&context));
            file.push_str(random.pick(&["\n", "\n", "\n", " \n", " x\n", "\n# x\n", "\n\n"]));
            if random.below(300) == 0 {
                file.push_str(random.pick(&["/x\n", "/x -x y\n", "/\u{e4} x\n", "/x\0 y\n"]));
            }
        }
        file
    }

    fn compile(compiler: &str, file: &Path) {
        let silent = std::process::Stdio::null;
        // It refuses what has a mistake in it.
        let _ = Command::new(compiler)
            .arg(file)
            .stderr(silent())
            .stdout(silent())
            .status()
            .unwrap();
    }

    fn how_long(lib: &'static LibSelinux, random: &mut Random, root: &Path, regexes: &[String]) {
        let paths: Vec<_> = regexes.iter().map(|r| path_for(random, r)).collect();
        let time = |what, open: &dyn Fn() -> Box<dyn Fn(&str)>| {
            let start = std::time::Instant::now();
            let lookup = open();
            let opened = start.elapsed();
            lookup("/usr/lib/systemd/system/x.service");
            let first = start.elapsed() - opened;
            for path in &paths {
                lookup(path);
            }
            println!(
                "{what}: {opened:?} to open, {first:?} for the first path, {:?} for {} more",
                start.elapsed() - opened - first,
                paths.len()
            );
        };
        time("libselinux", &|| {
            let db = Theirs::open(lib, root).unwrap();
            Box::new(move |path| drop(db.lookup(path, libc::S_IFREG)))
        });
        time("ours", &|| {
            let db = FileContexts::open(root.to_str().unwrap()).unwrap();
            Box::new(move |path| drop(db.lookup(path, libc::S_IFREG)))
        });
    }

    fn library() -> &'static LibSelinux {
        let library = env::var("LIBSELINUX").expect("LIBSELINUX is not set");
        // The table finds what is loaded already by its soname.
        Library::open(&library).unwrap();
        let lib = LibSelinux::get(LOG_ERR).unwrap();
        let log: unsafe extern "C" fn(c_int, *const c_char, ...) -> c_int = silent;
        // SAFETY: the type of a logging callback in the library's header.
        unsafe { (lib.selinux_set_callback)(0, log as *const c_void) };
        lib
    }

    #[test]
    #[ignore = "needs $LIBSELINUX"]
    fn same_labels_as_libselinux() {
        let lib = library();
        let compiler = env::var("SEFCONTEXT_COMPILE").ok();
        let mut random = Random(0x9e37_79b9_7f4a_7c15);

        for root in env::var("SELINUX_POLICIES")
            .iter()
            .flat_map(|p| p.split_terminator(':'))
        {
            let root = Path::new(root);
            let regexes = regexes_of(root);
            assert!(!regexes.is_empty(), "nothing in {}", root.display());
            how_long(lib, &mut random, root, &regexes);
            let mut count = Count::default();
            compare(lib, &mut random, root, &regexes, 20, &mut count);
            assert_eq!(count.refused, 0);
            println!(
                "{}: {} of {} lookups give a label",
                root.display(),
                count.labels,
                count.lookups
            );
        }

        let n: usize = env::var("N").map_or(20_000, |n| n.parse().unwrap());
        let (mut count, mut n_compiled) = (Count::default(), 0);
        for _ in 0..n {
            let policy = Policy::new();
            for suffix in ["", ".homedirs", ".local"] {
                if suffix.is_empty() || random.below(3) == 0 {
                    policy.write(suffix, random_file(&mut random));
                }
            }
            for suffix in [".subs", ".subs_dist"] {
                if random.below(4) == 0 {
                    let line = |random: &mut Random| {
                        let path = |r: &mut Random| {
                            r.pick(&["/a", "/", "/usr", "/lib", "/usr/lib", "/a/", "#x"])
                        };
                        format!("{} {}\n", path(random), path(random))
                    };
                    policy.write(suffix, line(&mut random) + &line(&mut random));
                }
            }
            let regexes = regexes_of(&policy.0);
            if let Some(compiler) = compiler.as_ref().filter(|_| random.below(4) == 0) {
                for suffix in ["", ".homedirs", ".local"] {
                    let file = policy.file(suffix);
                    if !file.exists() || random.below(4) == 0 {
                        continue;
                    }
                    compile(compiler, &file);
                    if policy.file(&format!("{suffix}.bin")).exists() {
                        n_compiled += 1;
                        // Now only the compiled one has it.
                        if random.below(2) == 0 {
                            fs::remove_file(&file).unwrap();
                        } else if random.below(2) == 0 {
                            fs::write(&file, random_file(&mut random)).unwrap();
                        }
                    }
                }
            }
            compare(lib, &mut random, &policy.0, &regexes, 6, &mut count);
        }
        println!(
            "{} random policies, {n_compiled} files compiled, {} refused, {} of {} lookups give a label, {} stopped by an invalid pattern",
            count.policies, count.refused, count.labels, count.lookups, count.invalid
        );
    }
}
