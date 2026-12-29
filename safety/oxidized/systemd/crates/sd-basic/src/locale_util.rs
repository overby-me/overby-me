use crate::env_util::{getenv_bool, secure_getenv, secure_getenv_bool};
use crate::errno::errno_of;
use crate::path_util::{filename_is_valid, hidden_or_backup_file, path_join};
use crate::string_util::{ALPHANUMERICAL, in_charset};
use crate::{Errno, Result};
use std::collections::BTreeSet;
use std::ffi::{CStr, c_char};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::OnceLock;

string_table! {
    /// LC_ALL is missing on purpose, people should use LANG instead.
    pub enum LocaleVariable {
        Lang = "LANG",
        Language = "LANGUAGE",
        LcCtype = "LC_CTYPE",
        LcNumeric = "LC_NUMERIC",
        LcTime = "LC_TIME",
        LcCollate = "LC_COLLATE",
        LcMonetary = "LC_MONETARY",
        LcMessages = "LC_MESSAGES",
        LcPaper = "LC_PAPER",
        LcName = "LC_NAME",
        LcAddress = "LC_ADDRESS",
        LcTelephone = "LC_TELEPHONE",
        LcMeasurement = "LC_MEASUREMENT",
        LcIdentification = "LC_IDENTIFICATION",
    }
}

/// Indexed by [`LocaleVariable`].
pub type LocaleVariables = [Option<String>; LocaleVariable::COUNT];

/// Drops what is empty or says the same as `LANG`.
pub fn locale_variables_simplify(l: &mut LocaleVariables) {
    let (lang, others) = l.split_at_mut(1);
    for v in others {
        if v.as_ref()
            .is_none_or(|v| v.is_empty() || lang[0].as_ref() == Some(v))
        {
            *v = None;
        }
    }
}

/// glibc spells the charset `utf8` on disk, everybody else `UTF-8`.
fn normalize_locale(name: &str) -> String {
    if let Some(prefix) = name.strip_suffix(".utf8") {
        format!("{prefix}.UTF-8")
    } else if let Some((prefix, suffix)) = name.split_once(".utf8@") {
        format!("{prefix}.UTF-8@{suffix}")
    } else {
        name.into()
    }
}

fn get_locale_dir() -> String {
    secure_getenv("SYSTEMD_LOCALE_DIRECTORY").unwrap_or_else(|| "/usr/lib/locale/".into())
}

fn add_locales_from_archive(locales: &mut BTreeSet<String>) -> Result {
    // glibc's struct locarhead: magic, serial, then offset, used and size of the name hash table,
    // the string table, the locale records and the checksums.
    const HEADER_WORDS: usize = 14;
    // struct namehashent: hashval, name_offset, locrec_offset.
    const ENTRY_SIZE: usize = 12;

    let path = path_join(&[&get_locale_dir(), "locale-archive"]);
    let file = match std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)
    {
        Err(e) if errno_of(&e) == Errno::ENOENT => return Ok(()),
        r => r.map_err(|e| errno_of(&e))?,
    };
    let metadata = file.metadata().map_err(|e| errno_of(&e))?;
    if !metadata.is_file() {
        return Err(if metadata.is_dir() {
            Errno::EISDIR
        } else {
            Errno::EBADFD
        });
    }
    let size = metadata.len();
    let word = |b: &[u8], i: usize| {
        u32::from_ne_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]])
    };
    let read = |offset: u32, len: usize| -> Result<Vec<u8>> {
        let mut buf = vec![0; len];
        file.read_exact_at(&mut buf, offset.into())
            .map_err(|_e| Errno::EBADMSG)?;
        Ok(buf)
    };

    if size < 4 * HEADER_WORDS as u64 {
        return Err(Errno::EBADMSG);
    }
    let head = read(0, 4 * HEADER_WORDS)?;
    let table = |i: usize| (word(&head, i), word(&head, i + 2));
    if word(&head, 0) != 0xde02_0109
        || [2, 5, 8, 11]
            .iter()
            .any(|i| u64::from(table(*i).0) + u64::from(table(*i).1) > size)
    {
        return Err(Errno::EBADMSG);
    }
    let (names, n_names) = table(2);
    let entries = read(names, n_names as usize * ENTRY_SIZE)?;
    let (strings_offset, strings_size) = table(5);
    let strings = read(strings_offset, strings_size as usize)?;
    for e in entries.as_chunks::<ENTRY_SIZE>().0 {
        let (name_offset, locrec_offset) = (word(e, 1), word(e, 2));
        if locrec_offset == 0 {
            continue;
        }
        let name = name_offset
            .checked_sub(strings_offset)
            .and_then(|o| strings.get(o as usize..))
            .and_then(|s| CStr::from_bytes_until_nul(s).ok())
            .and_then(|s| s.to_str().ok())
            .filter(|s| crate::utf8::utf8_is_valid(s));
        if let Some(name) = name {
            locales.insert(normalize_locale(name));
        }
    }
    Ok(())
}

fn add_locales_from_libdir(locales: &mut BTreeSet<String>) -> Result {
    let dir = match std::fs::read_dir(get_locale_dir()) {
        Err(e) if errno_of(&e) == Errno::ENOENT => return Ok(()),
        r => r.map_err(|e| errno_of(&e))?,
    };
    for de in dir {
        let de = de.map_err(|e| errno_of(&e))?;
        let Ok(name) = de.file_name().into_string() else {
            continue;
        };
        if !hidden_or_backup_file(&name) && de.file_type().is_ok_and(|t| t.is_dir()) {
            locales.insert(normalize_locale(&name));
        }
    }
    Ok(())
}

pub fn get_locales() -> Result<Vec<String>> {
    let mut locales = BTreeSet::new();
    add_locales_from_archive(&mut locales)?;
    add_locales_from_libdir(&mut locales)?;

    let mut l = Vec::new();
    for locale in locales {
        if locale_is_installed(&locale)? {
            l.push(locale);
        }
    }

    let all = getenv_bool("SYSTEMD_LIST_NON_UTF8_LOCALES").unwrap_or_else(|e| {
        if e != Errno::ENXIO {
            log_debug_errno!(
                e,
                "Failed to parse $SYSTEMD_LIST_NON_UTF8_LOCALES as boolean, ignoring"
            );
        }
        false
    });
    if !all {
        l.retain(|a| a.ends_with("UTF-8") || a.contains(".UTF-8@"));
    }
    Ok(l)
}

/// `ll_CC.ENC@variant`, see the gettext manual.
pub fn locale_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 128
        && filename_is_valid(name)
        && in_charset(name, &format!("{ALPHANUMERICAL}_.-@"))
}

pub fn locale_is_installed(name: &str) -> Result<bool> {
    if !locale_is_valid(name) {
        return Ok(false);
    }
    if matches!(name, "C" | "POSIX") {
        return Ok(true);
    }
    let name = std::ffi::CString::new(name).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: the name is terminated, and there is no other locale to take over.
    let loc = unsafe { libc::newlocale(libc::LC_ALL_MASK, name.as_ptr(), std::ptr::null_mut()) };
    if loc.is_null() {
        return if Errno::last() == Errno::ENOMEM {
            Err(Errno::ENOMEM)
        } else {
            Ok(false)
        };
    }
    // SAFETY: a new locale that nobody uses.
    unsafe { libc::freelocale(loc) };
    Ok(true)
}

fn is_locale_utf8_impl() -> bool {
    match secure_getenv_bool("SYSTEMD_UTF8") {
        Ok(b) => return b,
        Err(Errno::ENXIO) => {}
        Err(e) => {
            log_debug_errno!(e, "Failed to parse $SYSTEMD_UTF8, ignoring");
        }
    }

    // setlocale() is not thread safe.
    if nix::unistd::gettid() != nix::unistd::getpid() {
        return true;
    }
    // SAFETY: on the main thread, with a terminated string.
    if unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) }.is_null() {
        return true;
    }
    // SAFETY: the main thread is the only one that changes the locale, and it is here.
    let codeset = unsafe { libc::nl_langinfo(libc::CODESET) };
    if codeset.is_null() {
        return true;
    }
    // SAFETY: terminated, and valid until the locale changes.
    if unsafe { CStr::from_ptr(codeset) } == c"UTF-8" {
        return true;
    }
    // SAFETY: on the main thread, and this only asks for the name.
    let ctype = unsafe { libc::setlocale(libc::LC_CTYPE, std::ptr::null()) };
    if ctype.is_null() {
        return true;
    }
    // SAFETY: terminated, and valid until the next call of setlocale().
    let ctype = unsafe { CStr::from_ptr(ctype) };

    // Unless LC_CTYPE is explicitly overridden, everything can do UTF-8 nowadays.
    (ctype == c"C" || ctype == c"POSIX")
        && [c"LC_ALL", c"LC_CTYPE", c"LANG"]
            .iter()
            // SAFETY: the names are terminated, and the value is not looked at.
            .all(|v| unsafe { libc::getenv(v.as_ptr()) }.is_null())
}

pub fn is_locale_utf8() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(is_locale_utf8_impl)
}

/// The message in the language of the locale. Without `setlocale()`, which [`is_locale_utf8()`] calls, that is English.
pub fn gettext(message: &CStr) -> String {
    unsafe extern "C" {
        fn dgettext(domainname: *const c_char, msgid: *const c_char) -> *mut c_char;
    }
    // SAFETY: both arguments are terminated strings.
    let text = unsafe { dgettext(c"systemd".as_ptr(), message.as_ptr()) };
    // SAFETY: a string that is never freed, or the message itself if there is no translation.
    let text = unsafe { CStr::from_ptr(text) };
    text.to_string_lossy().into_owned()
}

#[cfg(test)]
#[path = "tests/locale_util.rs"]
mod tests;
