//! For ../compare.rs: runs steps on both sides and compares what they say.

use std::fmt::Write;
use std::process::{Command, Stdio};

/// Output and messages of a command become part of what is compared.
pub fn shell(command: &str) {
    let out = Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    print!("{}", String::from_utf8_lossy(&out.stdout));
    print!("{}", String::from_utf8_lossy(&out.stderr));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Library,
    Crate,
}

pub const SIDES: [Side; 2] = [Side::Library, Side::Crate];

/// What the steps print, and the messages that a program would show to its user.
pub fn run(side: Side, steps: &str) -> String {
    // A header can ask for work without an end.
    let out = Command::new("timeout")
        .arg("240")
        .arg(std::env::current_exe().unwrap())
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

pub fn sh(command: &str) -> String {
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

/// Whether a case is one of those that somebody wants, by a regular expression in `$COMPARE_ONLY`.
pub fn is_wanted(what: &str) -> bool {
    let Ok(only) = std::env::var("COMPARE_ONLY") else {
        return true;
    };
    sh(&format!("printf %s '{what}' | grep -cE '{only}' || true")) != "0"
}

/// Both name a temporary device after their process.
fn without_pid(text: &str) -> String {
    const NAME: &str = "temporary-cryptsetup-";
    let mut parts = text.split(NAME);
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        out.push_str(NAME);
        out.push_str(part.trim_start_matches(|c: char| c.is_ascii_digit()));
    }
    out
}

/// Counts what was compared, and collects what was different.
#[derive(Default)]
pub struct Tally {
    same: usize,
    different: Vec<String>,
    succeeded: usize,
    /// All that libcryptsetup has said. The crate may have a text of its messages only from here, see its comment.
    said: std::collections::BTreeSet<String>,
}

impl Tally {
    pub fn compare(&mut self, what: &str, library: &str, ours: &str) {
        let (library, ours) = (&without_pid(library), &without_pid(ours));
        if library.lines().any(|l| l.starts_with("ok")) {
            self.succeeded += 1;
        }
        let messages = library.lines().filter_map(|l| l.strip_prefix("message: "));
        self.said.extend(messages.map(str::to_owned));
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

    /// The same steps for both, with `prepare` run before each of them. Returns what we have said.
    pub fn steps(&mut self, what: &str, prepare: &str, steps: &str) -> String {
        if !is_wanted(what) {
            return String::new();
        }
        let out = SIDES.map(|side| {
            sh(prepare);
            run(side, steps)
        });
        self.compare(what, &out[0], &out[1]);
        let [_, ours] = out;
        ours
    }

    pub fn count(&self) -> usize {
        self.same + self.different.len()
    }

    pub fn finish(self, name: &str) {
        println!(
            "{name}: {} compared, {} the same, in {} of them libcryptsetup succeeded with something",
            self.count(),
            self.same,
            self.succeeded
        );
        for message in &self.said {
            println!("said by C: {message}");
        }
        assert!(self.count() > 0, "nothing was compared");
        assert!(self.different.is_empty(), "{} differ", self.different.len());
    }
}

/// Root, and not on somebody's computer. A comparison that was asked for and cannot be made is no success.
pub fn need_vm() {
    // SAFETY: only asks for the user.
    let root = unsafe { libc::geteuid() } == 0;
    assert!(
        root && std::env::var("SYSTEMD_CRYPTSETUP_TEST_VM").is_ok(),
        "wants root in a virtual machine, see docs/TESTING.md"
    );
}

/// A directory of `$CRYPTSETUP_IMAGES`
pub fn images(name: &str) -> String {
    let dir = std::env::var("CRYPTSETUP_IMAGES").expect("$CRYPTSETUP_IMAGES, see docs/TESTING.md");
    format!("{dir}/{name}")
}

/// What the kernel has, and what is in it
pub const STATE: &str = "sh udevadm settle; dmsetup table --showkeys v 2>&1; dmsetup info -c --noheadings -o uuid,readonly,suspended,open v 2>&1; \
     dmsetup status v 2>&1; blockdev --getra --getsz /dev/mapper/v 2>&1; sha256sum </dev/mapper/v; udevadm info -q property /dev/mapper/v | \
     grep -E '^DM_'";

#[allow(dead_code, reason = "the tests of sd-luks have this file, too")]
pub fn loops(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .map(|n| sh(&format!("losetup --show -f {n}")))
        .collect()
}

pub fn directory() {
    sh("mkdir -p /run/compare; dmsetup remove_all --force 2>/dev/null || true");
    std::env::set_current_dir("/run/compare").unwrap();
}
