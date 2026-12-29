//! Writing the new files: first temporary ones, then backups, and only then the new ones take their
//! place.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::os::fd::AsFd;

use nix::fcntl::AT_FDCWD;
use nix::sys::stat::{Mode, fchmod, fstat};
use sd_basic::copy::{CopyFlags, copy_bytes, copy_rights_with_fallback};
use sd_basic::creds_util::{get_credential_user_password, read_credential};
use sd_basic::fs_util::{fchmod_and_chown_with_fallback, futimens_opath};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::libaudit_util::{AUDIT_ADD_GROUP, AUDIT_ADD_USER, audit_log_acct_message};
use sd_basic::libcrypt_util::hash_password;
use sd_basic::log::program_name;
use sd_basic::path_util::{path_join, path_simplify};
use sd_basic::sync_util::fsync_full;
use sd_basic::time::now;
use sd_basic::tmpfile_util::{TmpfileCleanup, fopen_temporary_label};
use sd_basic::user_util::{
    Group, GroupShadow, NOLOGIN, PASSWORD_LOCKED_AND_INVALID, PASSWORD_SEE_SHADOW,
    PASSWORD_UNPROVISIONED, Passwd, Shadow, default_root_shell, fgetgrent_sane, fgetpwent_sane,
    fgetsgent_sane, fgetspent_sane, putgrent_sane, putpwent_sane, putsgent_sane, putspent_sane,
    valid_shell,
};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_info, log_warning_errno};
use sd_shared::log_error_synthetic;

use crate::{Context, Item, ItemType};

const USEC_PER_DAY: u64 = 86400 * 1_000_000;

/// The file that will replace another one, removed unless that happens.
struct Temporary {
    file: BufWriter<File>,
    path: String,
    cleanup: TmpfileCleanup<'static>,
}

impl Temporary {
    fn new(c: &Context, target: &str) -> Result<Self> {
        let (file, path) = fopen_temporary_label(target, target, c.label_context.as_ref())?;
        let cleanup = TmpfileCleanup::new(AT_FDCWD, Some(path.clone()));
        Ok(Self {
            file: BufWriter::new(file),
            path,
            cleanup,
        })
    }

    /// Opens the current version, and gives the new one the same owner and mode, or `mode` if there is
    /// none yet.
    fn original(&self, path: &str, mode: libc::mode_t) -> Result<Option<BufReader<File>>> {
        let original = match File::open(path) {
            Ok(original) => original,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fchmod(self.file.get_ref(), Mode::from_bits_truncate(mode))
                    .map_err(|e| log_error_errno!(e, "Failed to fchmod {}", self.path))?;
                return Ok(None);
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to open {path}")),
        };
        // Packaging tools call us without /proc.
        copy_rights_with_fallback(
            original.as_fd(),
            self.file.get_ref().as_fd(),
            Some(&self.path),
        )
        .map_err(|e| {
            log_error_errno!(e, "Failed to copy permissions from {path} to {}", self.path)
        })?;
        Ok(Some(BufReader::new(original)))
    }

    fn sync(&mut self) -> Result {
        self.file
            .flush()
            .map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO)))
            .and_then(|()| fsync_full(self.file.get_ref().as_fd()))
            .map_err(|e| log_error_errno!(e, "Failed to flush {}", self.path))
    }

    fn rename(mut self, target: &str) -> Result {
        nix::fcntl::renameat(AT_FDCWD, self.path.as_str(), AT_FDCWD, target)?;
        self.cleanup.disarm();
        Ok(())
    }
}

/// Keeps the previous version as `x-`.
fn make_backup(c: &Context, x: &str) -> Result {
    let src = match File::open(x) {
        Ok(src) => src,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO))),
    };
    let st = fstat(&src)?;
    let backup = format!("{x}-");
    let dst = Temporary::new(c, x)?;
    let fd = dst.file.get_ref().as_fd();
    copy_bytes(src.as_fd(), fd, u64::MAX, CopyFlags::empty())?;

    // Not too bad if it is still ours and nobody else can read it.
    if let Err(e) = fchmod_and_chown_with_fallback(
        fd,
        Some(&dst.path),
        st.st_mode & 0o7777,
        st.st_uid,
        st.st_gid,
    ) {
        log_warning_errno!(e, "Failed to change access mode or ownership of {backup}");
    }
    let times = [
        libc::timespec {
            tv_sec: st.st_atime,
            tv_nsec: st.st_atime_nsec,
        },
        libc::timespec {
            tv_sec: st.st_mtime,
            tv_nsec: st.st_mtime_nsec,
        },
    ];
    if let Err(e) = futimens_opath(fd, Some(&times)) {
        log_warning_errno!(e, "Failed to fix access and modification time of {backup}");
    }
    fsync_full(fd)?;
    dst.rename(&backup)
}

/// Entries for NIS, which have to stay at the end.
fn is_nis(name: &str) -> bool {
    name.starts_with(['+', '-'])
}

/// `$SOURCE_DATE_EPOCH`, for reproducible images
fn source_date_epoch_or_now() -> u64 {
    std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|e| e.parse::<u64>().ok()?.checked_mul(1_000_000))
        .unwrap_or_else(|| now(libc::CLOCK_REALTIME))
}

/// The login shell that the user gets if no credential says something else.
pub fn pick_shell(root: Option<&str>, i: &Item) -> Option<String> {
    if i.type_ != ItemType::AddUser {
        return None;
    }
    Some(match &i.shell {
        Some(shell) => shell.clone(),
        None if i.uid == Some(0) => default_root_shell(root).into(),
        None => NOLOGIN.into(),
    })
}

fn read_shell_credential(i: &Item) -> Result<Option<String>> {
    let cn = format!("passwd.shell.{}", i.name);
    let shell = match read_credential(&cn) {
        Ok(shell) => path_simplify(&String::from_utf8_lossy(&shell)),
        Err(e) => {
            log_debug_errno!(e, "Couldn't read credential '{cn}', ignoring");
            return Ok(None);
        }
    };
    if !valid_shell(&shell) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Shell credential '{cn}' specifies invalid login shell '{shell}'."
        ));
    }
    Ok(Some(shell))
}

/// Adds the members that are missing. Returns whether there were any.
fn add_members(c: &Context, group: &str, mem: &mut Vec<String>) -> bool {
    let missing: Vec<_> = c
        .members
        .get(group)
        .into_iter()
        .flatten()
        .filter(|m| !mem.contains(m))
        .cloned()
        .collect();
    if missing.is_empty() {
        return false;
    }
    mem.extend(missing);
    mem.sort();
    mem.dedup();
    true
}

impl Context {
    fn write_temporary_passwd(&self, path: &str) -> Result<Option<Temporary>> {
        if self.todo_uids.is_empty() {
            return Ok(None);
        }
        let todo = self.todo_uids.values().map(|n| &self.items[*n]);
        if self.args.dry_run {
            for i in todo {
                read_shell_credential(i)?;
            }
            log_info!("Would write /etc/passwd{}", glyph(Glyph::Ellipsis));
            return Ok(None);
        }

        let mut t = Temporary::new(self, path)
            .map_err(|e| log_debug_errno!(e, "Failed to open temporary copy of {path}"))?;
        let existing = |e: Errno, name: &str| {
            log_debug_errno!(
                e,
                "Failed to add existing user \"{name}\" to temporary passwd file"
            )
        };

        let mut original = t.original(path, 0o644)?;
        let mut next = || match &mut original {
            Some(f) => fgetpwent_sane(f).map_err(|e| log_debug_errno!(e, "Failed to read {path}")),
            None => Ok(None),
        };
        let mut nis = None;
        while let Some(pw) = next()? {
            if self
                .users
                .get(&pw.name)
                .is_some_and(|i| self.items[*i].todo_user)
            {
                return Err(log_error_synthetic!(
                    Errno::EEXIST,
                    "{path}: User \"{}\" already exists.",
                    pw.name
                ));
            }
            if self.todo_uids.contains_key(&pw.uid) {
                return Err(log_error_synthetic!(
                    Errno::EEXIST,
                    "{path}: Detected collision for UID {}.",
                    pw.uid
                ));
            }
            if is_nis(&pw.name) {
                nis = Some(pw);
                break;
            }
            putpwent_sane(&pw, &mut t.file).map_err(|e| existing(e, &pw.name))?;
        }

        for i in todo {
            let shell = read_shell_credential(i)?.or_else(|| pick_shell(self.root(), i));
            let n = Passwd {
                name: i.name.clone(),
                passwd: PASSWORD_SEE_SHADOW.into(),
                uid: i.uid.unwrap_or(0),
                gid: i.gid.unwrap_or(0),
                gecos: i.description.clone().unwrap_or_default(),
                dir: i.home.clone().unwrap_or_else(|| "/".into()),
                shell: shell.unwrap_or_default(),
            };
            putpwent_sane(&n, &mut t.file).map_err(|e| {
                log_debug_errno!(
                    e,
                    "Failed to add new user \"{}\" to temporary passwd file",
                    i.name
                )
            })?;
        }

        while let Some(pw) = nis {
            putpwent_sane(&pw, &mut t.file).map_err(|e| existing(e, &pw.name))?;
            nis = next()?;
        }
        t.sync()?;
        Ok(Some(t))
    }

    /// Users that are in the file already are taken off the list, and only marked as changed.
    fn write_temporary_shadow(&mut self, path: &str) -> Result<Option<Temporary>> {
        if self.todo_uids.is_empty() {
            return Ok(None);
        }
        if self.args.dry_run {
            log_info!("Would write /etc/shadow{}", glyph(Glyph::Ellipsis));
            return Ok(None);
        }

        let mut t = Temporary::new(self, path)
            .map_err(|e| log_debug_errno!(e, "Failed to open temporary copy of {path}"))?;
        let existing = |e: Errno, name: &str| {
            log_debug_errno!(
                e,
                "Failed to add existing user \"{name}\" to temporary shadow file"
            )
        };
        let lstchg = (source_date_epoch_or_now() / USEC_PER_DAY) as i64;

        let mut original = t.original(path, 0)?;
        let mut next = || match &mut original {
            Some(f) => fgetspent_sane(f).map_err(|e| log_debug_errno!(e, "Failed to read {path}")),
            None => Ok(None),
        };
        let mut nis = None;
        while let Some(mut sp) = next()? {
            if let Some(i) = self
                .users
                .get(&sp.name)
                .map(|i| &mut self.items[*i])
                .filter(|i| i.todo_user)
            {
                sp.lstchg = lstchg;
                i.todo_user = false;
                self.todo_uids.shift_remove(&i.uid.unwrap_or(0));
            }
            if is_nis(&sp.name) {
                nis = Some(sp);
                break;
            }
            putspent_sane(&sp, &mut t.file).map_err(|e| existing(e, &sp.name))?;
        }

        for i in self.todo_uids.values().map(|n| &self.items[*n]) {
            let password = match get_credential_user_password(&i.name) {
                Ok((password, true)) => Some(password),
                Ok((password, false)) => Some(
                    hash_password(&password)
                        .map_err(|e| log_debug_errno!(e, "Failed to hash password"))?,
                ),
                Err(e) => {
                    log_debug_errno!(
                        e,
                        "Couldn't read password credential for user '{}', ignoring",
                        i.name
                    );
                    None
                }
            };
            // Unless we know better, systemd-firstboot sets that of root later.
            let default = if i.name == "root" {
                PASSWORD_UNPROVISIONED
            } else {
                PASSWORD_LOCKED_AND_INVALID
            };
            let n = Shadow {
                name: i.name.clone(),
                passwd: password.unwrap_or_else(|| default.into()),
                lstchg,
                min: -1,
                max: -1,
                warn: -1,
                inact: -1,
                expire: if i.locked { 1 } else { -1 },
                flag: -1,
            };
            putspent_sane(&n, &mut t.file).map_err(|e| {
                log_debug_errno!(
                    e,
                    "Failed to add new user \"{}\" to temporary shadow file",
                    i.name
                )
            })?;
        }

        while let Some(sp) = nis {
            putspent_sane(&sp, &mut t.file).map_err(|e| existing(e, &sp.name))?;
            nis = next()?;
        }
        t.sync()?;
        Ok(Some(t))
    }

    fn write_temporary_group(&self, path: &str) -> Result<Option<Temporary>> {
        if self.todo_gids.is_empty() && self.members.is_empty() {
            return Ok(None);
        }
        if self.args.dry_run {
            log_info!("Would write /etc/group{}", glyph(Glyph::Ellipsis));
            return Ok(None);
        }

        let mut t = Temporary::new(self, path)
            .map_err(|e| log_error_errno!(e, "Failed to open temporary copy of {path}"))?;
        let existing = |e: Errno, name: &str| {
            log_error_errno!(
                e,
                "Failed to add existing group \"{name}\" to temporary group file"
            )
        };

        let mut original = t.original(path, 0o644)?;
        let mut next = || match &mut original {
            Some(f) => fgetgrent_sane(f).map_err(|e| log_error_errno!(e, "Failed to read {path}")),
            None => Ok(None),
        };
        let mut nis = None;
        let mut group_changed = false;
        while let Some(mut gr) = next()? {
            if self
                .groups
                .get(&gr.name)
                .is_some_and(|i| self.items[*i].todo_group)
            {
                return Err(log_error_synthetic!(
                    Errno::EEXIST,
                    "{path}: Group \"{}\" already exists.",
                    gr.name
                ));
            }
            if self.todo_gids.contains_key(&gr.gid) {
                return Err(log_error_synthetic!(
                    Errno::EEXIST,
                    "{path}: Detected collision for GID {}.",
                    gr.gid
                ));
            }
            if is_nis(&gr.name) {
                nis = Some(gr);
                break;
            }
            group_changed |= add_members(self, &gr.name, &mut gr.mem);
            putgrent_sane(&gr, &mut t.file).map_err(|e| existing(e, &gr.name))?;
        }

        for i in self.todo_gids.values().map(|n| &self.items[*n]) {
            let mut n = Group {
                name: i.name.clone(),
                passwd: PASSWORD_SEE_SHADOW.into(),
                gid: i.gid.unwrap_or(0),
                mem: Vec::new(),
            };
            add_members(self, &i.name, &mut n.mem);
            putgrent_sane(&n, &mut t.file).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to add new group \"{}\" to temporary group file",
                    i.name
                )
            })?;
            group_changed = true;
        }

        while let Some(gr) = nis {
            putgrent_sane(&gr, &mut t.file).map_err(|e| existing(e, &gr.name))?;
            nis = next()?;
        }
        t.sync()?;
        Ok(group_changed.then_some(t))
    }

    fn write_temporary_gshadow(&mut self, path: &str) -> Result<Option<Temporary>> {
        if self.todo_gids.is_empty() && self.members.is_empty() {
            return Ok(None);
        }
        if self.args.dry_run {
            log_info!("Would write /etc/gshadow{}", glyph(Glyph::Ellipsis));
            return Ok(None);
        }

        let mut t = Temporary::new(self, path)
            .map_err(|e| log_error_errno!(e, "Failed to open temporary copy of {path}"))?;
        let mut group_changed = false;
        if let Some(mut original) = t.original(path, 0)? {
            while let Some(mut sg) = fgetsgent_sane(&mut original)? {
                // It is in here already, so there is nothing left to do for it.
                if let Some(i) = self
                    .groups
                    .get(&sg.name)
                    .map(|i| &mut self.items[*i])
                    .filter(|i| i.todo_group)
                {
                    i.todo_group = false;
                    self.todo_gids.shift_remove(&i.gid.unwrap_or(0));
                }
                group_changed |= add_members(self, &sg.name, &mut sg.mem);
                putsgent_sane(&sg, &mut t.file).map_err(|e| {
                    log_error_errno!(
                        e,
                        "Failed to add existing group \"{}\" to temporary gshadow file",
                        sg.name
                    )
                })?;
            }
        }

        for i in self.todo_gids.values().map(|n| &self.items[*n]) {
            let mut n = GroupShadow {
                name: i.name.clone(),
                passwd: PASSWORD_LOCKED_AND_INVALID.into(),
                adm: Vec::new(),
                mem: Vec::new(),
            };
            add_members(self, &i.name, &mut n.mem);
            putsgent_sane(&n, &mut t.file).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to add new group \"{}\" to temporary gshadow file",
                    i.name
                )
            })?;
            group_changed = true;
        }
        t.sync()?;
        Ok(group_changed.then_some(t))
    }

    /// With the name and not the ID, or else the name would not be in the message.
    fn log_audit_accounts(&self, what: ItemType) {
        let Some(fd) = &self.audit_fd else { return };
        if self.args.dry_run {
            return;
        }
        let (kind, op, todo) = match what {
            ItemType::AddUser => (AUDIT_ADD_USER, "adding-user", &self.todo_uids),
            ItemType::AddGroup => (AUDIT_ADD_GROUP, "adding-group", &self.todo_gids),
        };
        for n in todo.values() {
            let _ = audit_log_acct_message(
                fd.as_fd(),
                kind,
                &program_name(),
                op,
                &self.items[*n].name,
                true,
            );
        }
    }

    pub fn write_files(&mut self) -> Result {
        let root = self.args.root.clone().unwrap_or_default();
        let [group_path, gshadow_path, passwd_path, shadow_path] =
            ["/etc/group", "/etc/gshadow", "/etc/passwd", "/etc/shadow"]
                .map(|p| path_join(&[&root, p]));

        let group = self.write_temporary_group(&group_path)?;
        let gshadow = self.write_temporary_gshadow(&gshadow_path)?;
        let passwd = self.write_temporary_passwd(&passwd_path)?;
        let shadow = self.write_temporary_shadow(&shadow_path)?;

        let files = [
            (group, group_path),
            (gshadow, gshadow_path),
            (passwd, passwd_path),
            (shadow, shadow_path),
        ];
        for (tmp, path) in &files {
            if tmp.is_some() {
                make_backup(self, path)
                    .map_err(|e| log_error_errno!(e, "Failed to backup {path}"))?;
            }
        }
        for (n, (tmp, path)) in files.into_iter().enumerate() {
            if let Some(tmp) = tmp {
                let from = tmp.path.clone();
                tmp.rename(&path)
                    .map_err(|e| log_error_errno!(e, "Failed to rename {from} to {path}"))?;
            }
            match n {
                0 => self.log_audit_accounts(ItemType::AddGroup),
                2 => self.log_audit_accounts(ItemType::AddUser),
                _ => {}
            }
        }
        Ok(())
    }
}
