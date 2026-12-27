//! src/shared/portable-util.c

use sd_basic::constants::conf_paths;
use sd_basic::fs_util::access_nofollow;
use sd_basic::path_lookup::{xdg_user_config_dir, xdg_user_runtime_dir};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::{Errno, Result};

pub fn portable_profile_dirs(scope: RuntimeScope) -> Result<Vec<String>> {
    let mut dirs = Vec::new();
    if scope == RuntimeScope::User {
        dirs.push(xdg_user_config_dir(Some("systemd/portable/profile"))?);
        match xdg_user_runtime_dir(Some("systemd/portable/profile")) {
            Ok(d) => dirs.push(d),
            Err(Errno::ENXIO) => {}
            Err(e) => return Err(e),
        }
    }
    let system = scope == RuntimeScope::System;
    dirs.extend(conf_paths(if system {
        "systemd/portable/profile"
    } else {
        "systemd/user/portable/profile"
    }));
    Ok(dirs)
}

/// The drop-in that the profile has for units of this type. `EINVAL` if `unit` has no suffix.
pub fn find_portable_profile(scope: RuntimeScope, name: &str, unit: &str) -> Result<String> {
    let (_, suffix) = unit.rsplit_once('.').ok_or(Errno::EINVAL)?;
    for p in portable_profile_dirs(scope)? {
        let joined = format!("{p}/{name}/{suffix}.conf");
        match access_nofollow(&joined, libc::F_OK) {
            Ok(()) => return Ok(joined),
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(e),
        }
    }
    Err(Errno::ENOENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_dirs() {
        let system = portable_profile_dirs(RuntimeScope::System).unwrap();
        assert_eq!(
            system.first().map(String::as_str),
            Some("/etc/systemd/portable/profile")
        );
        assert_eq!(
            system.last().map(String::as_str),
            Some("/usr/lib/systemd/portable/profile")
        );
        let global = portable_profile_dirs(RuntimeScope::Global).unwrap();
        assert_eq!(
            global.first().map(String::as_str),
            Some("/etc/systemd/user/portable/profile")
        );
        let user = portable_profile_dirs(RuntimeScope::User).unwrap();
        assert!(user.ends_with(&global) && user.len() > global.len());
        let r = find_portable_profile(RuntimeScope::System, "no-such-profile", "foo.service");
        assert_eq!(r, Err(Errno::ENOENT));
    }
}
