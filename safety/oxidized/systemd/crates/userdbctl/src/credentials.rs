//! The verb "load-credentials" of `src/userdb/userdbctl.c`: writes the records in credentials to the drop-in directories.

use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{AT_FDCWD, OFlag, openat};
use nix::sys::stat::Mode;
use nix::unistd::{AccessFlags, Gid, Uid, access, chown, mkdir, symlinkat};
use sd_basic::copy::{CopyFlags, copy_tree};
use sd_basic::creds_util::open_credentials_dir;
use sd_basic::fileio::{WriteStringFileFlags, write_string_file_at};
use sd_basic::fs_util::{XOpenFlags, xopenat_full};
use sd_basic::io_util::loop_write;
use sd_basic::log::LOG_DEBUG;
use sd_basic::mkdir::mkdir_parents;
use sd_basic::path_util::filename_is_valid;
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::user_util::{gid_is_valid, uid_is_valid};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info};
use sd_shared::log_error_synthetic;
use sd_userdb::user_record::UserDisposition;
use sd_userdb::{
    GroupRecord, UserDBFlags, UserRecord, UserRecordLoadFlags, groupdb_by_gid, groupdb_by_name,
    userdb_by_name, userdb_by_uid,
};
use sd_varlink::json::{self, FormatFlags, ParseFlags, Value};

/// A directory for records, which is opened when the first one comes.
struct UserdbDir {
    path: &'static str,
    fd: Option<Result<OwnedFd>>,
}

impl UserdbDir {
    fn new(path: &'static str) -> Self {
        Self { path, fd: None }
    }

    fn open(&mut self) -> Result<BorrowedFd<'_>> {
        let path = self.path;
        if let Some(Err(e)) = &self.fd {
            return Err(log_full_errno_field!(
                LOG_DEBUG,
                *e,
                "Previous attempt to open '{path}/' failed, skipping."
            ));
        }
        let fd = self.fd.get_or_insert_with(|| {
            let flags = OFlag::O_DIRECTORY | OFlag::O_CREAT | OFlag::O_CLOEXEC;
            xopenat_full(AT_FDCWD, path, flags, XOpenFlags::LABEL, 0o755)
                .map_err(|e| log_error_errno!(e, "Failed to open '{path}/'"))
        });
        fd.as_ref().map(OwnedFd::as_fd).map_err(|e| *e)
    }
}

struct Record {
    name: String,
    id: u32,
    /// "user" or "group"
    kind: &'static str,
    stripped: Value,
    privileged: Value,
    /// Pairs of a user and a group
    memberships: Vec<(String, String)>,
}

fn invalid<T>(message: &str) -> Result<T> {
    Err(log_error_synthetic!(Errno::EINVAL, "{message}"))
}

/// The flags for the part everybody may read, and for the rest.
fn split_flags() -> [UserRecordLoadFlags; 2] {
    use UserRecordLoadFlags as F;
    [
        F::LOAD_MASK_PRIVILEGED | F::LOG,
        F::EXTRACT_PRIVILEGED | F::EMPTY_OK | F::LOG,
    ]
}

/// `None` if the user is there already, as it should be.
fn prepare_user(name: &str, user: &str, v: &Value) -> Result<Option<(UserRecord, Record)>> {
    let ur = UserRecord::load(
        v,
        UserRecordLoadFlags::LOAD_MASK_SECRET | UserRecordLoadFlags::LOG,
    )?;
    let user_name = ur.user_name.clone().unwrap_or_default();
    if ur.is_root() {
        return invalid("Creating 'root' user from credentials is not supported.");
    }
    if ur.is_nobody() {
        return invalid("Creating 'nobody' user from credentials is not supported.");
    }
    if user != user_name {
        return invalid(&format!(
            "Credential suffix '{user}' does not match user record name '{}'",
            ur.user_name.as_deref().unwrap_or("n/a")
        ));
    }
    if !uid_is_valid(ur.uid) {
        return invalid("JSON user record missing uid field");
    }
    if !gid_is_valid(ur.gid()) {
        return invalid("JSON user record missing gid field");
    }

    let uid = ur.uid;
    let exists = || {
        log_info!(
            "User with name {user_name} and UID {uid} already exists, not creating user from credential {name}"
        );
        Ok(None)
    };
    match userdb_by_name(&user_name, None, UserDBFlags::SUPPRESS_SHADOW) {
        Ok(m) if m.uid == uid => return exists(),
        Ok(m) => {
            return Err(log_error_synthetic!(
                Errno::EEXIST,
                "Cannot create user {user_name} from credential {name} as it already exists with UID {} instead of {uid}",
                m.uid
            ));
        }
        Err(Errno::ESRCH) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if user with name {user_name} already exists"
            ));
        }
    }
    match userdb_by_uid(uid, None, UserDBFlags::SUPPRESS_SHADOW) {
        Ok(m) if m.user_name == ur.user_name => return exists(),
        Ok(m) => {
            return Err(log_error_synthetic!(
                Errno::EEXIST,
                "Cannot create user {user_name} from credential {name} as UID {uid} is already assigned to user {}",
                m.user_name.unwrap_or_default()
            ));
        }
        Err(Errno::ESRCH) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if user with UID {uid} already exists"
            ));
        }
    }

    let [stripped, privileged] = split_flags();
    let record = Record {
        id: uid,
        kind: "user",
        stripped: ur.clone_with(stripped)?.json,
        privileged: ur.clone_with(privileged)?.json,
        memberships: ur
            .member_of
            .iter()
            .map(|g| (user_name.clone(), g.clone()))
            .collect(),
        name: user_name,
    };
    Ok(Some((ur, record)))
}

fn prepare_group(name: &str, group: &str, v: &Value) -> Result<Option<Record>> {
    let gr = GroupRecord::load(
        v,
        UserRecordLoadFlags::LOAD_MASK_SECRET | UserRecordLoadFlags::LOG,
    )?;
    let group_name = gr.group_name.clone().unwrap_or_default();
    if gr.is_root() {
        return invalid("Creating 'root' group from credentials is not supported.");
    }
    if gr.is_nobody() {
        return invalid("Creating 'nobody' group from credentials is not supported.");
    }
    if group != group_name {
        return invalid(&format!(
            "Credential suffix '{group}' does not match group record name '{}'",
            gr.group_name.as_deref().unwrap_or("n/a")
        ));
    }
    if !gid_is_valid(gr.gid) {
        return invalid("JSON group record missing gid field");
    }

    let gid = gr.gid;
    let exists = || {
        log_info!(
            "Group with name {group_name} and GID {gid} already exists, not creating group from credential {name}"
        );
        Ok(None)
    };
    match groupdb_by_name(&group_name, None, UserDBFlags::SUPPRESS_SHADOW) {
        Ok(m) if m.gid == gid => return exists(),
        Ok(m) => {
            return Err(log_error_synthetic!(
                Errno::EEXIST,
                "Cannot create group {group_name} from credential {name} as it already exists with GID {} instead of {gid}",
                m.gid
            ));
        }
        Err(Errno::ESRCH) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if group with name {group_name} already exists"
            ));
        }
    }
    match groupdb_by_gid(gid, None, UserDBFlags::SUPPRESS_SHADOW) {
        Ok(m) if m.group_name == gr.group_name => return exists(),
        Ok(m) => {
            return Err(log_error_synthetic!(
                Errno::EEXIST,
                "Cannot create group {group_name} from credential {name} as GID {gid} is already assigned to group {}",
                m.group_name.unwrap_or_default()
            ));
        }
        Err(Errno::ESRCH) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if group with GID {gid} already exists"
            ));
        }
    }

    let [stripped, privileged] = split_flags();
    Ok(Some(Record {
        id: gid,
        kind: "group",
        stripped: gr.clone_with(stripped)?.json,
        privileged: gr.clone_with(privileged)?.json,
        memberships: gr
            .members
            .iter()
            .map(|u| (u.clone(), group_name.clone()))
            .collect(),
        name: group_name,
    }))
}

/// Writes a file, and a symlink to it that has the ID in its name.
fn write_record(
    dir_fd: BorrowedFd<'_>,
    dir: &str,
    record: &Record,
    json: &Value,
    suffix: &str,
    flags: WriteStringFileFlags,
) -> Result {
    let file = format!("{}.{}{suffix}", record.name, record.kind);
    let link = format!("{}.{}{suffix}", record.id, record.kind);
    let formatted = json::format(json, FormatFlags::NEWLINE)
        .map_err(|e| log_error_errno!(e, "Failed to format JSON record"))?;
    let flags = flags | WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC;
    write_string_file_at(dir_fd, &file, &formatted, flags)
        .map_err(|e| log_error_errno!(e, "Failed to write JSON record to {dir}/{file}"))?;
    symlinkat(file.as_str(), dir_fd, link.as_str())
        .map_err(|e| log_error_errno!(e, "Failed to create symlink from {link} to {file}"))?;
    log_info!("Installed {dir}/{file} from credential.");
    Ok(())
}

fn write_membership(dir_fd: BorrowedFd<'_>, dir: &str, user: &str, group: &str) -> Result {
    let membership = format!("{user}:{group}.membership");
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_CLOEXEC;
    let fd = openat(
        dir_fd,
        membership.as_str(),
        flags,
        Mode::from_bits_truncate(0o644),
    )
    .map_err(|e| log_error_errno!(e, "Failed to create {dir}/{membership}"))?;
    loop_write(fd.as_fd(), "{}\n").map_err(|e| {
        log_error_errno!(
            e,
            "Failed to write empty JSON object into {dir}/{membership}"
        )
    })?;
    log_info!("Installed {dir}/{membership} from credential.");
    Ok(())
}

/// Nothing else makes a home directory for such a user.
fn make_home_directory(ur: &UserRecord) -> Result {
    let hd = ur.home_directory();
    match access(hd, AccessFlags::F_OK) {
        Ok(()) => return Ok(()),
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(log_error_errno!(e, "Failed to check if {hd} exists")),
    }
    {
        let _umask = UmaskGuard::new(0);
        mkdir_parents(hd, 0o755)
            .map_err(|e| log_error_errno!(e, "Failed to create parent directories of {hd}"))?;
        match mkdir(hd, Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to create {hd}")),
        }
    }
    chown(
        hd,
        Some(Uid::from_raw(ur.uid)),
        Some(Gid::from_raw(ur.gid())),
    )
    .map_err(|e| log_error_errno!(e, "Failed to chown {hd}"))?;
    match copy_tree(
        ur.skeleton_directory(),
        hd,
        Some(ur.uid),
        Some(ur.gid()),
        CopyFlags::MERGE,
    ) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to copy skeleton directory to {hd}"
        )),
    }
}

/// Takes `userdb.user.NAME` and `userdb.group.NAME`, whose records stay, and `userdb.transient.user.NAME` and
/// `userdb.transient.group.NAME`, which are gone after a reboot.
fn load_credential_one(
    credential_dir_fd: BorrowedFd<'_>,
    name: &str,
    persist: &mut UserdbDir,
    transient: &mut UserdbDir,
) -> Result {
    let Some(suffix) = name.strip_prefix("userdb.") else {
        return Ok(());
    };
    let (dir, suffix) = match suffix.strip_prefix("transient.") {
        Some(rest) => (transient, rest),
        None => (persist, suffix),
    };
    let (user, group) = (suffix.strip_prefix("user."), suffix.strip_prefix("group."));
    if user.is_none() && group.is_none() {
        return Ok(());
    }
    let dir_path = dir.path;
    let dir_fd = dir.open()?;

    let parsed = openat(
        credential_dir_fd,
        name,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| json::ParseError {
        errno,
        line: 0,
        column: 0,
    })
    .and_then(|fd| json::parse_file(&mut File::from(fd), Some(name), ParseFlags::MUST_BE_OBJECT));
    let v = parsed.map_err(|e| {
        log_error_errno!(
            e.errno,
            "Failed to parse credential '{name}' as JSON at {}:{}",
            e.line,
            e.column
        )
    })?;

    let (ur, record) = match (user, group) {
        (Some(user), _) => match prepare_user(name, user, &v)? {
            Some((ur, record)) => (Some(ur), record),
            None => return Ok(()),
        },
        (None, group) => match prepare_group(name, group.unwrap_or_default(), &v)? {
            Some(record) => (None, record),
            None => return Ok(()),
        },
    };

    let file = format!("{}.{}", record.name, record.kind);
    if !filename_is_valid(&file) {
        return invalid(&format!(
            "Passed credential '{name}' would result in invalid filename '{file}'."
        ));
    }
    write_record(
        dir_fd,
        dir_path,
        &record,
        &record.stripped,
        "",
        WriteStringFileFlags::empty(),
    )?;
    if record.privileged.as_object().is_some_and(|o| !o.is_empty()) {
        let flags = WriteStringFileFlags::MODE_0600;
        write_record(
            dir_fd,
            dir_path,
            &record,
            &record.privileged,
            "-privileged",
            flags,
        )?;
    }
    for (user, group) in &record.memberships {
        write_membership(dir_fd, dir_path, user, group)?;
    }
    match ur {
        Some(ur) if ur.disposition() == Some(UserDisposition::Regular) => make_home_directory(&ur),
        _ => Ok(()),
    }
}

pub fn load_credentials() -> Result {
    let credential_dir_fd = match open_credentials_dir() {
        Err(Errno::ENXIO | Errno::ENOENT) => {
            log_debug!("No credentials found.");
            return Ok(());
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to open credentials directory"))?,
    };
    let flags = RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT | RecurseDirFlags::ENSURE_TYPE;
    let des = readdir_all(credential_dir_fd.as_fd(), flags)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate credentials"))?;

    let mut persist = UserdbDir::new("/etc/userdb");
    let mut transient = UserdbDir::new("/run/userdb");
    let mut ret = Ok(());
    for de in des.iter().filter(|de| de.kind == libc::DT_REG) {
        let name = de.name.to_string_lossy();
        ret = ret.and(load_credential_one(
            credential_dir_fd.as_fd(),
            &name,
            &mut persist,
            &mut transient,
        ));
    }
    ret
}
