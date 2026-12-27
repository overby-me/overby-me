//! systemd-getty-generator: `src/getty-generator/getty-generator.c`
//!
//! Starts a getty on the consoles of the kernel, of virtual machines and of containers.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::{AccessFlags, access};
use sd_basic::creds_util::{
    read_credential_with_decryption, read_credential_with_decryption_string,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::read_stripped_line;
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::LOG_WARNING;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{
    filename_is_valid, is_path, path_join, path_startswith, skip_dev_prefix,
};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse};
use sd_basic::process_util::getenv_for_pid;
use sd_basic::terminal_util::{get_kernel_consoles, isatty_safe, tty_is_vc};
use sd_basic::unit_name::unit_name_path_escape;
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field,
    log_warning_errno,
};
use sd_shared::generator::{
    SYSTEM_DATA_UNIT_DIR, generator_add_symlink, generator_add_symlink_full, generator_setup,
};
use sd_shared::main_func::main_function;

const PATH_MAX: usize = 4096;

bitflags::bitflags! {
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct GettySource: u32 {
        const CREDENTIAL = 1 << 0;
        const CONTAINER = 1 << 1;
        const CONSOLE = 1 << 2;
        const BUILTIN = 1 << 3;
    }
}

const GETTY_SOURCES: &[(GettySource, &str)] = &[
    (GettySource::CREDENTIAL, "credential"),
    (GettySource::CONTAINER, "container"),
    (GettySource::CONSOLE, "console"),
    (GettySource::BUILTIN, "builtin"),
];

fn parse_getty_sources(s: Option<&str>) -> Result<GettySource> {
    let Some(s) = s.filter(|s| !s.is_empty()) else {
        return Ok(GettySource::all());
    };
    if let Ok(b) = parse_boolean(s) {
        return Ok(if b {
            GettySource::all()
        } else {
            GettySource::empty()
        });
    }
    let mut sources = GettySource::empty();
    let mut p = Some(s);
    while let Some(word) = extract_first_word(&mut p, Some(","), ExtractFlags::empty())? {
        let (source, _) = GETTY_SOURCES
            .iter()
            .find(|(_, name)| *name == word)
            .ok_or(Errno::EINVAL)?;
        sources |= *source;
    }
    Ok(sources)
}

struct Generator {
    dest: String,
    sources: GettySource,
}

impl Generator {
    /// `path` is what was asked for, `tty` what is left of it, None if it cannot be a terminal of this
    /// type.
    fn add_getty(&self, tty: Option<&str>, path: &str, type_: &str, unit: &str) -> Result {
        let Some(tty) = tty.filter(|tty| filename_is_valid(tty)) else {
            log_debug!("Invalid {type_} tty device specified, ignoring: {path}");
            return Ok(());
        };
        let instance = unit_name_path_escape(tty)
            .map_err(|e| log_error_errno!(e, "Failed to escape {type_} tty path {tty}"))?;
        log_debug!("Automatically adding {type_} getty for {tty}.");
        generator_add_symlink_full(
            &self.dest,
            "getty.target",
            Some("wants"),
            &path_join(&[SYSTEM_DATA_UNIT_DIR, unit]),
            Some(&instance),
        )
    }

    fn add_serial_getty(&self, path: &str) -> Result {
        let tty = skip_dev_prefix(path);
        self.add_getty(Some(tty), path, "serial", "serial-getty@.service")
    }

    fn add_container_getty(&self, tty_or_path: &str) -> Result {
        let tty = if is_path(tty_or_path) {
            path_startswith(skip_dev_prefix(tty_or_path), "pts/")
        } else {
            Some(tty_or_path)
        };
        self.add_getty(tty, tty_or_path, "container", "container-getty@.service")
    }

    fn run_container(&self) -> Result {
        log_debug!("Automatically adding console shell.");
        generator_add_symlink(
            &self.dest,
            "getty.target",
            "wants",
            &path_join(&[SYSTEM_DATA_UNIT_DIR, "console-getty.service"]),
        )?;

        // Despite its name the variable only has pseudo terminals.
        let container_ttys = getenv_for_pid(1, "container_ttys").ok().flatten();
        let mut p = container_ttys.as_deref();
        while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to parse $container_ttys"))?
        {
            if is_path(&word) {
                self.add_container_getty(&word)?;
            }
        }
        Ok(())
    }

    fn add_credential_gettys(&self) -> Result {
        type Add = fn(&Generator, &str) -> Result;
        let table: [(&str, Add); 2] = [
            ("getty.ttys.serial", Self::add_serial_getty),
            ("getty.ttys.container", Self::add_container_getty),
        ];

        log_debug!("Checking credentials for configuration...");
        for (credential_name, add) in table {
            let Some(b) = read_credential_with_decryption(credential_name)? else {
                continue;
            };
            let mut f = b.as_slice();
            loop {
                match read_stripped_line(&mut f, PATH_MAX) {
                    Ok(Some(tty)) if tty.starts_with('#') => {}
                    Ok(Some(tty)) => add(self, &tty)?,
                    Ok(None) => break,
                    Err(e) => {
                        log_error_errno!(e, "Failed to parse credential {credential_name}");
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Those on virtual terminals are left to the configuration.
    fn add_console_gettys(&self) -> Result {
        let (consoles, known) = match get_kernel_consoles() {
            Ok(consoles) => consoles,
            Err(e) => {
                log_warning_errno!(e, "Failed to get active kernel consoles, ignoring");
                return Ok(());
            }
        };
        if !known {
            return Ok(());
        }
        for i in consoles.iter().filter(|i| !tty_is_vc(i)) {
            if verify_tty(i).is_ok() {
                self.add_serial_getty(i)?;
            }
        }
        Ok(())
    }

    /// The consoles of virtual machines, if they are there.
    fn add_builtin_gettys(&self) -> Result {
        for j in [
            "hvc0",
            "xvc0",
            "hvsi0",
            "sclp_line0",
            "ttysclp0",
            "3270/tty1",
        ] {
            if access(path_join(&["/dev", j]).as_str(), AccessFlags::F_OK).is_ok() {
                self.add_serial_getty(j)?;
            }
        }
        Ok(())
    }

    fn parse_env(&mut self) {
        let value = match getenv_for_pid(1, "SYSTEMD_GETTY_AUTO") {
            Ok(value) => value,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to read $SYSTEMD_GETTY_AUTO in PID 1's environment, ignoring"
                );
                return;
            }
        };
        let Some(value) = value else { return };
        match parse_getty_sources(Some(&value)) {
            Ok(sources) => self.sources = sources,
            Err(e) => {
                log_full_errno_field!(
                    LOG_WARNING,
                    e,
                    "Failed to parse $SYSTEMD_GETTY_AUTO from PID 1's environment, ignoring: {value}"
                );
            }
        }
    }

    fn parse_credentials(&mut self) {
        let value = match read_credential_with_decryption_string("getty.auto") {
            Ok(value) => value,
            Err(e) => {
                log_debug_errno!(e, "Failed to read credential 'getty.auto', ignoring");
                return;
            }
        };
        let Some(value) = value else { return };
        let p = value.trim_matches([' ', '\t', '\n', '\r']);
        match parse_getty_sources(Some(p)) {
            Ok(sources) => self.sources = sources,
            Err(e) => {
                log_full_errno_field!(
                    LOG_WARNING,
                    e,
                    "Invalid 'getty.auto' credential, ignoring: {p}"
                );
            }
        }
    }
}

/// Some terminals, like ttyS0 and its relatives, are listed but do not work.
fn verify_tty(path: &str) -> Result {
    // Without O_NONBLOCK this would wait for a carrier.
    let flags =
        OFlag::O_RDWR | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let fd = open(path, flags, Mode::empty())?;
    if isatty_safe(std::os::fd::AsFd::as_fd(&fd)) {
        Ok(())
    } else {
        Err(Errno::ENOTTY)
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() hands over the arguments"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let mut g = Generator {
        dest: generator_setup(&argv)?.dest,
        sources: GettySource::all(),
    };
    if in_initrd() {
        log_debug!("Skipping generator, running in the initrd.");
        return Ok(0);
    }

    let parsed = proc_cmdline_parse(
        |key: &str, value: Option<&str>| {
            if proc_cmdline_key_streq(key, "systemd.getty_auto") {
                match parse_getty_sources(value) {
                    Ok(sources) => g.sources = sources,
                    Err(e) => {
                        log_full_errno_field!(
                            LOG_WARNING,
                            e,
                            "Failed to parse systemd.getty_auto= kernel command line option, ignoring: {}",
                            value.unwrap_or_default()
                        );
                    }
                }
            }
            Ok(())
        },
        ProcCmdlineFlags::empty(),
    );
    if let Err(e) = parsed {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }
    g.parse_env();
    g.parse_credentials();

    if g.sources.is_empty() {
        log_debug!("Disabled, exiting.");
        return Ok(0);
    }
    if g.sources.contains(GettySource::CREDENTIAL) {
        g.add_credential_gettys()?;
    }
    // The consoles of the kernel are not those of a container.
    if detect_container().is_ok_and(|v| v != Virtualization::None) {
        if g.sources.contains(GettySource::CONTAINER) {
            g.run_container()?;
        }
        return Ok(0);
    }
    if g.sources.contains(GettySource::CONSOLE) {
        g.add_console_gettys()?;
    }
    if g.sources.contains(GettySource::BUILTIN) {
        g.add_builtin_gettys()?;
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources() {
        let (all, none) = (GettySource::all(), GettySource::empty());
        for (s, expected) in [
            (None, all),
            (Some(""), all),
            (Some("yes"), all),
            (Some("0"), none),
            (Some("console"), GettySource::CONSOLE),
            (
                Some("builtin,credential"),
                GettySource::BUILTIN | GettySource::CREDENTIAL,
            ),
        ] {
            assert!(parse_getty_sources(s) == Ok(expected), "{s:?}");
        }
        for s in ["foo", "console,foo", "console,yes"] {
            assert!(parse_getty_sources(Some(s)) == Err(Errno::EINVAL), "{s}");
        }
    }
}
