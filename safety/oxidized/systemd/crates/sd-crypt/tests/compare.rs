//! The crate and libcryptsetup, given the same to do. Both have to say the same, set up the same tables, and understand what the
//! other one has written.
//!
//! These tests are ignored since they need `libcryptsetup.so.12` where `dlopen()` finds it, and most of them root in a virtual machine
//! with `dmsetup`, `cryptsetup`, `veritysetup` and `integritysetup`: docs/TESTING.md. Each side runs in a process of its own, which is this
//! program again.

#![cfg(not(cryptsetup_in_rust))]

use std::fmt::Write;
use std::process::{Command, Stdio};

mod with_library {
    use sd_shared::cryptsetup_util::*;
    include!("compare/steps.rs");
}

mod with_crate {
    use sd_crypt::*;
    include!("compare/steps.rs");
}

/// Output and messages of a command become part of what is compared.
fn shell(command: &str) {
    let out = Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    print!("{}", String::from_utf8_lossy(&out.stdout));
    print!("{}", String::from_utf8_lossy(&out.stderr));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Library,
    Crate,
}

const SIDES: [Side; 2] = [Side::Library, Side::Crate];

/// Not a test: the process that [`run()`] starts.
#[test]
#[ignore = "started by the others"]
fn child() {
    let Ok(steps) = std::env::var("STEPS") else {
        return;
    };
    sd_basic::log::log_setup();
    match std::env::var("SIDE").unwrap().as_str() {
        "Library" => with_library::run(&steps),
        _ => with_crate::run(&steps),
    }
}

/// What the steps print, and the messages that a program would show to its user.
fn run(side: Side, steps: &str) -> String {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--ignored", "--nocapture"])
        .env("STEPS", steps)
        .env("SIDE", format!("{side:?}"))
        .env(
            "SYSTEMD_LOG_LEVEL",
            std::env::var("LOG_LEVEL").unwrap_or("info".to_owned()),
        )
        .env("SYSTEMD_LOG_TARGET", "console-prefixed")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let mut text = String::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if !line.is_empty() && !line.starts_with("running ") && !line.starts_with("test ") {
            let _ = writeln!(text, "{line}");
        }
    }
    // The order between the two streams is lost, and with it to which step a message belongs.
    for line in String::from_utf8_lossy(&out.stderr).lines() {
        let _ = writeln!(text, "message: {line}");
    }
    if !out.status.success() {
        let _ = writeln!(text, "{}", out.status);
    }
    text
}

fn sh(command: &str) -> String {
    let out = Command::new("sh")
        .args(["-ec", command])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{command}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Counts what was compared, and collects what was different.
#[derive(Default)]
struct Tally {
    same: usize,
    different: Vec<String>,
    succeeded: usize,
}

impl Tally {
    fn compare(&mut self, what: &str, library: &str, ours: &str) {
        if library.lines().any(|l| l.starts_with("ok")) {
            self.succeeded += 1;
        }
        if library == ours {
            self.same += 1;
            return;
        }
        let mut text = format!("--- {what}\n");
        let (a, b): (Vec<&str>, Vec<&str>) = (library.lines().collect(), ours.lines().collect());
        for i in 0..a.len().max(b.len()) {
            let (a, b) = (a.get(i), b.get(i));
            if a == b {
                let _ = writeln!(text, "  {}", a.unwrap_or(&""));
            } else {
                for (prefix, line) in [("C", a), ("R", b)] {
                    if let Some(line) = line {
                        let _ = writeln!(text, "{prefix} {line}");
                    }
                }
            }
        }
        println!("{text}");
        self.different.push(text);
    }

    /// The same steps for both, with `prepare` run before each of them.
    fn steps(&mut self, what: &str, prepare: &str, steps: &str) {
        let out = SIDES.map(|side| {
            sh(prepare);
            run(side, steps)
        });
        self.compare(what, &out[0], &out[1]);
    }

    fn finish(self, name: &str) {
        println!(
            "{name}: {} compared, {} the same, in {} of them libcryptsetup succeeded with something",
            self.same + self.different.len(),
            self.same,
            self.succeeded
        );
        assert!(self.different.is_empty(), "{} differ", self.different.len());
    }
}

/// Root, and not on somebody's computer
fn in_vm() -> bool {
    // SAFETY: only asks for the user.
    let root = unsafe { libc::geteuid() } == 0;
    if !root || std::env::var("SYSTEMD_CRYPTSETUP_TEST_VM").is_err() {
        println!("not root in a virtual machine, nothing tested");
        return false;
    }
    true
}

/// What the kernel has, and what is in it
const STATE: &str = "sh udevadm settle; dmsetup table --showkeys v 2>&1; dmsetup info -c --noheadings -o uuid,readonly,suspended,open v 2>&1; \
     dmsetup status v 2>&1; blockdev --getra --getsz /dev/mapper/v 2>&1; sha256sum </dev/mapper/v; udevadm info -q property /dev/mapper/v | \
     grep -E '^DM_'";

fn loops(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .map(|n| sh(&format!("losetup --show -f {n}")))
        .collect()
}

fn directory() {
    sh("mkdir -p /run/compare; dmsetup remove_all --force 2>/dev/null || true");
    std::env::set_current_dir("/run/compare").unwrap();
}

#[test]
#[ignore = "wants root in a virtual machine"]
fn verity() {
    if !in_vm() {
        return;
    }
    directory();
    let mut t = Tally::default();
    sh("head -c 4M /dev/urandom > data; truncate -s 1M hash fec; truncate -s 1M small");
    let l = loops(&["data", "hash", "fec", "small"]);
    let [d, h, f, small] = [0, 1, 2, 3].map(|i| l[i].as_str());
    const UUID: &str = "0d318174-56b0-4d6e-a324-ac1e7e7d235d";
    let root = |options: &str| {
        sh(&format!(
            "veritysetup format {options} --uuid {UUID} {d} {h} | sed -n 's/^Root hash:[ \t]*//p'"
        ))
    };

    // Every flag that systemd-veritysetup has an option for, alone and with all that go with it
    let r = root("--salt aabb");
    let flags: [u32; 9] = [
        1,
        1 | 1 << 8,
        1 | 1 << 9,
        1 | 1 << 10,
        1 | 1 << 15,
        1 | 1 << 23,
        1 | 1 << 8 | 1 << 10 | 1 << 15,
        0,
        1 | 1 << 4,
    ];
    for flags in flags {
        t.steps(
            &format!("flags {flags:#x}"),
            "true",
            &format!(
                "init {h}\nload_verity 0 - 0 0\nset_data {d}\ninfo\nactive v\nactivate_key v hex:{r} {flags}\n{STATE}\nactive v\n\
                 key -1 -\nhas_signature\ndeactivate v 0\nactive v\nsh ls /dev/mapper"
            ),
        );
    }
    // What each of them has made is understood by the other one.
    for options in [
        "--salt -",
        "--hash sha512",
        "--hash sha1 --salt 00",
        "--data-block-size 1024 --hash-block-size 1024",
        "--data-block-size 4096 --hash-block-size 1024",
        "--format 0",
        "--data-blocks 100",
        "--data-blocks 1",
        "--hash-offset 8192",
    ] {
        let r = root(options);
        let offset = if options.contains("offset") { 8192 } else { 0 };
        t.steps(
            options,
            "true",
            &format!(
                "init_data {h} {d}\nload_verity {offset} - 0 0\ninfo\nactivate_key v hex:{r} 1\n{STATE}\ndrop\ninit_by_name v\ninfo\n\
                 has_signature\nkey -1 -\ndeactivate v 0"
            ),
        );
    }
    let r = root(&format!("--fec-device {f} --fec-roots 4"));
    for (fec, offset, roots) in [
        (f, 0, 4),
        (f, 0, 1),
        (f, 0, 99),
        (f, 4096, 2),
        ("/dev/nosuch", 0, 2),
    ] {
        t.steps(
            &format!("error correction {fec} {offset} {roots}"),
            "true",
            &format!(
                "init_data {h} {d}\nload_verity 0 {fec} {offset} {roots}\nactivate_key v hex:{r} 1\n{STATE}\ndrop\ninit_by_name v\ninfo\n\
                 deactivate v 0"
            ),
        );
    }
    // On files, for which both make loop devices
    let r = root("--salt aabb");
    t.steps(
        "files",
        "true",
        &format!(
            "init hash\nload_verity 0 - 0 0\nset_data data\ninfo\nactivate_key v hex:{r} 1\ninfo\nsh dmsetup status v; losetup -ln -O \
             BACK-FILE,AUTOCLEAR,LOG-SEC,RO | sort\ndrop\nsh losetup -ln -O BACK-FILE,AUTOCLEAR,LOG-SEC,RO | sort\ndeactivate_by_name v 0\n\
             sh losetup -ln -O BACK-FILE | sort"
        ),
    );
    // Without a superblock
    for (options, without) in [
        (
            "--no-superblock --hash sha512 --format 0 --data-block-size 1024 --hash-block-size 2048 --data-blocks 100 --hash-offset 4096",
            format!("4096 sha512 {d} hex:aabb 0 1024 2048 100 -"),
        ),
        (
            "--no-superblock",
            format!("0 - {d} hex:aabb 1 4096 4096 0 {UUID}"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 1 4096 4096 9999999 -"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 2 4096 4096 0 -"),
        ),
        (
            "--no-superblock",
            format!("0 foo {d} hex:aabb 1 4096 4096 0 -"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 1 4096 100 0 -"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 1 4096 1048576 0 -"),
        ),
        (
            "--no-superblock",
            format!("100 sha256 {d} hex:aabb 1 4096 4096 0 -"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 /dev/nosuch hex:aabb 1 4096 4096 0 -"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 1 4096 4096 0 nouuid"),
        ),
    ] {
        let r = root(&format!("{options} --salt aabb"));
        t.steps(
            &format!("without a superblock {without}"),
            "true",
            &format!(
                "init {h}\nverity_without_header {without}\ninfo\nactivate_key v hex:{r} 1\n{STATE}\ndeactivate v 0"
            ),
        );
    }
    // What goes wrong
    let r = root("--salt aabb");
    let wrong = r.replace(['a', '1'], "b");
    let open = |more: &str| {
        format!("init_data {h} {d}\nload_verity 0 - 0 0\n{more}\nsh dmsetup ls\ndeactivate v 0")
    };
    for (what, steps) in [
        ("wrong hash", open(&format!("activate_key v hex:{wrong} 1\n{STATE}"))),
        ("short hash", open("activate_key v hex:0011 1")),
        ("no name", open(&format!("activate_key - hex:{r} 1"))),
        ("no hash", open("activate_key v - 1")),
        ("twice", open(&format!("activate_key v hex:{r} 1\nactivate_key v hex:{r} 1"))),
        ("data in use", open(&format!("activate_key v hex:{r} 1\nactivate_key w hex:{r} 1\ndeactivate w 0"))),
        ("long name", open(&format!("activate_key {0} hex:{r} 1\nsh dmsetup info -c -o uuid --noheadings\ndeactivate {0} 0", "n".repeat(100)))),
        ("too long name", open(&format!("activate_key {} hex:{r} 1", "n".repeat(130)))),
        ("bad name", open(&format!("activate_key a/b hex:{r} 1"))),
        ("signature", open(&format!("activate_signed v hex:{r} nosignature 1\nhas_signature"))),
        ("no data", format!("init {h}\nload_verity 0 - 0 0\nactivate_key v hex:{r} 1\ndeactivate v 0")),
        ("small data", format!("init_data {h} {small}\nload_verity 0 - 0 0\nactivate_key v hex:{r} 1\ndeactivate v 0")),
        ("no superblock", format!("init {d}\nload_verity 0 - 0 0\ninfo\nkey -1 -\nactivate_key v hex:{r} 1")),
        ("odd offset", format!("init {h}\nload_verity 100 - 0 0")),
        ("offset behind the end", format!("init {h}\nload_verity 1048576 - 0 0")),
        ("no such device", "init /dev/nosuch\ninit /dev\ninit /dev/null\ninit_data /dev/nosuch /dev/null\ninit_by_name nosuch".to_owned()),
        ("no such data", format!("init_data {h} /dev/nosuch\ninit {h}\nset_data /dev/nosuch\nset_data /dev/null")),
        ("not loaded", format!("init {h}\ninfo\nhas_signature\nkey -1 -\nactivate_key v hex:{r} 1\nactivate_signed v hex:{r} x 1")),
        ("not active", format!("init {h}\ndeactivate v 0\ndeactivate v 1\ndeactivate v 2\ndeactivate_by_name v 0\nactive v\nactive a/b")),
    ] {
        t.steps(what, "true", &steps);
    }
    // Something else has it open.
    for flags in [0, 1, 2] {
        t.steps(
            &format!("deactivated while in use, flags {flags}"),
            "true",
            &format!(
                "init_data {h} {d}\nload_verity 0 - 0 0\nactivate_key v hex:{r} 1\nsh (sleep 8 </dev/mapper/v >/dev/null 2>&1 &) ; sleep 0.5\n\
                 deactivate v {flags}\nsh dmsetup info -c --noheadings -o name,open; dmsetup table\nsh sleep 9; dmsetup ls\ndeactivate v 0"
            ),
        );
    }
    // Damaged data
    sh(&format!(
        "cp data keep; printf x | dd of={d} bs=1 seek=1000000 conv=notrunc 2>/dev/null; sync"
    ));
    t.steps("damaged data", "true", &open(&format!("activate_key v hex:{r} 1\nsh dmsetup status v; cat /dev/mapper/v | wc -c; dmsetup status v")));
    sh(&format!(
        "dd if=keep of={d} bs=1M conv=notrunc 2>/dev/null; sync"
    ));

    // Made by each, opened by each
    for (blocks, salt) in [
        ("4096 4096", "hex:0011"),
        ("4096 4096", "-"),
        ("512 4096", "hex:00"),
        ("4096 512", "hex:ff"),
        ("4096 1000", "-"),
        ("1048576 4096", "-"),
    ] {
        t.steps(
            &format!("hashes for blocks of {blocks}, salt {salt}"),
            &format!("dd if=/dev/zero of={h} bs=1M count=1 2>/dev/null; sync"),
            &format!(
                "init {h}\nformat_verity {UUID} {d} {blocks} {salt}\ninfo\nkey -1 -\nsh sha256sum < {h}\ndrop"
            ),
        );
    }
    t.steps(
        "hashes that do not fit",
        "truncate -s 8192 tiny",
        &format!("init tiny\nformat_verity {UUID} {d} 512 512 -\nsh stat -c %s tiny\ninit {d}\nformat_verity {UUID} {d} 4096 4096 -\ninit {h}\nformat_verity nouuid {d} 4096 4096 -"),
    );
    t.finish("verity");
}

#[test]
#[ignore = "wants root in a virtual machine"]
fn integrity() {
    if !in_vm() {
        return;
    }
    directory();
    let mut t = Tally::default();
    sh("truncate -s 16M disk; head -c 32 /dev/zero | tr '\\0' k > key");
    let l = loops(&["disk"]);
    let d = l[0].as_str();
    let flags: [u32; 7] = [
        0,
        1,
        1 << 3,
        1 << 12,
        1 << 12 | 1 << 20,
        1 << 4,
        1 << 3 | 1 << 12,
    ];
    for (options, algorithm, key) in [
        ("--integrity crc32c", "crc32c", "-"),
        ("--integrity crc32", "crc32", "-"),
        ("--integrity xxhash64", "xxhash64", "-"),
        ("--integrity sha1", "sha1", "-"),
        ("--integrity sha256 --sector-size 4096", "sha256", "-"),
        (
            "--integrity hmac-sha256 --integrity-key-file key --integrity-key-size 32",
            "hmac(sha256)",
            "@key",
        ),
    ] {
        sh(&format!("integritysetup -q format {options} {d}"));
        for flags in flags {
            for (watermark, time) in [(0, 0), (30, 500)] {
                t.steps(
                    &format!("{algorithm}, flags {flags:#x}, {watermark} {time}"),
                    "true",
                    &format!(
                        "init {d}\nload_integrity {watermark} {time} {algorithm}\ninfo\nactivate_key v {key} {flags}\n{STATE}\ndrop\n\
                         init_by_name v\ninfo\ndeactivate v 0"
                    ),
                );
            }
        }
        // Written by one, read by the other
        for (a, b) in [(SIDES[0], SIDES[1]), (SIDES[1], SIDES[0])] {
            let with = |command: &str| {
                format!(
                    "init {d}\nload_integrity 0 0 {algorithm}\nactivate_key v {key} 0\nsh {command}\ndeactivate v 0"
                )
            };
            run(
                a,
                &with(
                    "head -c 1M /dev/urandom | tee random | dd of=/dev/mapper/v bs=64k iflag=fullblock 2>/dev/null; sync",
                ),
            );
            let read = run(
                b,
                &with("head -c 1M /dev/mapper/v | cmp - random && echo the same"),
            );
            assert!(read.contains("\nthe same"), "{read}");
        }
    }
    sh(&format!("integritysetup -q format --integrity crc32c {d}"));
    let open = |algorithm: &str, more: &str| {
        format!(
            "init {d}\nload_integrity 0 0 {algorithm}\n{more}\nsh dmsetup table\ndeactivate v 0"
        )
    };
    for (what, steps) in [
        ("another algorithm", open("sha256", "activate_key v - 0")),
        ("no such algorithm", open("foo", "activate_key v - 0")),
        ("a key for none", open("crc32c", "activate_key v 0123 0")),
        ("no key", open("hmac(sha256)", "activate_key v - 0")),
        ("no name", open("crc32c", "activate_key - - 0")),
        (
            "twice",
            open(
                "crc32c",
                "activate_key v - 0\nactivate_key v - 0\nactivate_key w - 0\nkey -1 -",
            ),
        ),
    ] {
        t.steps(what, "true", &steps);
    }
    sh(&format!(
        "dd if=/dev/zero of={d} bs=4096 count=1 2>/dev/null; sync"
    ));
    t.steps(
        "no superblock",
        "true",
        &open("crc32c", "activate_key v - 0"),
    );
    // Superblocks with one byte changed: both refuse the same ones, and the kernel is the judge of the others.
    sh(&format!(
        "integritysetup -q format --integrity crc32c {d}; head -c 4096 {d} > good"
    ));
    for (at, values) in [
        (0, [0, 73]),
        (8, [0, 8]),
        (10, [0, 255]),
        (12, [0, 255]),
        (17, [1, 0]),
        (24, [2, 255]),
        (28, [3, 23]),
        (28, [22, 255]),
    ] {
        for v in values {
            t.steps(
                &format!("byte {at} is {v}"),
                &format!("dd if=good of={d} conv=notrunc 2>/dev/null; printf '\\{v:o}' | dd of={d} bs=1 seek={at} conv=notrunc 2>/dev/null; sync"),
                &open("crc32c", &format!("activate_key v - 0\n{STATE}")),
            );
        }
    }
    t.finish("integrity");
}
