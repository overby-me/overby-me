//! `src/oom/oomd-conf.c`: oomd.conf(5), and the rulesets of oomd.rules.d.

use indexmap::IndexMap;
use nix::sys::stat::fstat;
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigTableItem, ParseContext, config_item_table_lookup, config_parse,
    config_parse_enum, config_parse_loadavg, config_parse_permyriad, config_parse_sec,
    config_parse_standard_file_with_dropins,
};
use sd_basic::constants::conf_paths;
use sd_basic::errno::errno_of;
use sd_basic::log::LOG_WARNING;
use sd_basic::parse_util::{LoadAvg, store_loadavg_fixed_point};
use sd_basic::path_util::path_extract_filename;
use sd_basic::percent_util::format_permyriad_as_percent;
use sd_basic::stat_util::null_or_empty;
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, parse_sec};
use sd_basic::{
    Result, log_debug, log_error_errno, log_syntax, log_warning, log_warning_errno, string_table,
};

use crate::oomd_manager::Manager;

const DEFAULT_MEM_PRESSURE_DURATION_USEC: Usec = 30 * USEC_PER_SEC;
const DEFAULT_MEM_PRESSURE_LIMIT_PERCENT: u64 = 60;
const DEFAULT_SWAP_USED_LIMIT_PERCENT: i32 = 90;

pub struct Config {
    pub swap_used_limit_permyriad: i32,
    pub default_mem_pressure_limit: LoadAvg,
    pub default_mem_pressure_duration_usec: Usec,
    /// How long to wait for the hooks to answer, 0 to not call them.
    pub prekill_timeout: Usec,
}

impl Config {
    pub fn new() -> Self {
        let mut c = Self {
            swap_used_limit_permyriad: 0,
            default_mem_pressure_limit: 0,
            default_mem_pressure_duration_usec: 0,
            prekill_timeout: 0,
        };
        c.set_defaults();
        c
    }

    /// The timeout for the hooks stays as it is, as in upstream, even if the file does not set it anymore.
    pub fn set_defaults(&mut self) {
        self.default_mem_pressure_duration_usec = DEFAULT_MEM_PRESSURE_DURATION_USEC;
        self.swap_used_limit_permyriad = DEFAULT_SWAP_USED_LIMIT_PERCENT * 100;
        match store_loadavg_fixed_point(DEFAULT_MEM_PRESSURE_LIMIT_PERCENT, 0) {
            Ok(limit) => self.default_mem_pressure_limit = limit,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to set default for default_mem_pressure_limit, ignoring"
                );
            }
        }
    }
}

string_table! {
    /// What to kill
    pub enum OomdAction {
        All = "kill-all",
        ByPgscan = "kill-by-pgscan",
        BySwap = "kill-by-swap",
    }
}

pub struct OomdRuleset {
    /// In hundredths of a percent.
    pub memory_pressure_above: Option<i32>,
    pub swap_above: Option<i32>,
    pub action: OomdAction,
    pub lasting_usec: Usec,
    /// Since when the conditions are met, by path of the cgroup.
    pub start_times: IndexMap<String, Usec>,
    pub warned_no_swap: bool,
}

/// By name.
pub type Rulesets = IndexMap<String, OomdRuleset>;

fn config_parse_duration(c: &ParseContext<'_>, duration: &mut Usec) -> Result<bool> {
    let usec = match c.rvalue {
        "" => 0,
        s => match parse_sec(s) {
            Ok(usec) => usec,
            Err(e) => return c.parse_error(e),
        },
    };
    if usec == 0 {
        *duration = DEFAULT_MEM_PRESSURE_DURATION_USEC;
    } else if usec < USEC_PER_SEC || usec == USEC_INFINITY {
        let (lvalue, rvalue) = (c.lvalue, c.rvalue);
        log_syntax!(
            c.at(),
            LOG_WARNING,
            "{lvalue}= must be at least 1s and less than infinity, ignoring: {rvalue}"
        );
        return Ok(false);
    } else {
        *duration = usec;
    }
    Ok(true)
}

/// A `.oomrule` file as it is parsed.
#[derive(Default)]
struct RuleFile {
    memory_pressure_above: Option<i32>,
    swap_above: Option<i32>,
    action: Option<OomdAction>,
    lasting_usec: Usec,
}

fn config_parse_optional_permyriad(c: &ParseContext<'_>, data: &mut Option<i32>) -> Result<bool> {
    let mut v = data.unwrap_or(-1);
    let r = config_parse_permyriad(c, &mut v);
    *data = Some(v).filter(|v| *v >= 0);
    r
}

const RULE_ITEMS: &[ConfigTableItem<RuleFile>] = &[
    ConfigTableItem {
        section: Some("Rule"),
        lvalue: "MemoryPressureAbove",
        parse: |c, f| config_parse_optional_permyriad(c, &mut f.memory_pressure_above),
        ltype: 0,
    },
    ConfigTableItem {
        section: Some("Rule"),
        lvalue: "SwapUsageMax",
        parse: |c, f| config_parse_optional_permyriad(c, &mut f.swap_above),
        ltype: 0,
    },
    ConfigTableItem {
        section: Some("Rule"),
        lvalue: "Action",
        parse: |c, f| config_parse_enum(c, &mut f.action, |s| OomdAction::from_string(s).map(Some)),
        ltype: 0,
    },
    ConfigTableItem {
        section: Some("Rule"),
        lvalue: "LastingSec",
        parse: |c, f| config_parse_sec(c, &mut f.lasting_usec),
        ltype: 0,
    },
];

const CONFIG_ITEMS: &[ConfigTableItem<Config>] = &[
    ConfigTableItem {
        section: Some("OOM"),
        lvalue: "SwapUsedLimit",
        parse: |c, conf| config_parse_permyriad(c, &mut conf.swap_used_limit_permyriad),
        ltype: 0,
    },
    ConfigTableItem {
        section: Some("OOM"),
        lvalue: "DefaultMemoryPressureLimit",
        parse: |c, conf| config_parse_loadavg(c, &mut conf.default_mem_pressure_limit),
        ltype: 0,
    },
    ConfigTableItem {
        section: Some("OOM"),
        lvalue: "DefaultMemoryPressureDurationSec",
        parse: |c, conf| config_parse_duration(c, &mut conf.default_mem_pressure_duration_usec),
        ltype: 0,
    },
    ConfigTableItem {
        section: Some("OOM"),
        lvalue: "PrekillHookTimeoutSec",
        parse: |c, conf| config_parse_sec(c, &mut conf.prekill_timeout),
        ltype: 0,
    },
];

/// Whether a file is worth nothing is logged, and it is skipped then.
fn ruleset_load_one(rulesets: &mut Rulesets, filename: &str) -> Result {
    let f = std::fs::File::open(filename)
        .map_err(|e| log_warning_errno!(errno_of(&e), "Failed to open '{filename}'"))?;
    let st = fstat(&f).map_err(|e| log_warning_errno!(e, "Failed to stat '{filename}'"))?;
    if null_or_empty(&st) {
        log_debug!("Skipping empty file: {filename}");
        return Ok(());
    }

    let name = path_extract_filename(filename)
        .map_err(|e| log_error_errno!(e, "Failed to extract file name of '{filename}'"))?;
    let name = name.strip_suffix(".oomrule").unwrap_or(&name);
    if !string_is_safe(name, StringSafeFlags::FILENAME) {
        log_warning!("Invalid ruleset name '{name}' derived from '{filename}', ignoring.");
        return Ok(());
    }

    let mut rule = RuleFile::default();
    let lookup = config_item_table_lookup(RULE_ITEMS);
    config_parse(
        None,
        filename,
        Some(f),
        Some(&["Rule"]),
        &lookup,
        ConfigParseFlags::WARN,
        &mut rule,
    )
    .map_err(|e| log_error_errno!(e, "Failed to parse ruleset file '{filename}'"))?;

    if rule.memory_pressure_above.is_none() && rule.swap_above.is_none() {
        log_warning!(
            "Ruleset '{name}' has no conditions configured (MemoryPressureAbove= or SwapUsageMax=), ignoring."
        );
        return Ok(());
    }
    let Some(action) = rule.action else {
        log_warning!("Ruleset '{name}' has no Action= configured, ignoring.");
        return Ok(());
    };
    if rule.lasting_usec == USEC_INFINITY {
        log_warning!(
            "Ruleset '{name}' has LastingSec=infinity which can never be satisfied, ignoring."
        );
        return Ok(());
    }
    for (setting, value) in [
        ("MemoryPressureAbove", rule.memory_pressure_above),
        ("SwapUsageMax", rule.swap_above),
    ] {
        if value == Some(10000) {
            log_warning!(
                "Ruleset '{name}' has {setting}={} (the maximum) which can never be exceeded, ignoring.",
                format_permyriad_as_percent(10000)
            );
            return Ok(());
        }
    }

    let RuleFile {
        memory_pressure_above,
        swap_above,
        lasting_usec,
        ..
    } = rule;
    let ruleset = OomdRuleset {
        memory_pressure_above,
        swap_above,
        action,
        lasting_usec,
        start_times: IndexMap::new(),
        warned_no_swap: false,
    };
    rulesets.insert(name.into(), ruleset);
    Ok(())
}

pub fn manager_parse_config_file(m: &mut Manager) {
    let r = config_parse_standard_file_with_dropins(
        "systemd/oomd.conf",
        Some(&["OOM"]),
        &config_item_table_lookup(CONFIG_ITEMS),
        ConfigParseFlags::WARN,
        &mut m.conf,
    );
    if r.is_ok() {
        log_debug!("Config file successfully parsed.");
    }

    let dirs = conf_paths("systemd/oomd/rules.d");
    let files = match conf_files_list_strv(Some(".oomrule"), None, ConfFilesFlags::WARN, &dirs) {
        Ok(files) => files,
        Err(e) => {
            log_error_errno!(
                e,
                "Failed to enumerate ruleset files, keeping previously loaded rulesets"
            );
            return;
        }
    };
    m.rulesets.clear();
    for f in files {
        let _ = ruleset_load_one(&mut m.rulesets, &f);
    }

    for (name, r) in &m.rulesets {
        let percent =
            |v: Option<i32>| v.map_or_else(|| "unset".into(), format_permyriad_as_percent);
        log_debug!("Registered ruleset: {name}");
        log_debug!("  MemoryPressureAbove={}", percent(r.memory_pressure_above));
        log_debug!("  SwapUsageMax={}", percent(r.swap_above));
        log_debug!("  Action={}", r.action);
        log_debug!(
            "  LastingSec={}",
            format_timespan(r.lasting_usec, USEC_PER_SEC)
        );
    }
}
