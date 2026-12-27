//! `src/core/smack-setup.c`: loading the rules of the Smack security module.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;

use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use sd_basic::dirent_util::{Dirent, read_entries};
use sd_basic::errno::errno_of;
use sd_basic::fileio::{LONG_LINE_MAX, read_line, xopendirat};
use sd_basic::log::LOG_EMERG;
use sd_basic::path_util::NAME_MAX;
use sd_basic::sd_messages::SD_MESSAGE_SMACK_FAILED_WRITE;
use sd_basic::string_util::COMMENTS;
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_info, log_struct_errno,
    log_warning_errno,
};

const LOAD2: &str = "/sys/fs/smackfs/load2";
const CHANGE_RULE: &str = "/sys/fs/smackfs/change-rule";
const CIPSO2: &str = "/sys/fs/smackfs/cipso2";
const NETLABEL: &str = "/sys/fs/smackfs/netlabel";
const ONLYCAP: &str = "/sys/fs/smackfs/onlycap";
const ONLYCAP_LIST: &str = "/etc/smack/onlycap";

/// `ENOENT` if Smack is not enabled.
fn open_smackfs(path: &str, read: bool) -> Result<File> {
    let flags = libc::O_NONBLOCK | libc::O_NOCTTY;
    OpenOptions::new()
        .read(read)
        .write(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|e| {
            let e = errno_of(&e);
            if e != Errno::ENOENT {
                log_warning_errno!(e, "Failed to open {path}");
            }
            e
        })
}

fn is_comment(line: &str) -> bool {
    line.is_empty() || line.starts_with(|c| COMMENTS.contains(c))
}

/// Calls `write` with the name of the file for every line in every file of the directory, until it
/// returns false for the file. Returns false if there is no such directory, or the first error,
/// after going through the rest.
fn write_rules(
    srcdir: &str,
    accept: impl Fn(&Dirent) -> bool,
    mut write: impl FnMut(&str, &str, &mut Result<bool>) -> bool,
) -> Result<bool> {
    let mut dir = match xopendirat(sd_basic::fd_util::AT_FDCWD, srcdir, OFlag::empty()) {
        Ok(dir) => dir,
        Err(Errno::ENOENT) => return Ok(false),
        Err(e) => return Err(log_warning_errno!(e, "Failed to open {srcdir}/")),
    };

    let mut r = Ok(true);
    for entry in read_entries(&mut dir).unwrap_or_default() {
        let Some(name) = entry.name().filter(|_| accept(&entry)) else {
            continue;
        };
        let policy = match nix::fcntl::openat(
            dir.as_fd(),
            name,
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(e) => {
                log_warning_errno!(e, "Failed to open \"{srcdir}/{name}\"");
                r = r.and(Err(e));
                continue;
            }
        };

        // The kernel wants one rule per write().
        let mut policy = BufReader::new(policy);
        while let Some(line) = read_line(&mut policy, NAME_MAX)
            .map_err(|e| log_error_errno!(e, "{srcdir}/{name}: failed to read line"))?
        {
            if !write(name, &line, &mut r) {
                break;
            }
        }
    }
    r
}

fn write_access2_rules(srcdir: &str) -> Result<bool> {
    let mut load2 = open_smackfs(LOAD2, true)?;
    let mut change = open_smackfs(CHANGE_RULE, true)?;

    write_rules(srcdir, Dirent::is_file, |name, line, r| {
        if is_comment(line) {
            return true;
        }
        // Three words load a rule, subject, object and access, and a fourth one changes it.
        let words = line.split_ascii_whitespace().count();
        if words < 3 {
            log_error!("{srcdir}/{name}: failed to parse rule '{line}', ignoring.");
            return true;
        }
        let (f, path) = if words == 3 {
            (&mut load2, LOAD2)
        } else {
            (&mut change, CHANGE_RULE)
        };
        if let Err(e) = f.write(line.as_bytes()) {
            let e = log_error_errno!(e, "{srcdir}/{name}: failed to write '{line}' to '{path}'");
            *r = r.and(Err(e));
        }
        true
    })
}

fn write_cipso2_rules(srcdir: &str) -> Result<bool> {
    let mut cipso2 = open_smackfs(CIPSO2, true)?;

    write_rules(srcdir, Dirent::is_file, |name, line, r| {
        if is_comment(line) {
            return true;
        }
        if let Err(e) = cipso2.write(line.as_bytes()) {
            let e = log_error_errno!(e, "{srcdir}/{name}: failed to write '{line}' to {CIPSO2}");
            *r = r.and(Err(e));
            return false;
        }
        true
    })
}

fn write_netlabel_rules(srcdir: &str) -> Result<bool> {
    let mut dst = open_smackfs(NETLABEL, false)?;

    write_rules(
        srcdir,
        |_| true,
        |_, line, r| {
            if line.is_empty() {
                return true;
            }
            if let Err(e) = dst.write(line.as_bytes()) {
                let e = log_error_errno!(e, "Failed to flush {NETLABEL}");
                *r = r.and(Err(e));
                return false;
            }
            true
        },
    )
}

fn write_onlycap_list() -> Result<bool> {
    let f = match File::open(ONLYCAP_LIST) {
        Ok(f) => f,
        Err(e) if errno_of(&e) == Errno::ENOENT => return Ok(false),
        Err(e) => return Err(log_warning_errno!(e, "Failed to open {ONLYCAP_LIST}")),
    };

    let mut f = BufReader::new(f);
    let mut labels = Vec::new();
    while let Some(line) = read_line(&mut f, LONG_LINE_MAX)
        .map_err(|e| log_error_errno!(e, "{ONLYCAP_LIST}: failed to read line"))?
    {
        if !is_comment(&line) {
            labels.push(line);
        }
    }
    if labels.is_empty() {
        return Ok(true);
    }

    let list = labels.join(" ");
    let mut onlycap = open_smackfs(ONLYCAP, false)?;
    // Upstream includes the terminating NUL.
    onlycap
        .write(format!("{list}\0").as_bytes())
        .map_err(|e| log_error_errno!(e, "{ONLYCAP}: failed to write onlycap list({list})"))?;
    Ok(true)
}

/// Returns whether a policy was loaded.
pub fn mac_smack_setup() -> Result<bool> {
    match write_access2_rules("/etc/smack/accesses.d") {
        Err(Errno::ENOENT) => {
            log_debug!("Smack is not enabled in the kernel.");
            return Ok(false);
        }
        Ok(false) => {
            log_debug!("Smack access rules directory '/etc/smack/accesses.d/' not found");
            return Ok(false);
        }
        Ok(true) => log_info!("Successfully loaded Smack policies."),
        Err(e) => {
            log_warning_errno!(e, "Failed to load Smack access rules, ignoring");
            return Ok(false);
        }
    }

    match write_cipso2_rules("/etc/smack/cipso.d") {
        Err(Errno::ENOENT) => {
            log_debug!("Smack/CIPSO is not enabled in the kernel.");
            return Ok(false);
        }
        Ok(false) => {
            log_debug!("Smack/CIPSO access rules directory '/etc/smack/cipso.d/' not found")
        }
        Ok(true) => log_info!("Successfully loaded Smack/CIPSO policies."),
        Err(e) => {
            log_warning_errno!(e, "Failed to load Smack/CIPSO access rules, ignoring");
        }
    }

    match write_netlabel_rules("/etc/smack/netlabel.d") {
        Err(Errno::ENOENT) => {
            log_debug!("Smack/CIPSO is not enabled in the kernel.");
            return Ok(false);
        }
        Ok(false) => {
            log_debug!("Smack network host rules directory '/etc/smack/netlabel.d/' not found")
        }
        Ok(true) => log_info!("Successfully loaded Smack network host rules."),
        Err(e) => {
            log_warning_errno!(e, "Failed to load Smack network host rules, ignoring");
        }
    }

    match write_onlycap_list() {
        Err(Errno::ENOENT) => log_debug!("Smack is not enabled in the kernel."),
        Ok(false) => log_debug!("Smack onlycap list file '/etc/smack/onlycap' not found"),
        Ok(true) => log_info!("Successfully wrote Smack onlycap list."),
        Err(e) => {
            return Err(log_struct_errno!(
                LOG_EMERG,
                e,
                ["MESSAGE_ID" => SD_MESSAGE_SMACK_FAILED_WRITE],
                "Failed to write Smack onlycap list"
            ));
        }
    }
    Ok(true)
}
