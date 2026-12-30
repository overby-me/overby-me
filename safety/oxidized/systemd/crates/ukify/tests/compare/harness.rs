//! Runs both programs in directories of their own, and compares what they leave behind.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::inputs::Inputs;

/// xorshift64*
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        ((self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) % n as u64) as usize
    }

    /// In `percent` of all cases
    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }

    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.below(256) as u8).collect()
    }
}

/// One call, or several one after the other in the same directory
#[derive(Default)]
pub struct Case {
    pub commands: Vec<Vec<OsString>>,
    /// Whether the signature has the time in it, so that both have to run in the same second
    pub timed: bool,
    /// The option that only upstream's needs, as it does not find out by itself
    pub told: Option<&'static str>,
    /// What only has to be there, since it is made of random numbers
    pub random: bool,
    /// Whether 60-ukify.install is called, which calls ukify. `@` in these variables and in the arguments stands for the directory.
    pub plugin: Option<Vec<(&'static str, String)>>,
    /// Files that are there from the start
    pub files: Vec<(&'static str, String)>,
}

#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    status: Vec<Option<i32>>,
    stdout: String,
    stderr: String,
    /// Names, modes and contents
    files: BTreeMap<String, (u32, Vec<u8>)>,
}

const LETTERS: &str = "abcdefghijklmnopqrstuvwxyz0123456789_";

/// The names of temporary files end in eight random characters.
fn mask(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("/tmp/") {
        let end = rest[at..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || "/._-%+@".contains(c)))
            .map_or(rest.len(), |e| at + e);
        let (before, name) = rest[..end].split_at(at);
        out.push_str(before);
        let known = ["/tmp/tmp", "/tmp/linux-", "/tmp/uki"];
        let random = name.len().saturating_sub(8);
        if known.iter().any(|k| name.starts_with(k))
            && name.is_char_boundary(random)
            && name[random..].chars().all(|c| LETTERS.contains(c))
        {
            out.push_str(&name[..random]);
            out.push_str("XXXXXXXX");
        } else {
            out.push_str(name);
        }
        rest = &rest[end..];
    }
    out + rest
}

/// These come from modules of Python, whose texts nobody promises.
const FOREIGN: [&str; 10] = [
    "json.decoder.JSONDecodeError",
    "gzip.BadGzipFile",
    "zlib.error",
    "EOFError",
    "_lzma.LZMAError",
    "compression.zstd.ZstdError",
    "_zstd.ZstdError",
    "OSError: Invalid data stream",
    "TypeError",
    "AttributeError",
];

/// Messages show some paths as objects of Python.
fn without_classes(text: &str) -> String {
    let mut parts = text.split("PosixPath('");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        out.push('\'');
        out += &part.replacen("')", "'", 1);
    }
    out
}

/// Leaves only the last line of a traceback, as ours has it.
fn without_traceback(stderr: &str) -> String {
    const START: &str = "Traceback (most recent call last):\n";
    let Some(at) = stderr.find(START) else {
        return stderr.replace("argparse.ArgumentTypeError: ", "ArgumentTypeError: ");
    };
    let (before, trace) = stderr.split_at(at);
    let last = trace.rfind(START).unwrap_or(0) + START.len();
    let error = trace[last..]
        .split_inclusive('\n')
        .skip_while(|l| l.starts_with(' ') || l.trim().is_empty())
        .collect::<String>();
    let error = error.strip_prefix("__main__.").unwrap_or(&error);
    format!("{before}{error}").replace("argparse.ArgumentTypeError: ", "ArgumentTypeError: ")
}

fn normalize(stderr: &str, dir: &Path) -> String {
    let text = without_classes(&mask(&without_traceback(stderr)));
    let text = text.replace(&dir.display().to_string(), "DIRECTORY");
    // OpenSSL begins with the number of the thread.
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| l.split_once(":error:").map_or(l, |(_, l)| l).to_owned())
        .collect();
    if let Some(at) = lines
        .iter()
        .position(|l| FOREIGN.iter().any(|f| l.starts_with(f)))
    {
        lines.truncate(at);
        lines.push("(an error in a module of Python)".into());
    }
    lines.join("\n")
}

fn collect(dir: &Path, prefix: &str, files: &mut BTreeMap<String, (u32, Vec<u8>)>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        let meta = entry.metadata().unwrap();
        if meta.is_dir() {
            collect(&entry.path(), &format!("{name}/"), files);
        } else {
            let data = fs::read(entry.path()).unwrap();
            files.insert(name, (meta.permissions().mode(), data));
        }
    }
}

/// Upstream's programs or ours
struct Side {
    ukify: Vec<String>,
    /// 60-ukify.install
    plugin: Vec<String>,
    is_upstream: bool,
}

fn run(side: &Side, case: &Case, dir: &Path) -> Outcome {
    let program = if case.plugin.is_some() {
        &side.plugin
    } else {
        &side.ukify
    };
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).unwrap();
    for (name, contents) in &case.files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    let here = dir.display().to_string();
    let insert = |s: &str| s.replace('@', &here);
    let mut outcome = Outcome {
        status: Vec::new(),
        stdout: String::new(),
        stderr: String::new(),
        files: BTreeMap::new(),
    };
    for args in &case.commands {
        let mut command = Command::new(&program[0]);
        command.args(&program[1..]);
        if let Some(env) = &case.plugin {
            command.args(args.iter().map(|a| insert(a.to_str().unwrap())));
            command.envs(env.iter().map(|(n, v)| (n, insert(v))));
            command.env("KERNEL_INSTALL_UKIFY", &side.ukify[side.ukify.len() - 1]);
        } else {
            command.args(args);
            command.args(case.told.filter(|_| side.is_upstream));
        }
        let output = command
            .current_dir(dir)
            .env("SOURCE_DATE_EPOCH", "1700000000")
            .env_remove("COLUMNS")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        outcome.status.push(output.status.code());
        outcome.stdout +=
            &mask(&String::from_utf8_lossy(&output.stdout)).replace(&here, "DIRECTORY");
        outcome.stderr += &normalize(&String::from_utf8_lossy(&output.stderr), dir);
        outcome.stderr.push('\n');
    }
    collect(dir, "", &mut outcome.files);
    if case.random {
        for (_, data) in outcome.files.values_mut() {
            let lines = String::from_utf8_lossy(data).lines().map(str::len).max();
            let first = String::from_utf8_lossy(data)
                .lines()
                .next()
                .map(ToOwned::to_owned);
            // Numbers in DER can be a few bytes shorter.
            *data = format!("{first:?} {lines:?} {}", data.len() / 100).into_bytes();
        }
    }
    outcome
}

fn describe(a: &Outcome, b: &Outcome) -> String {
    let mut text = String::new();
    if a.status != b.status {
        let _ = writeln!(text, "  status: {:?} and {:?}", a.status, b.status);
    }
    for (what, a, b) in [
        ("stdout", &a.stdout, &b.stdout),
        ("stderr", &a.stderr, &b.stderr),
    ] {
        if a != b {
            let first = a.lines().zip(b.lines()).position(|(a, b)| a != b);
            let line = |s: &str| {
                let n = first.unwrap_or(s.lines().count().saturating_sub(1));
                let line = s.lines().nth(n).unwrap_or_default();
                line.chars().take(600).collect::<String>()
            };
            let _ = writeln!(
                text,
                "  {what}:\n    C:    {}\n    ours: {}",
                line(a),
                line(b)
            );
        }
    }
    for name in a.files.keys().chain(b.files.keys()) {
        let (Some(x), Some(y)) = (a.files.get(name), b.files.get(name)) else {
            let _ = writeln!(text, "  only one has {name}");
            continue;
        };
        if x != y {
            let at = x.1.iter().zip(&y.1).position(|(a, b)| a != b);
            let _ = writeln!(
                text,
                "  {name}: mode {:o} and {:o}, {} and {} bytes, first different at {at:?}",
                x.0,
                y.0,
                x.1.len(),
                y.1.len()
            );
        }
    }
    text
}

fn number(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// What is meant to be different, see ukify in docs/DEVIATIONS.md.
fn is_accepted(case: &Case, a: &Outcome, b: &Outcome) -> bool {
    // Upstream loses the first eight bytes of a kernel that is neither compressed nor a complete PE file.
    let is_whole = |arg: &OsString| {
        arg.to_str()
            .and_then(|a| a.strip_prefix("--linux="))
            .and_then(|p| fs::read(p).ok())
            .is_some_and(|k| k.starts_with(b"MZ") && !k[4..].starts_with(b"zimg"))
    };
    (a.stderr == b.stderr
        && a.stderr.contains("cannot be loaded by UEFI, decompressing")
        && case.commands[0].iter().any(is_whole))
        || b.stderr.contains("PEError: FileAlignment is 0x")
}

/// Runs `$N` cases that `make` makes up. Fails if one of them differs, or if hardly any of them works.
pub fn compare(group: &str, make: fn(&mut Random, &Inputs) -> Case) {
    let Ok(reference) = std::env::var("UKIFY_REFERENCE") else {
        panic!("$UKIFY_REFERENCE is not set");
    };
    let words = |s: &str| {
        s.split_whitespace()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>()
    };
    let c = Side {
        plugin: words(&reference.replace("bin/ukify", "lib/kernel/install.d/60-ukify.install")),
        ukify: words(&reference),
        is_upstream: true,
    };
    let ours = Side {
        plugin: vec![env!("CARGO_BIN_EXE_kernel-install-60-ukify").into()],
        ukify: vec![env!("CARGO_BIN_EXE_ukify").into()],
        is_upstream: false,
    };
    let dir = std::env::temp_dir().join(format!(
        "ukify-compare-{}-{}",
        std::process::id(),
        group.replace(' ', "-")
    ));
    fs::create_dir_all(&dir).unwrap();
    let seed = number("SEED", 1) as u64;
    let inputs = Inputs::new(&dir.join("inputs"), &c.ukify, seed);

    let n = number("N", 200);
    let only = std::env::var("ONLY").ok().and_then(|o| o.parse().ok());
    let (next, good, accepted) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let different = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..number("JOBS", 4) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    if only.is_some_and(|o: usize| o != i) {
                        continue;
                    }
                    let mut random = Random::new(seed << 32 | i as u64);
                    let case = make(&mut random, &inputs);
                    let dirs = ["c", "ours"].map(|d| dir.join(format!("{i}")).join(d));
                    let mut difference = String::new();
                    for _ in 0..if case.timed { 12 } else { 1 } {
                        let (a, b) = std::thread::scope(|s| {
                            let a = s.spawn(|| run(&c, &case, &dirs[0]));
                            let b = s.spawn(|| run(&ours, &case, &dirs[1]));
                            (a.join().unwrap(), b.join().unwrap())
                        });
                        if only.is_some() {
                            println!(
                                "{case:#?}\nC: {:?}\n{}\n{}",
                                a.status,
                                a.stdout,
                                a.stderr,
                                case = case.commands
                            );
                            println!("ours: {:?}\n{}\n{}", b.status, b.stdout, b.stderr);
                        }
                        difference = describe(&a, &b);
                        if !difference.is_empty() && is_accepted(&case, &a, &b) {
                            accepted.fetch_add(1, Ordering::Relaxed);
                            difference.clear();
                            break;
                        }
                        if difference.is_empty() {
                            let worked = a.status.last() == Some(&Some(0));
                            good.fetch_add(worked.into(), Ordering::Relaxed);
                            break;
                        }
                    }
                    if difference.is_empty() {
                        if only.is_none() {
                            let _ = fs::remove_dir_all(dir.join(format!("{i}")));
                        }
                    } else {
                        let text = format!("{group} {i}: {:?}\n{difference}", case.commands);
                        different.lock().unwrap().push(text);
                    }
                }
            });
        }
    });

    let different = different.into_inner().unwrap();
    let good = good.into_inner();
    for d in different.iter().take(number("SHOW", 20)) {
        println!("{d}");
    }
    println!(
        "{group}: {n} cases, {good} succeed with C, {} differ, {} as they should. {}",
        different.len(),
        accepted.into_inner(),
        dir.display()
    );
    assert!(different.is_empty(), "{} cases differ", different.len());
    assert!(only.is_some() || good * 5 > n, "hardly any case works");
    let _ = fs::remove_dir_all(&dir);
}

pub fn find_program(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}
