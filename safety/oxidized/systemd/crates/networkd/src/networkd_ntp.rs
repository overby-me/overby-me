//! The NTP servers that are configured, and whether those that a network has are to be used.

use libsystemd_network::dns_domain::dns_name_is_valid_or_address;
use sd_basic::conf_log_errno_field;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};

use crate::prelude::*;

/// More are taken for a mistake.
const MAX_NTP_SERVERS: usize = 128;

pub fn link_get_use_ntp(link: &Link, proto: NetworkConfigSource) -> bool {
    let Some(n) = link.network() else {
        return false;
    };
    let network = if proto == NetworkConfigSource::Dhcp4 {
        n.dhcp_use_ntp
    } else {
        n.dhcp6_use_ntp
    };
    network.or(n.compat_dhcp_use_ntp).unwrap_or(true)
}

pub fn config_parse_ntp(c: &ParseContext<'_>, servers: &mut Vec<String>) -> Result<bool> {
    if c.rvalue.is_empty() {
        servers.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    loop {
        let w = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(w)) => w,
            Ok(None) => return Ok(false),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to extract NTP server name, ignoring: {}",
                    c.rvalue
                );
                return Ok(false);
            }
        };
        if !dns_name_is_valid_or_address(&w) {
            conf_log!(
                c,
                LOG_WARNING,
                "{w} is not a valid domain name or IP address, ignoring."
            );
            continue;
        }
        if servers.len() > MAX_NTP_SERVERS {
            conf_log!(
                c,
                LOG_WARNING,
                "More than {MAX_NTP_SERVERS} NTP servers specified, ignoring \"{w}\" and any subsequent entries."
            );
            return Ok(false);
        }
        servers.push(w);
    }
}
