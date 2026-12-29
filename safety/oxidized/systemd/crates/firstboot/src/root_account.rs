//! The root account: its password and shell.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::{OFlag, openat, renameat};
use nix::sys::stat::{Mode, fchmod};
use sd_basic::ask_password_api::{
    AskPasswordFlags, AskPasswordRequest, Passwords, ask_password_tty,
};
use sd_basic::chase::{ChaseFlags, chaseat};
use sd_basic::copy::copy_rights;
use sd_basic::creds_util::get_credential_user_password;
use sd_basic::errno::{errno_is_not_supported, errno_of};
use sd_basic::glyph_util::Glyph;
use sd_basic::libcrypt_util::hash_password;
use sd_basic::lock_util::make_lock_file_at;
use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::password_quality_util::{check_password_quality, suggest_passwords};
use sd_basic::prompt_util::{Prompt, PromptFlags, prompt_loop};
use sd_basic::selinux_util::LabelContext;
use sd_basic::stat_util::verify_regular_at;
use sd_basic::sync_util::fsync_full;
use sd_basic::time::{USEC_INFINITY, USEC_PER_DAY, now};
use sd_basic::tmpfile_util::{TmpfileCleanup, fopen_temporary_at_label};
use sd_basic::user_util::{
    ETC_PASSWD_LOCK_FILENAME, PASSWORD_LOCKED_AND_INVALID, PASSWORD_NONE, PASSWORD_SEE_SHADOW,
    Passwd, Shadow, default_root_shell_at, fgetpwent_sane, fgetspent_sane, getpwnam_malloc,
    putpwent_sane, putspent_sane, valid_shell,
};
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno, log_info, log_warning};
use sd_shared::log_error_synthetic;

use crate::{FirstBoot, read_credential_or_debug, should_configure};

pub fn find_shell(rfd: BorrowedFd, path: &str) -> Result {
    if !valid_shell(path) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "{path} is not a valid shell"
        ));
    }
    chaseat(rfd, rfd, path, ChaseFlags::empty())
        .map(drop)
        .map_err(|e| log_error_errno!(e, "Failed to resolve shell {path}"))
}

/// The hashed password of root on this system.
fn host_root_password() -> Result<String> {
    Errno::clear();
    // SAFETY: the name is a constant string, and no other thread uses the static buffer.
    let p = unsafe { libc::getspnam(c"root".as_ptr()) };
    // SAFETY: NULL, or an entry that is valid until the next call.
    let Some(p) = (unsafe { p.as_ref() }) else {
        let e = Errno::last();
        return Err(if e == Errno::from_raw(0) {
            Errno::EIO
        } else {
            e
        });
    };
    // SAFETY: the fields of an entry are strings, never NULL.
    let password = unsafe { std::ffi::CStr::from_ptr(p.sp_pwdp) };
    Ok(password.to_string_lossy().into_owned())
}

/// Copies the file with `copy` to a new one, and lets that take its place. `mode` is for the case that
/// there is no file yet.
fn rewrite(
    etc_fd: BorrowedFd,
    name: &str,
    mode: libc::mode_t,
    label_context: Option<&LabelContext>,
    copy: impl FnOnce(Option<&mut BufReader<File>>, &mut BufWriter<File>) -> Result,
) -> Result {
    let (file, tmp) = fopen_temporary_at_label(etc_fd, name, name, label_context)?;
    let mut cleanup = TmpfileCleanup::new(etc_fd, Some(tmp.clone()));

    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let mut original = match openat(etc_fd, name, flags, Mode::empty()) {
        Ok(fd) => {
            copy_rights(fd.as_fd(), file.as_fd())?;
            Some(BufReader::new(File::from(fd)))
        }
        Err(Errno::ENOENT) => {
            fchmod(&file, Mode::from_bits_truncate(mode))?;
            None
        }
        Err(e) => return Err(e),
    };

    let mut file = BufWriter::new(file);
    copy(original.as_mut(), &mut file)?;
    file.flush().map_err(|e| errno_of(&e))?;
    fsync_full(file.get_ref().as_fd())?;
    renameat(etc_fd, tmp.as_str(), etc_fd, name)?;
    cleanup.disarm();
    Ok(())
}

fn write_root_passwd(
    rfd: BorrowedFd,
    etc_fd: BorrowedFd,
    password: Option<&str>,
    shell: Option<&str>,
    label_context: Option<&LabelContext>,
) -> Result {
    rewrite(
        etc_fd,
        "passwd",
        0o644,
        label_context,
        |mut original, passwd| {
            let mut found = false;
            while let Some(original) = &mut original
                && let Some(mut i) = fgetpwent_sane(*original)?
            {
                if i.name == "root" {
                    if let Some(password) = password {
                        i.passwd = password.into();
                    }
                    if let Some(shell) = shell {
                        i.shell = shell.into();
                    }
                    found = true;
                }
                putpwent_sane(&i, passwd)?;
            }
            if found {
                return Ok(());
            }
            let root = Passwd {
                name: "root".into(),
                passwd: password.unwrap_or(PASSWORD_SEE_SHADOW).into(),
                uid: 0,
                gid: 0,
                gecos: "Super User".into(),
                dir: "/root".into(),
                shell: shell.unwrap_or_else(|| default_root_shell_at(rfd)).into(),
            };
            putpwent_sane(&root, passwd)
        },
    )
}

fn write_root_shadow(
    etc_fd: BorrowedFd,
    hashed_password: Option<&str>,
    label_context: Option<&LabelContext>,
) -> Result {
    let today = (now(libc::CLOCK_REALTIME) / USEC_PER_DAY) as i64;
    rewrite(
        etc_fd,
        "shadow",
        0o000,
        label_context,
        |mut original, shadow| {
            let mut found = false;
            while let Some(original) = &mut original
                && let Some(mut i) = fgetspent_sane(*original)?
            {
                if i.name == "root" {
                    if let Some(password) = hashed_password {
                        i.passwd = password.into();
                        i.lstchg = today;
                    }
                    found = true;
                }
                putspent_sane(&i, shadow)?;
            }
            if found {
                return Ok(());
            }
            let root = Shadow {
                name: "root".into(),
                passwd: hashed_password
                    .unwrap_or(PASSWORD_LOCKED_AND_INVALID)
                    .into(),
                lstchg: today,
                min: -1,
                max: -1,
                warn: -1,
                inact: -1,
                expire: -1,
                flag: -1,
            };
            putspent_sane(&root, shadow)
        },
    )
}

fn ask_root_password(message: &str) -> Result<Passwords> {
    let req = AskPasswordRequest {
        message: Some(message),
        until: USEC_INFINITY,
        ..Default::default()
    };
    let l = ask_password_tty(&req, AskPasswordFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to query root password"))?;
    if l.len() != 1 {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Received multiple passwords, where we expected one."
        ));
    }
    Ok(l)
}

impl FirstBoot {
    fn prompt_root_password(&mut self) -> Result {
        if self.args.root_password.is_some() {
            return Ok(());
        }
        if let Ok((password, is_hashed)) = get_credential_user_password("root") {
            self.args.root_password = Some(password);
            self.args.root_password_is_hashed = is_hashed;
            return Ok(());
        }
        if !self.may_prompt_for("root password", self.args.prompt_root_password) {
            return Ok(());
        }
        self.print_welcome();
        let _ = suggest_passwords();

        loop {
            let a = ask_root_password("Please enter the new root password (empty to skip):")?;
            if a[0].is_empty() {
                log_info!("No password entered, skipping.");
                return Ok(());
            }
            match check_password_quality(&a[0], None, Some("root")) {
                Ok(None) => {}
                Ok(Some(error)) => log_warning!("Password is weak, accepting anyway: {error}"),
                Err(e) if errno_is_not_supported(e) => {
                    log_warning!("Password quality check is not supported, proceeding anyway.");
                }
                Err(e) => return Err(log_error_errno!(e, "Failed to check password quality")),
            }
            let b = ask_root_password("Please enter the new root password again:")?;
            if a[0] == b[0] {
                self.args.root_password = Some(a[0].clone());
                return Ok(());
            }
            log_error!("Entered passwords did not match, please try again.");
        }
    }

    fn prompt_root_shell(&mut self) -> Result {
        if self.args.root_shell.is_some() {
            return Ok(());
        }
        if let Some(shell) = read_credential_or_debug("passwd.shell.root") {
            find_shell(self.rfd.as_fd(), &shell)?;
            log_debug!("Acquired root shell from credential.");
            self.args.root_shell = Some(shell);
            return Ok(());
        }
        if !self.may_prompt_for("root shell", self.args.prompt_root_shell) {
            return Ok(());
        }
        self.print_welcome();

        self.args.root_shell = prompt_loop(Prompt {
            text: "Please enter the new root shell",
            emoji: Some(Glyph::Shell),
            n_columns: Some(3),
            column_width: Some(20),
            is_valid: Some(&mut |path| Ok(find_shell(self.rfd.as_fd(), path).is_ok())),
            flags: PromptFlags::MAY_SKIP,
            ..Default::default()
        })?;
        Ok(())
    }

    pub fn process_root_account(&mut self) -> Result {
        let (_, pfd) = self.open_parent("/etc/passwd", "/etc/passwd")?;
        let pfd = pfd.as_fd();

        // Both have to be in the same directory, and not be symlinks.
        let mut configure = false;
        for s in ["passwd", "shadow"] {
            match verify_regular_at(pfd, s, false) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Verification of /etc/{s} being regular file failed"
                    ));
                }
            }
            configure |= should_configure(&self.args, pfd, s)?;
        }
        if !configure {
            log_debug!(
                "Found /etc/passwd and /etc/shadow, assuming root account has been initialized."
            );
            return Ok(());
        }

        let _lock = make_lock_file_at(pfd, ETC_PASSWD_LOCK_FILENAME, libc::LOCK_EX)
            .map_err(|e| log_error_errno!(e, "Failed to take a lock on /etc/passwd"))?;

        if self.may_copy(self.args.copy_root_shell)? {
            let p = getpwnam_malloc("root")
                .map_err(|e| log_error_errno!(e, "Failed to find passwd entry for root"))?;
            self.args.root_shell = Some(p.shell);
        }
        self.prompt_root_shell()?;

        if self.may_copy(self.args.copy_root_password)? {
            let p = host_root_password()
                .map_err(|e| log_error_errno!(e, "Failed to find shadow entry for root"))?;
            self.args.root_password = Some(p);
            self.args.root_password_is_hashed = true;
        }
        self.prompt_root_password()?;

        let hashed_password = match self.args.root_password.take() {
            Some(password) if self.args.root_password_is_hashed => Some(password),
            Some(password) => {
                let r = hash_password(&password);
                explicit_bzero_safe(&mut password.into_bytes());
                Some(r.map_err(|e| log_error_errno!(e, "Failed to hash password"))?)
            }
            None if self.args.delete_root_password => Some(PASSWORD_NONE.into()),
            // Asked, but there was no answer.
            None if self.args.prompt_root_password => Some(PASSWORD_LOCKED_AND_INVALID.into()),
            None => None,
        };
        let shell = self.args.root_shell.as_deref();
        if hashed_password.is_none() && shell.is_none() {
            log_debug!("Initialization of root account was not requested, skipping.");
            return Ok(());
        }

        let password = hashed_password.as_ref().map(|_| PASSWORD_SEE_SHADOW);
        write_root_passwd(
            self.rfd.as_fd(),
            pfd,
            password,
            shell,
            self.label_context.as_deref(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to write /etc/passwd"))?;
        log_info!("/etc/passwd written.");

        write_root_shadow(
            pfd,
            hashed_password.as_deref(),
            self.label_context.as_deref(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to write /etc/shadow"))?;
        log_info!("/etc/shadow written.");
        Ok(())
    }
}
