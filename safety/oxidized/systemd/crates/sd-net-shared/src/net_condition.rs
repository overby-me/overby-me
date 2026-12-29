//! `net-condition.c`: the [Match] sections of .link, .network and .netdev files.

use indexmap::IndexSet;
use sd_basic::condition::{Condition, ConditionType};
use sd_basic::conf_parser::ParseContext;
use sd_basic::env_util::env_assignment_is_valid;
use sd_basic::ether_addr_util::{EtherAddr, HwAddrData};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::glob_util::fnmatch;
use sd_basic::log::LOG_WARNING;
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full};
use sd_basic::{Errno, Result, conf_log, conf_log_errno_field};
use sd_device::Device;

use crate::netif_util::net_get_type_string;
use crate::wifi_util::Nl80211Iftype;

/// Patterns are ORed, unless they are inverted by a leading `!`. Different settings are ANDed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetMatch {
    pub hw_addr: IndexSet<HwAddrData>,
    pub permanent_hw_addr: IndexSet<HwAddrData>,
    pub path: Vec<String>,
    pub driver: Vec<String>,
    /// The DEVTYPE of udev or `ARPHRD_XXX`, like ether or wlan.
    pub iftype: Vec<String>,
    /// The kind of virtual interfaces, like gre.
    pub kind: Vec<String>,
    pub ifname: Vec<String>,
    pub property: Vec<String>,
    pub wlan_iftype: Vec<String>,
    pub ssid: Vec<String>,
    pub bssid: IndexSet<EtherAddr>,
}

/// What is known about the interface that is compared with a [`NetMatch`].
#[derive(Clone, Copy, Default)]
pub struct NetMatchTarget<'a> {
    pub device: Option<&'a Device>,
    pub hw_addr: Option<&'a HwAddrData>,
    pub permanent_hw_addr: Option<&'a HwAddrData>,
    pub driver: Option<&'a str>,
    pub iftype: u16,
    pub kind: Option<&'a str>,
    pub ifname: Option<&'a str>,
    pub alternative_names: &'a [String],
    pub wlan_iftype: Option<Nl80211Iftype>,
    pub ssid: Option<&'a str>,
    pub bssid: Option<&'a EtherAddr>,
}

pub fn net_match_is_empty(match_: &NetMatch) -> bool {
    *match_ == NetMatch::default()
}

fn net_condition_test_strv(patterns: &[String], string: Option<&str>) -> bool {
    let mut matched = false;
    let mut has_positive_rule = false;
    for p in patterns {
        let (invert, q) = p
            .strip_prefix('!')
            .map_or((false, p.as_str()), |q| (true, q));
        has_positive_rule |= !invert;
        if string.is_some_and(|s| fnmatch(q, s, 0)) {
            if invert {
                return false;
            }
            matched = true;
        }
    }
    matched || !has_positive_rule
}

fn net_condition_test_ifname(
    patterns: &[String],
    ifname: Option<&str>,
    alternative_names: &[String],
) -> bool {
    net_condition_test_strv(patterns, ifname)
        || alternative_names
            .iter()
            .any(|n| net_condition_test_strv(patterns, Some(n)))
}

fn net_condition_test_property(match_property: &[String], device: Option<&Device>) -> bool {
    match_property.iter().all(|p| {
        let (invert, p) = p
            .strip_prefix('!')
            .map_or((false, p.as_str()), |p| (true, p));
        // The parser made sure that they are assignments.
        let Some((key, val)) = p.split_once('=') else {
            return true;
        };
        let v = device
            .and_then(|d| d.property_value(key).ok())
            .is_some_and(|d| fnmatch(val, &d, 0));
        v != invert
    })
}

/// Whether the interface is meant.
pub fn net_match_config(match_: &NetMatch, t: &NetMatchTarget<'_>) -> bool {
    fn contains<T: std::hash::Hash + Eq>(set: &IndexSet<T>, value: Option<&T>) -> bool {
        set.is_empty() || value.is_some_and(|v| set.contains(v))
    }
    let iftype = net_get_type_string(t.device, t.iftype);
    let path = t.device.and_then(|d| d.property_value("ID_PATH").ok());
    let wlan_iftype = t
        .wlan_iftype
        .filter(|i| *i != Nl80211Iftype::Unspecified)
        .map(Nl80211Iftype::as_str);

    contains(&match_.hw_addr, t.hw_addr)
        && contains(&match_.permanent_hw_addr, t.permanent_hw_addr)
        && net_condition_test_strv(&match_.path, path.as_deref())
        && net_condition_test_strv(&match_.driver, t.driver)
        && net_condition_test_strv(&match_.iftype, iftype.as_deref())
        && net_condition_test_strv(&match_.kind, t.kind)
        && net_condition_test_ifname(&match_.ifname, t.ifname, t.alternative_names)
        && net_condition_test_property(&match_.property, t.device)
        && net_condition_test_strv(&match_.wlan_iftype, wlan_iftype)
        && net_condition_test_strv(&match_.ssid, t.ssid)
        && contains(&match_.bssid, t.bssid)
}

/// There is only one condition of each type, the last one that was assigned.
pub fn config_parse_net_condition(
    c: &ParseContext<'_>,
    list: &mut Vec<Condition>,
    cond: ConditionType,
) -> Result<bool> {
    list.retain(|c| c.condition_type != cond);
    if !c.rvalue.is_empty() {
        let (negate, parameter) = c
            .rvalue
            .strip_prefix('!')
            .map_or((false, c.rvalue), |p| (true, p));
        list.insert(0, Condition::new(cond, parameter, false, negate));
    }
    Ok(true)
}

/// Appends the words that `accept` does not refuse, and that may complain. A `!` in front of the first one is for all
/// of them.
fn parse_match_words(
    c: &ParseContext<'_>,
    sv: &mut Vec<String>,
    flags: ExtractFlags,
    on_error: impl FnOnce(Errno),
    accept: impl Fn(&str) -> bool,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        sv.clear();
        return Ok(true);
    }
    let (invert, words) = c
        .rvalue
        .strip_prefix('!')
        .map_or(("", c.rvalue), |p| ("!", p));
    let mut p = Some(words);
    loop {
        match extract_first_word(&mut p, None, flags) {
            Ok(Some(word)) if accept(&word) => sv.push(format!("{invert}{word}")),
            Ok(Some(_)) => {}
            Ok(None) => return Ok(true),
            Err(e) => {
                on_error(e);
                return Ok(false);
            }
        }
    }
}

pub fn config_parse_match_strv(c: &ParseContext<'_>, sv: &mut Vec<String>) -> Result<bool> {
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE;
    let on_error = |e| {
        conf_log_errno_field!(c, LOG_WARNING, e, "Invalid syntax, ignoring: {}", c.rvalue);
    };
    parse_match_words(c, sv, flags, on_error, |_| true)
}

/// `ltype` has [`IfnameValidFlags`].
pub fn config_parse_match_ifnames(c: &ParseContext<'_>, sv: &mut Vec<String>) -> Result<bool> {
    let on_error = |_| {
        conf_log!(
            c,
            LOG_WARNING,
            "Failed to parse interface name list, ignoring: {}",
            c.rvalue
        )
    };
    parse_match_words(c, sv, ExtractFlags::empty(), on_error, |word| {
        let valid = ifname_valid_full(word, IfnameValidFlags::from_bits_truncate(c.ltype as u32));
        if !valid {
            conf_log!(
                c,
                LOG_WARNING,
                "Interface name is not valid or too long, ignoring assignment: {word}"
            );
        }
        valid
    })
}

pub fn config_parse_match_property(c: &ParseContext<'_>, sv: &mut Vec<String>) -> Result<bool> {
    let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE;
    let on_error = |_| conf_log!(c, LOG_WARNING, "Invalid syntax, ignoring: {}", c.rvalue);
    parse_match_words(c, sv, flags, on_error, |word| {
        let valid = env_assignment_is_valid(word);
        if !valid {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid property or value, ignoring assignment: {word}"
            );
        }
        valid
    })
}
