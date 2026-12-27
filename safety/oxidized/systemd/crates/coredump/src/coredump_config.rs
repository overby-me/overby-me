//! `src/coredump/coredump-config.c`: coredump.conf(5).

use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigParserCallback, ConfigTableItem, config_item_table_lookup,
    config_parse_bool, config_parse_enum, config_parse_iec_size, config_parse_iec_uint64,
    config_parse_iec_uint64_infinity, config_parse_standard_file_with_dropins,
};
use sd_basic::format_util::format_bytes;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::string_util::yes_no;
use sd_basic::{Result, log_debug, log_full, log_warning, string_table};
use sd_shared::elf_util::dlopen_dw_has_dwfl_set_sysroot;

/// Up to this size core files are processed.
#[cfg(target_pointer_width = "64")]
const PROCESS_SIZE_MAX: u64 = 32 * 1024 * 1024 * 1024;
#[cfg(target_pointer_width = "32")]
const PROCESS_SIZE_MAX: u64 = 1024 * 1024 * 1024;

/// Up to this size they are kept on disk.
const EXTERNAL_SIZE_MAX: u64 = PROCESS_SIZE_MAX;

/// Up to this size they are stored in the journal, whose limit for a field (`DATA_SIZE_MAX`) is 768M.
const JOURNAL_SIZE_MAX: u64 = 767 * 1024 * 1024;

string_table! {
    pub enum CoredumpStorage {
        None = "none",
        External = "external",
        Journal = "journal",
    }
}

#[derive(Clone, Debug)]
pub struct CoredumpConfig {
    pub storage: CoredumpStorage,
    pub compress: bool,
    pub process_size_max: u64,
    pub external_size_max: u64,
    pub journal_size_max: u64,
    /// `u64::MAX` for a part of the file system, as with `max_use`.
    pub keep_free: u64,
    pub max_use: u64,
    pub enter_namespace: bool,
}

impl Default for CoredumpConfig {
    fn default() -> Self {
        Self {
            storage: CoredumpStorage::External,
            compress: true,
            process_size_max: PROCESS_SIZE_MAX,
            external_size_max: EXTERNAL_SIZE_MAX,
            journal_size_max: JOURNAL_SIZE_MAX,
            keep_free: u64::MAX,
            max_use: u64::MAX,
            enter_namespace: false,
        }
    }
}

const fn item(
    lvalue: &'static str,
    parse: ConfigParserCallback<CoredumpConfig>,
) -> ConfigTableItem<CoredumpConfig> {
    ConfigTableItem {
        section: Some("Coredump"),
        lvalue,
        parse,
        ltype: 0,
    }
}

const ITEMS: &[ConfigTableItem<CoredumpConfig>] = &[
    item("Storage", |c, d| {
        config_parse_enum(c, &mut d.storage, CoredumpStorage::from_string)
    }),
    item("Compress", |c, d| config_parse_bool(c, &mut d.compress)),
    item("ProcessSizeMax", |c, d| {
        config_parse_iec_uint64(c, &mut d.process_size_max)
    }),
    item("ExternalSizeMax", |c, d| {
        config_parse_iec_uint64_infinity(c, &mut d.external_size_max)
    }),
    item("JournalSizeMax", |c, d| {
        config_parse_iec_size(c, &mut d.journal_size_max)
    }),
    item("KeepFree", |c, d| {
        config_parse_iec_uint64(c, &mut d.keep_free)
    }),
    item("MaxUse", |c, d| config_parse_iec_uint64(c, &mut d.max_use)),
    item("EnterNamespace", |c, d| {
        config_parse_bool(c, &mut d.enter_namespace)
    }),
];

impl CoredumpConfig {
    /// Settings that cannot be parsed are logged and left out.
    pub fn load() -> Self {
        let mut config = Self::default();
        let _ = coredump_parse_config(&mut config);
        config
    }
}

fn coredump_parse_config(config: &mut CoredumpConfig) -> Result {
    config_parse_standard_file_with_dropins(
        "systemd/coredump.conf",
        Some(&["Coredump"]),
        &config_item_table_lookup(ITEMS),
        ConfigParseFlags::WARN,
        config,
    )?;

    if config.journal_size_max > JOURNAL_SIZE_MAX {
        log_full!(
            if config.storage == CoredumpStorage::Journal {
                LOG_WARNING
            } else {
                LOG_DEBUG
            },
            "JournalSizeMax= set to larger value ({}) than journald would accept ({}), lowering automatically.",
            format_bytes(config.journal_size_max),
            format_bytes(JOURNAL_SIZE_MAX)
        );
        config.journal_size_max = JOURNAL_SIZE_MAX;
    }

    if config.enter_namespace && !dlopen_dw_has_dwfl_set_sysroot() {
        log_warning!(
            "EnterNamespace= is enabled but libdw does not support dwfl_set_sysroot(), disabling."
        );
        config.enter_namespace = false;
    }

    log_debug!("Selected storage '{}'.", config.storage.as_str());
    log_debug!("Selected compression {}.", yes_no(config.compress));
    Ok(())
}

pub fn coredump_storage_size_max(config: &CoredumpConfig) -> u64 {
    match config.storage {
        CoredumpStorage::None => 0,
        CoredumpStorage::External => config.external_size_max,
        CoredumpStorage::Journal => config.journal_size_max,
    }
}
