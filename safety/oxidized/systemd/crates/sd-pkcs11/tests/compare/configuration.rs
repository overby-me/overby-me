//! Random files of configuration, with modules that write down which of their functions are called.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use sd_pkcs11::{Directories, Module, Modules};

use crate::library::{CModule, CModules};
use crate::random::{Random, number_of_cases, one_at_a_time};

/// What the test module can do that matters for loading, starting and ending it. The first ones work.
const KINDS: &[&str] = &[
    "",
    "",
    "",
    "",
    "version3",
    "init-already",
    "close-fails",
    "finalize-fails",
    "slots-none",
    "init-fails",
    "list-fails",
    "interface-fails",
];
const NAMES: &[&str] = &["a", "b", "c", "d", "e"];
const ODD_SUFFIXES: &[&str] = &[".conf", ".module~", ""];

struct Files {
    root: PathBuf,
    program: String,
}

impl Files {
    fn directories(&self) -> Directories {
        // Where the C library looks for modules without a path is part of it.
        let library = PathBuf::from(std::env::var("P11KIT_LIBRARY").unwrap());
        Directories {
            system: self.root.join("system"),
            user: self.root.join("user"),
            package_modules: self.root.join("package"),
            libraries: vec![library.parent().unwrap().join("pkcs11")],
        }
    }

    fn log(&self) -> PathBuf {
        self.root.join("log")
    }

    /// What the modules have written, one after the other. The order of the modules is another one in C, which goes by a hash table.
    fn take_log(&self) -> BTreeMap<String, Vec<String>> {
        let mut log = BTreeMap::<_, Vec<_>>::new();
        for line in fs::read_to_string(self.log()).unwrap_or_default().lines() {
            let (module, call) = line.split_once(": ").unwrap();
            log.entry(module.to_owned())
                .or_default()
                .push(call.to_owned());
        }
        let _ = fs::remove_file(self.log());
        log
    }

    fn random_list(&self, r: &mut Random) -> String {
        let n = r.below(4);
        let words: Vec<_> = (0..n)
            .map(|_| match r.below(6) {
                0 | 1 => self.program.clone(),
                2 => format!("{}x", self.program),
                3 => format!("x{}", self.program),
                4 => self.program[1..].to_owned(),
                _ => "other".to_owned(),
            })
            .collect();
        words.join(r.pick(&[",", ", ", " ", "\t", ";"]))
    }

    fn random_settings(&self, r: &mut Random, name: &str, kinds: &BTreeMap<&str, &str>) -> String {
        let mut s = String::new();
        if r.chance(80) {
            // The other file with this name may name another library, but not the same one as another module.
            let kind = if r.chance(80) { kinds[name] } else { "" };
            let file = format!("{name}--{kind}.so");
            let path = self.root.join("libraries").join(file);
            let _ = match r.below(20) {
                0 => writeln!(s, "module: missing.so"),
                1 if name == "a" => writeln!(s, "module: p11-kit-trust.so"),
                2 => writeln!(s, "module: {}", self.root.join("system").display()),
                3 => writeln!(
                    s,
                    "remote: {}",
                    r.pick(&["unix:path=/nonexistent", "|true", "x:"])
                ),
                _ => writeln!(s, "module: {}", path.display()),
            };
        }
        for _ in 0..r.below(4) {
            let boolean = r.pick(&["yes", "yes", "no", "no", "true", ""]);
            let _ = match r.below(12) {
                0..=2 => writeln!(
                    s,
                    "priority: {}",
                    r.pick(&[
                        "1",
                        "2",
                        "-3",
                        "+4",
                        " 5x",
                        "x",
                        "",
                        "99999999999",
                        "2147483648"
                    ])
                ),
                3 => writeln!(s, "enable-in: {}", self.random_list(r)),
                4 => writeln!(s, "disable-in: {}", self.random_list(r)),
                5 | 6 => writeln!(s, "managed: {boolean}"),
                7 if r.chance(40) => writeln!(s, "critical: {boolean}"),
                8 => writeln!(s, "x-init-reserved: {}", r.pick(&["a b", "", "text"])),
                9 => writeln!(s, "  # {boolean}\n\nx{boolean} :: {boolean}"),
                10 => writeln!(s, "trust-policy: {boolean}"),
                11 if r.chance(5) => writeln!(s, "{}", r.pick(&["[x]", "x", "-----BEGIN x"])),
                _ => Ok(()),
            };
        }
        if r.chance(20) {
            s = s.replace('\n', "\r\n");
        }
        s
    }

    fn write(&self, name: &str, contents: &str) {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn make(&self, r: &mut Random) {
        for d in ["system", "user", "package"] {
            let _ = fs::remove_dir_all(self.root.join(d));
        }
        let kinds: BTreeMap<_, _> = NAMES.iter().map(|n| (*n, r.pick(KINDS))).collect();
        for who in ["system", "user"] {
            if r.chance(60) {
                let mode = r.pick(&["none", "merge", "only", "override", "", "x"]);
                let mode = if r.chance(8) {
                    mode
                } else {
                    r.pick(&["merge", "only", "none"])
                };
                let managed = if r.chance(10) { "managed: no\n" } else { "" };
                let s = if r.chance(70) {
                    format!("user-config: {mode}\n{managed}")
                } else {
                    managed.to_owned()
                };
                self.write(&format!("{who}/pkcs11.conf"), &s);
            }
        }
        for d in ["system/modules", "user/modules", "package"] {
            for name in NAMES {
                if !r.chance(45) {
                    continue;
                }
                let (mut s, mut suffix) = (self.random_settings(r, name, &kinds), ".module");
                if r.chance(8) {
                    // The whole name of the file is the name of the module. It has a library of its own, since the last one of two modules
                    // with the same library counts, and C goes by a hash table there.
                    let n = r.below(ODD_SUFFIXES.len());
                    suffix = ODD_SUFFIXES[n];
                    let odd = format!("{}{n}--.so", name.to_uppercase());
                    for kind in KINDS {
                        s = s.replace(&format!("/{name}--{kind}.so"), &format!("/{odd}"));
                    }
                    s = s.replace("p11-kit-trust.so", "missing.so");
                }
                self.write(&format!("{d}/{name}{suffix}"), &s);
            }
            let directory = self.root.join(d);
            if !directory.is_dir() {
                continue;
            }
            match r.below(60) {
                0 => symlink("nowhere", directory.join("x.module")).unwrap(),
                1 => fs::create_dir(directory.join("x.module")).unwrap(),
                2 => {
                    let path = directory.join("x.module");
                    fs::write(&path, "critical: yes").unwrap();
                    fs::set_permissions(path, fs::Permissions::from_mode(0o0)).unwrap();
                }
                _ => {}
            }
        }
    }
}

fn use_c(m: &CModule<'_>, leave_open: bool) -> String {
    let slots = m.slots();
    let mut s = format!("{}: {slots:?}", m.name());
    let session = m.open_session(7);
    let _ = write!(s, " {session:?}");
    let close = m.functions().C_CloseSession;
    if let (Ok(session), Some(close), false) = (session, close, leave_open) {
        // SAFETY: any number is allowed.
        let _ = write!(s, " {:?}", unsafe { close(session) });
    }
    s
}

fn use_ours(m: &Module, leave_open: bool) -> String {
    let slots = m.slots().map_err(|e| e.0);
    let mut s = format!("{}: {slots:?}", m.name());
    match m.open_session(7) {
        Ok(session) => {
            // What the test module returns
            let _ = write!(s, " {:?}", Ok::<_, u64>(42));
            if !leave_open {
                let _ = write!(s, " {:?}", session.close().map_or_else(|e| e.0, |()| 0));
            }
        }
        Err(e) => {
            let _ = write!(s, " {:?}", Err::<u64, _>(e.0));
        }
    }
    s
}

/// Runs the function in a process of its own and returns what it says. libp11-kit keeps its state if a module does not end properly, and then
/// does not read the configuration again.
fn in_child(output: &Path, f: impl FnOnce() -> Option<Vec<String>>) -> Option<Vec<String>> {
    let _ = fs::remove_file(output);
    // SAFETY: the child only does what is here, and does not return.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        if let Some(lines) = f() {
            fs::write(output, lines.join("\n")).unwrap();
        }
        // SAFETY: nothing is left to do.
        unsafe { libc::_exit(0) };
    }
    let mut status = 0;
    // SAFETY: the child is ours, and there is room for the result.
    unsafe { libc::waitpid(pid, &raw mut status, 0) };
    assert_eq!(status, 0, "a process died");
    let s = fs::read_to_string(output).ok()?;
    Some(s.lines().map(str::to_owned).collect())
}

#[test]
#[ignore = "needs libp11-kit"]
fn configurations() {
    let _guard = one_at_a_time();
    let module = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|d| d.join("examples/libpkcs11_test_module.so"))
        .find(|p| p.exists())
        .expect("build the examples first");
    let root = std::env::temp_dir().join(format!("sd-pkcs11-compare-{}", std::process::id()));
    let files = Files {
        program: Path::new(&std::env::args_os().next().unwrap())
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned(),
        root: root.clone(),
    };
    fs::create_dir_all(root.join("libraries")).unwrap();
    for name in NAMES {
        for kind in KINDS {
            let to = root.join("libraries").join(format!("{name}--{kind}.so"));
            fs::copy(&module, to).unwrap();
        }
        for n in 0..ODD_SUFFIXES.len() {
            let odd = format!("libraries/{}{n}--.so", name.to_uppercase());
            fs::copy(&module, root.join(odd)).unwrap();
        }
    }
    // SAFETY: no other test runs at the same time.
    unsafe { std::env::set_var("PKCS11_TEST_LOG", files.log()) };
    let d = files.directories();

    let n = number_of_cases(3000);
    let (mut failed, mut total) = (0, 0);
    for i in 0..n {
        let r = &mut Random::new(i);
        files.make(r);
        let leave_open = r.chance(30);
        let output = root.join("output");
        let c = in_child(&output, || {
            let modules = CModules::load(&d)?;
            let used = modules.modules();
            Some(used.iter().map(|m| use_c(m, leave_open)).collect())
        });
        let c_log = files.take_log();
        let ours = in_child(&output, || {
            let modules = Modules::load(&d).ok()?;
            let used = modules.modules().iter();
            Some(used.map(|m| use_ours(m, leave_open)).collect())
        });
        let our_log = files.take_log();
        assert_eq!(ours, c, "case {i}, see {}", root.display());
        let Some(modules) = c else {
            // How far they came depends on the order of the modules. And C does not end those that work.
            failed += 1;
            continue;
        };
        assert_eq!(our_log, c_log, "case {i}, see {}", root.display());
        total += modules.len();
    }
    println!("{n} configurations, {failed} are refused, the others have {total} modules");
    fs::remove_dir_all(root).unwrap();
}
