//! The service manager's command line, after `parse_argv()` in upstream's
//! `src/core/main.c`.

use std::os::fd::RawFd;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Action {
    #[default]
    Run,
    Help,
    Version,
    /// `--test`: load the units, report on them and exit.
    Test,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ManagerArgs {
    pub action: Action,
    pub user: bool,
    pub unit: Option<String>,
    pub log_level: Option<log::LevelFilter>,
    pub switched_root: bool,
    pub deserialize_fd: Option<RawFd>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arity {
    None,
    Optional,
    Required,
}

use Arity::{None as NoArg, Optional, Required};

const LONG_OPTIONS: &[(&str, Arity)] = &[
    ("help", NoArg),
    ("version", NoArg),
    ("test", NoArg),
    ("dry-run", NoArg),
    ("system", NoArg),
    ("user", NoArg),
    ("unit", Required),
    ("dump-core", Optional),
    ("crash-chvt", Required),
    ("crash-vt", Required),
    ("crash-action", Required),
    ("crash-shell", Optional),
    ("crash-reboot", Optional),
    ("confirm-spawn", Optional),
    ("show-status", Optional),
    ("log-target", Required),
    ("log-level", Required),
    ("log-color", Optional),
    ("log-location", Optional),
    ("log-time", Optional),
    ("default-standard-output", Required),
    ("default-standard-error", Required),
    ("no-pager", NoArg),
    ("service-watchdogs", Required),
    ("deserialize", Required),
    ("switched-root", NoArg),
    ("machine-id", Required),
];

pub fn parse_log_level(s: &str) -> Option<log::LevelFilter> {
    Some(match s {
        "emerg" | "alert" | "crit" | "err" | "0" | "1" | "2" | "3" => log::LevelFilter::Error,
        "warning" | "4" => log::LevelFilter::Warn,
        "notice" | "info" | "5" | "6" => log::LevelFilter::Info,
        "debug" | "7" => log::LevelFilter::Debug,
        _ => return None,
    })
}

impl ManagerArgs {
    /// Parse this process's own arguments.
    ///
    /// PID 1 never fails here. The kernel hands it every command line word it
    /// does not know, and a previous manager execs it with its own flags, so
    /// parsing stops silently at the first thing it cannot make sense of.
    pub fn from_env() -> Result<Self, String> {
        let args: Vec<String> = std::env::args_os()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        Self::parse(&args, std::process::id() == 1)
    }

    fn parse(args: &[String], is_pid1: bool) -> Result<Self, String> {
        let mut parsed = Self::default();
        match parsed.apply(args, is_pid1) {
            Err(_) if is_pid1 => Ok(parsed),
            other => other.map(|()| parsed),
        }
    }

    fn apply(&mut self, args: &[String], is_pid1: bool) -> Result<(), String> {
        let mut words = args.iter();
        let mut excess = false;
        while let Some(word) = words.next() {
            if word == "--" {
                excess |= words.next().is_some();
                break;
            }
            if let Some(long) = word.strip_prefix("--") {
                let (name, inline) = match long.split_once('=') {
                    Some((name, value)) => (name, Some(value.to_owned())),
                    None => (long, None),
                };
                let (name, arity) = lookup_long(name)?;
                let value = match (arity, inline) {
                    (NoArg, Some(_)) => {
                        return Err(format!("option '--{name}' doesn't allow an argument"));
                    }
                    (Required, None) => Some(
                        words
                            .next()
                            .ok_or_else(|| format!("option '--{name}' requires an argument"))?
                            .clone(),
                    ),
                    (_, inline) => inline,
                };
                self.apply_long(name, value.as_deref())?;
            } else if let Some(shorts) = word.strip_prefix('-').filter(|s| !s.is_empty()) {
                let mut chars = shorts.chars();
                while let Some(c) = chars.next() {
                    match c {
                        'h' => self.action = Action::Help,
                        'd' => self.action = Action::Test,
                        'D' => self.log_level = Some(log::LevelFilter::Debug),
                        // sysvinit's own switches, which the kernel passes on.
                        'b' | 's' if is_pid1 => {}
                        'z' if is_pid1 => {
                            if chars.as_str().is_empty() {
                                words.next();
                            }
                            break;
                        }
                        'b' | 's' | 'z' => {
                            return Err(format!(
                                "Switch -{c} is only supported when running as PID 1."
                            ));
                        }
                        _ => return Err(format!("invalid option -- '{c}'")),
                    }
                }
            } else {
                excess = true;
            }
        }
        if excess && !is_pid1 {
            return Err("Excess arguments.".to_owned());
        }
        Ok(())
    }

    fn apply_long(&mut self, name: &str, value: Option<&str>) -> Result<(), String> {
        let value = value.unwrap_or_default();
        match name {
            "help" => self.action = Action::Help,
            "version" => self.action = Action::Version,
            "test" | "dry-run" => self.action = Action::Test,
            "system" => self.user = false,
            "user" => self.user = true,
            "unit" => self.unit = Some(value.to_owned()),
            "switched-root" => self.switched_root = true,
            "log-level" => {
                self.log_level = Some(
                    parse_log_level(value)
                        .ok_or_else(|| format!("Failed to parse log level \"{value}\""))?,
                );
            }
            "deserialize" => {
                self.deserialize_fd = Some(
                    value
                        .parse::<RawFd>()
                        .ok()
                        .filter(|fd| *fd >= 0)
                        .ok_or_else(|| format!("Failed to parse serialization fd \"{value}\""))?,
                );
            }
            // Accepted so that a command line written for upstream still boots;
            // these tune crash handling and console output we do not have.
            _ => {}
        }
        Ok(())
    }
}

/// Look an option up by name or, like getopt_long(3), by unambiguous prefix.
fn lookup_long(name: &str) -> Result<(&'static str, Arity), String> {
    if let Some(exact) = LONG_OPTIONS.iter().find(|(n, _)| *n == name) {
        return Ok(*exact);
    }
    let mut candidates = LONG_OPTIONS.iter().filter(|(n, _)| n.starts_with(name));
    match (candidates.next(), candidates.next()) {
        (Some(only), None) => Ok(*only),
        (Some(_), Some(_)) => Err(format!("option '--{name}' is ambiguous")),
        _ => Err(format!("unrecognized option '--{name}'")),
    }
}

pub const HELP: &str = "\
systemd [OPTIONS...]

Start and monitor system and user services.

  -h --help                      Show this help
     --version                   Show package version
     --test                      Determine initial transaction, dump it and exit
     --system                    Combined with --test: operate in system mode
     --user                      Combined with --test: operate in user mode
     --unit=UNIT                 Set default unit
     --log-level=LEVEL           Set log level (debug, info, notice, warning,
                                 err, crit, alert, emerg)
";

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str], is_pid1: bool) -> Result<ManagerArgs, String> {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        ManagerArgs::parse(&args, is_pid1)
    }

    #[test]
    fn pid1_accepts_what_upstream_passes_after_switch_root() {
        let args = parse(&["--switched-root", "--system", "--deserialize=43"], true).unwrap();
        assert!(args.switched_root);
        assert_eq!(args.deserialize_fd, Some(43));
        assert_eq!(args.action, Action::Run);
    }

    #[test]
    fn pid1_stops_at_an_unknown_option_and_keeps_what_came_before() {
        let args = parse(&["--unit=rescue.target", "--bogus", "--user"], true).unwrap();
        assert_eq!(args.unit.as_deref(), Some("rescue.target"));
        assert!(!args.user);
    }

    #[test]
    fn pid1_ignores_kernel_command_line_words() {
        assert_eq!(parse(&["splash", "-b"], true), Ok(ManagerArgs::default()));
        assert_eq!(parse(&["-z", "xxx"], true), Ok(ManagerArgs::default()));
    }

    #[test]
    fn other_processes_reject_bad_arguments() {
        for bad in [
            &["--bogus"][..],
            &["splash"],
            &["--", "x"],
            &["-b"],
            &["--unit"],
            &["--user=yes"],
            &["--deserialize=x"],
            &["--log-level=loud"],
            &["--log"],
        ] {
            assert!(parse(bad, false).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn user_manager_takes_a_unit_in_either_form() {
        for args in [
            &["--user", "--unit=a.target"][..],
            &["--user", "--unit", "a.target"],
        ] {
            let args = parse(args, false).unwrap();
            assert!(args.user);
            assert_eq!(args.unit.as_deref(), Some("a.target"));
        }
    }

    #[test]
    fn unambiguous_prefixes_are_accepted() {
        assert_eq!(parse(&["--vers"], false).unwrap().action, Action::Version);
    }
}
