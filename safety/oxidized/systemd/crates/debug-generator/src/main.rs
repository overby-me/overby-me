//! systemd-debug-generator: `src/debug-generator/debug-generator.c`
//!
//! Masks and starts units as the kernel command line says, opens a shell for debugging, and installs units and drop-ins
//! that come as credentials.

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::creds_util::{
    get_credentials_dir, get_encrypted_credentials_dir, read_credential_with_decryption,
};
use sd_basic::dropin::write_drop_in;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{path_equal, path_join, skip_dev_prefix};
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse, proc_cmdline_value_missing,
};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all_at};
use sd_basic::special::{SPECIAL_DEFAULT_TARGET, SPECIAL_INITRD_TARGET};
use sd_basic::unit_file::runlevel_to_target;
use sd_basic::unit_name::{UnitNameFlags, UnitNameMangle, unit_name_is_valid, unit_name_mangle};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full, log_warning, log_warning_errno,
};
use sd_shared::generator::{SYSTEM_DATA_UNIT_DIR, generator_add_symlink, generator_setup};
use sd_shared::main_func::main_function;

fn here() -> &'static str {
    if in_initrd() {
        "in the initrd"
    } else {
        "on the host"
    }
}

/// Without /dev/
const DEBUGTTY: &str = "tty9";

struct Breakpoint {
    name: &'static str,
    unit: &'static str,
    in_initrd: bool,
    on_host: bool,
    is_default: bool,
}

const BREAKPOINTS: &[Breakpoint] = &[
    Breakpoint {
        name: "pre-udev",
        unit: "breakpoint-pre-udev.service",
        in_initrd: true,
        on_host: true,
        is_default: false,
    },
    Breakpoint {
        name: "pre-basic",
        unit: "breakpoint-pre-basic.service",
        in_initrd: true,
        on_host: true,
        is_default: false,
    },
    Breakpoint {
        name: "pre-mount",
        unit: "breakpoint-pre-mount.service",
        in_initrd: true,
        on_host: false,
        is_default: false,
    },
    Breakpoint {
        name: "pre-switch-root",
        unit: "breakpoint-pre-switch-root.service",
        in_initrd: true,
        on_host: false,
        is_default: true,
    },
];

impl Breakpoint {
    fn applies(&self, log_level: i32) -> bool {
        let applies = if in_initrd() {
            self.in_initrd
        } else {
            self.on_host
        };
        if !applies {
            log_full!(
                log_level,
                "Breakpoint '{}' not valid {}, ignoring.",
                self.name,
                here()
            );
        }
        applies
    }
}

#[derive(Default)]
struct Args {
    default_unit: Option<String>,
    mask: Vec<String>,
    wants: Vec<String>,
    debug_shell: bool,
    debug_tty: Option<String>,
    default_debug_tty: Option<String>,
    /// Which of [`BREAKPOINTS`]
    breakpoints: [bool; BREAKPOINTS.len()],
}

impl Args {
    /// Without a value it is the default one.
    fn parse_breakpoints(&mut self, s: Option<&str>) -> Result {
        if s.is_none_or(str::is_empty) {
            match BREAKPOINTS
                .iter()
                .position(|b| b.is_default && b.applies(LOG_DEBUG))
            {
                Some(i) => self.breakpoints[i] = true,
                None => log_warning!("No default breakpoint defined {}, ignoring.", here()),
            }
            return Ok(());
        }

        let mut p = s;
        let mut found = [false; BREAKPOINTS.len()];
        while let Some(t) =
            extract_first_word(&mut p, Some(","), ExtractFlags::DONT_COALESCE_SEPARATORS)?
        {
            let Some(i) = BREAKPOINTS.iter().position(|b| b.name == t) else {
                log_warning!("Invalid breakpoint value '{t}', ignoring.");
                continue;
            };
            found[i] |= BREAKPOINTS[i].applies(LOG_WARNING);
        }
        for (all, found) in self.breakpoints.iter_mut().zip(found) {
            *all |= found;
        }
        Ok(())
    }

    fn parse_proc_cmdline_item(&mut self, key: &str, value: Option<&str>) -> Result {
        let mangle = |value: &str| {
            unit_name_mangle(value, UnitNameMangle::WARN)
                .map_err(|e| log_error_errno!(e, "Failed to glob unit name"))
        };
        match (key, value) {
            ("systemd.mask" | "systemd.wants" | "systemd.unit", None) => {
                proc_cmdline_value_missing(key, value);
            }
            ("systemd.mask", Some(value)) => self.mask.push(mangle(value)?),
            ("systemd.wants", Some(value)) => self.wants.push(mangle(value)?),
            ("systemd.unit", Some(value)) => self.default_unit = Some(value.to_owned()),
            ("systemd.break", value) => self.parse_breakpoints(value).map_err(|e| {
                log_warning_errno!(
                    e,
                    "Failed to parse breakpoint value '{}'",
                    value.unwrap_or_default()
                )
            })?,
            (key, value) if proc_cmdline_key_streq(key, "systemd.debug_shell") => {
                match value.map(|v| (v, parse_boolean(v))) {
                    None => self.debug_shell = true,
                    Some((_, Ok(b))) => self.debug_shell = b,
                    // Then it is the terminal to use.
                    Some((tty, Err(_))) => {
                        self.debug_shell = true;
                        self.debug_tty = Some(skip_dev_prefix(tty).to_owned());
                    }
                }
            }
            (key, value) if proc_cmdline_key_streq(key, "systemd.default_debug_tty") => {
                if proc_cmdline_value_missing(key, value) {
                    return Ok(());
                }
                self.default_debug_tty = value.map(|tty| skip_dev_prefix(tty).to_owned());
            }
            (key, None) => {
                if let Some(target) = runlevel_to_target(key) {
                    self.default_unit = Some(target.to_owned());
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn generate_mask_symlinks(&self, dest: &str) -> Result {
        let mut r = Ok(());
        for u in &self.mask {
            let p = path_join(&[dest, u]);
            let linked = nix::unistd::symlinkat("/dev/null", AT_FDCWD, p.as_str())
                .map_err(|e| log_error_errno!(e, "Failed to create mask symlink '{p}'"));
            r = r.and(linked);
        }
        r
    }

    fn generate_wants_symlinks(&self, dest: &str) -> Result {
        // The same choice as in PID 1.
        let default = if in_initrd() {
            SPECIAL_INITRD_TARGET
        } else {
            SPECIAL_DEFAULT_TARGET
        };
        let target = self.default_unit.as_deref().unwrap_or(default);
        let mut r = Ok(());
        for u in &self.wants {
            let f = path_join(&[SYSTEM_DATA_UNIT_DIR, u]);
            r = r.and(generator_add_symlink(dest, target, "wants", &f));
        }
        r
    }

    fn install_debug_shell_dropin(&self, dest: &str) -> Result {
        let tty = self
            .debug_tty
            .as_ref()
            .or(self.default_debug_tty.as_ref())
            .filter(|tty| !path_equal(tty, DEBUGTTY));
        let Some(tty) = tty else { return Ok(()) };
        let data = format!(
            "# Automatically generated by systemd-debug-generator\n\n\
             [Unit]\n\
             Description=Early root shell on /dev/{tty} FOR DEBUGGING ONLY\n\
             ConditionPathExists=\n\
             \n[Service]\n\
             TTYPath=/dev/{tty}\n"
        );
        write_drop_in(dest, "debug-shell.service", Some(50), "tty", &data)
            .map_err(|e| log_warning_errno!(e, "Failed to write drop-in for debug-shell.service"))
    }
}

fn write_unit(dest: &str, unit: &str, data: &str, credential: &str) {
    if !unit_name_is_valid(unit, UnitNameFlags::ANY) {
        log_warning!("Invalid unit name '{unit}' in credential '{credential}', ignoring.");
        return;
    }
    let flags = WriteStringFileFlags::CREATE
        | WriteStringFileFlags::ATOMIC
        | WriteStringFileFlags::MKDIR_0755
        | WriteStringFileFlags::LABEL;
    match write_string_file(&path_join(&[dest, unit]), data, flags) {
        Ok(()) => log_debug!("Wrote unit file '{unit}' from credential '{credential}'"),
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to write unit file '{unit}' from credential '{credential}', ignoring"
            );
        }
    }
}

/// The name of the drop-in can follow the unit after a tilde.
fn write_unit_dropin(dest: &str, dropin: &str, data: &str, credential: &str) {
    let (unit, name) = dropin.split_once('~').unwrap_or((dropin, "50-credential"));
    if !unit_name_is_valid(unit, UnitNameFlags::ANY) {
        log_warning!("Invalid unit name '{unit}' in credential '{credential}', ignoring.");
        return;
    }
    if name.is_empty() {
        log_warning!(
            "Empty drop-in name for unit '{unit}' in credential '{credential}', ignoring."
        );
        return;
    }
    match write_drop_in(dest, unit, None, name, data) {
        Ok(()) => {
            log_debug!("Wrote drop-in '{name}' for unit '{unit}' from credential '{credential}'");
        }
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to write drop-in '{name}' for unit '{unit}' from credential '{credential}', ignoring"
            );
        }
    }
}

fn process_unit_credentials(dest: &str, credentials_dir: &str) -> Result {
    let flags =
        RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT | RecurseDirFlags::MUST_BE_REGULAR;
    let entries = readdir_all_at(AT_FDCWD, credentials_dir, flags).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to enumerate credentials from credentials directory '{credentials_dir}'"
        )
    })?;
    for de in entries {
        let Some(name) = de.name() else { continue };
        let unit = name.strip_prefix("systemd.extra-unit.");
        let dropin = name.strip_prefix("systemd.unit-dropin.");
        if unit.is_none() && dropin.is_none() {
            continue;
        }

        let data = match read_credential_with_decryption(name) {
            Ok(data) => data.unwrap_or_default(),
            Err(e) => {
                log_warning_errno!(e, "Failed to read credential '{name}', ignoring");
                continue;
            }
        };
        if data.contains(&0) {
            log_warning_errno!(
                Errno::EBADMSG,
                "Failed to read credential '{name}', ignoring"
            );
            continue;
        }
        let data = String::from_utf8_lossy(&data);
        if let Some(unit) = unit {
            write_unit(dest, unit, &data, name);
        } else if let Some(dropin) = dropin {
            write_unit_dropin(dest, dropin, &data, name);
        }
    }
    Ok(())
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() hands over the arguments"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let dest = generator_setup(&argv)?.early;

    let mut args = Args::default();
    let flags = ProcCmdlineFlags::RD_STRICT | ProcCmdlineFlags::STRIP_RD_PREFIX;
    let parsed = proc_cmdline_parse(
        |key: &str, value: Option<&str>| args.parse_proc_cmdline_item(key, value),
        flags,
    );
    if let Err(e) = &parsed {
        log_warning_errno!(*e, "Failed to parse kernel command line, ignoring");
    }

    // Whatever goes wrong with one thing is no reason not to do the others.
    let mut r = parsed;
    if args.debug_shell {
        args.wants.push("debug-shell.service".into());
        r = r.and(args.install_debug_shell_dropin(&dest));
    }
    for (breakpoint, _) in BREAKPOINTS
        .iter()
        .zip(args.breakpoints)
        .filter(|(_, on)| *on)
    {
        args.wants.push(breakpoint.unit.into());
    }
    for dir in [get_credentials_dir(), get_encrypted_credentials_dir()]
        .iter()
        .flatten()
    {
        r = r.and(process_unit_credentials(&dest, dir));
    }
    r = r.and(args.generate_mask_symlinks(&dest));
    r = r.and(args.generate_wants_symlinks(&dest));
    r.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(items: &[(&str, Option<&str>)]) -> Args {
        let mut args = Args::default();
        for (key, value) in items {
            args.parse_proc_cmdline_item(key, *value).unwrap();
        }
        args
    }

    #[test]
    fn units_are_mangled() {
        let args = parse(&[
            ("systemd.mask", Some("a")),
            ("systemd.mask", Some("/dev/sda")),
            ("systemd.wants", Some("b.mount")),
            ("systemd.wants", None),
        ]);
        assert_eq!(args.mask, ["a.service", "dev-sda.device"]);
        assert_eq!(args.wants, ["b.mount"]);
        let empty = Args::default().parse_proc_cmdline_item("systemd.mask", Some(""));
        assert_eq!(empty, Err(Errno::EINVAL));
    }

    #[test]
    fn debug_shell_takes_a_boolean_or_a_terminal() {
        let shell = |value| {
            let args = parse(&[("systemd.debug_shell", value)]);
            (args.debug_shell, args.debug_tty)
        };
        assert_eq!(shell(None), (true, None));
        assert_eq!(shell(Some("yes")), (true, None));
        assert_eq!(shell(Some("0")), (false, None));
        assert_eq!(shell(Some("/dev/tty5")), (true, Some("tty5".into())));
        let args = parse(&[("systemd.debug-shell", Some("ttyS1"))]);
        assert_eq!(args.debug_tty.as_deref(), Some("ttyS1"));
    }

    #[test]
    fn the_last_target_counts() {
        let unit = |items: &[(&str, Option<&str>)]| parse(items).default_unit;
        let rescue = Some("rescue.target".to_owned());
        assert_eq!(
            unit(&[("systemd.unit", Some("a.target")), ("1", None)]),
            rescue
        );
        assert_eq!(unit(&[("single", None)]), rescue);
        assert_eq!(unit(&[("1", Some("x"))]), None);
        let last = [("emergency", None), ("systemd.unit", Some("a.target"))];
        assert_eq!(unit(&last).as_deref(), Some("a.target"));
    }

    /// On the host, where not all of them are valid.
    #[test]
    fn breakpoints() {
        let on = |value| parse(&[("systemd.break", value)]).breakpoints;
        assert_eq!(on(Some("pre-udev")), [true, false, false, false]);
        assert_eq!(
            on(Some("pre-basic,nonsense,pre-udev,pre-mount")),
            [true, true, false, false]
        );
        assert_eq!(on(None), [false; 4]);
    }
}
