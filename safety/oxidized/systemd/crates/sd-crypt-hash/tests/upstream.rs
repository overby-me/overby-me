//! libxcrypt's own tests, unchanged. `$LIBXCRYPT_PROGRAMS` is what `unit-tests/small-libraries.nix` builds: the programs load `libcrypt.so.1`, which is
//! libxcrypt's or the one of `examples/crypt_interface.rs`. They are compiled for the methods that ours has, and say so if they are about another one.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What a program says that was compiled without a method that it needs, or without another source of random bytes.
const UNSUPPORTED: i32 = 77;

/// Those that end when they want something that ours does not have.
const ABSENT: &[(&str, &str)] = &[
    (
        "checksalt",
        "crypt_checksalt(), which systemd does not call",
    ),
    (
        "crypt-gost-yescrypt",
        "compiles libxcrypt's source of the method into itself",
    ),
    (
        "crypt-sm3-yescrypt",
        "compiles libxcrypt's source of the method into itself",
    ),
    ("getrandom-interface", "how libxcrypt gets random bytes"),
];

/// Those that get to a point where they do so as well. What they have said until then counts.
const PARTS: &[(&str, &str)] = &[
    ("alg-gost3411-2012", "digests of 512 bits"),
    (
        "alg-pbkdf-hmac-sha256",
        "PBKDF2 with more than one iteration",
    ),
    (
        "alg-yescrypt",
        "a ROM, encrypted hashes, and results of more than 32 bytes",
    ),
];

/// yescrypt takes as much as a setting says.
const MEMORY: &str = "--as=6000000000";

struct Setup {
    root: PathBuf,
    programs: PathBuf,
}

struct Run {
    code: Option<i32>,
    output: String,
    /// Whether it has called anything of the library.
    called: bool,
}

impl Setup {
    fn new(name: &str) -> Self {
        let programs = std::env::var_os("LIBXCRYPT_PROGRAMS");
        let root = std::env::temp_dir().join(format!("libxcrypt-{name}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("lib")).unwrap();
        let exe = std::env::current_exe().unwrap();
        let ours = "examples/libcrypt_interface.so";
        let ours = exe.ancestors().map(|d| d.join(ours)).find(|p| p.exists());
        let ours = ours.expect("the example crypt_interface is not there, build it first");
        std::os::unix::fs::symlink(ours, root.join("lib/libcrypt.so.1")).unwrap();
        Self {
            root,
            programs: programs.expect("$LIBXCRYPT_PROGRAMS is not set").into(),
        }
    }

    fn run(&self, program: &str, ours: bool) -> Run {
        let library = if ours { &self.root } else { &self.programs }.join("lib");
        let bindings = self.root.join("bindings");
        let output = Command::new("prlimit")
            .args([MEMORY, "timeout", "100"])
            .arg(self.programs.join("tests").join(program))
            .env("LD_LIBRARY_PATH", &library)
            .env("LD_DEBUG", "bindings")
            .env("LD_DEBUG_OUTPUT", &bindings)
            .output()
            .unwrap();
        // One file for each process.
        let mut called = false;
        for entry in std::fs::read_dir(&self.root).unwrap() {
            let path = entry.unwrap().path();
            if path.file_stem() == Some(OsStr::new("bindings")) {
                let text = std::fs::read_to_string(&path).unwrap();
                let to = format!("to {} ", library.join("libcrypt.so.1").display());
                called |= text.lines().any(|l| {
                    l.contains(&to) && !l.contains(&format!("file {}", library.display()))
                });
                std::fs::remove_file(path).unwrap();
            }
        }
        let text = [output.stdout, output.stderr].concat();
        Run {
            code: output.status.code(),
            output: String::from_utf8_lossy(&text).into_owned(),
            called,
        }
    }

    fn all(&self) -> Vec<String> {
        let programs = std::fs::read_dir(self.programs.join("tests")).unwrap();
        let names = programs.map(|e| e.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<_> = names
            .filter(|n| Path::new(n).extension().is_none())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn reason(list: &[(&str, &'static str)], program: &str) -> Option<&'static str> {
    Some(list.iter().find(|(name, _)| *name == program)?.1)
}

#[test]
#[ignore = "needs $LIBXCRYPT_PROGRAMS"]
fn programs() {
    let s = Setup::new("programs");
    let mut counts = BTreeMap::<_, usize>::new();
    let mut wrong = Vec::new();
    for program in s.all() {
        let original = s.run(&program, false);
        let ours = s.run(&program, true);
        assert!(
            matches!(original.code, Some(0 | UNSUPPORTED)),
            "{program} fails with libxcrypt: {}",
            original.output
        );
        assert!(!original.output.contains("undefined symbol"), "{program}");
        let result = if original.code == Some(UNSUPPORTED) {
            assert!(!original.called && !ours.called, "{program}");
            "not compiled"
        } else if !original.called {
            "never call the library"
        } else if let Some(reason) = reason(ABSENT, &program).or_else(|| reason(PARTS, &program)) {
            if ours.code == Some(0) {
                wrong.push(format!("{program} passes, though it is about {reason}"));
            }
            "want something else"
        } else if ours.code == Some(0) && ours.called {
            "pass"
        } else {
            wrong.push(format!("{program}: {:?} {}", ours.code, ours.output));
            "wrong"
        };
        *counts.entry(result).or_default() += 1;
    }
    println!("{counts:?}");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let expected = [
        ("not compiled", 12),
        ("never call the library", 3),
        ("pass", 30),
        ("want something else", 7),
    ];
    assert_eq!(counts, expected.into());
}

/// How far the programs in [`PARTS`] get, and whether that is right.
#[test]
#[ignore = "needs $LIBXCRYPT_PROGRAMS"]
fn parts() {
    let s = Setup::new("parts");
    let both = |program| [s.run(program, true).output, s.run(program, false).output];

    // Four digests of 256 bits, one of which has to be wrong.
    let [ours, theirs] = both("alg-gost3411-2012").map(|output| {
        let lines = output.lines().filter(|l| l.ends_with("(256 Bit)"));
        lines.map(str::to_owned).collect::<Vec<_>>()
    });
    assert_eq!(ours, theirs);
    assert_eq!(ours.len(), 4);

    // It only says what is wrong, and ends with this number when it wants more iterations: after 6 for HMAC and one for PBKDF2.
    let run = s.run("alg-pbkdf-hmac-sha256", true);
    assert_eq!((run.code, run.output.contains("FAIL")), (Some(78), false));

    // scrypt and yescrypt themselves. Ours has 32 bytes of each result.
    let [ours, theirs] = both("alg-yescrypt");
    let results = |output: &str| {
        let lines = output.lines().filter_map(|l| l.split_once(") = "));
        let short = |bytes: &str| bytes.split_whitespace().take(32).collect::<String>();
        lines
            .map(|(call, bytes)| (call.to_owned(), short(bytes)))
            .collect::<Vec<_>>()
    };
    assert_eq!(results(&ours), results(&theirs));
    assert_eq!(results(&ours).len(), 29);

    // The hashes of one password, whose settings have all sizes of salts.
    let hashes: Vec<_> = theirs
        .lines()
        .take_while(|l| !l.contains("ROM"))
        .filter(|l| l.starts_with("Plaintext: ") || l.starts_with("'$7$"))
        .map(|l| l.split('\'').nth(1).unwrap())
        .collect();
    for hash in &hashes {
        assert_eq!(
            sd_crypt_hash::crypt(b"pleaseletmein", hash).as_deref(),
            Ok(*hash)
        );
    }
    assert_eq!(hashes.len(), 20);
}
