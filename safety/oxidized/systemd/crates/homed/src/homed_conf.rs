//! `src/home/homed-conf.c`

use sd_basic::conf_parser::{
    ConfigParseFlags, ParseContext, config_item_perf_lookup, config_parse_enum,
    config_parse_standard_file_with_dropins,
};
use sd_basic::log::LOG_WARNING;
use sd_basic::{Result, conf_log, config_items};
use sd_home_shared::supported_fstype;
use sd_userdb::UserStorage;

/// The settings of homed.conf.
#[derive(Default)]
pub struct Config {
    pub default_storage: Option<UserStorage>,
    pub default_file_system_type: Option<String>,
}

fn config_parse_default_storage(
    c: &ParseContext<'_>,
    storage: &mut Option<UserStorage>,
) -> Result<bool> {
    config_parse_enum(c, storage, |s| UserStorage::from_string(s).map(Some))
}

fn config_parse_default_file_system_type(
    c: &ParseContext<'_>,
    fstype: &mut Option<String>,
) -> Result<bool> {
    if !c.rvalue.is_empty() && !supported_fstype(c.rvalue) {
        conf_log!(
            c,
            LOG_WARNING,
            "Unsupported file system, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    *fstype = Some(c.rvalue.to_owned()).filter(|s| !s.is_empty());
    Ok(true)
}

config_items! {
    fn homed_gperf_lookup(c: &mut Config) {
        "Home.DefaultStorage": config_parse_default_storage => c.default_storage;
        "Home.DefaultFileSystemType": config_parse_default_file_system_type => c.default_file_system_type;
    }
}

pub fn manager_parse_config_file(c: &mut Config) -> Result {
    config_parse_standard_file_with_dropins(
        "systemd/homed.conf",
        Some(&["Home"]),
        &config_item_perf_lookup(homed_gperf_lookup),
        ConfigParseFlags::WARN,
        c,
    )
    .map(drop)
}
