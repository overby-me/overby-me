//! libseccomp's own tests, whose programs run once with libseccomp and once with ours in its place (`examples/seccomp_for_tests.rs`).
//! The `.tests` files next to them say which system calls each filter has to treat how. `unit-tests/tests-of-libraries.nix` builds them.
//!
//! libseccomp is under version 2.1 of the LGPL only: run its tests and read these files, but not the sources.

#![cfg(target_arch = "x86_64")]

use sd_basic::syscall_list::{SCMP_ARCH_X86_64, seccomp_syscall_resolve_name_arch};
use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Names in the files, tokens of the kernel, whether they are little endian.
const ARCHITECTURES: [(&str, u32, bool); 23] = [
    ("x86", 0x4000_0003, true),
    ("x86_64", SCMP_ARCH_X86_64, true),
    ("x32", 0x4000_003e, true),
    ("arm", 0x4000_0028, true),
    ("aarch64", 0xc000_00b7, true),
    ("loongarch64", 0xc000_0102, true),
    ("mipsel", 0x4000_0008, true),
    ("mipsel64", 0xc000_0008, true),
    ("mipsel64n32", 0xe000_0008, true),
    ("ppc64le", 0xc000_0015, true),
    ("riscv64", 0xc000_00f3, true),
    ("sh", 0x4000_002a, true),
    ("sheb", 0x0000_002a, false),
    ("m68k", 0x0000_0004, false),
    ("mips", 0x0000_0008, false),
    ("mips64", 0x8000_0008, false),
    ("mips64n32", 0xa000_0008, false),
    ("parisc", 0x0000_000f, false),
    ("parisc64", 0x8000_000f, false),
    ("ppc", 0x0000_0014, false),
    ("ppc64", 0x8000_0015, false),
    ("s390", 0x0000_0016, false),
    ("s390x", 0x8000_0016, false),
];

/// Bit that all system calls of x32 have.
const X32: u32 = 0x4000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Library {
    C,
    Ours,
}

/// What does not apply to ours: for each kind how many cases, and what they want that we do not have, because systemd does not call it.
/// The other byte order is that of machines that this one makes no filters for.
const NOT_OURS: [(&str, usize, &str); 17] = [
    ("basic", 3, "seccomp_api_get"),
    ("basic", 1, "seccomp_attr_get"),
    ("basic", 2, "seccomp_export_pfc"),
    ("basic", 1, "seccomp_syscall_resolve_name_rewrite"),
    ("basic", 1, "seccomp_version"),
    ("basic", 1, "SCMP_FLTATR_API_SYSRAWRC"),
    ("bpf-sim", 3, "SCMP_FLTATR_API_TSKIP"),
    ("bpf-sim", 288, "the other byte order"),
    ("bpf-sim", 26, "seccomp_merge"),
    ("bpf-sim", 13, "seccomp_precompute"),
    ("bpf-sim", 25, "seccomp_transaction_reject"),
    ("bpf-sim", 4, "seccomp_transaction_start"),
    ("bpf-sim", 24, "m68k"),
    ("bpf-sim", 72, "sh"),
    ("bpf-sim", 24, "sheb"),
    ("live", 2, "SCMP_FLTATR_CTL_TSYNC"),
    ("live", 1, "seccomp_notify_fd"),
];

/// How many cases there were of a kind, and those that failed or do not apply
#[derive(Default)]
struct Count {
    passed: usize,
    failed: Vec<String>,
    /// By the reason
    skipped: BTreeMap<String, Vec<String>>,
}

impl Count {
    fn check(&mut self, what: String, expected: &str, got: &str) {
        if expected == got {
            self.passed += 1;
        } else {
            self.failed
                .push(format!("{what}: expected {expected}, got {got}"));
        }
    }

    fn total(&self) -> usize {
        let skipped: usize = self.skipped.values().map(Vec::len).sum();
        self.passed + self.failed.len() + skipped
    }
}

fn number(s: &str) -> u64 {
    let (negative, s) = s.strip_prefix('-').map_or((false, s), |s| (true, s));
    let n = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => s.parse(),
    };
    let n = n.unwrap_or_else(|e| panic!("{s}: {e}"));
    if negative { n.wrapping_neg() } else { n }
}

/// `1`, `0x1`, `1-5`, or `N` for whatever it is, which the simulator takes for 0.
fn values(s: &str) -> Vec<u64> {
    if s == "N" {
        return vec![0];
    }
    match s.split_once('-') {
        Some((from, to)) if !from.is_empty() => (number(from)..=number(to)).collect(),
        _ => vec![number(s)],
    }
}

/// Which architectures a line is for. Without `+` it is about the one that we run on.
fn architectures(s: &str) -> Vec<&'static str> {
    let mut found = Vec::new();
    for part in s.split(',') {
        let (sign, name) = match part.as_bytes()[0] {
            sign @ (b'+' | b'-') => (sign, &part[1..]),
            _ => (b' ', part),
        };
        let matching = ARCHITECTURES
            .iter()
            .filter(|(n, token, little)| match name {
                "all" => true,
                "all_64" => token & 0x8000_0000 != 0,
                "all_le" => *little,
                "all_be" => !little,
                _ => *n == name,
            })
            .map(|a| a.0)
            .collect::<Vec<_>>();
        assert!(!matching.is_empty(), "unknown architecture {name}");
        match sign {
            b'-' => found.retain(|n| !matching.contains(n)),
            b'+' => found.extend(matching),
            _ => found.extend(matching.into_iter().filter(|n| *n == "x86_64")),
        }
    }
    found
}

fn action(k: u32) -> String {
    match (k & 0xffff_0000, k & 0xffff) {
        (0x8000_0000, _) => "KILL_PROCESS".into(),
        (0, _) => "KILL".into(),
        (0x0003_0000, _) => "TRAP".into(),
        (0x0005_0000, e) => format!("ERRNO({e})"),
        (0x7ff0_0000, n) => format!("TRACE({n})"),
        (0x7ffc_0000, _) => "LOG".into(),
        (0x7fff_0000, _) => "ALLOW".into(),
        _ => format!("{k:#x}"),
    }
}

/// What the kernel does with the program. Whoever has the other byte order gets programs in it.
fn simulate(program: &[u8], number: u32, token: u32, arguments: [u64; 6]) -> String {
    let little = ARCHITECTURES.iter().any(|a| a.1 == token && a.2);
    let bytes = |v: u32| {
        if little {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    };
    let word = |b: &[u8]| {
        let v = u32::from_be_bytes(b.try_into().unwrap());
        if little { v.swap_bytes() } else { v }
    };
    let mut data = bytes(number).to_vec();
    data.extend(bytes(token));
    data.extend([0; 8]);
    for a in arguments {
        let (low, high) = (a as u32, (a >> 32) as u32);
        let halves = if little { [low, high] } else { [high, low] };
        data.extend(halves.into_iter().flat_map(bytes));
    }
    let program = program.as_chunks::<8>().0;
    let (mut pc, mut a) = (0usize, 0u32);
    loop {
        let Some(i) = program.get(pc) else {
            return "the end of the program".into();
        };
        let code = if little { i[0] } else { i[1] };
        let (jt, jf, k) = (i[2], i[3], word(&i[4..]));
        pc += 1;
        let taken = match code {
            // ld [k], and k, ja, ret
            0x20 => {
                let Some(w) = data.get(k as usize..k as usize + 4) else {
                    return format!("loads from {k}");
                };
                a = word(w);
                continue;
            }
            0x54 => {
                a &= k;
                continue;
            }
            0x05 => {
                pc += k as usize;
                continue;
            }
            0x06 => return action(k),
            0x15 => a == k,
            0x25 => a > k,
            0x35 => a >= k,
            _ => return format!("unknown instruction {code:#x}"),
        };
        pc += usize::from(if taken { jt } else { jf });
    }
}

struct Tests {
    directory: PathBuf,
    /// Has ours by the name of theirs.
    ours: PathBuf,
    not_there: PathBuf,
}

impl Tests {
    fn run(&self, library: Library, name: &str, arguments: &[&str]) -> Output {
        let mut c = Command::new(self.directory.join("tests").join(name));
        c.args(arguments)
            .current_dir(self.directory.join("tests"))
            .stdin(Stdio::null());
        if library == Library::Ours {
            // The programs have the directory of theirs in their RUNPATH, which comes second.
            c.env("LD_LIBRARY_PATH", &self.ours)
                .env("SECCOMP_NOT_THERE", &self.not_there);
        }
        let _ = std::fs::remove_file(&self.not_there);
        c.output().unwrap()
    }

    /// What the program wanted that we do not have
    fn missing(&self) -> Option<String> {
        let s = std::fs::read_to_string(&self.not_there).ok()?;
        Some(s.lines().next()?.split_once(' ')?.1.to_string())
    }
}

/// These load the filter into the kernel. Each program gets the action that it has to end by, and says so in its status.
fn live(tests: &Tests, library: Library, fields: &[&str], count: &mut Count) {
    let (name, expected) = (fields[0], fields[2]);
    let out = tests.run(library, name, &[expected]);
    let what = format!("{name} {expected}");
    if library == Library::Ours
        && let Some(reason) = tests.missing()
    {
        count.skipped.entry(reason).or_default().push(what);
        return;
    }
    let status = match expected {
        "KILL" | "KILL_PROCESS" => 128 + libc::SIGSYS,
        "ALLOW" => 160,
        "TRAP" => 161,
        "ERRNO" => 163,
        _ => panic!("{expected}"),
    };
    let got = out
        .status
        .signal()
        .map_or(out.status.code(), |s| Some(128 + s));
    count.check(what, &status.to_string(), &got.unwrap_or(-1).to_string());
}

fn simulated(
    tests: &Tests,
    library: Library,
    fields: &[&str],
    programs: &mut BTreeMap<String, Result<Vec<u8>, String>>,
    count: &mut Count,
) {
    let [name, archs, syscall, arguments @ .., expected] = fields else {
        panic!("{fields:?}")
    };
    let program = programs.entry(name.to_string()).or_insert_with(|| {
        let out = tests.run(library, name, &["-b"]);
        match tests.missing() {
            Some(reason) if library == Library::Ours => Err(reason),
            _ if out.status.success() => Ok(out.stdout),
            _ => {
                count.failed.push(format!("{name}: {}", out.status));
                Err("the program failed".into())
            }
        }
    });
    let mut cases: Vec<Vec<u64>> = vec![Vec::new()];
    for a in arguments {
        cases = cases
            .iter()
            .flat_map(|c| values(a).into_iter().map(|v| [&c[..], &[v]].concat()))
            .collect();
    }
    for arch in architectures(archs) {
        let token = ARCHITECTURES.iter().find(|a| a.0 == arch).unwrap().1;
        let unknown = seccomp_syscall_resolve_name_arch(token, "read").is_none();
        let by_name = syscall.starts_with(|c: char| c.is_ascii_alphabetic());
        let numbers: Vec<u32> = if by_name && !unknown {
            let resolve = |name| seccomp_syscall_resolve_name_arch(token, name);
            match resolve(syscall) {
                // These are calls of one system call, whose first argument is in the line.
                Some(-199..=-100) => vec![resolve("socketcall").unwrap() as u32],
                Some(-299..=-200) => vec![resolve("ipc").unwrap() as u32],
                Some(n) => vec![n as u32],
                None => panic!("{arch} {syscall}"),
            }
        } else if unknown && (by_name || library == Library::Ours) {
            let what = format!("{name} {arch} {syscall}");
            let skipped = count.skipped.entry(arch.into());
            let n = if by_name { 1 } else { values(syscall).len() };
            skipped
                .or_default()
                .extend(std::iter::repeat_n(what, n * cases.len()));
            continue;
        } else {
            values(syscall).into_iter().map(|n| n as u32).collect()
        };
        for number in numbers {
            for case in &cases {
                let what = format!("{name} {arch} {syscall}={} {case:x?}", number as i32);
                match program {
                    Err(reason) => count.skipped.entry(reason.clone()).or_default().push(what),
                    Ok(program) => {
                        let (token, number) = if arch == "x32" {
                            (SCMP_ARCH_X86_64, number | X32)
                        } else {
                            (token, number)
                        };
                        let mut arguments = [0; 6];
                        arguments[..case.len()].copy_from_slice(case);
                        let got = simulate(program, number, token, arguments);
                        count.check(what, expected, &got);
                    }
                }
            }
        }
    }
}

/// Runs everything that `$LIBSECCOMP_TESTS` has, but not what looks for mistakes with the memory in C.
fn run(tests: &Tests, library: Library, kinds: &[&str]) -> BTreeMap<&'static str, Count> {
    let mut counts: BTreeMap<&'static str, Count> = BTreeMap::new();
    let mut files: Vec<_> = std::fs::read_dir(tests.directory.join("tests"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "tests"))
        .collect();
    files.sort();
    for file in &files {
        let mut programs = BTreeMap::new();
        let mut kind = "";
        for line in std::fs::read_to_string(file).unwrap().lines() {
            if let Some(k) = line.strip_prefix("test type: ") {
                kind = match k.trim() {
                    "basic" => "basic",
                    "bpf-sim" => "bpf-sim",
                    "live" => "live",
                    // The first has no expected results, the second looks for mistakes with memory.
                    "bpf-sim-fuzz" | "bpf-valgrind" => "",
                    _ => panic!("{k}"),
                };
                continue;
            }
            let fields: Vec<_> = line.split_whitespace().collect();
            if !kinds.contains(&kind) || fields.is_empty() || line.starts_with('#') {
                continue;
            }
            let count = counts.entry(kind).or_default();
            match kind {
                "bpf-sim" => simulated(tests, library, &fields, &mut programs, count),
                "live" => live(tests, library, &fields, count),
                _ => {
                    let out = tests.run(library, fields[0], &[]);
                    match tests.missing() {
                        Some(reason) if library == Library::Ours => {
                            let skipped = count.skipped.entry(reason).or_default();
                            skipped.push(fields[0].to_string());
                        }
                        _ => count.check(
                            fields[0].to_string(),
                            "0",
                            &format!("{}", out.status.code().unwrap_or(-1)),
                        ),
                    }
                }
            }
        }
    }
    counts
}

fn tests_directory() -> PathBuf {
    std::env::var_os("LIBSECCOMP_TESTS")
        .map(PathBuf::from)
        .expect("$LIBSECCOMP_TESTS")
}

fn open_libseccomp() -> sd_basic::dlfcn_util::Library {
    let path = tests_directory().join("lib/libseccomp.so.2");
    sd_basic::dlfcn_util::Library::open(path.to_str().unwrap()).unwrap()
}

fn symbol(library: &sd_basic::dlfcn_util::Library, name: &str) -> *mut libc::c_void {
    library.symbol(name, libc::LOG_ERR).unwrap()
}

fn setup() -> Tests {
    let directory = tests_directory();
    let library = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|d| d.join("examples/libseccomp_for_tests.so"))
        .find(|p| p.exists())
        .expect("build the examples first");
    let ours = Path::new(env!("CARGO_TARGET_TMPDIR")).join("libseccomp");
    let _ = std::fs::remove_dir_all(&ours);
    std::fs::create_dir_all(&ours).unwrap();
    std::os::unix::fs::symlink(library, ours.join("libseccomp.so.2")).unwrap();
    let not_there = ours.join("not-there");
    Tests {
        directory,
        ours,
        not_there,
    }
}

/// libseccomp has to pass all of them, or else we misunderstand them, and ours what applies.
fn check(kinds: &[&str], numbers: &[(&str, usize)]) {
    let tests = setup();
    for library in [Library::C, Library::Ours] {
        let counts = run(&tests, library, kinds);
        for (kind, c) in &counts {
            println!(
                "{library:?}, {kind}: {} of {} pass, {} fail",
                c.passed,
                c.total(),
                c.failed.len()
            );
            for f in &c.failed {
                println!("  {f}");
            }
            let skipped: BTreeMap<_, _> = c
                .skipped
                .iter()
                .map(|(reason, cases)| (reason.as_str(), cases.len()))
                .collect();
            if library == Library::Ours {
                let expected: BTreeMap<_, _> = NOT_OURS
                    .iter()
                    .filter(|n| n.0 == *kind)
                    .map(|n| (n.2, n.1))
                    .collect();
                assert_eq!(skipped, expected, "{kind}");
            }
            assert!(c.failed.is_empty());
        }
        let totals: Vec<_> = counts.iter().map(|(kind, c)| (*kind, c.total())).collect();
        assert_eq!(totals, numbers);
    }
}

#[test]
#[ignore = "needs $LIBSECCOMP_TESTS"]
fn tests_of_libseccomp() {
    check(&["basic", "bpf-sim"], &[("basic", 10), ("bpf-sim", 7838)]);
}

/// Some of these programs have to die by a signal, which others would take notice of.
#[test]
#[ignore = "needs $LIBSECCOMP_TESTS, in a virtual machine"]
fn tests_of_libseccomp_that_load_filters() {
    check(&["live"], &[("live", 11)]);
}

/// All system calls on all architectures. What is different the kernel has, and this version of libseccomp does not know.
#[test]
#[ignore = "needs $LIBSECCOMP_TESTS"]
fn same_numbers_as_libseccomp() {
    let library = open_libseccomp();
    // SAFETY: this is its type.
    let resolve = unsafe {
        std::mem::transmute::<
            *mut libc::c_void,
            unsafe extern "C" fn(u32, *const libc::c_char) -> i32,
        >(symbol(&library, "seccomp_syscall_resolve_name_arch"))
    };
    let (mut same, mut different) = (0, Vec::new());
    for line in include_str!("../src/syscall_list.txt").lines().skip(1) {
        let name = line.split(' ').next().unwrap();
        for (arch, token, _) in ARCHITECTURES {
            let Some(ours) = seccomp_syscall_resolve_name_arch(token, name) else {
                continue;
            };
            let name = std::ffi::CString::new(name).unwrap();
            // SAFETY: it is a string.
            let theirs = unsafe { resolve(token, name.as_ptr()) };
            if ours == theirs {
                same += 1;
            } else {
                different.push(format!("{} {arch}", name.to_str().unwrap()));
            }
        }
    }
    println!("{same} numbers are the same");
    different.retain(|d| !d.starts_with("fchroot "));
    assert_eq!(
        different,
        ["memfd_secret loongarch64", "sync_file_range2 arm"]
    );
}

/// The same rules for libseccomp itself and for ours: which are refused, and what happens to calls.
#[test]
#[ignore = "needs $LIBSECCOMP_TESTS"]
fn same_filters_as_libseccomp() {
    use sd_basic::seccomp_bpf::{Compare, Condition, SeccompFilter, scmp_act_errno};
    type Context = *mut libc::c_void;
    type AddRule = unsafe extern "C" fn(Context, u32, i32, u32, *const [u64; 3]) -> i32;

    fn holds((argument, compare): &Condition, call: &[u64; 6]) -> bool {
        let v = call[*argument];
        match *compare {
            Compare::Ne(w) => v != w,
            Compare::Lt(w) => v < w,
            Compare::Le(w) => v <= w,
            Compare::Eq(w) => v == w,
            Compare::Ge(w) => v >= w,
            Compare::Gt(w) => v > w,
            Compare::MaskedEq(mask, w) => v & mask == w & mask,
        }
    }

    let library = open_libseccomp();
    let symbol = |name| symbol(&library, name);
    // SAFETY: these are their types.
    let (init, release, add, export) = unsafe {
        (
            std::mem::transmute::<*mut libc::c_void, unsafe extern "C" fn(u32) -> Context>(symbol(
                "seccomp_init",
            )),
            std::mem::transmute::<*mut libc::c_void, unsafe extern "C" fn(Context)>(symbol(
                "seccomp_release",
            )),
            std::mem::transmute::<*mut libc::c_void, AddRule>(symbol(
                "seccomp_rule_add_exact_array",
            )),
            std::mem::transmute::<
                *mut libc::c_void,
                unsafe extern "C" fn(Context, *mut u8, *mut usize) -> i32,
            >(symbol("seccomp_export_bpf_mem")),
        )
    };

    let number =
        |name: &str, default: u64| std::env::var(name).map_or(default, |v| v.parse().unwrap());
    let mut seed = number("SEED", 1);
    let mut random = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    const VALUES: [u64; 8] = [0, 1, 2, 3, 0xffff_ffff, 1 << 32, (1 << 32) + 1, 3 << 32];
    let rounds = number("N", 5_000);
    let (mut refused, mut forgotten, mut differences) = (0, 0, 0);
    let (mut only_theirs, mut masks) = (0, 0);
    for round in 0..rounds {
        // libseccomp looks at the halves of a number one after the other, and has an order for each. Ours is the same for whole numbers
        // of 32 bits. It only matters for rules with different actions.
        let (actions, values, max_rules) = if round % 2 == 0 { (1, 8, 6) } else { (3, 5, 2) };
        // SAFETY: the number is an action.
        let ctx = unsafe { init(0x7fff_0000) };
        let mut ours = SeccompFilter::new(0x7fff_0000, 0);
        ours.add_arch(SCMP_ARCH_X86_64);
        let mut text = String::new();
        let mut wrong = false;
        let mut comparable = true;
        let mut rules = Vec::new();
        for _ in 0..=random(max_rules) {
            let act = scmp_act_errno(1 + random(actions) as i32);
            let mut conditions = Vec::new();
            let mut raw = Vec::new();
            for argument in 0..3 {
                if random(2) == 0 {
                    continue;
                }
                let (a, b) = (
                    VALUES[random(values) as usize],
                    VALUES[random(values) as usize],
                );
                let op = 1 + random(7);
                let compare = match op {
                    1 => Compare::Ne(a),
                    2 => Compare::Lt(a),
                    3 => Compare::Le(a),
                    4 => Compare::Eq(a),
                    5 => Compare::Ge(a),
                    6 => Compare::Gt(a),
                    _ => Compare::MaskedEq(a, b),
                };
                conditions.push((argument as usize, compare));
                raw.push([argument | op << 32, a, b]);
            }
            // SAFETY: there are as many conditions as it says.
            let r = unsafe { add(ctx, act, 0, raw.len() as u32, raw.as_ptr()) };
            let o = ours.rule_add_exact(act, 0, &conditions);
            let o = o.map_or_else(|e| -(e as i32), |()| 0);
            refused += u64::from(r != 0);
            text += &format!("  {} {conditions:x?}: {r} {o}\n", act & 0xffff);
            if r == -libc::EEXIST && o == 0 {
                // It compares halves of numbers, and refuses more than what we would have no place for either.
                only_theirs += 1;
                rules.push((act, conditions));
                comparable = false;
                break;
            }
            wrong |= r != o;
            if r != o {
                break;
            }
            if r == 0 {
                rules.push((act, conditions));
            }
        }
        let mut program = vec![0u8; 1 << 16];
        let mut size = program.len();
        // SAFETY: that is how much room there is.
        assert_eq!(
            unsafe { export(ctx, program.as_mut_ptr(), &raw mut size) },
            0
        );
        // SAFETY: nobody uses it again.
        unsafe { release(ctx) };
        program.truncate(size);
        let ours: Vec<u8> = ours
            .compile()
            .iter()
            .flat_map(|i| {
                let ([a, b], [c, d, e, f]) = (i.code.to_ne_bytes(), i.k.to_ne_bytes());
                [a, b, i.jt, i.jf, c, d, e, f]
            })
            .collect();
        if !wrong {
            'calls: for a in VALUES.into_iter().take(values as usize) {
                for b in VALUES.into_iter().take(values as usize) {
                    for c in VALUES.into_iter().take(values as usize) {
                        let call = [a, b, c, 0, 0, 0];
                        let run = |p| simulate(p, 0, SCMP_ARCH_X86_64, call);
                        let (theirs, ours) = (run(&program), run(&ours));
                        let mut possible: Vec<_> = rules
                            .iter()
                            .filter(|(_, c)| c.iter().all(|c| holds(c, &call)))
                            .map(|(a, _)| action(*a))
                            .collect();
                        if possible.is_empty() {
                            possible.push("ALLOW".into());
                        }
                        assert!(possible.contains(&ours), "{text}{call:x?}: {ours}");
                        if !comparable {
                            continue;
                        }
                        // With some rules it forgets others, which its manual page does not allow.
                        if !possible.contains(&theirs) {
                            forgotten += 1;
                            break 'calls;
                        }
                        let masked = |(_, c): &(u32, Vec<Condition>)| {
                            c.iter().any(
                                |(_, c)| matches!(c, Compare::MaskedEq(m, _) if *m != u64::MAX),
                            )
                        };
                        if theirs != ours && rules.iter().any(masked) {
                            masks += 1;
                            break 'calls;
                        }
                        if theirs != ours {
                            wrong = true;
                            text += &format!("  {a:x} {b:x} {c:x}: {theirs}, ours {ours}\n");
                            break 'calls;
                        }
                    }
                }
            }
        }
        if wrong {
            differences += 1;
            if differences <= 10 {
                println!("round {round}\n{text}");
            }
        }
    }
    println!(
        "{rounds} filters, {refused} rules refused, {only_theirs} of them only by libseccomp, {forgotten} filters \
         where it forgets a rule, {masks} with masks have another order, {differences} differ"
    );
    assert_eq!(differences, 0);
}
