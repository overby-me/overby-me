//! `src/sysupdate/sysupdate-util.c`: what the update tool, its daemon and `updatectl` have in common.

use std::collections::BTreeSet;

use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv_full};
use sd_basic::constants::conf_paths;
use sd_basic::login_util::SD_LOGIND_ROOT_CHECK_INHIBITORS;
use sd_basic::path_util::filename_is_valid;
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::{Result, log_error_errno, log_error_errno_field};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BUS_LOGIN_MGR, bus_call_method};

/// Flags of the D-Bus methods.
pub const SD_SYSUPDATE_OFFLINE: u64 = 1 << 0;
pub const SD_SYSUPDATE_FLAGS_ALL: u64 = SD_SYSUPDATE_OFFLINE;

pub fn reboot_now() -> Result {
    let bus =
        Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to open bus connection"))?;
    bus_call_method(
        &bus,
        &BUS_LOGIN_MGR,
        "RebootWithFlags",
        &(SD_LOGIND_ROOT_CHECK_INHIBITORS,),
    )
    .map_err(|e| {
        log_error_errno_field!(
            e,
            "Failed to issue reboot request: {}",
            e.bus_error_message()
        );
        e.errno()
    })?;
    Ok(())
}

pub fn feature_name_valid(c: &str) -> bool {
    string_is_safe(c, StringSafeFlags::FILENAME_PART)
        && filename_is_valid(&format!("{c}.feature.d"))
}

/// Whether the names of the files and directories of a component are possible.
pub fn component_name_valid(c: &str) -> bool {
    string_is_safe(c, StringSafeFlags::FILENAME_PART)
        // sysupdate.<foobar>.component.d/ would be ambiguous.
        && !c.ends_with(".component")
        && filename_is_valid(&format!("sysupdate.{c}.component.d"))
}

/// All components with a directory of definitions, sorted.
pub fn get_component_list(root: Option<&str>) -> Result<Vec<String>> {
    let directories = conf_files_list_strv_full(
        Some(".d"),
        root,
        ConfFilesFlags::DIRECTORY | ConfFilesFlags::WARN,
        &conf_paths(""),
    )?;
    let names: BTreeSet<&str> = directories
        .iter()
        .filter_map(|e| e.filename.strip_prefix("sysupdate.")?.strip_suffix(".d"))
        .filter(|n| component_name_valid(n))
        .collect();
    Ok(names.into_iter().map(str::to_string).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `test-sysupdate-util.c`
    #[test]
    fn component_names() {
        for valid in ["foo", "foo-bar", "foo.bar", "foo_bar_baz", "0815", "über"] {
            assert!(component_name_valid(valid), "{valid}");
        }
        // Upstream's last case is not UTF-8, which a str cannot be.
        for invalid in [
            "", "foo/bar", "/foo", "foo/", "foo\tbar", "foo\nbar", "foo\x7f",
        ] {
            assert!(!component_name_valid(invalid), "{invalid:?}");
        }
        assert!(!component_name_valid("foo.component"));
    }

    #[test]
    fn components_are_found_below_a_root() {
        let dir = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
        for d in [
            "etc/sysupdate.d",
            "etc/sysupdate.zebra.d",
            "usr/lib/sysupdate.zebra.d",
            "usr/lib/sysupdate.ant.d",
            "usr/lib/sysupdate..d",
            "run/sysupdate.ant.component.d",
        ] {
            std::fs::create_dir_all(format!("{dir}/{d}")).unwrap();
        }
        std::fs::write(format!("{dir}/etc/sysupdate.file.d"), "").unwrap();
        assert_eq!(get_component_list(Some(&dir)).unwrap(), ["ant", "zebra"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
