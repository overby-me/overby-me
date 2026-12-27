//! `src/timesync/timesyncd-conf.c`: timesyncd.conf(5).

use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigTableItem, ParseContext, config_item_table_lookup, config_parse_sec,
    config_parse_standard_file_with_dropins,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::log::LOG_WARNING;
use sd_basic::time::USEC_PER_SEC;
use sd_basic::{Result, log_error, log_error_errno, log_syntax_errno, log_warning};
use sd_shared::dns_domain::dns_name_is_valid_or_address;

use crate::timesyncd_manager::{
    DEFAULT_CONNECTION_RETRY_USEC, Manager, NTP_POLL_INTERVAL_MAX_USEC, NTP_POLL_INTERVAL_MIN_USEC,
    manager_flush_server_names,
};
use crate::timesyncd_server::{ServerType, server_name_new};

pub fn manager_parse_server_string(m: &mut Manager, type_: ServerType, string: &str) -> Result {
    if type_ == ServerType::Fallback {
        m.fallback_set = true;
    }
    let mut p = Some(string);
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to parse timesyncd server syntax \"{string}\""))?
    {
        if !dns_name_is_valid_or_address(&word) {
            log_error!("Invalid NTP server name or address, ignoring: {word}");
        } else if !m.servers[type_ as usize].iter().any(|n| n.string == word) {
            server_name_new(m, type_, &word);
        }
    }
    Ok(())
}

/// The built-in servers, unless the configuration says something about that, even if it is that there are none.
pub fn manager_parse_fallback_string(m: &mut Manager, string: &str) -> Result {
    if m.fallback_set {
        Ok(())
    } else {
        manager_parse_server_string(m, ServerType::Fallback, string)
    }
}

fn config_parse_servers(c: &ParseContext<'_>, m: &mut Manager, type_: ServerType) -> Result<bool> {
    if c.rvalue.is_empty() {
        manager_flush_server_names(m, type_);
        if type_ == ServerType::Fallback {
            m.fallback_set = true;
        }
        return Ok(true);
    }
    if let Err(e) = manager_parse_server_string(m, type_, c.rvalue) {
        log_syntax_errno!(
            c.at(),
            LOG_WARNING,
            e,
            "Failed to parse NTP server string '{}', ignoring",
            c.rvalue
        );
        return Ok(false);
    }
    Ok(true)
}

macro_rules! item {
    ($lvalue:literal, $parse:expr) => {
        ConfigTableItem {
            section: Some("Time"),
            lvalue: $lvalue,
            parse: $parse,
            ltype: 0,
        }
    };
}

const ITEMS: &[ConfigTableItem<Manager>] = &[
    item!("NTP", |c, m| config_parse_servers(c, m, ServerType::System)),
    item!("Servers", |c, m| config_parse_servers(
        c,
        m,
        ServerType::System
    )),
    item!("FallbackNTP", |c, m| config_parse_servers(
        c,
        m,
        ServerType::Fallback
    )),
    item!("RootDistanceMaxSec", |c, m| config_parse_sec(
        c,
        &mut m.root_distance_max_usec
    )),
    item!("PollIntervalMinSec", |c, m| config_parse_sec(
        c,
        &mut m.poll_interval_min_usec
    )),
    item!("PollIntervalMaxSec", |c, m| config_parse_sec(
        c,
        &mut m.poll_interval_max_usec
    )),
    item!("ConnectionRetrySec", |c, m| config_parse_sec(
        c,
        &mut m.connection_retry_usec
    )),
    item!("SaveIntervalSec", |c, m| config_parse_sec(
        c,
        &mut m.save_time_interval_usec
    )),
];

pub fn manager_parse_config_file(m: &mut Manager) -> Result {
    config_parse_standard_file_with_dropins(
        "systemd/timesyncd.conf",
        Some(&["Time"]),
        &config_item_table_lookup(ITEMS),
        ConfigParseFlags::WARN,
        m,
    )?;

    if m.poll_interval_min_usec < 16 * USEC_PER_SEC {
        log_warning!("Invalid PollIntervalMinSec=. Using default value.");
        m.poll_interval_min_usec = NTP_POLL_INTERVAL_MIN_USEC;
    }
    if m.poll_interval_max_usec < m.poll_interval_min_usec {
        log_warning!(
            "PollIntervalMaxSec= is smaller than PollIntervalMinSec=. Using default value."
        );
        m.poll_interval_max_usec =
            NTP_POLL_INTERVAL_MAX_USEC.max(m.poll_interval_min_usec.saturating_mul(32));
    }
    if m.connection_retry_usec < USEC_PER_SEC {
        log_warning!("Invalid ConnectionRetrySec=. Using default value.");
        m.connection_retry_usec = DEFAULT_CONNECTION_RETRY_USEC;
    }
    Ok(())
}
