//! `src/shared/extension-util.c`: images that extend `/usr/`, `/opt/` and `/etc/` of a host.

use std::os::fd::AsFd;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, major};
use sd_basic::architecture::uname_architecture;
use sd_basic::blockdev_util::block_get_originating;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::devnum_util::parse_devnum;
use sd_basic::env_util::getenv_path_list;
use sd_basic::fileio::read_one_line_file_at;
use sd_basic::filesystems::OVERLAYFS_SUPER_MAGIC;
use sd_basic::os_util::ImageClass;
use sd_basic::stat_util::fd_is_fs_type;
use sd_basic::{Errno, Result};

/// The value of a non-empty field. The list alternates between names and values.
fn field<'a>(pairs: &'a [String], name: &str) -> Option<&'a str> {
    let pair = pairs.as_chunks::<2>().0.iter().rfind(|p| p[0] == name)?;
    Some(pair[1].as_str()).filter(|v| !v.is_empty())
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

/// Whether the extension fits the host. `extension_release` is a list of alternating names and values.
#[allow(clippy::too_many_arguments)]
pub fn extension_release_validate(
    name: &str,
    host_os_release_id: &str,
    host_os_release_id_like: Option<&str>,
    host_os_release_version_id: Option<&str>,
    host_os_extension_release_level: Option<&str>,
    host_extension_scope: Option<&str>,
    extension_release: &[String],
    image_class: ImageClass,
) -> Result<bool> {
    let (level_field, scope_field) = if image_class == ImageClass::Confext {
        ("CONFEXT_LEVEL", "CONFEXT_SCOPE")
    } else {
        ("SYSEXT_LEVEL", "SYSEXT_SCOPE")
    };
    let version_id = non_empty(host_os_release_version_id);
    let level = non_empty(host_os_extension_release_level);

    if extension_release.is_empty() {
        log_debug!("Extension '{name}' carries no release data, ignoring.");
        return Ok(false);
    }

    if let Some(host_scope) = host_extension_scope {
        // Set but empty is not the same as not set here: it is good for nothing.
        let scope = extension_release
            .as_chunks::<2>()
            .0
            .iter()
            .rfind(|p| p[0] == scope_field)
            .map(|p| p[1].as_str());
        if !scope
            .unwrap_or("system portable")
            .split_ascii_whitespace()
            .any(|s| s == host_scope)
        {
            log_debug!("Extension '{name}' is not suitable for scope {host_scope}, ignoring.");
            return Ok(false);
        }
    }

    let host_architecture = uname_architecture();
    if let Some(a) = field(extension_release, "ARCHITECTURE")
        && a != "_any"
        && a != host_architecture.as_str()
    {
        log_debug!(
            "Extension '{name}' is for architecture '{a}', but deployed on top of '{host_architecture}'."
        );
        return Ok(false);
    }

    let Some(id) = field(extension_release, "ID") else {
        log_debug!(
            "Extension '{name}' does not contain ID in release file but requested to match '{host_os_release_id}' or be '_any'"
        );
        return Ok(false);
    };
    // Without dependencies on the OS, as with static binaries, no version is required either.
    if id == "_any" {
        log_debug!("Extension '{name}' matches '_any' OS.");
        return Ok(true);
    }
    if id != host_os_release_id
        && !host_os_release_id_like
            .unwrap_or_default()
            .split_ascii_whitespace()
            .any(|l| l == id)
    {
        let like = host_os_release_id_like
            .map(|l| format!(" (like '{l}')"))
            .unwrap_or_default();
        log_debug!(
            "Extension '{name}' is for OS '{id}', but deployed on top of '{host_os_release_id}'{like}."
        );
        return Ok(false);
    }

    if version_id.is_none() && level.is_none() {
        log_debug!("No version info on the host (rolling release?), but ID in {name} matched.");
        return Ok(true);
    }

    // The level is what counts if both have one, otherwise it is the version of the OS.
    if let (Some(host), Some(own)) = (level, field(extension_release, level_field)) {
        if host != own {
            log_debug!(
                "Extension '{name}' is for API level '{own}', but running on API level '{host}'"
            );
            return Ok(false);
        }
    } else if let Some(host) = version_id {
        let Some(own) = field(extension_release, "VERSION_ID") else {
            log_debug!(
                "Extension '{name}' does not contain VERSION_ID in release file but requested to match '{host}'"
            );
            return Ok(false);
        };
        if host != own {
            log_debug!("Extension '{name}' is for OS '{own}', but deployed on top of '{host}'.");
            return Ok(false);
        }
    }

    log_debug!("Version info of extension '{name}' matches host.");
    Ok(true)
}

/// The directories that are extended, from the environment variable or the default for it.
pub fn parse_env_extension_hierarchies(hierarchy_env: &str) -> Result<Vec<String>> {
    let default: &[&str] = match getenv_path_list(hierarchy_env) {
        Err(Errno::ENXIO) => match hierarchy_env {
            "SYSTEMD_CONFEXT_HIERARCHIES" => &["/etc"],
            "SYSTEMD_SYSEXT_HIERARCHIES" => &["/usr", "/opt"],
            "SYSTEMD_SYSEXT_AND_CONFEXT_HIERARCHIES" => &["/usr", "/opt", "/etc"],
            _ => return Err(Errno::ENXIO),
        },
        r => return r,
    };
    Ok(default.iter().map(|s| (*s).to_owned()).collect())
}

/// Whether the extension would replace the os-release file of the host. One in /etc/ is not merged, and so is fine.
pub fn extension_has_forbidden_content(root: &str) -> Result<bool> {
    match chase("/usr/lib/os-release", Some(root), ChaseFlags::PREFIX_ROOT) {
        Ok(_) => {
            log_debug!("Extension contains '/usr/lib/os-release', which is not allowed, refusing.");
            Ok(true)
        }
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to determine whether '/usr/lib/os-release' exists in the extension"
        )),
    }
}

/// The device behind the overlay that systemd-sysext made on `p`, which it notes down in a file there. `None` if
/// there is none, and `ENOENT` or `ENOTTY` if this is no such overlay.
pub fn extension_overlay_block(p: &str, image_class: ImageClass) -> Result<Option<libc::dev_t>> {
    let j = format!(
        "{}/{}",
        p.trim_end_matches('/'),
        if image_class == ImageClass::Confext {
            ".systemd-confext"
        } else {
            ".systemd-sysext"
        }
    );
    let fd = open(
        j.as_str(),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open '{j}'"))?;
    if !fd_is_fs_type(fd.as_fd(), OVERLAYFS_SUPER_MAGIC)
        .map_err(|e| log_debug_errno!(e, "Failed to determine backing file system of '{j}'"))?
    {
        log_debug!("Backing file system of '{j}' is not an overlayfs.");
        return Err(Errno::ENOTTY);
    }
    let buf = read_one_line_file_at(fd.as_fd(), "backing")
        .map_err(|e| log_debug_errno!(e, "Failed to read contents of '{j}/backing'"))?;
    let d = parse_devnum(&buf)
        .map_err(|e| log_debug_errno!(e, "Failed to parse contents of '{j}/backing'"))?;
    if major(d) == 0 {
        return Ok(None);
    }
    Ok(Some(block_get_originating(d, false).unwrap_or(d)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Upstream's test: name, host ID, ID_LIKE, VERSION_ID, level, scope, extension-release.
    #[test]
    fn validation() {
        let check = |id, like, version, level, scope, release: &[&str], class| {
            let release: Vec<String> = release.iter().map(|s| (*s).to_owned()).collect();
            extension_release_validate("test", id, like, version, level, scope, &release, class)
                .unwrap()
        };
        use ImageClass::{Confext, Sysext};
        let fedora = ["ID", "fedora", "VERSION_ID", "40"];
        assert!(!check("fedora", None, Some("40"), None, None, &[], Sysext));
        assert!(check(
            "fedora",
            None,
            Some("40"),
            None,
            None,
            &fedora,
            Sysext
        ));
        assert!(!check(
            "fedora",
            None,
            Some("41"),
            None,
            None,
            &fedora,
            Sysext
        ));
        assert!(!check(
            "debian",
            None,
            Some("40"),
            None,
            None,
            &fedora,
            Sysext
        ));
        assert!(check(
            "nobara",
            Some("rhel fedora"),
            Some("40"),
            None,
            None,
            &fedora,
            Sysext
        ));
        assert!(check(
            "arch",
            None,
            None,
            None,
            None,
            &["ID", "arch"],
            Sysext
        ));
        assert!(!check(
            "arch",
            None,
            Some("1"),
            None,
            None,
            &["ID", "arch"],
            Sysext
        ));
        assert!(check(
            "arch",
            None,
            Some("1"),
            None,
            None,
            &["ID", "_any"],
            Sysext
        ));
        assert!(!check(
            "arch",
            None,
            None,
            None,
            None,
            &["VERSION_ID", "1"],
            Sysext
        ));
        // The level is preferred, and each class has its own.
        let levels = [
            "ID",
            "x",
            "VERSION_ID",
            "9",
            "SYSEXT_LEVEL",
            "1.0",
            "CONFEXT_LEVEL",
            "2.0",
        ];
        assert!(check(
            "x",
            None,
            Some("8"),
            Some("1.0"),
            None,
            &levels,
            Sysext
        ));
        assert!(!check(
            "x",
            None,
            Some("8"),
            Some("1.0"),
            None,
            &levels,
            Confext
        ));
        assert!(check(
            "x",
            None,
            Some("8"),
            Some("2.0"),
            None,
            &levels,
            Confext
        ));
        // By default an extension is for the system and for portable services.
        for (scope, field, expected) in [
            ("system", None, true),
            ("initrd", None, false),
            ("initrd", Some("initrd system"), true),
            ("portable", Some(""), false),
        ] {
            let mut release = vec!["ID", "x"];
            release.extend(field.iter().flat_map(|f| ["SYSEXT_SCOPE", *f]));
            assert_eq!(
                check("x", None, None, None, Some(scope), &release, Sysext),
                expected,
                "{scope} {field:?}"
            );
        }
        let native = uname_architecture().as_str();
        for (a, expected) in [(native, true), ("_any", true), ("pdp11", false), ("", true)] {
            assert_eq!(
                check(
                    "x",
                    None,
                    None,
                    None,
                    None,
                    &["ID", "x", "ARCHITECTURE", a],
                    Sysext
                ),
                expected,
                "{a}"
            );
        }
    }

    #[test]
    fn hierarchies() {
        assert_eq!(
            parse_env_extension_hierarchies("SYSTEMD_CONFEXT_HIERARCHIES").unwrap(),
            ["/etc"]
        );
        assert_eq!(
            parse_env_extension_hierarchies("SYSTEMD_SYSEXT_HIERARCHIES").unwrap(),
            ["/usr", "/opt"]
        );
        assert_eq!(
            parse_env_extension_hierarchies("SOMETHING_ELSE"),
            Err(Errno::ENXIO)
        );
    }
}
