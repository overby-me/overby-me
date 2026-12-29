//! `src/shared/ask-password-api.c`: getting a password from the credentials, the kernel keyring, or
//! somebody who is asked on the terminal, by an agent, or through Plymouth.

use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;

use nix::fcntl::OFlag;
use nix::unistd::UnlinkatFlags;

use crate::ansi_color::{ANSI_HIGHLIGHT, ANSI_NORMAL, ansi_grey, colors_enabled};
use crate::creds_util::read_credential;
use crate::env_util::secure_getenv;
use crate::errno::{errno_is_not_supported, errno_is_transient, errno_of};
use crate::fs_util::{open_mkdir, rename_noreplace, touch_fd};
use crate::glyph_util::{Glyph, emoji_enabled, glyph};
use crate::inotify_util::{inotify_add_watch, inotify_add_watch_fd, inotify_init1};
use crate::io_util::{flush_fd, loop_write, loop_write_full, ppoll_usec};
use crate::memory_util::{Erased, explicit_bzero_safe};
use crate::nulstr_util::{strv_make_nulstr, strv_parse_nulstr};
use crate::parse_util::safe_atoi;
use crate::path_lookup::xdg_user_runtime_dir;
use crate::plymouth_util::{plymouth_build_password_packet, plymouth_connect};
use crate::process_util::getpid_cached;
use crate::random_util::random_u64;
use crate::signal_util::{BlockSignals, signalfd_new};
use crate::socket_address::{bind, setsockopt_int, sockaddr_un_set_path};
use crate::socket_util::{recvmsg_safe, socket};
use crate::string_util::{StringSafeFlags, char_is_cc, string_is_safe};
use crate::terminal_util::{
    dev_console_colors_enabled, isatty_safe, tcgetattr, tcsetattr, termios_disable_echo,
};
use crate::time::{USEC_INFINITY, USEC_PER_MINUTE, USEC_PER_SEC, Usec, now, parse_sec};
use crate::tmpfile_util::fopen_temporary_at;
use crate::umask_util::UmaskGuard;
use crate::utf8::{utf8_encoded_valid_unichar, utf8_n_codepoints};
use crate::{Errno, Result};

const KEYRING_TIMEOUT_USEC: Usec = 5 * USEC_PER_MINUTE / 2;
const KEY_SPEC_USER_KEYRING: i32 = -4;
const KEYCTL_READ: libc::c_long = 11;
const KEYCTL_SET_TIMEOUT: libc::c_long = 15;
const LINE_MAX: usize = 2048;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct AskPasswordFlags: u32 {
        /// Read from the kernel keyring.
        const ACCEPT_CACHED = 1 << 0;
        /// Write what was acquired otherwise to the kernel keyring.
        const PUSH_CACHE = 1 << 1;
        /// Show the password while it is typed.
        const ECHO = 1 << 2;
        /// Show nothing while it is typed, not even asterisks.
        const SILENT = 1 << 3;
        const NO_TTY = 1 << 4;
        const NO_AGENT = 1 << 5;
        /// Use colors if /dev/console has them.
        const CONSOLE_COLOR = 1 << 6;
        const NO_CREDENTIAL = 1 << 7;
        const HIDE_EMOJI = 1 << 8;
        /// Never ask anybody.
        const HEADLESS = 1 << 9;
        /// Only the agents of this user, not those of the system.
        const USER = 1 << 10;
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AskPasswordRequest<'a> {
    pub message: Option<&'a str>,
    /// Name of a key of type "user".
    pub keyring: Option<&'a str>,
    /// As in the icon naming specification.
    pub icon: Option<&'a str>,
    pub id: Option<&'a str>,
    /// Name of a credential.
    pub credential: Option<&'a str>,
    /// The question is withdrawn when this file vanishes.
    pub flag_file: Option<&'a str>,
    pub tty_fd: Option<BorrowedFd<'a>>,
    /// The question is withdrawn at `POLLHUP`.
    pub hup_fd: Option<BorrowedFd<'a>>,
    /// In `CLOCK_MONOTONIC`, 0 for no limit.
    pub until: Usec,
}

/// Passwords, which are erased when dropped.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Passwords(Vec<String>);

impl From<Vec<String>> for Passwords {
    fn from(l: Vec<String>) -> Self {
        Self(l)
    }
}

impl std::ops::Deref for Passwords {
    type Target = [String];
    fn deref(&self) -> &[String] {
        &self.0
    }
}

impl Drop for Passwords {
    fn drop(&mut self) {
        for s in &mut self.0 {
            explicit_bzero_safe(&mut std::mem::take(s).into_bytes());
        }
    }
}

fn passwords_from_nulstr(b: &[u8]) -> Result<Passwords> {
    let l: Result<Vec<String>> = strv_parse_nulstr(b)
        .into_iter()
        .map(|s| String::from_utf8(s.to_vec()).map_err(|_e| Errno::EINVAL))
        .collect();
    l.map(Passwords)
}

fn lookup_key(keyname: &str) -> Result<i32> {
    let name = std::ffi::CString::new(keyname).map_err(|_e| Errno::EINVAL)?;
    let none = std::ptr::null::<libc::c_char>();
    // SAFETY: strings or NULL.
    let serial = unsafe {
        libc::syscall(
            libc::SYS_request_key,
            c"user".as_ptr(),
            name.as_ptr(),
            none,
            0,
        )
    };
    Ok(Errno::result(serial)? as i32)
}

/// `keyring_read()`
pub fn keyring_read(serial: i32) -> Result<Erased> {
    let mut buf = Erased::from(vec![0; 100]);
    loop {
        // SAFETY: the buffer comes with its size.
        let n = Errno::result(unsafe {
            libc::syscall(
                libc::SYS_keyctl,
                KEYCTL_READ,
                serial,
                buf.as_mut_ptr(),
                buf.len(),
                0,
            )
        })? as usize;
        // The key may be larger, or grow in between.
        if n <= buf.len() {
            return Ok(Erased::from(buf[..n].to_vec()));
        }
        buf = Erased::from(vec![0; n]);
    }
}

fn retrieve_key(serial: i32) -> Result<Passwords> {
    passwords_from_nulstr(&keyring_read(serial)?)
}

/// Where the agent of this user looks for questions, `None` without a runtime directory.
pub fn acquire_user_ask_password_directory() -> Result<Option<String>> {
    match xdg_user_runtime_dir(Some("systemd/ask-password")) {
        Err(Errno::ENXIO) => Ok(None),
        r => r.map(Some),
    }
}

fn get_ask_password_directory_for_flags(flags: AskPasswordFlags) -> Result<Option<String>> {
    if flags.contains(AskPasswordFlags::USER) {
        return acquire_user_ask_password_directory();
    }
    Ok(Some("/run/systemd/ask-password/".into()))
}

fn touch_ask_password_directory(flags: AskPasswordFlags) -> Result {
    if let Some(p) = get_ask_password_directory_for_flags(flags)? {
        let fd = open_mkdir(&p, OFlag::O_CLOEXEC, 0o755)?;
        touch_fd(fd.as_fd(), USEC_INFINITY)?;
    }
    Ok(())
}

fn keyring_cache_timeout() -> Usec {
    static SAVED: OnceLock<Usec> = OnceLock::new();
    *SAVED.get_or_init(|| {
        let Some(e) = secure_getenv("SYSTEMD_ASK_PASSWORD_KEYRING_TIMEOUT_SEC") else {
            return KEYRING_TIMEOUT_USEC;
        };
        parse_sec(&e).unwrap_or_else(|r| {
            log_debug_errno_field!(
                r,
                "Invalid value in $SYSTEMD_ASK_PASSWORD_KEYRING_TIMEOUT_SEC, ignoring: {e}"
            );
            KEYRING_TIMEOUT_USEC
        })
    })
}

fn keyring_from_string(s: &str) -> Option<i32> {
    [
        "thread",
        "process",
        "session",
        "user",
        "user-session",
        "group",
    ]
    .iter()
    .position(|k| *k == s)
    .map(|i| -(i as i32 + 1))
}

fn keyring_cache_type() -> i32 {
    static SAVED: OnceLock<i32> = OnceLock::new();
    *SAVED.get_or_init(|| {
        let Some(e) = secure_getenv("SYSTEMD_ASK_PASSWORD_KEYRING_TYPE") else {
            return KEY_SPEC_USER_KEYRING;
        };
        let keyring = match safe_atoi(&e) {
            Ok(n) => (n >= 0).then_some(n),
            Err(_) => keyring_from_string(&e),
        };
        keyring.unwrap_or_else(|| {
            log_debug_errno_field!(
                Errno::EINVAL,
                "Invalid value in $SYSTEMD_ASK_PASSWORD_KEYRING_TYPE, ignoring: {e}"
            );
            KEY_SPEC_USER_KEYRING
        })
    })
}

fn add_to_keyring(keyname: &str, flags: AskPasswordFlags, passwords: &[String]) -> Result {
    if !flags.contains(AskPasswordFlags::PUSH_CACHE)
        || keyring_cache_timeout() == 0
        || passwords.is_empty()
    {
        return Ok(());
    }
    let mut l = match lookup_key(keyname) {
        Ok(serial) => retrieve_key(serial)?,
        Err(Errno::ENOKEY) => Passwords::default(),
        Err(e) => return Err(e),
    };
    let n = l.len();
    for p in passwords {
        if !l.contains(p) {
            l.0.push(p.clone());
        }
    }
    if l.len() == n {
        return Ok(());
    }

    // The separator is only there if there is something to separate.
    let p = Erased::from(strv_make_nulstr(&l));
    let len = p.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    let name = std::ffi::CString::new(keyname).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: strings, and a buffer with its size.
    let serial = Errno::result(unsafe {
        libc::syscall(
            libc::SYS_add_key,
            c"user".as_ptr(),
            name.as_ptr(),
            p.as_ptr(),
            len,
            keyring_cache_type(),
        )
    })?;

    if keyring_cache_timeout() != USEC_INFINITY {
        let secs = keyring_cache_timeout().div_ceil(USEC_PER_SEC);
        // SAFETY: integers only.
        let r = unsafe { libc::syscall(libc::SYS_keyctl, KEYCTL_SET_TIMEOUT, serial, secs, 0, 0) };
        if let Err(e) = Errno::result(r) {
            log_debug_errno!(e, "Failed to adjust kernel keyring key timeout");
        }
    }
    // Whoever waits for an answer looks at the keyring then.
    let _ = touch_ask_password_directory(flags);
    log_debug!("Added key to kernel keyring as {serial}.");
    Ok(())
}

fn add_to_keyring_and_log(keyname: &str, flags: AskPasswordFlags, passwords: &[String]) {
    if let Err(e) = add_to_keyring(keyname, flags, passwords) {
        log_debug_errno!(e, "Failed to add password to kernel keyring");
    }
}

/// `ENOKEY` if there is no such key, whatever the reason.
fn ask_password_keyring(keyname: &str, flags: AskPasswordFlags) -> Result<Passwords> {
    if !flags.contains(AskPasswordFlags::ACCEPT_CACHED) {
        return Err(Errno::EUNATCH);
    }
    let serial = match lookup_key(keyname) {
        // EACCES is different: there is a keyring, but we may not use the key.
        Err(e) if errno_is_not_supported(e) || matches!(e, Errno::EPERM | Errno::ENOKEY) => {
            return Err(Errno::ENOKEY);
        }
        r => r.map_err(|e| log_debug_errno!(e, "Failed to look up key {keyname} in keyring"))?,
    };
    let l = retrieve_key(serial)?;
    if l.is_empty() {
        log_debug!("Found an empty password from keyring.");
        return Err(Errno::ENOKEY);
    }
    Ok(l)
}

fn pollfd(fd: Option<BorrowedFd>, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: fd.map_or(-1, |fd| fd.as_raw_fd()),
        events,
        revents: 0,
    }
}

fn remaining(until: Usec) -> Usec {
    match until {
        0 => USEC_INFINITY,
        until => until.saturating_sub(now(libc::CLOCK_MONOTONIC)),
    }
}

/// Waits for an event, `EINTR` being like none.
fn wait(fds: &mut [libc::pollfd], until: Usec) -> Result {
    match ppoll_usec(fds, remaining(until)) {
        Err(Errno::EINTR) => {
            fds.iter_mut().for_each(|p| p.revents = 0);
            Ok(())
        }
        Ok(0) => Err(Errno::ETIME),
        r => r.map(drop),
    }
}

/// Watches a file for changes of the link count, i.e. for its removal.
fn watch_flag_file(inotify_fd: &OwnedFd, flag_file: &str) -> Result {
    inotify_add_watch(inotify_fd.as_fd(), flag_file, libc::IN_ATTRIB).map(drop)
}

fn check_flag_file(flag_file: Option<&str>) -> Result {
    flag_file.map_or(Ok(()), |f| {
        nix::unistd::access(f, nix::unistd::AccessFlags::F_OK)
    })
}

/// Asks through the boot splash.
pub fn ask_password_plymouth(
    req: &AskPasswordRequest,
    mut flags: AskPasswordFlags,
) -> Result<Passwords> {
    if flags.contains(AskPasswordFlags::HEADLESS) {
        return Err(Errno::ENOEXEC);
    }
    let message = req.message.unwrap_or("Password:");

    let mut inotify_fd = None;
    if let Some(flag_file) = req.flag_file {
        let fd = inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK)?;
        watch_flag_file(&fd, flag_file)?;
        inotify_fd = Some(fd);
    }

    let fd = plymouth_connect(libc::SOCK_NONBLOCK)?;
    let ask = || {
        loop_write_full(
            fd.as_fd(),
            &plymouth_build_password_packet(message)?,
            USEC_INFINITY,
        )
    };
    if flags.contains(AskPasswordFlags::ACCEPT_CACHED) {
        loop_write_full(fd.as_fd(), b"c\0", USEC_INFINITY)?;
    } else {
        ask()?;
    }

    let mut buffer = Erased::from(vec![0; LINE_MAX]);
    let mut p = 0;
    let mut pollfds = [
        pollfd(Some(fd.as_fd()), libc::POLLIN),
        pollfd(inotify_fd.as_ref().map(AsFd::as_fd), libc::POLLIN),
        pollfd(req.hup_fd, libc::POLLHUP),
    ];
    loop {
        check_flag_file(req.flag_file)?;
        wait(&mut pollfds, req.until)?;
        if pollfds[2].revents & libc::POLLHUP != 0 {
            return Err(Errno::ECONNRESET);
        }
        if let (true, Some(fd)) = (pollfds[1].revents != 0, &inotify_fd) {
            let _ = flush_fd(fd.as_fd());
        }
        if pollfds[0].revents == 0 {
            continue;
        }
        match nix::unistd::read(&fd, &mut buffer[p..]) {
            Err(e) if errno_is_transient(e) => continue,
            Ok(0) => return Err(Errno::EIO),
            r => p += r?,
        }

        match buffer[0] {
            // No password. If it was a cached one we wanted, ask for a new one.
            5 if flags.contains(AskPasswordFlags::ACCEPT_CACHED) => {
                ask()?;
                flags.remove(AskPasswordFlags::ACCEPT_CACHED);
                p = 0;
            }
            // The splash is not shown.
            5 => return Err(Errno::ENOENT),
            // One answer, or several.
            2 | 9 => {
                if p < 5 {
                    continue;
                }
                let size =
                    u32::from_le_bytes([buffer[1], buffer[2], buffer[3], buffer[4]]) as usize;
                if size + 5 > buffer.len() {
                    return Err(Errno::EIO);
                }
                if p - 5 < size {
                    continue;
                }
                let l = passwords_from_nulstr(&buffer[5..5 + size])?;
                if l.is_empty() {
                    log_debug!("Received an empty password.");
                    return Err(Errno::ECANCELED);
                }
                return Ok(l);
            }
            _ => return Err(Errno::EIO),
        }
    }
}

const NO_ECHO: &str = "(no echo) ";
const PRESS_TAB: &str = "(press TAB for no echo) ";
const SKIPPED: &str = "(skipped)";

/// The terminal we ask on. Without one, the answer comes from standard input.
struct Tty<'a>(Option<BorrowedFd<'a>>);

impl Tty<'_> {
    fn write(&self, s: impl AsRef<[u8]>) {
        if let Some(fd) = self.0 {
            let _ = loop_write(fd, s);
        }
    }

    fn backspace_chars(&self, n: usize) {
        self.write("\x08 \x08".repeat(n));
    }

    /// If it is not valid UTF-8 there probably was one character per byte. Too many do no harm.
    fn backspace_string(&self, s: &[u8]) {
        self.backspace_chars(utf8_n_codepoints(s).unwrap_or(s.len()));
    }
}

/// What was typed so far.
struct Line {
    buffer: Erased,
    len: usize,
    /// Where the character starts that is not complete yet.
    codepoint: usize,
    flags: AskPasswordFlags,
    dirty: bool,
}

impl Line {
    fn typed(&self) -> &[u8] {
        &self.buffer[..self.len]
    }

    fn truncate(&mut self, len: usize) {
        explicit_bzero_safe(&mut self.buffer[len..]);
        self.len = len;
        self.codepoint = len;
    }

    fn silent(&self) -> bool {
        self.flags.contains(AskPasswordFlags::SILENT)
    }

    fn become_silent(&mut self, tty: &Tty) {
        self.flags |= AskPasswordFlags::SILENT;
        tty.write(NO_ECHO);
    }

    /// Where the last character starts.
    fn last_character(&self) -> usize {
        let mut q = 0;
        loop {
            match utf8_encoded_valid_unichar(&self.buffer[q..]) {
                Ok(z) if z > 0 && q + z >= self.len => return q,
                Ok(z) if z > 0 => q += z,
                _ => return self.len - 1,
            }
        }
    }

    fn key(&mut self, c: u8, tty: &Tty) {
        const CTRL_U: u8 = 21;
        const DELETE: u8 = 127;
        match c {
            CTRL_U => {
                if !self.silent() {
                    tty.backspace_string(self.typed());
                }
                self.truncate(0);
            }
            b'\x08' | DELETE if self.len > 0 => {
                if !self.silent() {
                    tty.backspace_chars(1);
                }
                self.truncate(self.last_character());
            }
            // As the very first key it turns the echo off.
            b'\x08' | DELETE if !self.dirty && !self.silent() => self.become_silent(tty),
            // And so does this at any time.
            b'\t' if !self.silent() => {
                tty.backspace_string(self.typed());
                self.become_silent(tty);
            }
            c if char_is_cc(c) || self.len >= LINE_MAX => tty.write("\x07"),
            c => {
                self.buffer[self.len] = c;
                self.len += 1;
                self.dirty = true;
                if self.silent() || tty.0.is_none() {
                    return;
                }
                // Once the character is complete.
                if let Ok(n) = utf8_encoded_valid_unichar(&self.buffer[self.codepoint..]) {
                    if self.flags.contains(AskPasswordFlags::ECHO) {
                        tty.write(&self.buffer[self.codepoint..self.codepoint + n]);
                    } else {
                        tty.write(glyph(Glyph::Bullet));
                    }
                    self.codepoint = self.len;
                }
            }
        }
    }
}

/// The new line at the end, and the echo as it was.
struct RestoreTty<'a>(BorrowedFd<'a>, libc::termios);

impl Drop for RestoreTty<'_> {
    fn drop(&mut self) {
        let _ = loop_write(self.0, "\n");
        let _ = tcsetattr(self.0, &self.1);
    }
}

pub fn ask_password_tty(req: &AskPasswordRequest, flags: AskPasswordFlags) -> Result<Passwords> {
    type F = AskPasswordFlags;
    if flags.contains(F::HEADLESS) {
        return Err(Errno::ENOEXEC);
    }
    if flags.contains(F::NO_TTY) {
        return Err(Errno::EUNATCH);
    }
    let mut message = req.message.unwrap_or("Password:").to_owned();
    if !flags.contains(F::HIDE_EMOJI) && emoji_enabled() {
        message = format!("{} {message}", glyph(Glyph::LockAndKey));
    }

    let cached = req.keyring.filter(|_| flags.contains(F::ACCEPT_CACHED));
    let mut inotify_fd = None;
    if req.flag_file.is_some() || cached.is_some() {
        inotify_fd = Some(inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK)?);
    }
    if let (Some(fd), Some(flag_file)) = (&inotify_fd, req.flag_file) {
        watch_flag_file(fd, flag_file)?;
    }
    if let (Some(fd), Some(keyring)) = (&inotify_fd, cached) {
        match ask_password_keyring(keyring, flags) {
            Err(Errno::ENOKEY) => {}
            r => return r,
        }
        // It is touched when the keyring changes, see add_to_keyring().
        if let Some(path) = get_ask_password_directory_for_flags(flags)? {
            let dir = open_mkdir(&path, OFlag::O_CLOEXEC | OFlag::O_RDONLY, 0o755)?;
            inotify_add_watch_fd(fd.as_fd(), dir.as_fd(), libc::IN_ONLYDIR | libc::IN_ATTRIB)?;
        }
    }

    let own_tty;
    let mut tty = Tty(req.tty_fd);
    if tty.0.is_none() {
        let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
        own_tty = nix::fcntl::open("/dev/tty", flags, nix::sys::stat::Mode::empty()).ok();
        tty = Tty(own_tty.as_ref().map(AsFd::as_fd));
    }

    let mut press_tab_visible = false;
    let mut _restore = None;
    if let Some(fd) = tty.0 {
        let old_termios = tcgetattr(fd)?;
        let use_color = if flags.contains(F::CONSOLE_COLOR) {
            dev_console_colors_enabled()
        } else {
            colors_enabled()
        };
        let color = |c: &'static str| if use_color { c } else { "" };
        press_tab_visible = !flags.intersects(F::SILENT | F::ECHO);
        let hint = if press_tab_visible {
            format!("{}{PRESS_TAB}", color(ansi_grey()))
        } else {
            String::new()
        };
        tty.write(format!(
            "{}{message} {hint}{}",
            color(ANSI_HIGHLIGHT),
            color(ANSI_NORMAL)
        ));

        let mut new_termios = old_termios;
        termios_disable_echo(&mut new_termios);
        tcsetattr(fd, &new_termios)?;
        _restore = Some(RestoreTty(fd, old_termios));
    }

    // SAFETY: only read from.
    let input = tty
        .0
        .unwrap_or(unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) });
    let mut line = Line {
        buffer: Erased::from(vec![0; LINE_MAX + 1]),
        len: 0,
        codepoint: 0,
        flags,
        dirty: false,
    };
    let mut pollfds = [
        pollfd(Some(input), libc::POLLIN),
        pollfd(inotify_fd.as_ref().map(AsFd::as_fd), libc::POLLIN),
        pollfd(req.hup_fd, libc::POLLHUP),
    ];
    loop {
        check_flag_file(req.flag_file)?;
        wait(&mut pollfds, req.until)?;
        if pollfds[2].revents & libc::POLLHUP != 0 {
            return Err(Errno::ECONNRESET);
        }
        if let (true, Some(fd), Some(keyring)) = (pollfds[1].revents != 0, &inotify_fd, req.keyring)
        {
            let _ = flush_fd(fd.as_fd());
            match ask_password_keyring(keyring, line.flags) {
                Err(Errno::ENOKEY) => {}
                r => return r,
            }
        }
        if pollfds[0].revents == 0 {
            continue;
        }
        let mut c = [0];
        let n = match nix::unistd::read(input, &mut c) {
            Err(e) if errno_is_transient(e) => continue,
            r => r?,
        };
        if std::mem::take(&mut press_tab_visible) {
            tty.backspace_chars(PRESS_TAB.len());
        }
        const CTRL_D: u8 = 4;
        match c[0] {
            // The end of the file as well.
            b'\n' | 0 => break,
            _ if n == 0 => break,
            CTRL_D => {
                tty.write(SKIPPED);
                log_debug!("Password query was cancelled.");
                return Err(Errno::ECANCELED);
            }
            c => line.key(c, &tty),
        }
        explicit_bzero_safe(&mut c);
    }

    let password = String::from_utf8(line.typed().to_vec()).map_err(|e| {
        explicit_bzero_safe(&mut e.into_bytes());
        Errno::EINVAL
    })?;
    let l = Passwords(vec![password]);
    if let Some(keyring) = req.keyring {
        add_to_keyring_and_log(keyring, line.flags, &l);
    }
    Ok(l)
}

/// A file that is removed when this is dropped.
struct Unlink<'a> {
    dir_fd: BorrowedFd<'a>,
    name: String,
}

impl Drop for Unlink<'_> {
    fn drop(&mut self) {
        let _ = nix::unistd::unlinkat(self.dir_fd, self.name.as_str(), UnlinkatFlags::NoRemoveDir);
    }
}

fn create_socket(askpwdir: &str) -> Result<(OwnedFd, String)> {
    let fd = socket(
        libc::AF_UNIX,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )?;
    let path = format!("{askpwdir}/sck.{:x}", random_u64());
    let sa = sockaddr_un_set_path(&path)?;
    {
        let _umask = UmaskGuard::new(0o177);
        bind(fd.as_fd(), &sa)?;
    }
    setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, 1)?;
    const SO_PASSRIGHTS: i32 = 83;
    let _ = setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, SO_PASSRIGHTS, 0);
    Ok((fd, path))
}

/// The fields go into a file with assignments, to which a line break could add another one.
pub fn ask_password_agent_prompt_fields_are_safe(req: &AskPasswordRequest) -> bool {
    let flags = StringSafeFlags::ALLOW_EMPTY
        | StringSafeFlags::ALLOW_BACKSLASHES
        | StringSafeFlags::ALLOW_QUOTES
        | StringSafeFlags::ALLOW_GLOBS;
    [req.message, req.icon, req.id]
        .into_iter()
        .flatten()
        .all(|s| string_is_safe(s, flags))
}

/// Receives one answer. `None` if it was not a valid one.
fn receive_answer(socket_fd: BorrowedFd) -> Result<Option<Passwords>> {
    let mut passphrase = Erased::from(vec![0; LINE_MAX + 1]);
    let control = size_of::<libc::cmsghdr>() + size_of::<libc::ucred>() + 16;
    let m = match recvmsg_safe(socket_fd, &mut passphrase, control, 0) {
        Err(e) if errno_is_transient(e) => return Ok(None),
        Err(e @ (Errno::ECHRNG | Errno::EXFULL)) => {
            log_debug_errno!(e, "Got truncated message, ignoring");
            return Ok(None);
        }
        r => r?,
    };
    if m.size == 0 {
        log_debug!("Got empty reply from ask-password agent, ignoring.");
        return Ok(None);
    }
    let Some(ucred) = m.ucred() else {
        log_debug!("Received message without credentials, ignoring.");
        return Ok(None);
    };
    // SAFETY: always succeeds.
    if ucred.uid != unsafe { libc::getuid() } && ucred.uid != 0 {
        log_debug!("Got password response from bad user, ignoring.");
        return Ok(None);
    }

    match passphrase[0] {
        b'-' => return Err(Errno::ECANCELED),
        // Without anything after it this is an empty password.
        b'+' if m.size == 1 => return Ok(Some(Passwords(vec![String::new()]))),
        b'+' => {
            let l = passwords_from_nulstr(&passphrase[1..m.size])?;
            if !l.is_empty() {
                return Ok(Some(l));
            }
        }
        _ => {}
    }
    log_debug!("Got invalid response from ask-password agent, ignoring.");
    Ok(None)
}

pub fn ask_password_agent(req: &AskPasswordRequest, flags: AskPasswordFlags) -> Result<Passwords> {
    if flags.contains(AskPasswordFlags::HEADLESS) {
        return Err(Errno::ENOEXEC);
    }
    if flags.contains(AskPasswordFlags::NO_AGENT) {
        return Err(Errno::EUNATCH);
    }
    if req.flag_file.is_some() {
        return Err(Errno::EOPNOTSUPP);
    }
    if !ask_password_agent_prompt_fields_are_safe(req) {
        log_debug!("Password request contains unsafe characters, refusing.");
        return Err(Errno::EINVAL);
    }

    let askpwdir = get_ask_password_directory_for_flags(flags)?.ok_or(Errno::ENXIO)?;
    let dir = open_mkdir(&askpwdir, OFlag::O_CLOEXEC, 0o755)
        .map_err(|e| log_debug_errno!(e, "Failed to open directory '{askpwdir}'"))?;

    let mut inotify_fd = None;
    if let Some(keyring) = req
        .keyring
        .filter(|_| flags.contains(AskPasswordFlags::ACCEPT_CACHED))
    {
        match ask_password_keyring(keyring, flags) {
            Err(Errno::ENOKEY) => {}
            r => return r,
        }
        let fd = inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK)?;
        inotify_add_watch_fd(fd.as_fd(), dir.as_fd(), libc::IN_ONLYDIR | libc::IN_ATTRIB)?;
        inotify_fd = Some(fd);
    }

    let signals = [libc::SIGINT, libc::SIGTERM];
    let _blocked = BlockSignals::new(&signals)?;
    let signal_fd = signalfd_new(&signals, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC)?;

    let target = format!("ask.{}", random_u64());
    let (mut f, name) = fopen_temporary_at(dir.as_fd(), &target)?;
    let mut file = Unlink {
        dir_fd: dir.as_fd(),
        name,
    };
    let (socket_fd, socket_name) = create_socket(&askpwdir)?;
    let _socket = Unlink {
        dir_fd: crate::fd_util::AT_FDCWD,
        name: socket_name.clone(),
    };

    let has = |flag| flags.contains(flag) as i32;
    let mut question = format!(
        "[Ask]\nPID={}\nSocket={socket_name}\nAcceptCached={}\nEcho={}\nNotAfter={}\nSilent={}\n",
        getpid_cached(),
        has(AskPasswordFlags::ACCEPT_CACHED),
        has(AskPasswordFlags::ECHO),
        req.until,
        has(AskPasswordFlags::SILENT),
    );
    for (key, value) in [("Message", req.message), ("Icon", req.icon), ("Id", req.id)] {
        if let Some(value) = value {
            question += &format!("{key}={value}\n");
        }
    }
    nix::sys::stat::fchmod(&f, nix::sys::stat::Mode::from_bits_retain(0o644))?;
    f.write_all(question.as_bytes()).map_err(|e| errno_of(&e))?;
    drop(f);
    rename_noreplace(dir.as_fd(), &file.name, dir.as_fd(), &target)?;
    file.name = target;

    let mut pollfds = [
        pollfd(Some(socket_fd.as_fd()), libc::POLLIN),
        pollfd(Some(signal_fd.as_fd()), libc::POLLIN),
        pollfd(inotify_fd.as_ref().map(AsFd::as_fd), libc::POLLIN),
        pollfd(req.hup_fd, libc::POLLHUP),
    ];
    let l = loop {
        wait(&mut pollfds, req.until)?;
        if pollfds[1].revents & libc::POLLIN != 0 {
            return Err(Errno::EINTR);
        }
        if pollfds[3].revents & libc::POLLHUP != 0 {
            return Err(Errno::ECONNRESET);
        }
        if let (true, Some(fd), Some(keyring)) = (pollfds[2].revents != 0, &inotify_fd, req.keyring)
        {
            let _ = flush_fd(fd.as_fd());
            match ask_password_keyring(keyring, flags) {
                Err(Errno::ENOKEY) => {}
                r => return r,
            }
        }
        match pollfds[0].revents {
            0 => {}
            libc::POLLIN => {
                if let Some(l) = receive_answer(socket_fd.as_fd())? {
                    break l;
                }
            }
            _ => return Err(Errno::EIO),
        }
    };

    if let Some(keyring) = req.keyring {
        add_to_keyring_and_log(keyring, flags, &l);
    }
    Ok(l)
}

fn ask_password_credential(credential: &str) -> Result<Passwords> {
    let buffer = match read_credential(credential) {
        Err(Errno::ENXIO | Errno::ENOENT) => return Err(Errno::ENOKEY),
        r => Erased::from(r?),
    };
    let l = passwords_from_nulstr(&buffer)?;
    if l.is_empty() {
        log_debug!("Found an empty password in credential.");
        return Err(Errno::ENOKEY);
    }
    Ok(l)
}

/// Asks in the way that suits. Some errors have a meaning:
///
/// - `ETIME`: nobody answered in time
/// - `EUNATCH`: there is no way to ask, and nothing is cached
/// - `ENOENT`: the flag file is gone
/// - `ECANCELED`: whoever was asked does not want to answer
/// - `EINTR`: `SIGINT` or `SIGTERM` came
/// - `ENOEXEC`: headless mode, and nothing is known without asking
/// - `ECONNRESET`: hangup of `hup_fd`
pub fn ask_password_auto(req: &AskPasswordRequest, flags: AskPasswordFlags) -> Result<Passwords> {
    if let Some(credential) = req
        .credential
        .filter(|_| !flags.contains(AskPasswordFlags::NO_CREDENTIAL))
    {
        match ask_password_credential(credential) {
            Err(Errno::ENOKEY) => {}
            r => return r,
        }
    }

    // SAFETY: only looked at if it is open.
    let stdin_is_tty = isatty_safe(unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) });
    if let Some(keyring) = req.keyring
        && flags.contains(AskPasswordFlags::ACCEPT_CACHED | AskPasswordFlags::NO_AGENT)
        && (flags.contains(AskPasswordFlags::NO_TTY) || !stdin_is_tty)
    {
        match ask_password_keyring(keyring, flags) {
            Err(Errno::ENOKEY) => {}
            r => return r,
        }
    }

    if !flags.contains(AskPasswordFlags::NO_TTY) && stdin_is_tty {
        return ask_password_tty(req, flags);
    }
    if !flags.contains(AskPasswordFlags::NO_AGENT) {
        return ask_password_agent(req, flags);
    }
    Err(Errno::EUNATCH)
}

#[cfg(test)]
#[path = "tests/ask_password_api.rs"]
mod tests;
