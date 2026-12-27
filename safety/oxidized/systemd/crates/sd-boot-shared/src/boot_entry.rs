//! `src/shared/boot-entry.c`: the token that starts the names of the boot entries of an installation.

use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::chase::{ChaseFlags, chase_and_openat};
use sd_basic::fd_util::XAT_FDROOT;
use sd_basic::fileio::read_line;
use sd_basic::id128::Id128;
use sd_basic::os_util::parse_os_release_at;
use sd_basic::path_util::{empty_or_root, path_join};
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::{Errno, Result, log_debug, log_error_errno, string_table};
use sd_shared::log_error_synthetic;

string_table! {
    pub enum BootEntryTokenType {
        MachineId = "machine-id",
        OsImageId = "os-image-id",
        OsId = "os-id",
        Literal = "literal",
        Auto = "auto",
    }
}

/// Which kind of token is wanted, and the token once it is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootEntryToken {
    pub kind: BootEntryTokenType,
    pub token: Option<String>,
}

impl Default for BootEntryToken {
    fn default() -> Self {
        Self {
            kind: BootEntryTokenType::Auto,
            token: None,
        }
    }
}

pub fn boot_entry_token_valid(p: &str) -> bool {
    string_is_safe(p, StringSafeFlags::FILENAME)
}

fn entry_token_load_one(rfd: BorrowedFd<'_>, dir: &str) -> Result<Option<BootEntryToken>> {
    let p = path_join(&[dir, "entry-token"]);
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let fd = match chase_and_openat(rfd, rfd, &p, ChaseFlags::empty(), flags) {
        Err(Errno::ENOENT) => return Ok(None),
        r => r.map_err(|e| log_error_errno!(e, "Failed to chase and open '{p}'"))?,
    };
    let mut f = std::io::BufReader::new(std::fs::File::from(fd));
    let buf = read_line(&mut f, libc::NAME_MAX as usize)
        .map_err(|e| log_error_errno!(e, "Failed to read {p}"))?
        .unwrap_or_default();
    if buf.is_empty() {
        return Ok(None);
    }
    if !boot_entry_token_valid(&buf) {
        log_debug!("Invalid entry token specified in {p}, ignoring.");
        return Ok(None);
    }
    Ok(Some(BootEntryToken {
        kind: BootEntryTokenType::Literal,
        token: Some(buf),
    }))
}

fn entry_token_load(
    rfd: BorrowedFd<'_>,
    conf_root: Option<&str>,
) -> Result<Option<BootEntryToken>> {
    if let Some(conf_root) = conf_root {
        return entry_token_load_one(rfd, conf_root);
    }
    for path in ["/etc/kernel", "/usr/lib/kernel"] {
        if let Some(t) = entry_token_load_one(rfd, path)? {
            return Ok(Some(t));
        }
    }
    Ok(None)
}

fn entry_token_from_machine_id(machine_id: Id128) -> Option<BootEntryToken> {
    (machine_id != Id128::NULL).then(|| BootEntryToken {
        kind: BootEntryTokenType::MachineId,
        token: Some(machine_id.to_string()),
    })
}

/// From the fields for which there is a type in `kinds`.
fn entry_token_from_os_release(
    rfd: BorrowedFd<'_>,
    kinds: &[BootEntryTokenType],
) -> Result<Option<BootEntryToken>> {
    let fields = match parse_os_release_at(rfd, ["IMAGE_ID", "ID"]) {
        Err(Errno::ENOENT) => return Ok(None),
        r => r.map_err(|e| log_error_errno!(e, "Failed to load /etc/os-release"))?,
    };
    Ok([BootEntryTokenType::OsImageId, BootEntryTokenType::OsId]
        .into_iter()
        .zip(fields)
        .filter(|(kind, _)| kinds.contains(kind))
        .find_map(|(kind, token)| {
            let token = token.filter(|t| !t.is_empty() && boot_entry_token_valid(t))?;
            Some(BootEntryToken {
                kind,
                token: Some(token),
            })
        }))
}

/// Determines the token, of the wanted kind, if there is none yet. A machine ID that is `machine_id_is_random` was
/// made up right now, so others are preferred to it.
pub fn boot_entry_token_ensure_at(
    rfd: BorrowedFd<'_>,
    conf_root: Option<&str>,
    machine_id: Id128,
    machine_id_is_random: bool,
    token: &mut BootEntryToken,
) -> Result {
    use BootEntryTokenType as T;
    if token.token.is_some() {
        return Ok(());
    }

    let (found, error) = match token.kind {
        T::Auto => {
            let from_id = || entry_token_from_machine_id(machine_id);
            let mut found = entry_token_load(rfd, conf_root)?;
            if found.is_none() && !machine_id_is_random {
                found = from_id();
            }
            if found.is_none() {
                found = entry_token_from_os_release(rfd, &[T::OsImageId, T::OsId])?;
            }
            if found.is_none() && machine_id_is_random {
                found = from_id();
            }
            (
                found,
                "No machine ID set, and /etc/os-release carries no ID=/IMAGE_ID= fields.",
            )
        }
        T::MachineId => (
            entry_token_from_machine_id(machine_id),
            "No machine ID set.",
        ),
        T::OsImageId => (
            entry_token_from_os_release(rfd, &[T::OsImageId])?,
            "IMAGE_ID= field not set in /etc/os-release.",
        ),
        T::OsId => (
            entry_token_from_os_release(rfd, &[T::OsId])?,
            "ID= field not set in /etc/os-release.",
        ),
        T::Literal => (None, "Literal token indicated but not specified."),
    };
    *token = found.ok_or_else(|| log_error_synthetic!(Errno::EUNATCH, "{error}"))?;
    Ok(())
}

pub fn boot_entry_token_ensure(
    root: Option<&str>,
    conf_root: Option<&str>,
    machine_id: Id128,
    machine_id_is_random: bool,
    token: &mut BootEntryToken,
) -> Result {
    if token.token.is_some() {
        return Ok(());
    }
    let opened = match root {
        Some(root) if !empty_or_root(Some(root)) => Some(open(
            root,
            OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH,
            Mode::empty(),
        )?),
        _ => None,
    };
    let rfd = opened.as_ref().map_or(XAT_FDROOT, AsFd::as_fd);
    boot_entry_token_ensure_at(rfd, conf_root, machine_id, machine_id_is_random, token)
}

/// The argument of `--entry-token=`.
pub fn parse_boot_entry_token_type(s: &str) -> Result<BootEntryToken> {
    if let Some(e) = s.strip_prefix("literal:") {
        if !boot_entry_token_valid(e) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Invalid entry token literal is specified for --entry-token=."
            ));
        }
        return Ok(BootEntryToken {
            kind: BootEntryTokenType::Literal,
            token: Some(e.to_owned()),
        });
    }
    match BootEntryTokenType::from_string(s) {
        Some(kind) if kind != BootEntryTokenType::Literal => {
            Ok(BootEntryToken { kind, token: None })
        }
        _ => Err(log_error_synthetic!(
            Errno::EINVAL,
            "Unexpected parameter for --entry-token=: {s}"
        )),
    }
}
