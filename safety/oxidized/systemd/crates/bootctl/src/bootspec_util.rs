//! `src/bootctl/bootspec-util.c`

use sd_basic::devnum_util::devnum_set_and_equal;
use sd_basic::efi_loader::efi_loader_get_entries;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::parse_util::safe_atou64_full;
use sd_basic::path_util::{filename_is_valid, path_extract_filename};
use sd_basic::string_util::{StringSafeFlags, endswith_no_case, string_is_safe, strrstr_no_case};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_warning_errno,
};
use sd_boot_shared::boot_entry::boot_entry_token_valid;
use sd_boot_shared::bootspec::{
    BootConfig, BootEntry, BootEntryType, boot_config_augment_from_loader, boot_config_load,
    boot_config_select_special_entries, boot_config_selected_entry, boot_filename_extract_tries,
};

/// Where a boot partition is, and which one.
pub type Place<'a> = (Option<&'a str>, libc::dev_t);

/// Loads the entries. XBOOTLDR may be the same as the ESP. Below another root the EFI variables mean nothing.
pub fn boot_config_load_and_select(
    root: Option<&str>,
    (esp_path, esp_devid): Place<'_>,
    (xbootldr_path, xbootldr_devid): Place<'_>,
) -> Result<BootConfig> {
    let same = esp_path.is_some()
        && xbootldr_path.is_some()
        && devnum_set_and_equal(esp_devid, xbootldr_devid);
    let mut config = BootConfig::default();
    boot_config_load(
        &mut config,
        esp_path,
        if same { None } else { xbootldr_path },
    )?;

    if root.is_none() {
        match efi_loader_get_entries() {
            Ok(efi_entries) => boot_config_augment_from_loader(&mut config, &efi_entries, false),
            Err(e) if e == Errno::ENOENT || errno_is_not_supported(e) => {
                log_debug_errno_field!(e, "Boot loader reported no entries.");
            }
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to determine entries reported by boot loader, ignoring"
                );
            }
        }
    }
    boot_config_select_special_entries(&mut config, root.is_some());
    Ok(config)
}

pub fn entry_commit_valid(commit: u64) -> bool {
    commit > 0 && commit < u64::MAX
}

/// `TOKEN-commit_NR.VERSION@PROFILE+TRIES.conf`
pub fn boot_entry_make_commit_filename(
    entry_token: &str,
    entry_commit: u64,
    version: Option<&str>,
    profile_nr: u32,
    tries_left: Option<u32>,
) -> Result<String> {
    if !boot_entry_token_valid(entry_token) || !entry_commit_valid(entry_commit) {
        return Err(Errno::EINVAL);
    }
    let mut filename = format!("{entry_token}-commit_{entry_commit}");
    if let Some(version) = version {
        filename += &format!(".{version}");
    }
    if profile_nr > 0 {
        filename += &format!("@{profile_nr}");
    }
    if let Some(tries_left) = tries_left {
        filename += &format!("+{tries_left}");
    }
    filename += ".conf";
    if string_is_safe(&filename, StringSafeFlags::FILENAME) {
        Ok(filename)
    } else {
        Err(Errno::EINVAL)
    }
}

/// Returns token and number. `EBADMSG` if this is not the name of a commit.
pub fn boot_entry_parse_commit_filename(filename: &str) -> Result<(String, u64)> {
    const MARKER: &str = "-commit_";
    if !filename_is_valid(filename) {
        return Err(Errno::EINVAL);
    }
    let stripped = boot_filename_extract_tries(filename)?.stripped;
    let a = strrstr_no_case(&stripped, MARKER).ok_or(Errno::EBADMSG)?;
    endswith_no_case(&stripped, ".conf").ok_or(Errno::EBADMSG)?;
    let entry_token = &stripped[..stripped.len() - a.len()];
    if !boot_entry_token_valid(entry_token) {
        return Err(Errno::EBADMSG);
    }

    let b = &a[MARKER.len()..];
    let n = b.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 || !b[n..].starts_with(['+', '.', '@']) {
        return Err(Errno::EBADMSG);
    }
    let entry_commit = safe_atou64_full(&b[..n], 10)?;
    if !entry_commit_valid(entry_commit) {
        return Err(Errno::EBADMSG);
    }
    Ok((entry_token.to_owned(), entry_commit))
}

/// `EADDRNOTAVAIL` for entries that are no files of type 1.
fn boot_entry_parse_commit(entry: &BootEntry) -> Result<(String, u64)> {
    if entry.kind != BootEntryType::Type1 {
        return Err(Errno::EADDRNOTAVAIL);
    }
    boot_entry_parse_commit_filename(&path_extract_filename(&entry.path)?)
}

/// The IDs of all entries (one per profile) of the oldest commit that is not booted right now. `ENXIO` if there is no
/// commit, `EBUSY` if the booted one is the only one.
pub fn boot_config_find_oldest_commit(
    config: &BootConfig,
    entry_token: &str,
) -> Result<Vec<String>> {
    let commits: Vec<_> = config
        .entries
        .iter()
        .filter_map(|b| match boot_entry_parse_commit(b) {
            Ok((token, commit)) => (token == entry_token).then_some((b, commit)),
            Err(e) => {
                if e != Errno::EADDRNOTAVAIL {
                    log_debug_errno!(e, "Failed to parse entry filename of '{}', ignoring", b.id);
                }
                None
            }
        })
        .collect();
    if commits.is_empty() {
        log_debug!("No matching entry found while determining oldest entry.");
        return Err(Errno::ENXIO);
    }

    let selected = boot_config_selected_entry(config);
    let blocked = commits
        .iter()
        .find(|(b, _)| selected.is_some_and(|s| std::ptr::eq(s, *b)))
        .map(|(_, c)| *c);
    let picked = commits
        .iter()
        .map(|(_, c)| *c)
        .filter(|c| Some(*c) != blocked)
        .min();
    let Some(picked) = picked else {
        log_debug!(
            "Only matching entry found while determining oldest entry is current one, skipping it."
        );
        return Err(Errno::EBUSY);
    };
    log_debug!("Determined commit {picked} to be oldest.");
    Ok(commits
        .iter()
        .filter(|(_, c)| *c == picked)
        .map(|(b, _)| b.id.clone())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_filenames() {
        let make = |version, profile, tries| {
            boot_entry_make_commit_filename("foo", 7, version, profile, tries)
        };
        assert_eq!(make(None, 0, None).as_deref(), Ok("foo-commit_7.conf"));
        assert_eq!(
            make(Some("1.2"), 3, Some(5)).as_deref(),
            Ok("foo-commit_7.1.2@3+5.conf")
        );
        assert_eq!(
            boot_entry_make_commit_filename("foo", 0, None, 0, None),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            boot_entry_make_commit_filename("a/b", 1, None, 0, None),
            Err(Errno::EINVAL)
        );

        for name in [
            "foo-commit_7.conf",
            "foo-commit_7.1.2@3+5.conf",
            "foo-commit_7+3-1.conf",
        ] {
            assert_eq!(
                boot_entry_parse_commit_filename(name),
                Ok(("foo".to_owned(), 7)),
                "{name}"
            );
        }
        for name in [
            "foo.conf",
            "foo-commit_.conf",
            "foo-commit_7x.conf",
            "foo-commit_0.conf",
            "foo-commit_7.efi",
        ] {
            assert_eq!(
                boot_entry_parse_commit_filename(name),
                Err(Errno::EBADMSG),
                "{name}"
            );
        }
    }

    #[test]
    fn oldest_commit() {
        let mut config = BootConfig::default();
        for name in [
            "t-commit_2.conf",
            "t-commit_3.conf",
            "t-commit_2@1.conf",
            "other-commit_1.conf",
            "x.conf",
        ] {
            let source = Default::default();
            let mut f = std::io::empty();
            let r = sd_boot_shared::bootspec::boot_config_load_type1(
                &mut config,
                &mut f,
                "/",
                source,
                "/e",
                name,
            );
            r.unwrap();
        }
        let oldest = |c: &BootConfig, token| boot_config_find_oldest_commit(c, token);
        assert_eq!(
            oldest(&config, "t").unwrap(),
            ["t-commit_2.conf", "t-commit_2@1.conf"]
        );
        assert_eq!(oldest(&config, "none"), Err(Errno::ENXIO));
        config.selected_entry = Some(2);
        assert_eq!(oldest(&config, "t").unwrap(), ["t-commit_3.conf"]);
        config.selected_entry = Some(3);
        assert_eq!(oldest(&config, "other"), Err(Errno::EBUSY));
    }
}
