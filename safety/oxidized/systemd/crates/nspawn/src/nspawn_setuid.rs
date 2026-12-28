//! `src/nspawn/nspawn-setuid.c`: becoming a user of the container, who is looked up by its getent(1).

use std::ffi::CString;
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::unistd::{Gid, Uid, execvp, fchown, pipe2};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::read_line;
use sd_basic::mkdir::{MkdirFlags, mkdir_parents, mkdir_safe};
use sd_basic::pidref::PidRef;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork_full, pidref_wait_for_terminate_and_check,
};
use sd_basic::user_util::{
    fully_set_uid_gid, gid_is_valid, parse_gid, parse_uid, reset_uid_gid, uid_is_valid,
};
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::log_error_synthetic;

const LONG_LINE_MAX: usize = 1024 * 1024;

fn spawn_getent(database: &str, key: &str) -> Result<(File, PidRef)> {
    let (read, write): (OwnedFd, OwnedFd) =
        pipe2(OFlag::O_CLOEXEC).map_err(|e| log_error_errno!(e, "Failed to allocate pipe"))?;
    let argv = ["getent", database, key]
        .map(|a| CString::new(a).map_err(|_has_nul| Errno::EINVAL))
        .into_iter()
        .collect::<Result<Vec<_>>>()?;

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::LOG
        | ForkFlags::RLIMIT_NOFILE_SAFE;
    match pidref_safe_fork_full(
        "(getent)",
        Some([-libc::EBADF, write.as_raw_fd(), -libc::EBADF]),
        &mut [],
        flags,
    )? {
        ForkResult::Child(_) => {
            let _ = execvp(c"getent", &argv);
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(libc::EXIT_FAILURE) }
        }
        ForkResult::Parent(pidref) => Ok((File::from(read), pidref)),
    }
}

/// The first line that getent prints about the user.
fn getent(database: &str, user: &str) -> Result<String> {
    let (f, pidref) = spawn_getent(database, user)?;
    let mut f = std::io::BufReader::new(f);
    let line = read_line(&mut f, LONG_LINE_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to read from getent"))?
        .ok_or_else(|| log_error_synthetic!(Errno::ESRCH, "Failed to resolve user {user}."))?;
    let _ = pidref_wait_for_terminate_and_check(
        Some(&format!("getent {database}")),
        &pidref,
        WaitFlags::LOG,
    );
    Ok(line)
}

pub fn change_uid_gid_raw(
    uid: libc::uid_t,
    gid: libc::gid_t,
    supplementary_gids: &[libc::gid_t],
    chown_stdio: bool,
) -> Result {
    let uid = if uid_is_valid(uid) { uid } else { 0 };
    let gid = if gid_is_valid(gid) { gid } else { 0 };

    if chown_stdio {
        let owner = (Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)));
        let _ = fchown(std::io::stdin(), owner.0, owner.1);
        let _ = fchown(sd_basic::stdio::stdout(), owner.0, owner.1);
        let _ = fchown(std::io::stderr(), owner.0, owner.1);
    }

    fully_set_uid_gid(uid, gid, supplementary_gids)
        .map_err(|e| log_error_errno!(e, "Changing privileges failed"))
}

/// Returns the home directory, which is created if it is missing, unless the user is root.
pub fn change_uid_gid(user: Option<&str>, chown_stdio: bool) -> Result<Option<String>> {
    let user = match user {
        None | Some("root" | "0") => {
            reset_uid_gid().map_err(|e| log_error_errno!(e, "Failed to become root"))?;
            return Ok(None);
        }
        Some(user) => user,
    };

    let line = getent("passwd", user)?;
    let mut fields = line.split(':');
    // Each field but the last is invalid if no colon follows.
    let mut field = |what: &str| {
        fields.next().ok_or_else(|| {
            log_error_synthetic!(Errno::EIO, "/etc/passwd entry has invalid {what} field.")
        })
    };
    field("user")?;
    field("user")?;
    let u = field("password")?;
    let g = field("UID")?;
    field("GID")?;
    let home = field("GECOS")?;
    field("home directory")?;

    let uid = parse_uid(u)
        .map_err(|_e| log_error_synthetic!(Errno::EIO, "Failed to parse UID of user."))?;
    let gid = parse_gid(g)
        .map_err(|_e| log_error_synthetic!(Errno::EIO, "Failed to parse GID of user."))?;

    // The name comes first, then the groups.
    let line = getent("initgroups", user)?;
    let mut p = line
        .split_once([' ', '\t', '\n', '\r'])
        .map(|(_, groups)| groups.trim_start());
    let mut gids = Vec::new();
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to parse group data from getent"))?
    {
        gids.push(
            parse_gid(&word)
                .map_err(|e| log_error_errno!(e, "Failed to parse group data from getent"))?,
        );
    }

    mkdir_parents(home, 0o775)
        .map_err(|e| log_error_errno!(e, "Failed to make home root directory"))?;
    match mkdir_safe(home, 0o755, uid, gid, MkdirFlags::empty()) {
        Ok(()) | Err(Errno::EEXIST | Errno::ENOTDIR) => {}
        Err(e) => return Err(log_error_errno!(e, "Failed to make home directory")),
    }

    change_uid_gid_raw(uid, gid, &gids, chown_stdio)?;
    Ok(Some(home.to_string()))
}
