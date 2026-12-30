//! Our systemd-update-helper and upstream's script, `$UPDATE_HELPER_REFERENCE`, with a stand-in for systemctl that writes down how it was
//! called: `cargo test -p systemd-update-helper --test compare -- --ignored --nocapture`, with bash, coreutils and sed in `$PATH`. Whether the
//! system is booted with systemd decides what both do, so run it in a sandbox with and without /run/systemd/system.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const VERBS: [&str; 18] = [
    "install-system-units",
    "install-user-units",
    "remove-system-units",
    "remove-user-units",
    "mark-restart-system-units",
    "mark-reload-system-units",
    "mark-restart-user-units",
    "mark-reload-user-units",
    "system-reload-restart",
    "system-reload",
    "system-restart",
    "user-reload-restart",
    "user-reload",
    "user-restart",
    "user-reexec",
    "system-reexec",
    "help",
    "",
];

const UNITS: [&[&str]; 5] = [
    &[],
    &["a.service"],
    &["a.service", "b with space.socket", "*.timer"],
    &["-x.service", ""],
    &[""],
];

const USERS: [&str; 4] = [
    "",
    "  user@1000.service loaded active running User Manager for UID 1000\n",
    "user@0.service loaded active running x\nuser@1000.service loaded y\nuser@.service z\n\n",
    "nothing\n",
];

fn find(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap()
}

struct Situation<'a> {
    verb: &'a str,
    units: &'a [&'a str],
    users: &'a str,
    /// What the call of systemctl with this word returns
    fails: Option<&'a str>,
}

/// The status, both outputs and all calls. Some of these are made at the same time, so they are sorted.
fn run(
    program: &[&Path],
    dir: &Path,
    s: &Situation<'_>,
) -> (Option<i32>, String, String, Vec<String>) {
    let log = dir.join("log");
    let _ = fs::remove_file(&log);
    let mut args = vec![s.verb];
    args.extend(s.units);
    if s.verb.is_empty() && s.units.is_empty() {
        args.clear();
    }
    let path = std::env::var("PATH").unwrap();
    let output = Command::new(program[0])
        .args(&program[1..])
        .args(args)
        .env("PATH", format!("{}:{path}", dir.display()))
        .env("LOG", &log)
        .env("USERS", s.users)
        .env("FAILS", s.fails.unwrap_or("no such word"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let mut calls: Vec<String> = fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    calls.sort();
    let text = |s: &[u8]| String::from_utf8_lossy(s).into_owned();
    // The shell says in which line.
    let stderr = text(&output.stderr);
    let stderr = stderr
        .split_once("1: parameter")
        .map_or("", |(_, rest)| rest)
        .to_owned();
    (output.status.code(), text(&output.stdout), stderr, calls)
}

#[test]
#[ignore = "needs $UPDATE_HELPER_REFERENCE"]
fn calls() {
    let reference = PathBuf::from(std::env::var_os("UPDATE_HELPER_REFERENCE").unwrap());
    let ours = Path::new(env!("CARGO_BIN_EXE_systemd-update-helper"));
    let dir = std::env::temp_dir().join(format!("update-helper-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let bash = find("bash");
    let stand_in = dir.join("systemctl");
    let script = format!(
        "#!{}\nprintf '%s|' \"$SYSTEMD_BUS_TIMEOUT\" \"$@\" | tr '\\n' ' ' | sed 's/$/\\n/' >>$LOG\n[ $1 != list-units ] || printf '%s' \"$USERS\"\nfor a; do [ \"$a\" != \"$FAILS\" ] || exit 7; done\n",
        bash.display()
    );
    fs::write(&stand_in, script).unwrap();
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).unwrap();

    let booted = Path::new("/run/systemd/system").is_dir();
    let (mut count, mut good) = (0, 0);
    for verb in VERBS {
        for units in UNITS {
            for users in USERS {
                for fails in [
                    None,
                    Some("list-units"),
                    Some("--no-warn"),
                    Some("daemon-reload"),
                    Some("reload"),
                    Some("enqueue-marked"),
                ] {
                    let situation = Situation {
                        verb,
                        units,
                        users,
                        fails,
                    };
                    let a = run(&[&bash, &reference], &dir, &situation);
                    let b = run(&[ours], &dir, &situation);
                    assert_eq!(a, b, "{verb} {units:?} {users:?} {fails:?}");
                    count += 1;
                    good += usize::from(a.0 == Some(0) && !a.3.is_empty());
                }
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
    println!("{count} cases are the same, {good} succeed and call systemctl, booted: {booted}");
}
