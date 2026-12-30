//! `src/rpm/systemd-update-helper.in`: what the scriptlets of rpm packages have to do about units. The work is systemctl's.

sd_basic::link_shared_library!();

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};

use sd_basic::config::UPDATE_HELPER_USER_TIMEOUT_SEC;
use sd_basic::path_util::find_executable;
use sd_basic::{eprintln, println};
use sd_shared::main_func::main_function_with_positive_failure;

/// The status that a call has failed with, which is that of the program then.
type Result<T = ()> = std::result::Result<T, i32>;

/// Whether every call is printed, as the shell does it for upstream.
fn is_debug() -> bool {
    std::env::var_os("SYSTEMD_LOG_LEVEL").is_some_and(|l| l == "debug")
}

fn words(args: &[&'static str]) -> Vec<&'static OsStr> {
    args.iter().map(|a| OsStr::new(*a)).collect()
}

fn systemctl(args: &[&OsStr], units: &[OsString]) -> Command {
    let mut command = Command::new("systemctl");
    command.args(args).args(units);
    if is_debug() {
        let words: Vec<_> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        eprintln!("+ systemctl {}", words.join(" "));
    }
    command
}

/// The same with a limit for how long a bus may take to answer. That of a user may never.
fn systemctl_for_user(args: &[&OsStr], units: &[OsString]) -> Command {
    let mut command = systemctl(args, units);
    command.env(
        "SYSTEMD_BUS_TIMEOUT",
        format!("{UPDATE_HELPER_USER_TIMEOUT_SEC}s"),
    );
    command
}

fn status_code(status: ExitStatus) -> Result {
    match status.code().or(status.signal().map(|s| 128 + s)) {
        Some(0) => Ok(()),
        code => Err(code.unwrap_or(1)),
    }
}

fn failed_to_start(e: &std::io::Error) -> i32 {
    eprintln!("systemctl: {e}");
    127
}

fn run(mut command: Command) -> Result {
    status_code(command.status().map_err(|e| failed_to_start(&e))?)
}

/// Starts all of them at once. What becomes of them does not matter.
fn run_all(commands: impl Iterator<Item = Command>) {
    let children: Vec<Child> = commands
        .filter_map(|mut c| c.spawn().map_err(|e| failed_to_start(&e)).ok())
        .collect();
    for mut child in children {
        let _ = child.wait();
    }
}

/// The UID in `user@UID.service`
fn user_of_line(line: &[u8]) -> Option<&str> {
    const START: &[u8] = b"user@";
    let starts = (0..line.len())
        .rev()
        .filter(|i| line[*i..].starts_with(START));
    starts
        .filter_map(|i| {
            let rest = &line[i + START.len()..];
            let end = rest.iter().position(|b| !b.is_ascii_digit())?;
            (end > 0 && rest.get(end + 1..)?.starts_with(b"service"))
                .then(|| std::str::from_utf8(&rest[..end]).ok())
                .flatten()
        })
        .next()
}

/// `UID@` for each user whose service manager is running
fn users() -> Result<Vec<OsString>> {
    let args = words(&["list-units", "user@*", "--legend=no"]);
    let output = systemctl(&args, &[])
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| failed_to_start(&e))?;
    status_code(output.status)?;
    let lines = output.stdout.split(|b| *b == b'\n');
    Ok(lines
        .filter_map(user_of_line)
        .map(|uid| format!("{uid}@").into())
        .collect())
}

/// Without a service manager there is nobody to tell that something has changed.
fn is_booted() -> bool {
    Path::new("/run/systemd/system").is_dir()
}

fn mark(units: &[OsString], marker: &str) {
    run_all(units.iter().map(|unit| {
        let args = ["set-property".as_ref(), unit.as_os_str(), marker.as_ref()];
        systemctl(&args, &[])
    }));
}

fn mark_for_users(units: &[OsString], marker: &str) -> Result {
    let users = users()?;
    let pairs = users
        .iter()
        .flat_map(|user| units.iter().map(move |unit| (user, unit)));
    run_all(pairs.map(|(user, unit)| {
        let args = words(&["--user", "-M"]);
        let rest = ["set-property".as_ref(), unit.as_os_str(), marker.as_ref()];
        systemctl_for_user(&[&args[..], &[user], &rest].concat(), &[])
    }));
    Ok(())
}

const RESTART: &str = "Markers=+needs-restart";
const RELOAD: &str = "Markers=+needs-reload";

fn remove_units(user: bool, units: &[OsString]) -> Result {
    if !user {
        let args: &[&str] = if is_booted() {
            &["--no-reload", "disable", "--now", "--no-warn"]
        } else {
            &["--no-reload", "disable", "--no-warn"]
        };
        return run(systemctl(&words(args), units));
    }
    run(systemctl(
        &words(&["--global", "disable", "--no-warn"]),
        units,
    ))?;
    if is_booted() {
        let users = users()?;
        run_all(users.iter().map(|user| {
            let mut args = words(&["--user", "-M"]);
            args.push(user);
            args.extend(words(&["disable", "--now", "--no-warn"]));
            systemctl_for_user(&args, units)
        }));
    }
    Ok(())
}

/// The verbs that apply what was marked: `reload`, `restart` or both for the system or for users
fn apply(verb: &str) -> Result {
    let (reload, restart) = (verb.contains("reload"), verb.contains("restart"));
    if verb.starts_with("system") {
        if reload {
            run(systemctl(&words(&["daemon-reload"]), &[]))?;
        }
        if restart {
            run(systemctl(&words(&["enqueue-marked"]), &[]))?;
        }
        return Ok(());
    }
    if reload || verb.contains("reexec") {
        let args = words(&["reload", "user@*.service"]);
        run(systemctl_for_user(&args, &[]))?;
    }
    if restart {
        let users = users()?;
        run_all(users.iter().map(|user| {
            let args = [
                "--user".as_ref(),
                "-M".as_ref(),
                user.as_os_str(),
                "enqueue-marked".as_ref(),
            ];
            systemctl_for_user(&args, &[])
        }));
    }
    Ok(())
}

fn update(args: &[OsString]) -> Result {
    let Some(verb) = args.get(1).filter(|v| !v.is_empty()) else {
        let program = args.first().map(|p| p.to_string_lossy());
        eprintln!(
            "{}: 1: parameter null or not set",
            program.unwrap_or_default()
        );
        return Err(1);
    };
    if find_executable("systemctl").is_err() {
        return Ok(());
    }
    let units = &args[2..];
    let shown = verb.to_string_lossy();
    match &*shown {
        "install-system-units" => run(systemctl(&words(&["--no-reload", "preset"]), units)),
        "install-user-units" => {
            let args = words(&["--no-reload", "preset", "--global"]);
            run(systemctl(&args, units))
        }
        "remove-system-units" => remove_units(false, units),
        "remove-user-units" => remove_units(true, units),
        verb @ ("mark-restart-system-units" | "mark-reload-system-units") if is_booted() => {
            mark(
                units,
                if verb.contains("restart") {
                    RESTART
                } else {
                    RELOAD
                },
            );
            Ok(())
        }
        verb @ ("mark-restart-user-units" | "mark-reload-user-units") if is_booted() => {
            mark_for_users(
                units,
                if verb.contains("restart") {
                    RESTART
                } else {
                    RELOAD
                },
            )
        }
        "mark-restart-system-units"
        | "mark-reload-system-units"
        | "mark-restart-user-units"
        | "mark-reload-user-units" => Ok(()),
        verb @ ("system-reload-restart"
        | "system-reload"
        | "system-restart"
        | "user-reload-restart"
        | "user-reload"
        | "user-restart"
        | "user-reexec") => {
            let rest = units.join(OsStr::new(" "));
            if !rest.as_bytes().is_empty() {
                println!("Unexpected arguments for '{verb}': {}", rest.display());
                return Err(2);
            }
            if is_booted() { apply(verb) } else { Ok(()) }
        }
        verb => {
            println!("Unknown verb '{verb}'");
            Err(3)
        }
    }
}

fn main() -> ExitCode {
    main_function_with_positive_failure(|args| Ok(update(&args).err().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uids() {
        for (line, expected) in [
            (
                "  user@1000.service loaded active running User Manager for UID 1000",
                Some("1000"),
            ),
            ("user@1.service user@22.service", Some("22")),
            ("user@1.service user@22.socket", Some("1")),
            ("user@.service", None),
            ("user@1000service", None),
            ("user@1000", None),
            ("", None),
        ] {
            assert_eq!(user_of_line(line.as_bytes()), expected, "{line}");
        }
    }
}
