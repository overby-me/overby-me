//! `src/shared/locale-setup.c`

use std::os::fd::AsFd;
use std::sync::OnceLock;

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fstat, stat};

use crate::efivars::{efi_get_variable, efi_global_variable, is_efi_boot};
use crate::env_file::{WriteEnvFileFlags, parse_env_file_fd, write_env_file};
use crate::env_util::{getenv, secure_getenv, strv_env_assign, strv_env_merge};
use crate::fd_util::AT_FDCWD;
use crate::locale_util::{
    LocaleVariable, LocaleVariables, locale_is_installed, locale_variables_simplify,
};
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key_many};
use crate::stat_util::{FileStat, stat_inode_unmodified};
use crate::{Errno, Result};

pub const SYSTEMD_DEFAULT_LOCALE: &str = "C.UTF-8";

bitflags::bitflags! {
    /// Where to look, in this order. The first place that sets anything wins.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct LocaleLoadFlags: u32 {
        const PROC_CMDLINE = 1 << 0;
        const LOCALE_CONF = 1 << 1;
        const ENVIRONMENT = 1 << 2;
        /// Leave out what is the same as LANG= anyway.
        const SIMPLIFY = 1 << 3;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct LocaleLangFromEfiFlags: u32 {
        const REQUIRE_INSTALLED = 1 << 0;
        const SUPPRESS_EN_US = 1 << 1;
    }
}

#[derive(Default)]
pub struct LocaleContext {
    /// Of /etc/locale.conf, which is not read again before it changes.
    pub st: Option<FileStat>,
    pub locale: LocaleVariables,
}

pub fn locale_context_clear(c: &mut LocaleContext) {
    *c = LocaleContext::default();
}

fn names() -> [&'static str; LocaleVariable::COUNT] {
    std::array::from_fn(|i| LocaleVariable::ALL[i].as_str())
}

fn locale_context_load_proc(c: &mut LocaleContext) -> Result<bool> {
    locale_context_clear(c);
    let keys = names().map(|name| format!("locale.{name}"));
    let keys = keys.each_ref().map(String::as_str);
    match proc_cmdline_get_key_many(ProcCmdlineFlags::STRIP_RD_PREFIX, &keys) {
        Ok(locale) => c.locale = locale,
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(crate::log_debug_errno!(e, "Failed to read /proc/cmdline")),
    }
    Ok(c.locale.iter().any(Option::is_some))
}

fn locale_context_load_conf(c: &mut LocaleContext) -> Result<bool> {
    let fd = match nix::fcntl::open(
        etc_locale_conf(),
        OFlag::O_CLOEXEC | OFlag::O_PATH,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(false),
        Err(e) => {
            return Err(crate::log_debug_errno!(
                e,
                "Failed to open /etc/locale.conf"
            ));
        }
    };
    let st =
        fstat(&fd).map_err(|e| crate::log_debug_errno!(e, "Failed to stat /etc/locale.conf"))?;
    if c.st
        .as_ref()
        .is_some_and(|old| stat_inode_unmodified(old, &st))
    {
        return Ok(true);
    }
    c.locale = parse_env_file_fd(fd.as_fd(), etc_locale_conf(), names())
        .map_err(|e| crate::log_debug_errno!(e, "Failed to read /etc/locale.conf"))?;
    c.st = Some(st);
    Ok(true)
}

fn locale_context_load_env(c: &mut LocaleContext) {
    locale_context_clear(c);
    c.locale = names().map(|name| getenv(name).filter(|v| !v.is_empty()));
}

/// If nothing is set, or on failure, the context is empty.
pub fn locale_context_load(c: &mut LocaleContext, flags: LocaleLoadFlags) -> Result {
    let mut load = || -> Result<bool> {
        if flags.contains(LocaleLoadFlags::PROC_CMDLINE) && locale_context_load_proc(c)? {
            return Ok(true);
        }
        if flags.contains(LocaleLoadFlags::LOCALE_CONF) && locale_context_load_conf(c)? {
            return Ok(true);
        }
        if flags.contains(LocaleLoadFlags::ENVIRONMENT) {
            locale_context_load_env(c);
            return Ok(true);
        }
        Ok(false)
    };
    let r = load();
    if r != Ok(true) {
        locale_context_clear(c);
        return r.map(drop);
    }
    if flags.contains(LocaleLoadFlags::SIMPLIFY) {
        locale_variables_simplify(&mut c.locale);
    }
    Ok(())
}

/// The assignments, and the names of variables that shall not be set.
pub fn locale_context_build_env(c: &LocaleContext) -> Result<(Vec<String>, Vec<String>)> {
    let (mut set, mut unset) = (Vec::new(), Vec::new());
    for (name, value) in names().into_iter().zip(&c.locale) {
        match value.as_deref().filter(|v| !v.is_empty()) {
            Some(value) => {
                strv_env_assign(&mut set, name, Some(value))?;
            }
            None => unset.push(name.to_owned()),
        }
    }
    Ok((set, unset))
}

/// Writes /etc/locale.conf, or removes it if nothing is set, in which case both returned lists
/// are empty. For the lists see [`locale_context_build_env`].
pub fn locale_context_save(c: &mut LocaleContext) -> Result<(Vec<String>, Vec<String>)> {
    let (set, unset) = locale_context_build_env(c)?;
    if set.is_empty() {
        return match nix::unistd::unlink(etc_locale_conf()) {
            Err(e) if e != Errno::ENOENT => Err(e),
            r => {
                if r.is_ok() {
                    c.st = None;
                }
                Ok(Default::default())
            }
        };
    }
    write_env_file::<&str, _>(
        AT_FDCWD,
        etc_locale_conf(),
        &[],
        &set,
        WriteEnvFileFlags::LABEL,
    )?;
    c.st = Some(stat(etc_locale_conf())?);
    Ok((set, unset))
}

/// Fills in what is missing in `l`.
pub fn locale_context_merge(c: &LocaleContext, l: &mut LocaleVariables) {
    for (value, l) in c.locale.iter().zip(l) {
        if value.as_ref().is_some_and(|v| !v.is_empty()) && l.as_ref().is_none_or(String::is_empty)
        {
            l.clone_from(value);
        }
    }
}

pub fn locale_context_take(c: &mut LocaleContext, l: LocaleVariables) {
    c.locale = l;
}

pub fn locale_context_equal(c: &LocaleContext, l: &LocaleVariables) -> bool {
    c.locale == *l
}

/// Adds the locale of the system to the environment.
pub fn locale_setup(environment: &mut Vec<String>) -> Result {
    let mut c = LocaleContext::default();
    locale_context_load(
        &mut c,
        LocaleLoadFlags::PROC_CMDLINE | LocaleLoadFlags::LOCALE_CONF,
    )?;
    let (mut add, _) = locale_context_build_env(&c)?;
    if add.is_empty() {
        add.push(format!("LANG={SYSTEMD_DEFAULT_LOCALE}"));
    }
    *environment = if environment.is_empty() {
        add
    } else {
        strv_env_merge(&[environment, &add])
    };
    Ok(())
}

fn overridable(cached: &'static OnceLock<String>, variable: &str, path: &str) -> &'static str {
    cached.get_or_init(|| secure_getenv(variable).unwrap_or_else(|| path.to_owned()))
}

pub fn etc_locale_conf() -> &'static str {
    static CACHED: OnceLock<String> = OnceLock::new();
    overridable(&CACHED, "SYSTEMD_ETC_LOCALE_CONF", "/etc/locale.conf")
}

pub fn etc_vconsole_conf() -> &'static str {
    static CACHED: OnceLock<String> = OnceLock::new();
    overridable(&CACHED, "SYSTEMD_ETC_VCONSOLE_CONF", "/etc/vconsole.conf")
}

/// From a language tag like `de-DE`, ignoring everything BCP 47 has beyond that.
fn locale_from_language_tag(tag: &str) -> Option<String> {
    let (language, territory) = tag.split_once('-')?;
    let is_code = |s: &str| s.len() == 2 && s.bytes().all(|b| b.is_ascii_alphabetic());
    (is_code(language) && is_code(territory)).then(|| {
        format!(
            "{}_{}",
            language.to_ascii_lowercase(),
            territory.to_ascii_uppercase()
        )
    })
}

/// The locale that fits the language of the firmware, `None` if that is not known.
pub fn locale_lang_from_efi(flags: LocaleLangFromEfiFlags) -> Result<Option<String>> {
    if !is_efi_boot() {
        return Ok(None);
    }
    // Unlike nearly all other variables this one is ASCII, not UTF-16.
    let value = match efi_get_variable(&efi_global_variable("PlatformLang")) {
        Ok((_, value)) => value,
        Err(Errno::ENOENT) => return Ok(None),
        Err(e) => {
            return Err(crate::log_debug_errno!(
                e,
                "Failed to read PlatformLang EFI variable"
            ));
        }
    };
    let tag = value.strip_suffix(&[0]).unwrap_or(&value);
    let Some(tag) = std::str::from_utf8(tag).ok().filter(|t| !t.contains('\0')) else {
        return Err(crate::log_debug_errno!(
            Errno::EINVAL,
            "Failed to convert PlatformLang EFI variable to C string"
        ));
    };
    let Some(locale) = locale_from_language_tag(tag) else {
        crate::log_debug!("PlatformLang variable does not have the form 'xx-XX', ignoring: {tag}");
        return Ok(None);
    };
    if flags.contains(LocaleLangFromEfiFlags::SUPPRESS_EN_US) && locale == "en_US" {
        crate::log_debug!(
            "Firmware language is en_US, suppressing because likely just the firmware default."
        );
        return Ok(None);
    }
    let locale = locale + ".UTF-8";
    if flags.contains(LocaleLangFromEfiFlags::REQUIRE_INSTALLED) && !locale_is_installed(&locale)? {
        crate::log_debug!(
            "Determined locale '{locale}' from PlatformLang, but it isn't installed, ignoring."
        );
        return Ok(None);
    }
    Ok(Some(locale))
}

#[cfg(test)]
#[path = "tests/locale_setup.rs"]
mod tests;
