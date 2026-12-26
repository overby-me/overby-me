//! `src/shared/hostname-setup.c`

use std::io::BufRead;
use std::os::fd::{AsFd, AsRawFd};

use nix::fcntl::OFlag;
use nix::sys::utsname::uname;

use crate::constants::conf_paths;
use crate::creds_util::read_credential_with_decryption_string;
use crate::env_util::secure_getenv;
use crate::errno::errno_of;
use crate::fileio::{
    LONG_LINE_MAX, ReadFullFileFlags, WriteStringFileFlags, read_full_fd, read_one_line_file,
    read_stripped_line, search_and_fopen, write_string_file,
};
use crate::fs_util::unlink_or_warn;
use crate::hexdecoct::hexchar;
use crate::hostname_util::{
    FALLBACK_HOSTNAME, HOSTNAME_WILDCARDS, LINUX_HOST_NAME_MAX, ValidHostnameFlags, etc_hostname,
    get_default_hostname_raw, hostname_cleanup, hostname_is_valid, is_localhost,
};
use crate::id128::{Id128, sd_id128_get_machine};
use crate::initrd_util::in_initrd;
use crate::io_util::{loop_read, loop_write};
use crate::namespace_util::{
    NamespaceType, pidref_in_same_namespace, pidref_namespace_open_by_type,
};
use crate::pidref::PidRef;
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key};
use crate::process_util::{
    ForkFlags, ForkResult, pidref_safe_fork, read_errno, report_errno_and_exit,
};
use crate::sd_daemon::sd_notify;
use crate::siphash24::Siphash;
use crate::{Errno, Result};

crate::string_table! {
    pub enum HostnameSource {
        /// From /etc/hostname.
        Static = "static",
        /// Set by systemd-hostnamed, a container manager, or otherwise.
        Transient = "transient",
        /// From os-release, or built in.
        Default = "default",
    }
}

fn nodename() -> Result<String> {
    Ok(uname()?.nodename().to_string_lossy().into_owned())
}

fn sethostname_idempotent_full(s: &str, really: bool) -> Result<bool> {
    if nodename()? == s {
        return Ok(false);
    }
    if really {
        nix::unistd::sethostname(s)?;
    }
    Ok(true)
}

/// Returns whether the name was another one.
pub fn sethostname_idempotent(s: &str) -> Result<bool> {
    sethostname_idempotent_full(s, true)
}

/// Shortens a name that is not valid up to the first dot, and to what the kernel accepts. `EDOM`
/// if that does not help. Returns whether that was necessary.
pub fn shorten_overlong(s: &str) -> Result<(String, bool)> {
    let valid = |h: &str| hostname_is_valid(h, ValidHostnameFlags::empty());
    if valid(s) {
        return Ok((s.to_owned(), false));
    }
    let h = s.split('.').next().unwrap_or_default();
    let h = &h[..h.floor_char_boundary(LINUX_HOST_NAME_MAX)];
    if valid(h) {
        Ok((h.to_owned(), true))
    } else {
        Err(Errno::EDOM)
    }
}

fn validate_and_substitute_hostname_from_source(raw: &str, source: &str) -> Result<String> {
    if !hostname_is_valid(raw, ValidHostnameFlags::TRAILING_DOT | HOSTNAME_WILDCARDS) {
        crate::log_warning!("Hostname specified {source} is invalid, ignoring: {raw}");
        return Err(Errno::EBADMSG);
    }
    let substituted = hostname_substitute_wildcards(raw).map_err(|e| {
        crate::log_warning_errno!(
            e,
            "Failed to substitute wildcards in hostname specified {source}, ignoring"
        )
    })?;
    if !hostname_is_valid(&substituted, ValidHostnameFlags::TRAILING_DOT) {
        crate::log_warning!(
            "Hostname specified {source} is invalid after expansion, ignoring: {substituted}"
        );
        return Err(Errno::EBADMSG);
    }
    Ok(substituted)
}

/// `ENXIO` if there is none.
fn acquire_hostname_from_credential() -> Result<String> {
    let cred = read_credential_with_decryption_string("system.hostname")
        .map_err(|e| {
            crate::log_warning_errno!(e, "Failed to read system.hostname credential, ignoring")
        })?
        .ok_or(Errno::ENXIO)?;
    let hn =
        validate_and_substitute_hostname_from_source(&cred, "in the system.hostname credential")?;
    crate::log_info!("Initializing hostname from credential.");
    Ok(hn)
}

/// `ENXIO` if there is none. In the initrd wildcards usually cannot be expanded yet, so that the
/// default is used until the host's file system is there.
fn acquire_hostname_from_cmdline() -> Result<String> {
    let hn = proc_cmdline_get_key("systemd.hostname", ProcCmdlineFlags::empty())
        .map_err(|e| {
            crate::log_warning_errno!(
                e,
                "Failed to retrieve system hostname from kernel command line, ignoring"
            )
        })?
        .ok_or(Errno::ENXIO)?;
    validate_and_substitute_hostname_from_source(&hn, "on the kernel command line")
}

/// The first line that is not empty or a comment, `ENOENT` if there is none, `EBADMSG` if it is
/// not valid.
pub fn read_etc_hostname_stream(f: &mut dyn BufRead, substitute_wildcards: bool) -> Result<String> {
    loop {
        let line = read_stripped_line(f, LONG_LINE_MAX)?.ok_or(Errno::ENOENT)?;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = if substitute_wildcards {
            hostname_substitute_wildcards(&line)?
        } else {
            line
        };
        let line = hostname_cleanup(&line);
        let mut flags = ValidHostnameFlags::TRAILING_DOT;
        flags.set(HOSTNAME_WILDCARDS, !substitute_wildcards);
        return if hostname_is_valid(&line, flags) {
            Ok(line)
        } else {
            Err(Errno::EBADMSG)
        };
    }
}

/// By default from /etc/hostname.
pub fn read_etc_hostname(path: Option<&str>, substitute_wildcards: bool) -> Result<String> {
    let f =
        std::fs::File::open(path.unwrap_or_else(|| etc_hostname())).map_err(|e| errno_of(&e))?;
    read_etc_hostname_stream(&mut std::io::BufReader::new(f), substitute_wildcards)
}

fn run_default_hostname_path() -> String {
    secure_getenv("SYSTEMD_RUN_DEFAULT_HOSTNAME_PATH")
        .unwrap_or_else(|| "/run/systemd/default-hostname".to_owned())
}

/// Remembers the name if it is the default. The name and not just the fact, so that it shows if
/// somebody else sets another one.
pub fn hostname_update_source_hint(hostname: &str, source: HostnameSource) {
    let path = run_default_hostname_path();
    if source == HostnameSource::Default {
        let flags = WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC;
        if let Err(e) = write_string_file(&path, hostname, flags) {
            crate::log_warning_errno!(e, "Failed to create \"{path}\", ignoring");
        }
    } else {
        let _ = unlink_or_warn(&path);
    }
}

/// Whether the name is the default that was remembered.
pub fn hostname_matches_default(hostname: Option<&str>) -> Result<bool> {
    let Some(hostname) = hostname else {
        return Ok(false);
    };
    match read_one_line_file(&run_default_hostname_path()) {
        Ok(recorded) => Ok(recorded == hostname),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The name that is configured, and where that comes from. `None` for the current one if that is
/// to stay.
fn choose_hostname() -> (String, Option<HostnameSource>) {
    if let Ok(hn) = acquire_hostname_from_cmdline() {
        return (hn, Some(HostnameSource::Transient));
    }
    let mut enoent = false;
    match read_etc_hostname(None, true) {
        Ok(hn) => return (hn, Some(HostnameSource::Static)),
        Err(Errno::ENOENT) => enoent = true,
        Err(e) => {
            crate::log_warning_errno!(e, "Failed to read configured hostname, ignoring");
        }
    }
    if let Ok(hn) = acquire_hostname_from_credential() {
        return (hn, Some(HostnameSource::Transient));
    }
    let Ok(hn) = gethostname_full(GetHostnameFlags::ALLOW_LOCALHOST) else {
        if enoent {
            crate::log_info!("No hostname configured, using default hostname.");
        }
        return (
            get_default_hostname_or_fallback(),
            Some(HostnameSource::Default),
        );
    };

    // Whoever set the name wins, unless it is the default from the initrd, which may be derived
    // from a random machine ID. Then this is the time to derive it from the real one.
    let is_default = hostname_matches_default(Some(&hn)).unwrap_or_else(|e| {
        crate::log_warning_errno!(
            e,
            "Failed to check whether hostname <{hn}> is the recorded default, assuming not"
        );
        false
    });
    if !is_default {
        crate::log_debug!("No hostname configured, leaving existing hostname <{hn}> in place.");
        return (hn, None);
    }
    match get_default_hostname() {
        Ok(rederived) => {
            crate::log_debug!(
                "Existing hostname <{hn}> is the default we recorded earlier, re-derived it as <{rederived}>."
            );
            (rederived, Some(HostnameSource::Default))
        }
        Err(e) => {
            crate::log_warning_errno!(
                e,
                "Failed to re-derive default hostname, leaving existing hostname <{hn}> in place"
            );
            (hn, None)
        }
    }
}

/// Sets the name of the system, or with `really` false only logs which one it would be.
pub fn hostname_setup(really: bool) -> Result {
    let (hn, source) = choose_hostname();
    if let Some(source) = source {
        let changed = sethostname_idempotent_full(&hn, really)
            .map_err(|e| crate::log_warning_errno!(e, "Failed to set hostname to <{hn}>"))?;
        if changed {
            crate::log_info!(
                "Hostname {} to <{hn}>.",
                if really { "set" } else { "would have been set" }
            );
        } else {
            crate::log_debug!("Hostname was already set to <{hn}>.");
        }
        if really {
            hostname_update_source_hint(&hn, source);
        }
    }
    if !in_initrd() {
        let _ = sd_notify(false, &format!("X_SYSTEMD_HOSTNAME={hn}"));
    }
    Ok(())
}

/// The word in the line that starts at `offset`, `None` for a comment or what is not valid.
fn pick_word_at(words: &[u8], offset: usize) -> Result<Option<String>> {
    let line = words[offset..]
        .split(|b| *b == b'\n')
        .next()
        .unwrap_or_default();
    if line.len() > LONG_LINE_MAX {
        return Err(Errno::EUCLEAN);
    }
    let word = line.trim_ascii();
    let Ok(word) = std::str::from_utf8(word) else {
        return Ok(None);
    };
    let word = word.to_ascii_lowercase();
    let good = !word.starts_with('#') && hostname_is_valid(&word, ValidHostnameFlags::empty());
    Ok(good.then_some(word))
}

/// The first word after `offset`, starting over at the end. `ENOENT` if there is none at all.
fn pick_word_linear_scan(words: &[u8], offset: usize) -> Result<String> {
    let next_line = |offset: usize| {
        words[offset..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(words.len(), |at| offset + at + 1)
    };
    let mut offset = next_line(offset);
    let mut wrapped = false;
    loop {
        if offset >= words.len() {
            if wrapped {
                return Err(Errno::ENOENT);
            }
            (wrapped, offset) = (true, 0);
        }
        if let Some(word) = pick_word_at(words, offset)? {
            return Ok(word);
        }
        offset = next_line(offset);
    }
}

/// Picks a word from the list for the `pos`th `$`, always the same one on the same machine.
pub fn hostname_pick_word(mid: Id128, pos: u64) -> Result<String> {
    const WORD_KEY: Id128 = Id128::make("2d9f1c7a4b8e43119a6d5f02c877e314");
    const MAX_ITERATIONS: u32 = 64;

    let search = match secure_getenv("SYSTEMD_HOSTNAME_WORDLIST_PATH") {
        Some(path) => vec![path],
        None => conf_paths("systemd/hostname-wordlist"),
    };
    let (f, _) = search_and_fopen(&pos.to_string(), None, &search)?;
    let words = read_full_fd(f.as_fd(), None, None, ReadFullFileFlags::VERIFY_REGULAR)?;
    if words.is_empty() {
        return Err(Errno::ENOENT);
    }

    // For every word to be equally likely, positions that do not start a line are dismissed
    // instead of moving on to the next line.
    let mut offset = 0;
    for i in 0..MAX_ITERATIONS {
        let mut state = Siphash::new(&WORD_KEY.bytes);
        state.compress(mid.bytes);
        state.compress((pos as usize).to_ne_bytes());
        state.compress(i.to_ne_bytes());
        offset = (state.finalize() % words.len() as u64) as usize;
        if offset > 0 && words[offset - 1] != b'\n' {
            continue;
        }
        if let Some(word) = pick_word_at(&words, offset)? {
            return Ok(word);
        }
    }
    crate::log_debug!(
        "Falling back to linear scan for a word in wordlist {pos} after trying {MAX_ITERATIONS} random offsets."
    );
    pick_word_linear_scan(&words, offset)
}

/// Replaces every `?` with a hexadecimal digit, and the nth `$` with a word from the list named
/// "n". Both are derived from the machine ID, but do not give it away.
pub fn hostname_substitute_wildcards(name: &str) -> Result<String> {
    const KEY: Id128 = Id128::make("9810addf8d7d4fb5891b4b56acc2268f");

    if !name.contains(['?', '$']) {
        return Ok(name.to_owned());
    }
    let mid = sd_id128_get_machine()?;
    let mut result = String::new();
    let (mut h, mut left_bits, mut counter, mut word_pos) = (0u64, 0, 0usize, 0);
    for c in name.chars() {
        match c {
            '?' => {
                if left_bits == 0 {
                    let mut state = Siphash::new(&KEY.bytes);
                    state.compress(mid.bytes);
                    state.compress(counter.to_ne_bytes());
                    h = state.finalize();
                    left_bits = 64;
                    counter += 1;
                }
                result.push(hexchar((h & 0xf) as u8).into());
                h >>= 4;
                left_bits -= 4;
            }
            '$' => {
                word_pos += 1;
                result.push_str(&hostname_pick_word(mid, word_pos)?);
            }
            _ => result.push(c),
        }
    }
    Ok(result)
}

/// The default. Fails if there are wildcards that cannot be expanded.
pub fn get_default_hostname() -> Result<String> {
    let h = get_default_hostname_raw();
    let substituted = hostname_substitute_wildcards(&h).map_err(|e| {
        crate::log_debug_errno!(e, "Failed to substitute wildcards in hostname '{h}'")
    })?;
    // With words in it the name may have become too long.
    if !hostname_is_valid(&substituted, ValidHostnameFlags::TRAILING_DOT) {
        crate::log_debug!("Substituted hostname '{substituted}' is invalid.");
        return Err(Errno::EINVAL);
    }
    Ok(substituted)
}

pub fn get_default_hostname_or_fallback() -> String {
    get_default_hostname().unwrap_or_else(|e| {
        crate::log_debug_errno!(e, "Falling back to built-in hostname");
        FALLBACK_HOSTNAME.to_owned()
    })
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct GetHostnameFlags: u32 {
        /// Accept "localhost" and similar names.
        const ALLOW_LOCALHOST = 1 << 0;
        /// Return the default if no name is set.
        const FALLBACK_DEFAULT = 1 << 1;
        /// Only up to the first dot.
        const SHORT = 1 << 2;
    }
}

/// `ENXIO` if no name is set.
pub fn gethostname_full(flags: GetHostnameFlags) -> Result<String> {
    let short = flags.contains(GetHostnameFlags::SHORT);
    let mut s = nodename()?;
    if s.is_empty()
        || s == "(none)"
        || (!flags.contains(GetHostnameFlags::ALLOW_LOCALHOST) && is_localhost(&s))
        || (short && s.starts_with('.'))
    {
        if !flags.contains(GetHostnameFlags::FALLBACK_DEFAULT) {
            return Err(Errno::ENXIO);
        }
        s = get_default_hostname_or_fallback();
        if short && s.starts_with('.') {
            return Err(Errno::ENXIO);
        }
    }
    if short {
        s.truncate(s.find('.').unwrap_or(s.len()));
    }
    Ok(s)
}

/// Fails with `ENXIO` if no name is set, or only "localhost".
pub fn gethostname_strict() -> Result<String> {
    gethostname_full(GetHostnameFlags::empty())
}

const ANY: GetHostnameFlags =
    GetHostnameFlags::ALLOW_LOCALHOST.union(GetHostnameFlags::FALLBACK_DEFAULT);

/// The name of the system, or what it is by default.
pub fn gethostname_malloc() -> String {
    gethostname_full(ANY).unwrap_or_else(|_| FALLBACK_HOSTNAME.to_owned())
}

pub fn gethostname_short_malloc() -> String {
    gethostname_full(ANY | GetHostnameFlags::SHORT).unwrap_or_else(|_| FALLBACK_HOSTNAME.to_owned())
}

/// The name in the UTS namespace of a process.
pub fn pidref_gethostname_full(pidref: &PidRef, flags: GetHostnameFlags) -> Result<String> {
    if pidref_in_same_namespace(Some(pidref), None, NamespaceType::Uts)? {
        return gethostname_full(flags);
    }
    let utsns_fd = pidref_namespace_open_by_type(pidref, NamespaceType::Uts)?;
    let errno_pipe = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;
    let result_pipe = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;

    let fork_flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL;
    let child = match pidref_safe_fork("(sd-gethostname)", fork_flags)? {
        ForkResult::Child(_) => {
            // SAFETY: plain system call.
            let entered =
                Errno::result(unsafe { libc::setns(utsns_fd.as_raw_fd(), libc::CLONE_NEWUTS) });
            let r = entered
                .and_then(|_| gethostname_full(flags))
                .and_then(|t| loop_write(result_pipe.1.as_fd(), t + "\0"));
            report_errno_and_exit(errno_pipe.1.as_fd(), r)
        }
        ForkResult::Parent(child) => crate::pidref::KillOnDrop {
            pidref: child,
            signal: libc::SIGKILL,
        },
    };
    drop((errno_pipe.1, result_pipe.1));
    read_errno(errno_pipe.0.as_fd())?;
    let mut buf = [0; LINUX_HOST_NAME_MAX + 1];
    let n = loop_read(result_pipe.0.as_fd(), &mut buf, false)?;
    drop(child);
    let name = buf[..n].strip_suffix(&[0]).ok_or(Errno::EPROTO)?;
    Ok(String::from_utf8_lossy(name).into_owned())
}

#[cfg(test)]
#[path = "tests/hostname_setup.rs"]
mod tests;
