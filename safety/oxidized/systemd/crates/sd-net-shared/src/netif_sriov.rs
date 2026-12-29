//! `netif-sriov.c`: the [SR-IOV] sections of .link and .network files, each about a virtual function.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use sd_basic::conf_parser::{ConfigSection, ParseContext};
use sd_basic::ether_addr_util::{
    ETH_ALEN, ETHER_ADDR_NULL, EtherAddr, ether_addr_is_null, parse_ether_addr,
};
use sd_basic::log::LOG_WARNING;
use sd_basic::parse_util::{parse_boolean, safe_atou};
use sd_basic::{Errno, Result, conf_log, conf_log_errno_field, log_warning, string_table};
use sd_device::{Device, log_device_debug, log_device_debug_errno};
use sd_netlink::Message;
use sd_netlink::netlink_types_rtnl::*;

string_table! {
    /// Each is set by a message of its own.
    pub enum SrIovAttribute {
        VfMac = "MAC address",
        VfSpoofchk = "spoof check",
        VfRssQueryEn = "RSS query",
        VfTrust = "trust",
        VfLinkState = "link state",
        VfVlanList = "vlan list",
    }
}

/// With the kernel's numbers, `IFLA_VF_LINK_STATE_*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum SrIovLinkState {
    Auto,
    Enable,
    Disable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SrIov {
    /// Up to 2147483646.
    pub vf: Option<u32>,
    /// Up to 4095, 0 disables the filter.
    pub vlan: u32,
    pub qos: u32,
    /// `ETH_P_8021Q` or `ETH_P_8021AD`
    pub vlan_proto: u16,
    pub vf_spoof_check_setting: Option<bool>,
    pub query_rss: Option<bool>,
    pub trust: Option<bool>,
    pub link_state: Option<SrIovLinkState>,
    pub mac: EtherAddr,
    /// Something in the section could not be parsed.
    pub invalid: bool,
}

impl Default for SrIov {
    fn default() -> Self {
        Self {
            vf: None,
            vlan: 0,
            qos: 0,
            vlan_proto: libc::ETH_P_8021Q as u16,
            vf_spoof_check_setting: None,
            query_rss: None,
            trust: None,
            link_state: None,
            mac: ETHER_ADDR_NULL,
            invalid: false,
        }
    }
}

pub type SrIovBySection = IndexMap<ConfigSection, SrIov>;

pub fn sr_iov_has_config(sr_iov: &SrIov, attr: SrIovAttribute) -> bool {
    match attr {
        SrIovAttribute::VfMac => !ether_addr_is_null(&sr_iov.mac),
        SrIovAttribute::VfSpoofchk => sr_iov.vf_spoof_check_setting.is_some(),
        SrIovAttribute::VfRssQueryEn => sr_iov.query_rss.is_some(),
        SrIovAttribute::VfTrust => sr_iov.trust.is_some(),
        SrIovAttribute::VfLinkState => sr_iov.link_state.is_some(),
        SrIovAttribute::VfVlanList => sr_iov.vlan > 0,
    }
}

/// `ENODATA` if there is no setting for this attribute.
pub fn sr_iov_set_netlink_message(
    sr_iov: &SrIov,
    attr: SrIovAttribute,
    req: &mut Message,
) -> Result {
    if !sr_iov_has_config(sr_iov, attr) {
        return Err(Errno::ENODATA);
    }
    // struct ifla_vf_spoofchk and others: the number of the virtual function and a value.
    let vf = sr_iov.vf.ok_or(Errno::EINVAL)?;
    let setting = |value: u32| [vf, value].map(u32::to_ne_bytes).concat();
    let boolean = |value: Option<bool>| setting(value.unwrap_or_default().into());

    req.open_container(IFLA_VFINFO_LIST)?;
    req.open_container(IFLA_VF_INFO)?;
    match attr {
        SrIovAttribute::VfMac => {
            // struct ifla_vf_mac
            let mut ivm = [0; 36];
            ivm[..4].copy_from_slice(&vf.to_ne_bytes());
            ivm[4..4 + ETH_ALEN].copy_from_slice(&sr_iov.mac);
            req.append_data(IFLA_VF_MAC, &ivm)?;
        }
        SrIovAttribute::VfSpoofchk => {
            req.append_data(IFLA_VF_SPOOFCHK, &boolean(sr_iov.vf_spoof_check_setting))?;
        }
        SrIovAttribute::VfRssQueryEn => {
            req.append_data(IFLA_VF_RSS_QUERY_EN, &boolean(sr_iov.query_rss))?
        }
        SrIovAttribute::VfTrust => req.append_data(IFLA_VF_TRUST, &boolean(sr_iov.trust))?,
        SrIovAttribute::VfLinkState => {
            let link_state = sr_iov.link_state.ok_or(Errno::ENODATA)?;
            req.append_data(IFLA_VF_LINK_STATE, &setting(link_state as u32))?;
        }
        SrIovAttribute::VfVlanList => {
            // struct ifla_vf_vlan_info
            let mut ivvi = [vf, sr_iov.vlan, sr_iov.qos, 0]
                .map(u32::to_ne_bytes)
                .concat();
            ivvi[12..14].copy_from_slice(&sr_iov.vlan_proto.to_be_bytes());
            req.append_container_data(IFLA_VF_VLAN_LIST, IFLA_VF_VLAN_INFO, &ivvi)?;
        }
    }
    req.close_container()?;
    req.close_container()
}

pub fn sr_iov_get_num_vfs(device: &Device) -> Result<u32> {
    device.sysattr_unsigned("device/sriov_numvfs")
}

/// Without a number there will be enough of them for the sections.
pub fn sr_iov_set_num_vfs(
    device: &Device,
    num_vfs: Option<u32>,
    sr_iov_by_section: &SrIovBySection,
) -> Result {
    const NUMVFS: &str = "device/sriov_numvfs";
    let num_vfs = match num_vfs {
        None => {
            let num_vfs = sr_iov_by_section
                .values()
                .filter_map(|s| s.vf)
                .map(|vf| vf + 1)
                .max()
                .unwrap_or(0);
            if num_vfs == 0 {
                return Ok(());
            }
            let current_num_vfs = sr_iov_get_num_vfs(device).map_err(|e| {
                log_device_debug_errno!(
                    device,
                    e,
                    "Failed to get the current number of SR-IOV virtual functions"
                )
            })?;
            if num_vfs <= current_num_vfs {
                return Ok(());
            }
            num_vfs
        }
        Some(0) => {
            return match device.set_sysattr_value(NUMVFS, Some("0")) {
                Err(e) => {
                    log_device_debug_errno!(
                        device,
                        e,
                        "Failed to write device/sriov_numvfs sysfs attribute, ignoring"
                    );
                    // There is nothing to disable without SR-IOV.
                    if e == Errno::ENOENT { Ok(()) } else { Err(e) }
                }
                r => r,
            };
        }
        Some(n) => n,
    };

    // TODO: netdevsim provides the information in debugfs.
    match device.sysattr_unsigned("device/sriov_totalvfs") {
        Ok(max_num_vfs) if num_vfs > max_num_vfs => {
            log_device_debug!(
                device,
                "Specified number of virtual functions is out of range. The maximum allowed value is {max_num_vfs}."
            );
            return Err(Errno::ERANGE);
        }
        // Currently only the PCI driver has the attribute.
        Ok(_) | Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_device_debug_errno!(
                device,
                e,
                "Failed to read device/sriov_totalvfs sysfs attribute"
            ));
        }
    }

    let val = num_vfs.to_string();
    let mut r = device.set_sysattr_value(NUMVFS, Some(&val));
    if r == Err(Errno::EBUSY) {
        // Some devices, like netdevsim, refuse to change it from one non-zero value to another.
        r = device
            .set_sysattr_value(NUMVFS, Some("0"))
            .and_then(|()| device.set_sysattr_value(NUMVFS, Some(&val)));
    }
    r.map_err(|e| {
        log_device_debug_errno!(
            device,
            e,
            "Failed to write device/sriov_numvfs sysfs attribute"
        )
    })?;
    log_device_debug!(
        device,
        "device/sriov_numvfs sysfs attribute set to '{val}'."
    );
    Ok(())
}

fn sr_iov_section_verify(
    num_vfs: Option<u32>,
    section: &ConfigSection,
    sr_iov: &SrIov,
) -> Option<u32> {
    if sr_iov.invalid {
        return None;
    }
    let Some(vf) = sr_iov.vf else {
        log_warning!(
            "{}: [SR-IOV] section without VirtualFunction= field configured. \
             Ignoring [SR-IOV] section from line {}.",
            section.filename,
            section.line
        );
        return None;
    };
    if num_vfs.is_some_and(|n| vf >= n) {
        log_warning!(
            "{}: VirtualFunction= must be smaller than the value specified in SR-IOVVirtualFunctions=. \
             Ignoring [SR-IOV] section from line {}.",
            section.filename,
            section.line
        );
        return None;
    }
    Some(vf)
}

/// Drops sections that did not parse, that are not complete, or whose virtual function a later section is about.
pub fn sr_iov_drop_invalid_sections(num_vfs: Option<u32>, sr_iov_by_section: &mut SrIovBySection) {
    let mut by_vf: HashMap<u32, &ConfigSection> = HashMap::new();
    for (section, sr_iov) in sr_iov_by_section.iter() {
        let Some(vf) = sr_iov_section_verify(num_vfs, section, sr_iov) else {
            continue;
        };
        if let Some(dup) = by_vf.insert(vf, section) {
            log_warning!(
                "{}: Conflicting [SR-IOV] section is specified at line {} and {}, dropping the [SR-IOV] section \
                 specified at line {}.",
                dup.filename,
                section.line,
                dup.line,
                dup.line
            );
        }
    }
    let keep: HashSet<ConfigSection> = by_vf.into_values().cloned().collect();
    sr_iov_by_section.retain(|section, _| keep.contains(section));
}

/// Parses into the object for the section. If that is not possible the whole section will be dropped.
fn parse_into_section(
    c: &ParseContext<'_>,
    sr_iov_by_section: &mut SrIovBySection,
    parse: impl FnOnce(&mut SrIov) -> bool,
) -> Result<bool> {
    let section = ConfigSection::new(c.filename, c.section_line);
    let sr_iov = sr_iov_by_section.entry(section).or_default();
    let parsed = parse(sr_iov);
    sr_iov.invalid |= !parsed;
    Ok(parsed)
}

pub fn config_parse_sr_iov_uint32(c: &ParseContext<'_>, data: &mut SrIovBySection) -> Result<bool> {
    parse_into_section(c, data, |sr_iov| {
        let k = match c.rvalue {
            "" => None,
            s => match safe_atou(s) {
                Ok(k) => Some(k),
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Failed to parse SR-IOV '{}=', ignoring assignment: {}",
                        c.lvalue,
                        c.rvalue
                    );
                    return false;
                }
            },
        };
        match (c.lvalue, k) {
            ("VLANId", Some(k @ (0 | 4096..))) => {
                conf_log!(c, LOG_WARNING, "Invalid SR-IOV VLANId: {k}");
                return false;
            }
            ("VirtualFunction", Some(k @ 0x7fff_ffff..)) => {
                conf_log!(c, LOG_WARNING, "Invalid SR-IOV virtual function: {k}");
                return false;
            }
            ("VLANId", k) => sr_iov.vlan = k.unwrap_or(0),
            ("VirtualFunction", k) => sr_iov.vf = k,
            (_, k) => sr_iov.qos = k.unwrap_or(0),
        }
        true
    })
}

pub fn config_parse_sr_iov_vlan_proto(
    c: &ParseContext<'_>,
    data: &mut SrIovBySection,
) -> Result<bool> {
    parse_into_section(c, data, |sr_iov| {
        sr_iov.vlan_proto = match c.rvalue {
            "" | "802.1Q" => libc::ETH_P_8021Q as u16,
            "802.1ad" => libc::ETH_P_8021AD as u16,
            _ => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Invalid SR-IOV '{}=', ignoring assignment: {}",
                    c.lvalue,
                    c.rvalue
                );
                return false;
            }
        };
        true
    })
}

pub fn config_parse_sr_iov_link_state(
    c: &ParseContext<'_>,
    data: &mut SrIovBySection,
) -> Result<bool> {
    parse_into_section(c, data, |sr_iov| {
        sr_iov.link_state = match (c.rvalue, parse_boolean(c.rvalue)) {
            ("", _) => None,
            ("auto", _) => Some(SrIovLinkState::Auto),
            (_, Ok(true)) => Some(SrIovLinkState::Enable),
            (_, Ok(false)) => Some(SrIovLinkState::Disable),
            _ => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    Errno::EINVAL,
                    "Failed to parse SR-IOV '{}=', ignoring assignment: {}",
                    c.lvalue,
                    c.rvalue
                );
                return false;
            }
        };
        true
    })
}

pub fn config_parse_sr_iov_boolean(
    c: &ParseContext<'_>,
    data: &mut SrIovBySection,
) -> Result<bool> {
    parse_into_section(c, data, |sr_iov| {
        let value = match c.rvalue {
            "" => None,
            s => match parse_boolean(s) {
                Ok(b) => Some(b),
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Failed to parse '{}=', ignoring: {}",
                        c.lvalue,
                        c.rvalue
                    );
                    return false;
                }
            },
        };
        match c.lvalue {
            "MACSpoofCheck" => sr_iov.vf_spoof_check_setting = value,
            "QueryReceiveSideScaling" => sr_iov.query_rss = value,
            _ => sr_iov.trust = value,
        }
        true
    })
}

pub fn config_parse_sr_iov_mac(c: &ParseContext<'_>, data: &mut SrIovBySection) -> Result<bool> {
    parse_into_section(c, data, |sr_iov| {
        let mac = if c.rvalue.is_empty() {
            Ok(ETHER_ADDR_NULL)
        } else {
            parse_ether_addr(c.rvalue)
        };
        match mac {
            Ok(mac) => sr_iov.mac = mac,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse SR-IOV '{}=', ignoring assignment: {}",
                    c.lvalue,
                    c.rvalue
                );
            }
        }
        mac.is_ok()
    })
}

pub fn config_parse_sr_iov_num_vfs(
    c: &ParseContext<'_>,
    num_vfs: &mut Option<u32>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *num_vfs = None;
        return Ok(true);
    }
    let n = match safe_atou(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}=, ignoring assignment: {}",
                c.lvalue,
                c.rvalue
            );
            return Ok(false);
        }
    };
    if n > i32::MAX as u32 {
        conf_log!(
            c,
            LOG_WARNING,
            "The number of SR-IOV virtual functions is too large. It must be equal to or smaller than 2147483647. \
             Ignoring assignment: {n}"
        );
        return Ok(false);
    }
    *num_vfs = Some(n);
    Ok(true)
}
