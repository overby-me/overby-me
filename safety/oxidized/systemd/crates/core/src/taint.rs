//! `src/core/taint.c`: what is wrong with this system.

use std::cmp::Ordering;

use sd_basic::clock_util::clock_is_localtime;
use sd_basic::config::TAINT_UNMERGED_USR;
use sd_basic::constants::KERNEL_BASELINE_VERSION;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fs_util::readlink_malloc;
use sd_basic::os_util::os_release_support_ended;
use sd_basic::path_util::path_in_set;
use sd_basic::string_util::strverscmp_improved;
use sd_basic::sysctl_util::sysctl_read_unsigned;
use sd_basic::uid_range::{UidRangeUsernsMode, uid_range_covers, uid_range_load_userns};
use sd_basic::user_util::{GID_NOBODY, UID_NOBODY};
use sd_basic::{Errno, log_debug_errno};

/// Whether we have fewer IDs than root to nobody.
fn short_uid_gid_range(mode: UidRangeUsernsMode) -> bool {
    match uid_range_load_userns(None, mode) {
        Ok(range) => !uid_range_covers(&range, 0, 65535),
        Err(e) => {
            if !errno_is_not_supported(e) {
                log_debug_errno!(e, "Failed to load uid_map or gid_map");
            }
            false
        }
    }
}

/// Whether a path that should be a symlink to one of `targets` is something
/// else. It is fine if it does not exist.
fn is_not_symlink_to(path: &str, targets: &[&str]) -> bool {
    match readlink_malloc(path) {
        Ok(target) => !path_in_set(&target, targets),
        Err(e) => e != Errno::ENOENT,
    }
}

/// Unreadable is fine, garbage is not.
fn sysctl_differs(property: &str, expected: u32) -> bool {
    match sysctl_read_unsigned(property) {
        Ok(value) => value != expected,
        Err(e) => matches!(e, Errno::EINVAL | Errno::ERANGE),
    }
}

/// Only what is detected at runtime. About what is known when compiling the
/// build system warns.
pub fn taint_strv() -> Vec<&'static str> {
    let old_kernel = nix::sys::utsname::uname().is_ok_and(|uts| {
        let release = uts.release().to_string_lossy();
        strverscmp_improved(&release, KERNEL_BASELINE_VERSION) == Ordering::Less
    });
    [
        (
            TAINT_UNMERGED_USR && is_not_symlink_to("/bin", &["usr/bin", "/usr/bin"]),
            "unmerged-usr",
        ),
        // Unlike default_path() this also minds symlinks that are not canonical.
        (
            TAINT_UNMERGED_USR && is_not_symlink_to("/usr/sbin", &["bin", "/usr/bin"]),
            "unmerged-bin",
        ),
        (
            is_not_symlink_to("/var/run", &["../run", "/run"]),
            "var-run-bad",
        ),
        (clock_is_localtime(None) == Ok(true), "local-hwclock"),
        (
            os_release_support_ended(None, true).is_ok_and(|(ended, _)| ended),
            "support-ended",
        ),
        (old_kernel, "old-kernel"),
        (
            sysctl_differs("kernel/overflowuid", UID_NOBODY),
            "overflowuid-not-65534",
        ),
        (
            sysctl_differs("kernel/overflowgid", GID_NOBODY),
            "overflowgid-not-65534",
        ),
        (
            short_uid_gid_range(UidRangeUsernsMode::UidInside),
            "short-uid-range",
        ),
        (
            short_uid_gid_range(UidRangeUsernsMode::GidInside),
            "short-gid-range",
        ),
    ]
    .into_iter()
    .filter_map(|(tainted, what)| tainted.then_some(what))
    .collect()
}

/// E.g. `local-hwclock:var-run-bad`.
pub fn taint_string() -> String {
    taint_strv().join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    // As upstream's test-taint.c.
    #[test]
    fn local_hwclock_taints() {
        assert_eq!(
            taint_strv().contains(&"local-hwclock"),
            clock_is_localtime(None) == Ok(true)
        );
    }
}
