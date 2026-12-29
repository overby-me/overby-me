// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/net/link-config.c`: .link files, and what they say about an interface.

use std::ops::Range;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::OnceLock;

use sd_basic::condition::{
    Condition, ConditionType, condition_test_list_net, condition_type_to_string,
};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::conf_parser::*;
use sd_basic::constants::conf_paths;
use sd_basic::cpu_set_util::{
    CpuSet, config_parse_cpu_set, cpu_set_add, cpu_set_add_all, cpu_set_realloc,
    cpu_set_to_mask_string,
};
use sd_basic::creds_util::read_credential;
use sd_basic::dirent_util::read_entries;
use sd_basic::env_util::strv_env_replace;
use sd_basic::escape::xescape;
use sd_basic::ether_addr_util::{
    HwAddrData, INFINIBAND_ALEN, hw_addr_is_valid, hw_addr_to_string, parse_ether_addr,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{
    ReadFullFileFlags, WriteStringFileFlags, read_full_file_full, warn_file_is_world_accessible,
    write_string_file,
};
use sd_basic::log::LOG_WARNING;
use sd_basic::memory_util::Erased;
use sd_basic::numa_util::{numa_get_node_from_cpu, numa_node_get_cpus};
use sd_basic::parse_util::safe_atou;
use sd_basic::path_util::{
    path_equal, path_extract_filename, path_is_absolute, path_is_safe, path_startswith,
};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool};
use sd_basic::random_util::random_bytes;
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid, ifname_valid_full};
use sd_basic::specifier::{specifier_printf, system_and_tmp_specifier_table};
use sd_basic::stat_util::null_or_empty_path;
use sd_basic::string_util::enable_disable;
use sd_basic::strv::strv_contains;
use sd_basic::time::{USEC_INFINITY, Usec};
use sd_basic::utf8::ascii_is_valid;
use sd_basic::{
    Errno, Result, conf_log, conf_log_errno, conf_log_errno_field, log_debug, log_debug_errno,
    log_error_errno, log_info, log_warning, log_warning_errno, string_table,
};
use sd_device::{Device, DeviceAction, device_property_can_set, log_device_debug_errno};
use sd_net_shared::arphrd_util::arphrd_to_hw_addr_len;
use sd_net_shared::ethtool_util::*;
use sd_net_shared::net_condition::*;
use sd_net_shared::netif_naming_scheme::{
    NamePolicy, NamingSchemeFlags, alternative_names_policy_from_string, naming_scheme_has,
};
use sd_net_shared::netif_sriov::*;
use sd_net_shared::netif_util::{net_get_unique_predictable_data, net_verify_hardware_address};
use sd_net_shared::{
    log_link_debug, log_link_debug_errno, log_link_error_errno, log_link_error_errno_field,
    log_link_info, log_link_warning, log_link_warning_errno,
};
use sd_netlink::netlink_types_rtnl::RTM_SETLINK;
use sd_netlink::netlink_util::{LinkProperties, rtnl_get_link_info_full, rtnl_set_link_properties};
use sd_netlink::{Message, Netlink};

use crate::udev_builtin::{udev_builtin_add_property, udev_builtin_import_property};
use crate::udev_def::{EventMode, udev_property_assignment_is_valid, udev_property_name_is_valid};
use crate::udev_event::UdevEvent;

/// `NET_NAME_*` and `NET_ADDR_*` of linux/netdevice.h
const NET_NAME_ENUM: u32 = 1;
const NET_NAME_PREDICTABLE: u32 = 2;
const NET_NAME_USER: u32 = 3;
const NET_NAME_RENAMED: u32 = 4;
const NET_ADDR_PERM: u32 = 0;
const NET_ADDR_RANDOM: u32 = 1;
const NET_ADDR_STOLEN: u32 = 2;
const NET_ADDR_SET: u32 = 3;

/// The size of an alias, including a NUL.
const IFALIASZ: usize = 256;

string_table! {
    pub enum MacAddressPolicy {
        Persistent = "persistent",
        Random = "random",
        None = "none",
    }
}

string_table! {
    pub enum IrqAffinityPolicy {
        Single = "single",
        Spread = "spread",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IrqAffinityNuma {
    #[default]
    Unset,
    /// The node of the device.
    Local,
    Node(u32),
}

/// One .link file with its drop-ins.
#[derive(Debug)]
pub struct LinkConfig {
    pub filename: String,
    pub dropins: Vec<String>,

    pub match_: NetMatch,
    pub conditions: Vec<Condition>,

    pub description: Option<String>,

    // Properties for udev
    pub properties: Vec<String>,
    pub import_properties: Vec<String>,
    pub unset_properties: Vec<String>,

    // By rtnetlink
    pub hw_addr: Option<HwAddrData>,
    pub mac_address_policy: MacAddressPolicy,
    pub name_policy: Vec<NamePolicy>,
    pub alternative_names_policy: Vec<NamePolicy>,
    pub name: Option<String>,
    pub alternative_names: Vec<String>,
    pub alias: Option<String>,
    pub txqueues: u32,
    pub rxqueues: u32,
    pub txqueuelen: Option<u32>,
    pub mtu: u32,
    pub gso_max_segments: u32,
    pub gso_max_size: u64,

    // By ethtool
    pub link_settings: LinkSettings,
    pub wol: Option<u32>,
    pub wol_password_file: Option<String>,
    pub wol_password: Option<Erased>,
    pub features: NetDevFeatures,
    pub channels: NetdevChannels,
    pub ring: NetdevRingParam,
    pub rx_flow_control: Option<bool>,
    pub tx_flow_control: Option<bool>,
    pub autoneg_flow_control: Option<bool>,
    pub coalesce: NetdevCoalesceParam,
    pub eee_enabled: Option<bool>,
    pub eee_tx_lpi_enabled: Option<bool>,
    pub eee_tx_lpi_timer_usec: Usec,
    pub eee_advertise: Advertise,

    // By sysfs and procfs
    pub rps_cpu_mask: CpuSet,
    pub irq_affinity_policy: Option<IrqAffinityPolicy>,
    pub irq_affinity_cpus: CpuSet,
    pub irq_affinity_numa: IrqAffinityNuma,
    pub sr_iov_num_vfs: Option<u32>,
    pub sr_iov_by_section: SrIovBySection,
}

impl LinkConfig {
    fn new(filename: &str) -> Self {
        Self {
            filename: filename.into(),
            dropins: Vec::new(),
            match_: NetMatch::default(),
            conditions: Vec::new(),
            description: None,
            properties: Vec::new(),
            import_properties: Vec::new(),
            unset_properties: Vec::new(),
            hw_addr: None,
            mac_address_policy: MacAddressPolicy::None,
            name_policy: Vec::new(),
            alternative_names_policy: Vec::new(),
            name: None,
            alternative_names: Vec::new(),
            alias: None,
            txqueues: 0,
            rxqueues: 0,
            txqueuelen: None,
            mtu: 0,
            gso_max_segments: 0,
            gso_max_size: 0,
            link_settings: LinkSettings::default(),
            wol: None,
            wol_password_file: None,
            wol_password: None,
            features: [None; NetDevFeature::COUNT],
            channels: NetdevChannels::default(),
            ring: NetdevRingParam::default(),
            rx_flow_control: None,
            tx_flow_control: None,
            autoneg_flow_control: None,
            coalesce: NetdevCoalesceParam::default(),
            eee_enabled: None,
            eee_tx_lpi_enabled: None,
            eee_tx_lpi_timer_usec: USEC_INFINITY,
            eee_advertise: Advertise::default(),
            rps_cpu_mask: CpuSet::default(),
            irq_affinity_policy: None,
            irq_affinity_cpus: CpuSet::default(),
            irq_affinity_numa: IrqAffinityNuma::Unset,
            sr_iov_num_vfs: None,
            sr_iov_by_section: SrIovBySection::new(),
        }
    }
}

/// All .link files, and a socket for ethtool.
#[derive(Default)]
pub struct LinkConfigContext {
    /// The first one that matches is used.
    configs: Vec<Rc<LinkConfig>>,
    ethtool_fd: Option<OwnedFd>,
    stats_by_path: StatsByPath,
}

/// An interface that is being set up.
#[derive(Debug)]
pub struct Link {
    pub dev: Device,
    pub ifname: String,
    pub ifindex: i32,
    pub action: DeviceAction,

    // From rtnetlink
    pub kind: Option<String>,
    pub driver: Option<String>,
    pub iftype: u16,
    pub flags: u32,
    pub hw_addr: HwAddrData,
    pub permanent_hw_addr: HwAddrData,
    pub name_assign_type: u32,
    pub addr_assign_type: u32,

    /// What it shall be called, or is called already.
    pub new_name: Option<String>,
}

fn network_dirs() -> Vec<String> {
    conf_paths("systemd/network")
}

/// Passwords have the same form as MAC addresses.
fn link_parse_wol_password(config: &mut LinkConfig, s: &[u8]) -> Result {
    let s = std::str::from_utf8(s).ok().ok_or(Errno::EINVAL)?;
    config.wol_password = Some(Erased::from(parse_ether_addr(s)?.to_vec()));
    Ok(())
}

fn link_read_wol_password_from_file(config: &mut LinkConfig) -> Result {
    let Some(file) = &config.wol_password_file else {
        return Ok(());
    };
    let flags = ReadFullFileFlags::SECURE
        | ReadFullFileFlags::WARN_WORLD_READABLE
        | ReadFullFileFlags::CONNECT_SOCKET;
    let password = Erased::from(read_full_file_full(
        AT_FDCWD, file, None, None, flags, None,
    )?);
    link_parse_wol_password(config, &password)
}

/// If a password is needed and there is none, not even one that could not be read.
fn link_read_wol_password_from_cred(config: &mut LinkConfig) -> Result {
    let needs_password = config.wol.is_some_and(|wol| wol & WAKE_MAGICSECURE != 0);
    if !needs_password || config.wol_password.is_some() || config.wol_password_file.is_some() {
        return Ok(());
    }
    let base = path_extract_filename(&config.filename)?;
    let password = match read_credential(&format!("{base}.wol.password")) {
        Err(Errno::ENOENT) => read_credential("wol.password"),
        r => r,
    };
    link_parse_wol_password(config, &Erased::from(password?))
}

fn link_adjust_wol_options(config: &mut LinkConfig) {
    if let Err(e) = link_read_wol_password_from_file(config) {
        let file = config.wol_password_file.as_deref().unwrap_or_default();
        log_warning_errno!(e, "Failed to read WakeOnLan password from {file}, ignoring");
    }
    if let Err(e) = link_read_wol_password_from_cred(config) {
        log_warning_errno!(
            e,
            "Failed to read WakeOnLan password from credential, ignoring"
        );
    }
    // Without options ethtool_set_wol() adds this one to what is enabled already.
    if let Some(wol) = config
        .wol
        .as_mut()
        .filter(|_| config.wol_password.is_some())
    {
        *wol |= WAKE_MAGICSECURE;
    }
}

/// Puts the file in front of those that were loaded before, if there is something in it that applies to this system.
pub fn link_load_one(ctx: &mut LinkConfigContext, filename: &str) -> Result {
    let empty = null_or_empty_path(filename)
        .map_err(|e| log_warning_errno!(e, "Failed to check if \"{filename}\" is empty"))?;
    if empty {
        log_debug!("Skipping empty file: {filename}");
        return Ok(());
    }

    let mut config = LinkConfig::new(filename);
    let file_basename = path_extract_filename(filename)
        .map_err(|e| log_error_errno!(e, "Failed to extract file name of '{filename}'"))?;

    let dirs = network_dirs();
    let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    let files = config_parse_many_full(
        &[filename.into()],
        &dirs,
        &format!("{file_basename}.d"),
        None,
        None,
        Some(&["Match", "Link", "SR-IOV", "EnergyEfficientEthernet"]),
        &config_item_perf_lookup(link_config_lookup),
        ConfigParseFlags::WARN,
        &mut config,
    )?;
    config.dropins = files.dropin_files;
    // What was there before stays.
    let known = std::mem::replace(&mut ctx.stats_by_path, files.stats_by_path);
    ctx.stats_by_path.extend(known);

    if net_match_is_empty(&config.match_) && config.conditions.is_empty() {
        log_warning!(
            "{filename}: No valid settings found in the [Match] section, ignoring file. \
             To match all interfaces, add OriginalName=* in the [Match] section."
        );
        return Ok(());
    }
    if !condition_test_list_net(&mut config.conditions, &[], condition_type_to_string, None) {
        log_debug!("{filename}: Conditions do not match the system environment, skipping.");
        return Ok(());
    }
    if config.mac_address_policy != MacAddressPolicy::None && config.hw_addr.is_some() {
        log_warning!(
            "{filename}: MACAddress= in [Link] section will be ignored when MACAddressPolicy= \
             is set to \"persistent\" or \"random\"."
        );
    }

    link_adjust_wol_options(&mut config);
    sr_iov_drop_invalid_sections(config.sr_iov_num_vfs, &mut config.sr_iov_by_section);

    log_debug!("Parsed configuration file \"{filename}\"");
    ctx.configs.insert(0, Rc::new(config));
    Ok(())
}

pub fn link_config_load(ctx: &mut LinkConfigContext) -> Result {
    ctx.configs.clear();
    ctx.stats_by_path.clear();

    let files = conf_files_list_strv(Some(".link"), None, ConfFilesFlags::WARN, &network_dirs())
        .map_err(|e| log_error_errno!(e, "failed to enumerate link files"))?;
    for f in files.iter().rev() {
        // Errors were logged, and the other files are independent of this one.
        let _ = link_load_one(ctx, f);
    }
    Ok(())
}

pub fn link_config_should_reload(ctx: &LinkConfigContext) -> bool {
    let dirs = network_dirs();
    let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    match config_get_stats_by_path(".link", None, ConfFilesFlags::empty(), &dirs, true) {
        Err(e) => {
            log_warning_errno!(e, "Failed to get stats of .link files, ignoring");
            true
        }
        Ok(stats_by_path) => !stats_by_path_equal(&ctx.stats_by_path, &stats_by_path),
    }
}

/// Collects what is known about the interface that the event is for. `ENODEV` if it is gone already.
pub fn link_new(ctx: &mut LinkConfigContext, event: &mut UdevEvent) -> Result<Link> {
    let dev = event.dev.clone();
    let mut link = Link {
        ifname: dev.ifname()?,
        ifindex: dev.ifindex()?,
        action: dev.action()?,
        dev,
        kind: None,
        driver: None,
        iftype: 0,
        flags: 0,
        hw_addr: HwAddrData::default(),
        permanent_hw_addr: HwAddrData::default(),
        name_assign_type: 0,
        addr_assign_type: 0,
        new_name: None,
    };

    let assign_type = |attribute: &str| match link.dev.sysattr_unsigned(attribute) {
        Ok(t) => {
            log_link_debug!(link, "Device has {attribute} attribute: {t}");
            t
        }
        Err(e) => {
            log_link_debug_errno!(link, e, "Failed to get \"{attribute}\" attribute, ignoring");
            0
        }
    };
    (link.name_assign_type, link.addr_assign_type) = (
        assign_type("name_assign_type"),
        assign_type("addr_assign_type"),
    );

    let info = rtnl_get_link_info_full(&mut event.rtnl, link.ifindex)?;
    link.iftype = info.iftype;
    link.flags = info.flags;
    link.kind = info.kind;
    link.hw_addr = info.hw_addr;
    link.permanent_hw_addr = info.permanent_hw_addr;
    if !link.hw_addr.bytes().is_empty() && link.permanent_hw_addr.bytes().is_empty() {
        match ethtool_get_permanent_hw_addr(&mut ctx.ethtool_fd, &link.ifname) {
            Ok(a) => link.permanent_hw_addr = a,
            Err(e) => {
                log_link_debug_errno!(
                    link,
                    e,
                    "Failed to get permanent hardware address, ignoring"
                );
            }
        }
    }

    match link.dev.property_value("ID_NET_DRIVER") {
        Ok(driver) => link.driver = Some(driver),
        Err(Errno::ENOENT) => {}
        Err(e) => {
            log_link_debug_errno!(link, e, "Failed to get driver, ignoring");
        }
    }
    Ok(link)
}

/// The first file that matches the interface.
pub fn link_get_config(ctx: &LinkConfigContext, link: &Link) -> Option<Rc<LinkConfig>> {
    if link.flags & libc::IFF_LOOPBACK as u32 != 0 {
        return None;
    }
    let target = NetMatchTarget {
        device: Some(&link.dev),
        hw_addr: Some(&link.hw_addr),
        permanent_hw_addr: Some(&link.permanent_hw_addr),
        driver: link.driver.as_deref(),
        iftype: link.iftype,
        kind: link.kind.as_deref(),
        ifname: Some(&link.ifname),
        ..Default::default()
    };
    let config = ctx
        .configs
        .iter()
        .find(|config| net_match_config(&config.match_, &target))?;

    let ifname = &config.match_.ifname;
    if !ifname.is_empty() && !strv_contains(ifname, "*") && link.name_assign_type == NET_NAME_ENUM {
        log_link_warning!(
            link,
            "Config file {} is applied to device based on potentially unpredictable interface name.",
            config.filename
        );
    } else {
        log_link_debug!(link, "Config file {} is applied", config.filename);
    }
    Some(Rc::clone(config))
}

/// Whether the system may be changed. Otherwise says that `what` is skipped.
fn check_event_mode(link: &Link, event: &UdevEvent, what: &str) -> bool {
    if event.event_mode != EventMode::UdevWorker {
        log_link_debug!(
            link,
            "Running in test mode, skipping application of {what}."
        );
        return false;
    }
    true
}

fn link_apply_ethtool_settings(
    ethtool_fd: &mut Option<OwnedFd>,
    config: &LinkConfig,
    link: &Link,
    event: &UdevEvent,
) {
    if !check_event_mode(link, event, "ethtool settings") {
        return;
    }
    let name = &link.ifname;

    let s = &config.link_settings;
    if let Err(e) = ethtool_set_link_settings(ethtool_fd, name, s) {
        // They are set at once, so it could be any of them.
        if let Some(b) = s.autonegotiation {
            log_link_warning_errno!(
                link,
                e,
                "Could not {} auto negotiation, ignoring",
                enable_disable(b)
            );
        }
        if s.advertise != Advertise::default() {
            log_link_warning_errno!(link, e, "Could not set advertise mode, ignoring");
        }
        if s.speed > 0 {
            let speed = s.speed.div_ceil(1_000_000);
            log_link_warning_errno!(link, e, "Could not set speed to {speed}Mbps, ignoring");
        }
        if let Some(duplex) = s.duplex {
            log_link_warning_errno!(link, e, "Could not set duplex to {duplex}, ignoring");
        }
        if let Some(port) = s.port {
            log_link_warning_errno!(link, e, "Could not set port to '{port}', ignoring");
        }
        if s.mdi != Mdi::Invalid {
            log_link_warning_errno!(link, e, "Could not set MDI-X to '{}', ignoring", s.mdi);
        }
    }

    let password = config.wol_password.as_deref();
    if let Err(e) = ethtool_set_wol(ethtool_fd, name, config.wol, password) {
        let to = config
            .wol
            .map(|wol| format!(" to {}", wol_options_to_string(wol)))
            .unwrap_or_default();
        log_link_warning_errno!(link, e, "Could not set WakeOnLan{to}, ignoring");
    }

    let warn = |r: Result, what: &str| {
        if let Err(e) = r {
            log_link_warning_errno!(link, e, "Could not set {what}, ignoring");
        }
    };
    warn(
        ethtool_set_features(ethtool_fd, name, &config.features),
        "offload features",
    );
    warn(
        ethtool_set_channels(ethtool_fd, name, &config.channels),
        "channels",
    );
    warn(
        ethtool_set_nic_buffer_size(ethtool_fd, name, &config.ring),
        "ring buffer",
    );
    let (rx, tx, autoneg) = (
        config.rx_flow_control,
        config.tx_flow_control,
        config.autoneg_flow_control,
    );
    warn(
        ethtool_set_flow_control(ethtool_fd, name, rx, tx, autoneg),
        "flow control",
    );
    warn(
        ethtool_set_nic_coalesce_settings(ethtool_fd, name, &config.coalesce),
        "coalesce settings",
    );
    let r = ethtool_set_eee_settings(
        ethtool_fd,
        name,
        config.eee_enabled,
        config.eee_tx_lpi_enabled,
        Some(config.eee_tx_lpi_timer_usec).filter(|t| *t != USEC_INFINITY),
        config.eee_advertise[0],
    );
    warn(r, "energy efficient ethernet settings");
}

/// The bytes of the address that are not fixed.
fn variable_part(iftype: u16) -> Range<usize> {
    let len = arphrd_to_hw_addr_len(iftype);
    if iftype == libc::ARPHRD_INFINIBAND {
        INFINIBAND_ALEN - 8..len
    } else {
        0..len
    }
}

/// An address according to the policy, nothing if the one that is there will do.
fn link_make_up_hw_addr(config: &LinkConfig, link: &Link) -> Result<HwAddrData> {
    let policy = config.mac_address_policy;
    if !matches!(link.iftype, libc::ARPHRD_ETHER | libc::ARPHRD_INFINIBAND) {
        return Ok(HwAddrData::default());
    }
    match link.addr_assign_type {
        NET_ADDR_RANDOM | NET_ADDR_PERM => {}
        t => {
            match t {
                NET_ADDR_SET => {
                    log_link_debug!(link, "MAC address on the device already set by userspace.")
                }
                NET_ADDR_STOLEN => {
                    log_link_debug!(
                        link,
                        "MAC address on the device already set based on another device."
                    );
                }
                _ => log_link_warning!(link, "Unknown addr_assign_type {t}, ignoring"),
            }
            return Ok(HwAddrData::default());
        }
    }
    if (policy == MacAddressPolicy::Random) == (link.addr_assign_type == NET_ADDR_RANDOM) {
        log_link_debug!(
            link,
            "MAC address on the device already matches policy \"{policy}\"."
        );
        return Ok(HwAddrData::default());
    }

    let mut bytes = vec![0; arphrd_to_hw_addr_len(link.iftype)];
    let variable = variable_part(link.iftype);
    if policy == MacAddressPolicy::Random {
        // Other systems may be booting up at the same time, and must not get the same.
        loop {
            random_bytes(&mut bytes[variable.clone()]);
            let hw_addr = HwAddrData::new(&bytes)?;
            if hw_addr_is_valid(&hw_addr, link.iftype) {
                return Ok(hw_addr);
            }
        }
    }

    let use_sysname = naming_scheme_has(NamingSchemeFlags::STABLE_VIRTUAL_MACS);
    let result = net_get_unique_predictable_data(&link.dev, use_sysname)
        .map_err(|e| log_link_warning_errno!(link, e, "Could not generate persistent MAC address"))?
        .to_ne_bytes();
    let len = variable.len();
    bytes[variable].copy_from_slice(&result[..len]);
    let hw_addr = HwAddrData::new(&bytes)?;
    if !hw_addr_is_valid(&hw_addr, link.iftype) {
        log_link_warning!(link, "Could not generate valid persistent MAC address.");
        return Err(Errno::EINVAL);
    }
    Ok(hw_addr)
}

/// Nothing if the address shall not be changed.
fn link_generate_new_hw_addr(config: &LinkConfig, link: &Link) -> Result<HwAddrData> {
    let is_static = config.mac_address_policy == MacAddressPolicy::None;
    let mut hw_addr = if link.hw_addr.bytes().is_empty() {
        HwAddrData::default()
    } else if is_static {
        log_link_debug!(link, "Using static MAC address.");
        config.hw_addr.clone().unwrap_or_default()
    } else {
        link_make_up_hw_addr(config, link)?
    };

    let is_static = is_static && !link.hw_addr.bytes().is_empty();
    net_verify_hardware_address(
        &link.ifname,
        is_static,
        link.iftype,
        &link.hw_addr,
        &mut hw_addr,
    )?;
    if hw_addr == link.hw_addr {
        return Ok(HwAddrData::default());
    }
    if !hw_addr.bytes().is_empty() {
        let kind = match config.mac_address_policy {
            MacAddressPolicy::None => "static",
            policy => policy.as_str(),
        };
        log_link_debug!(
            link,
            "Applying {kind} MAC address: {}",
            hw_addr_to_string(&hw_addr)
        );
    }
    Ok(hw_addr)
}

fn link_apply_rtnl_settings(config: &LinkConfig, link: &Link, event: &mut UdevEvent) {
    if !check_event_mode(link, event, "rtnl settings") {
        return;
    }
    let properties = LinkProperties {
        alias: config.alias.as_deref(),
        // Without a new address the other settings are applied nevertheless.
        hw_addr: link_generate_new_hw_addr(config, link).unwrap_or_default(),
        txqueues: config.txqueues,
        rxqueues: config.rxqueues,
        txqueuelen: config.txqueuelen,
        mtu: config.mtu,
        gso_max_size: config.gso_max_size as u32,
        gso_max_segments: config.gso_max_segments,
    };
    if let Err(e) = rtnl_set_link_properties(&mut event.rtnl, link.ifindex, &properties) {
        log_link_warning_errno!(
            link,
            e,
            "Could not set Alias=, MACAddress=/MACAddressPolicy=, TransmitQueues=, ReceiveQueues=, \
             TransmitQueueLength=, MTUBytes=, GenericSegmentOffloadMaxBytes= or \
             GenericSegmentOffloadMaxSegments=, ignoring"
        );
    }
}

fn enable_name_policy() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let enable = proc_cmdline_get_bool("net.ifnames", ProcCmdlineFlags::empty())
            .unwrap_or_else(|e| {
                log_warning_errno!(
                    e,
                    "Failed to parse net.ifnames= kernel command line option, ignoring"
                );
                None
            })
            .unwrap_or(true);
        if !enable {
            log_info!("Network interface NamePolicy= disabled on kernel command line.");
        }
        enable
    })
}

/// The name that net_id or the hardware database found.
fn name_by_policy(link: &Link, policy: NamePolicy) -> Option<String> {
    let property = match policy {
        NamePolicy::Kernel | NamePolicy::Keep => return None,
        NamePolicy::Database => "ID_NET_NAME_FROM_DATABASE",
        NamePolicy::Onboard => "ID_NET_NAME_ONBOARD",
        NamePolicy::Slot => "ID_NET_NAME_SLOT",
        NamePolicy::Path => "ID_NET_NAME_PATH",
        NamePolicy::Mac => "ID_NET_NAME_MAC",
    };
    link.dev.property_value(property).ok()
}

/// Nothing if it shall not be renamed.
fn link_choose_new_name(config: &LinkConfig, link: &Link) -> Option<String> {
    if link.action != DeviceAction::Add {
        log_link_debug!(
            link,
            "Not applying Name= and NamePolicy= on '{}' uevent.",
            link.action
        );
        return None;
    }
    let named_by_user = matches!(link.name_assign_type, NET_NAME_USER | NET_NAME_RENAMED);
    if named_by_user && !naming_scheme_has(NamingSchemeFlags::ALLOW_RERENAMES) {
        log_link_debug!(
            link,
            "Device already has a name given by userspace, not renaming."
        );
        return None;
    }

    let policies = if enable_name_policy() {
        &config.name_policy[..]
    } else {
        &[]
    };
    for policy in policies {
        match policy {
            NamePolicy::Kernel if link.name_assign_type == NET_NAME_PREDICTABLE => {
                log_link_debug!(link, "Policy *{policy}*: keeping predictable kernel name");
                return None;
            }
            NamePolicy::Keep if named_by_user => {
                log_link_debug!(link, "Policy *{policy}*: keeping existing userspace name");
                return None;
            }
            _ => {}
        }
        if let Some(name) = name_by_policy(link, *policy).filter(|n| ifname_valid(n)) {
            log_link_debug!(link, "Policy *{policy}* yields \"{name}\".");
            return Some(name);
        }
    }

    if let Some(name) = &config.name {
        log_link_debug!(
            link,
            "Policies didn't yield a name, using specified Name={name}."
        );
        return Some(name.clone());
    }
    log_link_debug!(
        link,
        "Policies didn't yield a name and Name= is not given, not renaming."
    );
    None
}

fn link_generate_new_name(config: &LinkConfig, link: &mut Link) -> Result {
    let new_name = match link_choose_new_name(config, link) {
        Some(name) => name,
        None if naming_scheme_has(NamingSchemeFlags::USE_INTERFACE_PROPERTY) => link.ifname.clone(),
        None => link.dev.sysname()?,
    };
    link.new_name = Some(new_name);
    Ok(())
}

fn link_generate_alternative_names(config: &LinkConfig, link: &Link, event: &mut UdevEvent) {
    if link.action != DeviceAction::Add {
        log_link_debug!(
            link,
            "Not applying AlternativeNames= and AlternativeNamesPolicy= on '{}' uevent.",
            link.action
        );
        return;
    }
    let by_policy = config
        .alternative_names_policy
        .iter()
        .filter_map(|p| name_by_policy(link, *p))
        .filter(|n| ifname_valid_full(n, IfnameValidFlags::ALTERNATIVE));
    event.altnames = config
        .alternative_names
        .iter()
        .cloned()
        .chain(by_policy)
        .collect();
}

fn sr_iov_configure(
    link: &Link,
    rtnl: &mut Option<Netlink>,
    sr_iov: &SrIov,
    attr: SrIovAttribute,
) -> Result {
    if !sr_iov_has_config(sr_iov, attr) {
        return Ok(());
    }
    let rtnl = match rtnl {
        Some(rtnl) => rtnl,
        None => rtnl.insert(Netlink::open()?),
    };
    let mut req = Message::new_link(rtnl, RTM_SETLINK, link.ifindex)?;
    sr_iov_set_netlink_message(sr_iov, attr, &mut req)?;
    rtnl.call(&mut req, 0).map(drop)
}

fn link_apply_sr_iov_config(config: &LinkConfig, link: &Link, event: &mut UdevEvent) {
    if !check_event_mode(link, event, "SR-IOV settings") {
        return;
    }
    if let Err(e) = sr_iov_set_num_vfs(&link.dev, config.sr_iov_num_vfs, &config.sr_iov_by_section)
    {
        log_link_warning_errno!(
            link,
            e,
            "Failed to set the number of SR-IOV virtual functions, ignoring"
        );
    }
    if config.sr_iov_by_section.is_empty() {
        return;
    }

    let n = match sr_iov_get_num_vfs(&link.dev) {
        Err(e) => {
            log_link_warning_errno!(
                link,
                e,
                "Failed to get the number of SR-IOV virtual functions, ignoring all [SR-IOV] sections"
            );
            return;
        }
        Ok(0) => {
            log_link_warning!(
                link,
                "No SR-IOV virtual functions exist, ignoring all [SR-IOV] sections."
            );
            return;
        }
        Ok(n) => n,
    };
    for sr_iov in config.sr_iov_by_section.values() {
        // Sections without a number were dropped.
        let Some(vf) = sr_iov.vf else { continue };
        if vf >= n {
            log_link_warning!(
                link,
                "SR-IOV virtual function {vf} does not exist, ignoring [SR-IOV] section for the virtual function."
            );
            continue;
        }
        for attr in SrIovAttribute::ALL {
            if let Err(e) = sr_iov_configure(link, &mut event.rtnl, sr_iov, *attr) {
                log_link_warning_errno!(
                    link,
                    e,
                    "Failed to set up {attr} for SR-IOV virtual function {vf}, ignoring"
                );
            }
        }
    }
}

/// `ENOENT` if the system or the device does not care about NUMA.
fn link_get_device_numa_node(link: &Link) -> Result<u32> {
    u32::try_from(link.dev.sysattr_int("device/numa_node")?)
        .ok()
        .ok_or(Errno::ENOENT)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CpuTopology {
    cpu: u32,
    package_id: u32,
    /// Those that share the L3 cache have the same.
    die_id: usize,
    core_id: u32,
    /// Whether this is the first of the hyperthreads of a core.
    is_first_thread: bool,
}

/// Groups the CPUs by L3 cache, in order of the first CPU: interrupts should be on CPUs that do not share one. The
/// physical dies that the kernel knows are no help, as AMD EPYC and Intel with Sub-NUMA Clustering have several L3
/// caches on one of them.
fn assign_sequential_die_ids(cpus: &mut [CpuTopology]) -> Result {
    let mut l3_groups = Vec::new();
    cpus.sort_unstable_by_key(|c| c.cpu);
    for cpu in cpus {
        let cpu_node =
            Device::new_from_syspath(&format!("/sys/devices/system/cpu/cpu{}", cpu.cpu))?;
        let Ok(l3_list) = cpu_node.sysattr_value("cache/index3/shared_cpu_list") else {
            cpu.die_id = cpu.package_id as usize;
            continue;
        };
        cpu.die_id = l3_groups
            .iter()
            .position(|g| *g == l3_list)
            .unwrap_or(l3_groups.len());
        if cpu.die_id == l3_groups.len() {
            l3_groups.push(l3_list);
        }
    }
    Ok(())
}

fn cpu_topology_get_first_thread(cpu_node: &Device) -> Result<u32> {
    let content = cpu_node.sysattr_value("topology/thread_siblings_list")?;
    safe_atou(content.split([',', '-']).next().unwrap_or_default())
}

/// The CPUs that are online, sorted by L3 cache, core and number.
fn discover_cpu_topology() -> Result<Vec<CpuTopology>> {
    let parent_node = Device::new_from_syspath("/sys/devices/system/cpu")?;
    let mut cpus = Vec::new();
    for (name, cpu_node) in parent_node.children().unwrap_or_default() {
        let Some(n) = name.strip_prefix("cpu") else {
            continue;
        };
        let cpu = match safe_atou(n) {
            Ok(cpu) => cpu,
            Err(e) => {
                log_debug_errno!(e, "Failed to convert {n} to unsigned, skipping");
                continue;
            }
        };
        // CPU 0 may not have the attribute, as it cannot be taken offline.
        match cpu_node.sysattr_unsigned("online") {
            Ok(0) => continue,
            Ok(_) | Err(Errno::ENOENT) => {}
            Err(_) => continue,
        }
        let topo_path = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
        if let Err(e) = nix::unistd::access(topo_path.as_str(), nix::unistd::AccessFlags::F_OK) {
            log_debug_errno!(e, "Failed to access {topo_path}, ignoring");
            continue;
        }
        if let Err(e) = numa_get_node_from_cpu(cpu as usize) {
            log_debug_errno!(
                e,
                "Failed to get NUMA node for CPU {cpu}, assuming NUMA node 0"
            );
        }

        cpus.push(CpuTopology {
            cpu,
            package_id: cpu_node
                .sysattr_unsigned("topology/physical_package_id")
                .unwrap_or_else(|e| {
                    log_device_debug_errno!(
                        &cpu_node,
                        e,
                        "Failed to get physical_package_id, assuming package ID 0"
                    );
                    0
                }),
            die_id: 0,
            core_id: cpu_node
                .sysattr_unsigned("topology/core_id")
                .unwrap_or_else(|e| {
                    log_device_debug_errno!(
                        &cpu_node,
                        e,
                        "Failed to get core_id, assuming core ID {cpu}"
                    );
                    cpu
                }),
            is_first_thread: cpu_topology_get_first_thread(&cpu_node)
                .map_or(true, |first| first == cpu),
        });
    }
    if cpus.is_empty() {
        return Err(Errno::ENOENT);
    }
    assign_sequential_die_ids(&mut cpus)?;
    cpus.sort_unstable_by_key(|c| (c.die_id, c.core_id, c.cpu));
    Ok(cpus)
}

/// Reorders the elements so that any number of them, from the first on, are about evenly spread over the original
/// range: `[0,1,2,3,4,5,6,7]` becomes `[0,4,2,6,1,5,3,7]`.
fn equidist_permute<T: Copy>(items: &[T]) -> Vec<T> {
    if items.len() <= 1 {
        return items.to_vec();
    }
    let (left, right) = items.split_at(items.len().div_ceil(2));
    let (left, right) = (equidist_permute(left), equidist_permute(right));
    let mut right = right.into_iter();
    left.into_iter()
        .flat_map(|l| [Some(l), right.next()])
        .flatten()
        .collect()
}

/// Chooses a CPU for every interrupt. Each gets a physical core of its own as long as there are enough of them, as far
/// away from those of the others as possible. After that they are reused: two interrupts on the same thread have the
/// advantage of a warm cache, unlike on two threads of a core.
fn select_spread_cpus(topology: &[CpuTopology], n_irqs: usize) -> Result<Vec<u32>> {
    let mut dies: Vec<(usize, Vec<u32>)> = Vec::new();
    for t in topology.iter().filter(|t| t.is_first_thread) {
        match dies.iter_mut().find(|d| d.0 == t.die_id) {
            Some(die) => die.1.push(t.cpu),
            None => dies.push((t.die_id, vec![t.cpu])),
        }
    }
    if dies.is_empty() {
        return Err(Errno::ENOENT);
    }

    // One from each die in turn.
    let dies: Vec<Vec<u32>> = dies.iter().map(|d| equidist_permute(&d.1)).collect();
    let order = equidist_permute(&(0..dies.len()).collect::<Vec<_>>());
    let rounds = dies.iter().map(Vec::len).max().unwrap_or(0);
    let cpus: Vec<u32> = (0..rounds)
        .flat_map(|i| {
            order
                .iter()
                .filter_map(|d| dies[*d].get(i).copied())
                .collect::<Vec<_>>()
        })
        .collect();
    Ok(cpus.into_iter().cycle().take(n_irqs).collect())
}

/// `1,00000000` is CPU 32.
fn cpu_mask(cpu: u32) -> String {
    format!(
        "{:x}{}",
        1u32 << (cpu % 32),
        ",00000000".repeat(cpu as usize / 32)
    )
}

fn set_irq_affinity(link: &Link, irq: u32, cpu: u32) {
    let path = format!("/proc/irq/{irq}/smp_affinity");
    match write_string_file(&path, &cpu_mask(cpu), WriteStringFileFlags::DISABLE_BUFFER) {
        Ok(()) => log_link_debug!(link, "Set IRQ {irq} affinity to CPU {cpu}."),
        Err(e) => {
            log_link_warning_errno!(link, e, "Failed to set IRQ {irq} affinity to CPU {cpu}");
        }
    }
}

/// In no particular order. None if the device does not have such interrupts.
fn link_get_msi_irqs(link: &Link) -> Result<Option<Vec<u32>>> {
    let mut dir = match link.dev.opendir(Some("device/msi_irqs")) {
        Err(e @ Errno::ENOENT) => {
            log_link_debug_errno!(
                link,
                e,
                "No MSI IRQs found, skipping IRQ affinity configuration"
            );
            return Ok(None);
        }
        r => r.map_err(|e| log_link_error_errno!(link, e, "Failed to open device/msi_irqs"))?,
    };
    let entries = read_entries(&mut dir)
        .map_err(|e| log_link_error_errno!(link, e, "Failed to read directory device/msi_irqs"))?;
    let irqs = entries.iter().map(|entry| {
        let name = entry.name().unwrap_or_default();
        safe_atou(name).inspect_err(|e| {
            log_link_error_errno_field!(link, e, "Failed to convert parse IRQ number: {name}");
        })
    });
    irqs.collect::<Result<_>>().map(Some)
}

fn link_apply_irq_affinity_spread(link: &Link, allowed_cpus: Option<&CpuSet>) -> Result {
    let Some(mut irqs) = link_get_msi_irqs(link)? else {
        return Ok(());
    };
    if irqs.is_empty() {
        log_link_debug!(link, "No IRQs found, skipping spread.");
        return Ok(());
    }
    irqs.sort_unstable();

    let mut topology = discover_cpu_topology()
        .map_err(|e| log_link_error_errno!(link, e, "Failed to discover CPU topology"))?;
    if let Some(allowed_cpus) = allowed_cpus {
        let topology_count = topology.len();
        topology.retain(|t| allowed_cpus.contains(t.cpu as usize));
        if topology.is_empty() {
            log_link_warning!(
                link,
                "IRQAffinity= filter excludes all CPUs, skipping spread."
            );
            return Ok(());
        }
        log_link_debug!(
            link,
            "Filtered to {} CPUs (from {topology_count}) based on IRQAffinity=.",
            topology.len()
        );
    }

    log_link_debug!(
        link,
        "Spreading {} IRQs across {} CPUs.",
        irqs.len(),
        topology.len()
    );
    let spread_cpus = select_spread_cpus(&topology, irqs.len())
        .map_err(|e| log_link_error_errno!(link, e, "Failed to select spread CPUs"))?;
    for (irq, cpu) in irqs.iter().zip(spread_cpus) {
        set_irq_affinity(link, *irq, cpu);
    }
    log_link_info!(
        link,
        "Applied IRQ affinity policy 'spread' across {} CPUs for {} IRQs.",
        topology.len().min(irqs.len()),
        irqs.len()
    );
    Ok(())
}

fn link_apply_irq_affinity_single(link: &Link, allowed_cpus: Option<&CpuSet>) -> Result {
    let target_cpu = match allowed_cpus.map(|c| c.iter().next()) {
        None => 0,
        Some(Some(cpu)) => cpu as u32,
        Some(None) => {
            log_link_warning!(
                link,
                "IRQAffinity= filter excludes all CPUs, skipping single."
            );
            return Ok(());
        }
    };
    let Some(irqs) = link_get_msi_irqs(link)? else {
        return Ok(());
    };
    for irq in irqs {
        set_irq_affinity(link, irq, target_cpu);
    }
    log_link_info!(
        link,
        "Applied IRQ affinity policy 'single' (pinning to CPU {target_cpu})."
    );
    Ok(())
}

/// What IRQAffinity= and IRQAffinityNUMA= permit, the inner None if that is all CPUs. The outer one if nothing can be
/// done.
fn link_get_irq_affinity_cpus(config: &LinkConfig, link: &Link) -> Result<Option<Option<CpuSet>>> {
    let affinity = Some(&config.irq_affinity_cpus).filter(|c| c.is_set());
    let numa_node = match config.irq_affinity_numa {
        IrqAffinityNuma::Unset => return Ok(Some(affinity.cloned())),
        IrqAffinityNuma::Node(n) => n,
        IrqAffinityNuma::Local => match link_get_device_numa_node(link) {
            Ok(n) => {
                log_link_debug!(link, "Device is on NUMA node {n}.");
                n
            }
            Err(e) => {
                log_link_warning_errno!(
                    link,
                    e,
                    "Failed to determine local NUMA node for device, skipping IRQ affinity configuration"
                );
                return Ok(None);
            }
        },
    };
    let numa_cpus = match numa_node_get_cpus(numa_node as usize) {
        Ok(c) => c,
        Err(e) => {
            log_link_warning_errno!(
                link,
                e,
                "Failed to get CPUs for NUMA node {numa_node}, skipping IRQ affinity configuration"
            );
            return Ok(None);
        }
    };

    let Some(affinity) = affinity else {
        log_link_debug!(link, "Using CPUs from NUMA node {numa_node}.");
        return Ok(Some(Some(numa_cpus).filter(CpuSet::is_set)));
    };
    let mut effective_cpus = CpuSet::default();
    for cpu in numa_cpus.iter().filter(|cpu| affinity.contains(*cpu)) {
        cpu_set_add(&mut effective_cpus, cpu)?;
    }
    if !effective_cpus.is_set() {
        log_link_warning!(
            link,
            "IRQAffinity= and IRQAffinityNUMA= intersection is empty, skipping IRQ affinity configuration."
        );
        return Ok(None);
    }
    log_link_debug!(
        link,
        "Using intersection of IRQAffinity= and NUMA node {numa_node} CPUs."
    );
    Ok(Some(Some(effective_cpus)))
}

fn link_apply_irq_affinity(config: &LinkConfig, link: &Link, event: &UdevEvent) -> Result {
    if !check_event_mode(link, event, "IRQ affinity settings") {
        return Ok(());
    }
    let Some(policy) = config.irq_affinity_policy else {
        return Ok(());
    };
    let Some(allowed_cpus) = link_get_irq_affinity_cpus(config, link)? else {
        return Ok(());
    };
    match policy {
        IrqAffinityPolicy::Single => link_apply_irq_affinity_single(link, allowed_cpus.as_ref()),
        IrqAffinityPolicy::Spread => link_apply_irq_affinity_spread(link, allowed_cpus.as_ref()),
    }
}

/// For receive packet steering. All queues get the same mask.
fn link_apply_rps_cpu_mask(config: &LinkConfig, link: &Link, event: &UdevEvent) {
    if !check_event_mode(link, event, "RPS setting") || !config.rps_cpu_mask.is_set() {
        return;
    }
    let mask_str = cpu_set_to_mask_string(&config.rps_cpu_mask);
    log_link_debug!(link, "Applying RPS CPU mask: {mask_str}");

    let is_rps_cpus = |attr: &str| {
        path_startswith(attr, "queues/")
            .and_then(|c| c.strip_prefix("rx-"))
            .and_then(|c| c.find('/').map(|i| &c[i..]))
            .is_some_and(|c| path_equal(c, "/rps_cpus"))
    };
    for attr in link.dev.sysattrs().iter().filter(|a| is_rps_cpus(a)) {
        if let Err(e) = link.dev.set_sysattr_value(attr, Some(&mask_str)) {
            log_link_warning_errno!(link, e, "Failed to write {attr} sysfs attribute, ignoring");
        }
    }
}

fn link_apply_udev_properties(config: &LinkConfig, link: &Link, event: &UdevEvent) {
    for p in &config.import_properties {
        let _ = udev_builtin_import_property(event, p);
    }
    for (key, value) in config.properties.iter().filter_map(|p| p.split_once('=')) {
        let _ = udev_builtin_add_property(event, key, Some(value));
    }
    for p in &config.unset_properties {
        let _ = udev_builtin_add_property(event, p, None);
    }

    let dropins: Vec<_> = config.dropins.iter().map(|d| xescape(d, ":")).collect();
    let _ = udev_builtin_add_property(event, "ID_NET_LINK_FILE", Some(&config.filename));
    let _ = udev_builtin_add_property(event, "ID_NET_LINK_FILE_DROPINS", Some(&dropins.join(":")));
    if let Some(name) = &link.new_name {
        let _ = udev_builtin_add_property(event, "ID_NET_NAME", Some(name));
    }
}

/// Applies the settings, and tells the event about names and properties.
pub fn link_apply_config(
    ctx: &mut LinkConfigContext,
    config: &LinkConfig,
    link: &mut Link,
    event: &mut UdevEvent,
) -> Result {
    link_apply_ethtool_settings(&mut ctx.ethtool_fd, config, link, event);
    link_apply_rtnl_settings(config, link, event);
    link_generate_new_name(config, link)?;
    link_generate_alternative_names(config, link, event);
    link_apply_sr_iov_config(config, link, event);
    link_apply_rps_cpu_mask(config, link, event);
    link_apply_irq_affinity(config, link, event)?;
    link_apply_udev_properties(config, link, event);
    Ok(())
}

sd_basic::config_items! {
    fn link_config_lookup(s: &mut LinkConfig) {
        "Match.MACAddress": config_parse_hw_addrs => s.match_.hw_addr;
        "Match.PermanentMACAddress": config_parse_hw_addrs => s.match_.permanent_hw_addr;
        "Match.OriginalName": config_parse_match_ifnames => s.match_.ifname;
        "Match.Path": config_parse_match_strv => s.match_.path;
        "Match.Driver": config_parse_match_strv => s.match_.driver;
        "Match.Type": config_parse_match_strv => s.match_.iftype;
        "Match.Kind": config_parse_match_strv => s.match_.kind;
        "Match.Property": config_parse_match_property => s.match_.property;
        "Match.Host": |c, s| config_parse_net_condition(c, &mut s.conditions, ConditionType::Host);
        "Match.Virtualization":
            |c, s| config_parse_net_condition(c, &mut s.conditions, ConditionType::Virtualization);
        "Match.KernelCommandLine":
            |c, s| config_parse_net_condition(c, &mut s.conditions, ConditionType::KernelCommandLine);
        "Match.KernelVersion": |c, s| config_parse_net_condition(c, &mut s.conditions, ConditionType::Version);
        "Match.Version": |c, s| config_parse_net_condition(c, &mut s.conditions, ConditionType::Version);
        "Match.Credential": |c, s| config_parse_net_condition(c, &mut s.conditions, ConditionType::Credential);
        "Match.Architecture":
            |c, s| config_parse_net_condition(c, &mut s.conditions, ConditionType::Architecture);
        "Match.Firmware": |c, s| config_parse_net_condition(c, &mut s.conditions, ConditionType::Firmware);
        "Match.MachineTag": |c, s| config_parse_net_condition(c, &mut s.conditions, ConditionType::MachineTag);

        "Link.Description": config_parse_string => s.description;

        "Link.Property": config_parse_udev_property => s.properties;
        "Link.ImportProperty": config_parse_udev_property_name => s.import_properties;
        "Link.UnsetProperty": config_parse_udev_property_name => s.unset_properties;

        "Link.MACAddressPolicy": config_parse_mac_address_policy => s.mac_address_policy;
        "Link.MACAddress": config_parse_hw_addr => s.hw_addr;
        "Link.NamePolicy": config_parse_name_policy => s.name_policy;
        "Link.Name": config_parse_ifname => s.name;
        "Link.AlternativeName":
            config_parse_ifnames, IfnameValidFlags::ALTERNATIVE.bits() as i32 => s.alternative_names;
        "Link.AlternativeNamesPolicy":
            config_parse_alternative_names_policy => s.alternative_names_policy;
        "Link.Alias": config_parse_ifalias => s.alias;
        "Link.TransmitQueues": config_parse_rx_tx_queues => s.txqueues;
        "Link.ReceiveQueues": config_parse_rx_tx_queues => s.rxqueues;
        "Link.TransmitQueueLength": config_parse_txqueuelen => s.txqueuelen;
        "Link.MTUBytes": config_parse_mtu, libc::AF_UNSPEC => s.mtu;
        "Link.GenericSegmentOffloadMaxBytes": config_parse_iec_size => s.gso_max_size;
        "Link.GenericSegmentOffloadMaxSegments": config_parse_uint32 => s.gso_max_segments;

        "Link.BitsPerSecond": config_parse_si_uint64 => s.link_settings.speed;
        "Link.Duplex": config_parse_duplex => s.link_settings.duplex;
        "Link.AutoNegotiation": config_parse_tristate => s.link_settings.autonegotiation;
        "Link.Advertise": config_parse_advertise => s.link_settings.advertise;
        "Link.Port": config_parse_port => s.link_settings.port;
        "Link.MDI": config_parse_mdi => s.link_settings.mdi;

        "Link.WakeOnLan": config_parse_wol => s.wol;
        "Link.WakeOnLanPassword": config_parse_wol_password;

        "Link.ReceiveChecksumOffload":
            config_parse_tristate => s.features[NetDevFeature::Rxcsum as usize];
        "Link.TransmitChecksumOffload":
            config_parse_tristate => s.features[NetDevFeature::Txcsum as usize];
        "Link.ScatterGather": config_parse_tristate => s.features[NetDevFeature::Sg as usize];
        "Link.ScatterGatherFragmentList":
            config_parse_tristate => s.features[NetDevFeature::Fraglist as usize];
        "Link.GenericSegmentationOffload": config_parse_tristate => s.features[NetDevFeature::Gso as usize];
        "Link.TCPSegmentationOffload": config_parse_tristate => s.features[NetDevFeature::Tso as usize];
        "Link.TCPECNSegmentationOffload":
            config_parse_tristate => s.features[NetDevFeature::TsoEcn as usize];
        "Link.TCPMangleIdSegmentationOffload":
            config_parse_tristate => s.features[NetDevFeature::TsoMangleid as usize];
        "Link.TCP6SegmentationOffload": config_parse_tristate => s.features[NetDevFeature::Tso6 as usize];
        "Link.PartialGenericSegmentationOffload":
            config_parse_tristate => s.features[NetDevFeature::GsoPartial as usize];
        "Link.UDPSegmentationOffload": config_parse_warn_compat, Disabled::Legacy as i32;
        "Link.GenericReceiveOffload": config_parse_tristate => s.features[NetDevFeature::Gro as usize];
        "Link.GenericReceiveOffloadHardware":
            config_parse_tristate => s.features[NetDevFeature::GroHw as usize];
        "Link.GenericReceiveOffloadList":
            config_parse_tristate => s.features[NetDevFeature::GroFraglist as usize];
        "Link.GenericReceiveOffloadUDPForwarding":
            config_parse_tristate => s.features[NetDevFeature::GroUdpFwd as usize];
        "Link.LargeReceiveOffload": config_parse_tristate => s.features[NetDevFeature::Lro as usize];
        "Link.ReceiveVLANCTAGHardwareAcceleration":
            config_parse_tristate => s.features[NetDevFeature::HwVlanCtagRx as usize];
        "Link.TransmitVLANCTAGHardwareAcceleration":
            config_parse_tristate => s.features[NetDevFeature::HwVlanCtagTx as usize];
        "Link.ReceiveVLANCTAGFilter":
            config_parse_tristate => s.features[NetDevFeature::HwVlanCtagFilter as usize];
        "Link.TransmitVLANSTAGHardwareAcceleration":
            config_parse_tristate => s.features[NetDevFeature::HwVlanStagTx as usize];
        "Link.NTupleFilter": config_parse_tristate => s.features[NetDevFeature::Ntuple as usize];
        "Link.ReceiveFCS": config_parse_tristate => s.features[NetDevFeature::Rxfcs as usize];
        "Link.ReceiveAll": config_parse_tristate => s.features[NetDevFeature::Rxall as usize];

        "Link.RxChannels": config_parse_ring_buffer_or_channel => s.channels.rx;
        "Link.TxChannels": config_parse_ring_buffer_or_channel => s.channels.tx;
        "Link.OtherChannels": config_parse_ring_buffer_or_channel => s.channels.other;
        "Link.CombinedChannels": config_parse_ring_buffer_or_channel => s.channels.combined;

        "Link.RxBufferSize": config_parse_ring_buffer_or_channel => s.ring.rx;
        "Link.RxMiniBufferSize": config_parse_ring_buffer_or_channel => s.ring.rx_mini;
        "Link.RxJumboBufferSize": config_parse_ring_buffer_or_channel => s.ring.rx_jumbo;
        "Link.TxBufferSize": config_parse_ring_buffer_or_channel => s.ring.tx;

        "Link.RxFlowControl": config_parse_tristate => s.rx_flow_control;
        "Link.TxFlowControl": config_parse_tristate => s.tx_flow_control;
        "Link.AutoNegotiationFlowControl": config_parse_tristate => s.autoneg_flow_control;

        "Link.RxCoalesceSec": config_parse_coalesce_sec => s.coalesce.rx_coalesce_usecs;
        "Link.RxMaxCoalescedFrames": config_parse_coalesce_u32 => s.coalesce.rx_max_coalesced_frames;
        "Link.RxCoalesceIrqSec": config_parse_coalesce_sec => s.coalesce.rx_coalesce_usecs_irq;
        "Link.RxMaxCoalescedIrqFrames":
            config_parse_coalesce_u32 => s.coalesce.rx_max_coalesced_frames_irq;
        "Link.TxCoalesceSec": config_parse_coalesce_sec => s.coalesce.tx_coalesce_usecs;
        "Link.TxMaxCoalescedFrames": config_parse_coalesce_u32 => s.coalesce.tx_max_coalesced_frames;
        "Link.TxCoalesceIrqSec": config_parse_coalesce_sec => s.coalesce.tx_coalesce_usecs_irq;
        "Link.TxMaxCoalescedIrqFrames":
            config_parse_coalesce_u32 => s.coalesce.tx_max_coalesced_frames_irq;
        "Link.StatisticsBlockCoalesceSec":
            config_parse_coalesce_sec => s.coalesce.stats_block_coalesce_usecs;
        "Link.UseAdaptiveRxCoalesce": config_parse_tristate => s.coalesce.use_adaptive_rx_coalesce;
        "Link.UseAdaptiveTxCoalesce": config_parse_tristate => s.coalesce.use_adaptive_tx_coalesce;
        "Link.CoalescePacketRateLow": config_parse_coalesce_u32 => s.coalesce.pkt_rate_low;
        "Link.RxCoalesceLowSec": config_parse_coalesce_sec => s.coalesce.rx_coalesce_usecs_low;
        "Link.RxMaxCoalescedLowFrames":
            config_parse_coalesce_u32 => s.coalesce.rx_max_coalesced_frames_low;
        "Link.TxCoalesceLowSec": config_parse_coalesce_sec => s.coalesce.tx_coalesce_usecs_low;
        "Link.TxMaxCoalescedLowFrames":
            config_parse_coalesce_u32 => s.coalesce.tx_max_coalesced_frames_low;
        "Link.CoalescePacketRateHigh": config_parse_coalesce_u32 => s.coalesce.pkt_rate_high;
        "Link.RxCoalesceHighSec": config_parse_coalesce_sec => s.coalesce.rx_coalesce_usecs_high;
        "Link.RxMaxCoalescedHighFrames":
            config_parse_coalesce_u32 => s.coalesce.rx_max_coalesced_frames_high;
        "Link.TxCoalesceHighSec": config_parse_coalesce_sec => s.coalesce.tx_coalesce_usecs_high;
        "Link.TxMaxCoalescedHighFrames":
            config_parse_coalesce_u32 => s.coalesce.tx_max_coalesced_frames_high;
        "Link.CoalescePacketRateSampleIntervalSec":
            config_parse_coalesce_sec => s.coalesce.rate_sample_interval;

        "Link.ReceivePacketSteeringCPUMask": config_parse_rps_cpu_mask => s.rps_cpu_mask;

        "Link.IRQAffinityPolicy": config_parse_irq_affinity_policy => s.irq_affinity_policy;
        "Link.IRQAffinity":
            |c, s| Ok(config_parse_cpu_set(c, c.lvalue, c.rvalue, &mut s.irq_affinity_cpus));
        "Link.IRQAffinityNUMA": config_parse_irq_affinity_numa => s.irq_affinity_numa;

        "Link.SR-IOVVirtualFunctions": config_parse_sr_iov_num_vfs => s.sr_iov_num_vfs;
        "SR-IOV.VirtualFunction": config_parse_sr_iov_uint32 => s.sr_iov_by_section;
        "SR-IOV.VLANId": config_parse_sr_iov_uint32 => s.sr_iov_by_section;
        "SR-IOV.QualityOfService": config_parse_sr_iov_uint32 => s.sr_iov_by_section;
        "SR-IOV.VLANProtocol": config_parse_sr_iov_vlan_proto => s.sr_iov_by_section;
        "SR-IOV.MACSpoofCheck": config_parse_sr_iov_boolean => s.sr_iov_by_section;
        "SR-IOV.QueryReceiveSideScaling": config_parse_sr_iov_boolean => s.sr_iov_by_section;
        "SR-IOV.Trust": config_parse_sr_iov_boolean => s.sr_iov_by_section;
        "SR-IOV.LinkState": config_parse_sr_iov_link_state => s.sr_iov_by_section;
        "SR-IOV.MACAddress": config_parse_sr_iov_mac => s.sr_iov_by_section;

        "EnergyEfficientEthernet.Enable": config_parse_tristate => s.eee_enabled;
        "EnergyEfficientEthernet.TxLowPowerIdle": config_parse_tristate => s.eee_tx_lpi_enabled;
        "EnergyEfficientEthernet.TxLowPowerIdleSec": config_parse_sec => s.eee_tx_lpi_timer_usec;
        "EnergyEfficientEthernet.LinkMode": config_parse_advertise => s.eee_advertise;
    }
}

/// Splits the value into words, and calls `add` with each of them and what it is with specifiers resolved. An empty
/// value resets the list.
fn parse_property_words(
    c: &ParseContext<'_>,
    properties: &mut Vec<String>,
    mut add: impl FnMut(&mut Vec<String>, &str, String),
) -> Result<bool> {
    if c.rvalue.is_empty() {
        properties.clear();
        return Ok(true);
    }
    let table = system_and_tmp_specifier_table();
    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(
            &mut p,
            None,
            ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE,
        ) {
            Ok(Some(word)) => word,
            Ok(None) => return Ok(true),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Invalid syntax, ignoring assignment: {}",
                    c.rvalue
                );
                return Ok(false);
            }
        };
        match specifier_printf(&word, usize::MAX, &table, None, &()) {
            Ok(resolved) => add(properties, &word, resolved),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to resolve specifiers in {word}, ignoring assignment"
                );
            }
        }
    }
}

fn config_parse_udev_property(c: &ParseContext<'_>, properties: &mut Vec<String>) -> Result<bool> {
    parse_property_words(c, properties, |properties, word, resolved| {
        let key = resolved
            .split_once('=')
            .map(|p| p.0)
            .filter(|_| udev_property_assignment_is_valid(&resolved));
        let Some(key) = key else {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid udev property, ignoring assignment: {word}"
            );
            return;
        };
        if !device_property_can_set(key) {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid udev property name '{key}', ignoring assignment: {resolved}"
            );
            return;
        }
        // This cannot fail with an assignment.
        let _ = strv_env_replace(properties, &resolved);
    })
}

fn config_parse_udev_property_name(
    c: &ParseContext<'_>,
    properties: &mut Vec<String>,
) -> Result<bool> {
    parse_property_words(c, properties, |properties, _, resolved| {
        if udev_property_name_is_valid(&resolved) && device_property_can_set(&resolved) {
            properties.push(resolved);
        } else {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid udev property name, ignoring assignment: {resolved}"
            );
        }
    })
}

fn config_parse_ifalias(c: &ParseContext<'_>, s: &mut Option<String>) -> Result<bool> {
    if !ascii_is_valid(c.rvalue) {
        conf_log!(
            c,
            LOG_WARNING,
            "Interface alias is not ASCII clean, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    if c.rvalue.len() >= IFALIASZ {
        conf_log!(
            c,
            LOG_WARNING,
            "Interface alias is too long, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    *s = Some(c.rvalue).filter(|s| !s.is_empty()).map(Into::into);
    Ok(true)
}

/// A number that `accept` does not refuse, or `unset` for the empty string.
fn parse_number<T>(
    c: &ParseContext<'_>,
    v: &mut T,
    unset: T,
    accept: impl FnOnce(u32) -> Option<T>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *v = unset;
        return Ok(true);
    }
    let what = match safe_atou(c.rvalue).map(accept) {
        Ok(Some(k)) => {
            *v = k;
            return Ok(true);
        }
        Ok(None) => "Invalid",
        Err(_) => "Failed to parse",
    };
    conf_log!(
        c,
        LOG_WARNING,
        "{what} {}=, ignoring assignment: {}.",
        c.lvalue,
        c.rvalue
    );
    Ok(false)
}

fn config_parse_rx_tx_queues(c: &ParseContext<'_>, v: &mut u32) -> Result<bool> {
    parse_number(c, v, 0, |k| (1..=16384).contains(&k).then_some(k))
}

fn config_parse_txqueuelen(c: &ParseContext<'_>, v: &mut Option<u32>) -> Result<bool> {
    parse_number(c, v, None, |k| (k != u32::MAX).then_some(Some(k)))
}

/// The password, or the path of a file with it.
fn config_parse_wol_password(c: &ParseContext<'_>, config: &mut LinkConfig) -> Result<bool> {
    if c.rvalue.is_empty() {
        config.wol_password = None;
        config.wol_password_file = None;
        return Ok(true);
    }
    if path_is_absolute(c.rvalue) && path_is_safe(c.rvalue) {
        config.wol_password = None;
        config.wol_password_file = Some(c.rvalue.into());
        return Ok(true);
    }

    let _ = warn_file_is_world_accessible(c.filename, None);
    if let Err(e) = link_parse_wol_password(config, c.rvalue.as_bytes()) {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Failed to parse {}=, ignoring assignment: {}.",
            c.lvalue,
            c.rvalue
        );
        return Ok(false);
    }
    config.wol_password_file = None;
    Ok(true)
}

fn config_parse_rps_cpu_mask(c: &ParseContext<'_>, mask: &mut CpuSet) -> Result<bool> {
    let mut set = CpuSet::default();
    match c.rvalue {
        // Set, but to nothing.
        "disable" => cpu_set_realloc(&mut set, 1)?,
        "all" => {
            if let Err(e) = cpu_set_add_all(&mut set) {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to create CPU affinity mask representing \"all\" cpus, ignoring"
                );
                return Ok(false);
            }
        }
        _ => return Ok(config_parse_cpu_set(c, c.lvalue, c.rvalue, mask)),
    }
    *mask = set;
    Ok(true)
}

fn config_parse_mac_address_policy(
    c: &ParseContext<'_>,
    policy: &mut MacAddressPolicy,
) -> Result<bool> {
    config_parse_enum_with_default(
        c,
        policy,
        MacAddressPolicy::from_string,
        MacAddressPolicy::None,
    )
}

fn config_parse_name_policy(c: &ParseContext<'_>, policies: &mut Vec<NamePolicy>) -> Result<bool> {
    config_parse_enumv(c, policies, NamePolicy::from_string)
}

fn config_parse_alternative_names_policy(
    c: &ParseContext<'_>,
    policies: &mut Vec<NamePolicy>,
) -> Result<bool> {
    config_parse_enumv(c, policies, alternative_names_policy_from_string)
}

fn config_parse_irq_affinity_numa(
    c: &ParseContext<'_>,
    numa: &mut IrqAffinityNuma,
) -> Result<bool> {
    *numa = match c.rvalue {
        "" => IrqAffinityNuma::Unset,
        "local" => IrqAffinityNuma::Local,
        s => match safe_atou(s) {
            // Upstream uses the last two for what is unset and local here.
            Ok(n) if n < u32::MAX - 1 => IrqAffinityNuma::Node(n),
            Ok(n) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Invalid NUMA node number {n}, ignoring assignment: {}",
                    c.rvalue
                );
                return Ok(false);
            }
            Err(e) => return c.parse_error(e),
        },
    };
    Ok(true)
}

fn config_parse_irq_affinity_policy(
    c: &ParseContext<'_>,
    policy: &mut Option<IrqAffinityPolicy>,
) -> Result<bool> {
    config_parse_enum_with_default(
        c,
        policy,
        |s| IrqAffinityPolicy::from_string(s).map(Some),
        None,
    )
}

#[cfg(test)]
#[path = "tests/link_config.rs"]
mod tests;
