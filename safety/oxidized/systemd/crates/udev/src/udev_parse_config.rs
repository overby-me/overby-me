//! The part of `src/shared/udev-util.c` that the programs in /usr/lib/udev/ need. They do not use the library, so that
//! they stay small.

use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigTableItem, config_item_table_lookup, config_parse_log_level,
    config_parse_noop, config_parse_standard_file_with_dropins,
};
use sd_basic::log::log_set_max_level;
use sd_basic::{Errno, Result};

/// Takes over the log level from udev.conf.
pub fn udev_parse_config() -> Result {
    let ignored = |lvalue| ConfigTableItem {
        section: None,
        lvalue,
        parse: config_parse_noop,
        ltype: 0,
    };
    let table = [
        ConfigTableItem {
            parse: config_parse_log_level,
            ..ignored("udev_log")
        },
        ignored("children_max"),
        ignored("exec_delay"),
        ignored("event_timeout"),
        ignored("resolve_names"),
        ignored("timeout_signal"),
    ];
    let mut log_val = -1;
    match config_parse_standard_file_with_dropins(
        "udev/udev.conf",
        None,
        &config_item_table_lookup(&table),
        ConfigParseFlags::WARN,
        &mut log_val,
    ) {
        Ok(_) | Err(Errno::ENOENT) => {}
        Err(e) => return Err(e),
    }
    if log_val >= 0 {
        log_set_max_level(log_val);
    }
    Ok(())
}
