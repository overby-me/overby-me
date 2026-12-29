//! `src/shared/import-util.c`: names and URLs of images that are imported, exported and downloaded.

use std::os::fd::BorrowedFd;

use sd_basic::btrfs_util::btrfs_subvol_auto_qgroup;
use sd_basic::chattr_util::{FS_NOCOW_FL, chattr_fd};
use sd_basic::errno::errno_is_ioctl_not_supported;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::string_table;
use sd_basic::string_util::endswith_set;
use sd_basic::{Errno, Result, log_debug, log_debug_errno_field, log_error_errno, log_full_errno};

string_table! {
    pub enum ImportType {
        Raw = "raw",
        Tar = "tar",
        Oci = "oci",
    }
}

string_table! {
    pub enum ImportVerify {
        No = "no",
        Checksum = "checksum",
        Signature = "signature",
    }
}

/// A very lenient implementation of section 3.2 of RFC 3986. Returns the offset of what follows.
fn skip_protocol_and_hostname(url: &str) -> Option<usize> {
    let colon = url.find(':').filter(|&i| i > 0)?;
    let host = colon + 1 + url[colon + 1..].bytes().take_while(|&c| c == b'/').count();
    let n = url[host..]
        .find(['/', '?', '#'])
        .unwrap_or(url.len() - host);
    (n > 0).then_some(host + n)
}

/// Where the path ends, without query, fragment and trailing slashes. `h` is where it starts.
fn end_of_path(url: &str, h: usize) -> usize {
    let e = url[h..].find(['?', '#']).map_or(url.len(), |i| h + i);
    h + url[h..e].trim_end_matches('/').len()
}

/// `EADDRNOTAVAIL` if the URL has no path.
pub fn import_url_last_component(url: &str) -> Result<String> {
    let h = skip_protocol_and_hostname(url).ok_or(Errno::EINVAL)?;
    let path = &url[h..end_of_path(url, h)];
    let last = &path[path.rfind('/').map_or(0, |i| i + 1)..];
    if last.is_empty() {
        return Err(Errno::EADDRNOTAVAIL);
    }
    Ok(last.to_owned())
}

/// Drops the last components of the path, and query and fragment in any case, and appends the suffix. If there are fewer
/// components than to be dropped, that is fine. Without a suffix the result ends in a slash.
pub fn import_url_change_suffix(
    url: &str,
    n_drop_components: usize,
    suffix: Option<&str>,
) -> Result<String> {
    let h = skip_protocol_and_hostname(url).ok_or(Errno::EINVAL)?;
    let mut e = end_of_path(url, h);
    for _ in 0..n_drop_components {
        if e == h {
            break;
        }
        e = h + url[h..e].rfind('/').map_or(0, |i| i + 1);
        e = h + url[h..e].trim_end_matches('/').len();
    }
    Ok(format!("{}/{}", &url[..e], suffix.unwrap_or_default()))
}

pub fn import_url_change_last_component(url: &str, suffix: Option<&str>) -> Result<String> {
    import_url_change_suffix(url, 1, suffix)
}

pub fn import_url_append_component(url: &str, suffix: Option<&str>) -> Result<String> {
    import_url_change_suffix(url, 0, suffix)
}

pub fn tar_strip_suffixes(name: &str) -> Result<String> {
    const SUFFIXES: [&str; 6] = [".tar", ".tar.xz", ".tar.gz", ".tar.bz2", ".tar.zst", ".tgz"];
    let s = endswith_set(name, &SUFFIXES).unwrap_or(name);
    if s.is_empty() {
        return Err(Errno::EINVAL);
    }
    Ok(s.to_owned())
}

pub fn raw_strip_suffixes(name: &str) -> String {
    const SUFFIXES: [&str; 10] = [
        ".xz",
        ".gz",
        ".bz2",
        ".zst",
        ".sysext.raw",
        ".confext.raw",
        ".raw",
        ".qcow2",
        ".img",
        ".bin",
    ];
    let mut s = name;
    loop {
        // Each round tries every suffix once, in this order, which shows if there are several.
        let t = SUFFIXES
            .iter()
            .fold(s, |s, suffix| s.strip_suffix(suffix).unwrap_or(s));
        if t == s {
            return s.to_owned();
        }
        s = t;
    }
}

pub fn import_assign_pool_quota_and_warn(path: &str) -> Result {
    match btrfs_subvol_auto_qgroup(path, 0, true) {
        Err(Errno::ENOTTY) => {
            log_debug_errno_field!(
                Errno::ENOTTY,
                "Failed to set up quota hierarchy for {path}, as directory is not on btrfs or not a subvolume. Ignoring."
            );
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to set up default quota hierarchy for {path}"
            ));
        }
        Ok(true) => log_debug!("Set up default quota hierarchy for {path}."),
        Ok(false) => {}
    }
    Ok(())
}

pub fn import_set_nocow_and_log(fd: BorrowedFd, path: &str) {
    if let Err(e) = chattr_fd(fd, FS_NOCOW_FL, FS_NOCOW_FL) {
        let level = if errno_is_ioctl_not_supported(e) {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno!(level, e, "Failed to set file attributes on {path}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_component() {
        for (url, expected) in [
            ("https://foobar/waldo/quux", Ok("quux")),
            ("https://foobar/waldo/quux/", Ok("quux")),
            ("https://foobar/waldo/", Ok("waldo")),
            ("https://foobar/", Err(Errno::EADDRNOTAVAIL)),
            ("https://foobar", Err(Errno::EADDRNOTAVAIL)),
            ("https://foobar/waldo/quux?foo=bar", Ok("quux")),
            ("https://foobar/waldo/quux/?foo=bar", Ok("quux")),
            ("https://foobar/waldo/quux/?foo=bar#piep", Ok("quux")),
            ("https://foobar/waldo/quux/#piep", Ok("quux")),
            ("https://foobar/waldo/quux#piep", Ok("quux")),
            ("https://", Err(Errno::EINVAL)),
            ("", Err(Errno::EINVAL)),
            (":", Err(Errno::EINVAL)),
            (":/", Err(Errno::EINVAL)),
            ("x:/", Err(Errno::EINVAL)),
            ("x:y", Err(Errno::EADDRNOTAVAIL)),
            ("x:y/z", Ok("z")),
        ] {
            assert_eq!(
                import_url_last_component(url),
                expected.map(str::to_owned),
                "{url}"
            );
        }
    }

    #[test]
    fn change_suffix() {
        for (url, n, expected) in [
            (
                "https://foobar/waldo/quux",
                1,
                Ok("https://foobar/waldo/wuff"),
            ),
            (
                "https://foobar/waldo/quux/",
                1,
                Ok("https://foobar/waldo/wuff"),
            ),
            (
                "https://foobar/waldo/quux///?mief",
                1,
                Ok("https://foobar/waldo/wuff"),
            ),
            (
                "https://foobar/waldo/quux///?mief#opopo",
                1,
                Ok("https://foobar/waldo/wuff"),
            ),
            (
                "https://foobar/waldo/quux/quff",
                2,
                Ok("https://foobar/waldo/wuff"),
            ),
            (
                "https://foobar/waldo/quux/quff/",
                2,
                Ok("https://foobar/waldo/wuff"),
            ),
            (
                "https://foobar/waldo/quux/quff",
                0,
                Ok("https://foobar/waldo/quux/quff/wuff"),
            ),
            (
                "https://foobar/waldo/quux/quff?aa?bb##4",
                0,
                Ok("https://foobar/waldo/quux/quff/wuff"),
            ),
            ("https://", 0, Err(Errno::EINVAL)),
            ("", 0, Err(Errno::EINVAL)),
            (":", 0, Err(Errno::EINVAL)),
            (":/", 0, Err(Errno::EINVAL)),
            ("x:/", 0, Err(Errno::EINVAL)),
            ("x:y", 0, Ok("x:y/wuff")),
            ("x:y/z", 0, Ok("x:y/z/wuff")),
            ("x:y/z/", 0, Ok("x:y/z/wuff")),
            ("x:y/z/", 1, Ok("x:y/wuff")),
            ("x:y/z/", 2, Ok("x:y/wuff")),
        ] {
            assert_eq!(
                import_url_change_suffix(url, n, Some("wuff")),
                expected.map(str::to_owned),
                "{url} {n}"
            );
        }
        assert_eq!(
            import_url_append_component("x:y/z?a", None).unwrap(),
            "x:y/z/"
        );
    }

    #[test]
    fn suffixes() {
        assert_eq!(tar_strip_suffixes("a.tar.xz").unwrap(), "a");
        assert_eq!(tar_strip_suffixes("a.tgz").unwrap(), "a");
        assert_eq!(tar_strip_suffixes("a.raw").unwrap(), "a.raw");
        assert_eq!(tar_strip_suffixes(".tar"), Err(Errno::EINVAL));
        assert_eq!(raw_strip_suffixes("a.sysext.raw.xz"), "a");
        assert_eq!(raw_strip_suffixes("a.img.raw.b"), "a.img.raw.b");
        assert_eq!(raw_strip_suffixes("a.sysext.raw.confext.raw"), "a.sysext");
        assert_eq!(raw_strip_suffixes(".raw"), "");
    }
}
