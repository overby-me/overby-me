//! `netdev/macsec.c`

use sd_basic::conf_log_errno_field;
use sd_basic::ether_addr_util::{ether_addr_is_null, parse_ether_addr};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full, warn_file_is_world_accessible};
use sd_basic::hexdecoct::unhexmem;
use sd_basic::memory_util::Erased;
use sd_basic::parse_helpers::{PathSimplifyWarnFlags, path_simplify_and_warn};
use sd_basic::parse_util::{parse_ip_port, parse_tristate, safe_atou};
use sd_netlink::linux::{
    ARPHRD_ETHER, MACSEC_CMD_ADD_RXSA, MACSEC_CMD_ADD_RXSC, MACSEC_CMD_ADD_TXSA, MACSEC_KEYID_LEN,
};
use sd_netlink::netlink_types_genl::{
    MACSEC_ATTR_IFINDEX, MACSEC_ATTR_RXSC_CONFIG, MACSEC_ATTR_SA_CONFIG, MACSEC_GENL_NAME,
    MACSEC_RXSC_ATTR_SCI, MACSEC_SA_ATTR_ACTIVE, MACSEC_SA_ATTR_AN, MACSEC_SA_ATTR_KEY,
    MACSEC_SA_ATTR_KEYID, MACSEC_SA_ATTR_PN,
};
use sd_netlink::netlink_types_rtnl::{
    IFLA_MACSEC_ENCODING_SA, IFLA_MACSEC_ENCRYPT, IFLA_MACSEC_PORT,
};

use super::{
    NetDevCreateType, NetDevData, NetDevVTable, manager_genl, netdev_call_async,
    netdev_enter_failed, netdev_is_managed,
};
use crate::prelude::*;

/// See the definition of MACSEC_NUM_AN in kernel's drivers/net/macsec.c.
const MACSEC_MAX_ASSOCIATION_NUMBER: usize = 4;
/// See DEFAULT_SAK_LEN in drivers/net/macsec.c.
const MACSEC_KEY_LEN: usize = 16;

/// Secure channel identifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct MacsecSci {
    pub mac: EtherAddr,
    pub port: u16,
}

impl MacsecSci {
    /// Its bytes in memory are what goes on the wire.
    fn as_uint64(self) -> u64 {
        let [m0, m1, m2, m3, m4, m5] = self.mac;
        let [p0, p1] = self.port.to_be_bytes();
        u64::from_ne_bytes([m0, m1, m2, m3, m4, m5, p0, p1])
    }
}

#[derive(Default)]
pub struct SecurityAssociation {
    pub association_number: u8,
    pub packet_number: u32,
    pub key_id: [u8; MACSEC_KEYID_LEN],
    pub key: Option<Erased>,
    pub key_file: Option<String>,
    pub activate: Option<bool>,
    pub use_for_encoding: Option<bool>,
}

/// Of a [MACsecTransmitAssociation], [MACsecReceiveAssociation] or [MACsecReceiveChannel] section.
#[derive(Default)]
pub struct MacsecSection {
    /// Something in it could not be parsed, so that it is not used.
    invalid: bool,
    /// Not of transmit associations.
    sci: MacsecSci,
    /// Not of channels.
    sa: SecurityAssociation,
}

type MacsecSections = IndexMap<ConfigSection, MacsecSection>;

#[derive(Default)]
pub struct Macsec {
    pub port: u16,
    pub encrypt: Option<bool>,
    pub encoding_an: u8,

    pub receive_channels_by_section: MacsecSections,
    pub transmit_associations_by_section: MacsecSections,
    pub receive_associations_by_section: MacsecSections,

    /// What the sections above become once they are verified.
    pub receive_channels: IndexMap<MacsecSci, Vec<SecurityAssociation>>,
    pub transmit_associations: Vec<SecurityAssociation>,
}

pub(super) fn netdev_macsec_create_message(
    m: &Manager,
    netdev: &NetDev,
    command: u8,
) -> Result<(EventNetlink<Manager>, Message)> {
    let genl = manager_genl(m)?;
    let mut message = genl.genl_message_new(MACSEC_GENL_NAME, command)?;
    message.append_u32(MACSEC_ATTR_IFINDEX, netdev.ifindex.get() as u32)?;
    Ok((genl, message))
}

pub(super) fn netdev_macsec_fill_message_sci(sci: MacsecSci, message: &mut Message) -> Result {
    message.open_container(MACSEC_ATTR_RXSC_CONFIG)?;
    message.append_u64(MACSEC_RXSC_ATTR_SCI, sci.as_uint64())?;
    message.close_container()
}

pub(super) fn netdev_macsec_fill_message_sa(
    a: &SecurityAssociation,
    message: &mut Message,
) -> Result {
    message.open_container(MACSEC_ATTR_SA_CONFIG)?;
    message.append_u8(MACSEC_SA_ATTR_AN, a.association_number)?;
    if a.packet_number > 0 {
        message.append_u32(MACSEC_SA_ATTR_PN, a.packet_number)?;
    }
    if let Some(key) = &a.key {
        message.append_data(MACSEC_SA_ATTR_KEYID, &a.key_id)?;
        message.append_data(MACSEC_SA_ATTR_KEY, key)?;
    }
    if let Some(activate) = a.activate {
        message.append_u8(MACSEC_SA_ATTR_ACTIVE, activate.into())?;
    }
    message.close_container()
}

/// Sends a request about a channel, an association, or an association of a channel.
fn netdev_macsec_configure_one(
    m: &mut Manager,
    netdev: &Rc<NetDev>,
    command: u8,
    (sci, sa): (Option<MacsecSci>, Option<&SecurityAssociation>),
    what: &str,
    handler: impl Fn(&mut Manager, &mut Message, &Rc<NetDev>) + 'static,
) -> Result {
    if !netdev_is_managed(m, netdev) {
        // Already detached, due to e.g. reloading .netdev files.
        return Ok(());
    }
    let (genl, mut message) = netdev_macsec_create_message(m, netdev, command)
        .map_err(|e| log_link_error_errno!(netdev, e, "Failed to create netlink message"))?;
    sa.map_or(Ok(()), |sa| netdev_macsec_fill_message_sa(sa, &mut message))
        .and_then(|()| {
            sci.map_or(Ok(()), |sci| {
                netdev_macsec_fill_message_sci(sci, &mut message)
            })
        })
        .map_err(|e| log_link_error_errno!(netdev, e, "Failed to fill netlink message"))?;
    netdev_call_async(&genl, &mut message, netdev, handler)
        .map_err(|e| log_link_error_errno!(netdev, e, "Failed to configure {what}"))
}

fn macsec_receive_association_handler(
    _m: &mut Manager,
    message: &mut Message,
    netdev: &Rc<NetDev>,
) {
    match message.errno() {
        Ok(()) => {}
        Err(Errno::EEXIST) => {
            log_link_info!(
                netdev,
                "MACsec receive secure association exists, using it without changing parameters"
            );
        }
        Err(e) => {
            log_link_warning_errno!(netdev, e, "Failed to add receive secure association");
            netdev_enter_failed(netdev);
            return;
        }
    }
    log_link_debug!(netdev, "Receive secure association is configured");
}

fn macsec_receive_channel_handler(
    m: &mut Manager,
    message: &mut Message,
    netdev: &Rc<NetDev>,
    sci: MacsecSci,
) {
    match message.errno() {
        Ok(()) => {}
        Err(Errno::EEXIST) => {
            log_link_debug!(
                netdev,
                "MACsec receive channel exists, using it without changing parameters"
            );
        }
        Err(e) => {
            log_link_warning_errno!(netdev, e, "Failed to add receive secure channel");
            netdev_enter_failed(netdev);
            return;
        }
    }
    log_link_debug!(netdev, "Receive channel is configured");

    let associations = netdev
        .macsec()
        .ok()
        .and_then(|s| s.receive_channels.get(&sci));
    for a in associations.into_iter().flatten() {
        if let Err(e) = netdev_macsec_configure_one(
            m,
            netdev,
            MACSEC_CMD_ADD_RXSA,
            (Some(sci), Some(a)),
            "receive secure association",
            macsec_receive_association_handler,
        ) {
            log_link_warning_errno!(
                netdev,
                e,
                "Failed to configure receive security association"
            );
            netdev_enter_failed(netdev);
            return;
        }
    }
}

fn macsec_transmit_association_handler(
    _m: &mut Manager,
    message: &mut Message,
    netdev: &Rc<NetDev>,
) {
    match message.errno() {
        Ok(()) => {}
        Err(Errno::EEXIST) => {
            log_link_info!(
                netdev,
                "MACsec transmit secure association exists, using it without changing parameters"
            );
        }
        Err(e) => {
            log_link_warning_errno!(netdev, e, "Failed to add transmit secure association");
            netdev_enter_failed(netdev);
            return;
        }
    }
    log_link_debug!(netdev, "Transmit secure association is configured");
}

fn netdev_macsec_configure(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    let s = netdev.macsec()?;
    for a in &s.transmit_associations {
        netdev_macsec_configure_one(
            m,
            netdev,
            MACSEC_CMD_ADD_TXSA,
            (None, Some(a)),
            "transmit secure association",
            macsec_transmit_association_handler,
        )?;
    }
    for sci in s.receive_channels.keys().copied() {
        netdev_macsec_configure_one(
            m,
            netdev,
            MACSEC_CMD_ADD_RXSC,
            (Some(sci), None),
            "receive channel",
            move |m, message, netdev| macsec_receive_channel_handler(m, message, netdev, sci),
        )?;
    }
    Ok(())
}

fn netdev_macsec_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let v = netdev.macsec()?;
    if let Some(encrypt) = v.encrypt {
        message.append_u8(IFLA_MACSEC_ENCRYPT, encrypt.into())?;
    }
    message.append_u8(IFLA_MACSEC_ENCODING_SA, v.encoding_an)?;

    // The port cannot be updated, and the kernel refuses the whole request if it is set for an existing interface.
    if netdev.ifindex.get() <= 0 && v.port > 0 {
        message.append_u16(IFLA_MACSEC_PORT, v.port.to_be())?;
    }
    Ok(())
}

/// Parses a setting of a section that there can be several of. If `parse` returns `false`, which it explained then, the whole
/// section is not used.
fn parse_in_section(
    c: &ParseContext<'_>,
    s: &mut Macsec,
    parse: impl FnOnce(&ParseContext<'_>, &mut MacsecSection) -> bool,
) -> Result<bool> {
    let sections = match c.section {
        Some("MACsecReceiveChannel") => &mut s.receive_channels_by_section,
        Some("MACsecTransmitAssociation") => &mut s.transmit_associations_by_section,
        _ => &mut s.receive_associations_by_section,
    };
    let section = sections
        .entry(ConfigSection::new(c.filename, c.section_line))
        .or_default();
    if !parse(c, section) {
        section.invalid = true;
    }
    Ok(false)
}

/// Port to make up the secure channel identifier. `None` if it is invalid.
fn parse_port(c: &ParseContext<'_>) -> Option<u16> {
    let rvalue = c.rvalue;
    parse_ip_port(rvalue)
        .map_err(|e| {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse port '{rvalue}' for secure channel identifier. Ignoring assignment"
            )
        })
        .ok()
}

pub fn config_parse_macsec_port(c: &ParseContext<'_>, s: &mut Macsec) -> Result<bool> {
    if c.section == Some("MACsec") {
        s.port = parse_port(c).unwrap_or(s.port);
        return Ok(false);
    }
    parse_in_section(c, s, |c, section| {
        parse_port(c).map(|port| section.sci.port = port).is_some()
    })
}

pub fn config_parse_macsec_hw_address(c: &ParseContext<'_>, s: &mut Macsec) -> Result<bool> {
    parse_in_section(c, s, |c, section| {
        let mac = match parse_ether_addr(c.rvalue) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse MAC address for secure channel identifier. Ignoring assignment: {}",
                    c.rvalue
                );
                return false;
            }
        };
        section.sci.mac = mac;
        true
    })
}

pub fn config_parse_macsec_packet_number(c: &ParseContext<'_>, s: &mut Macsec) -> Result<bool> {
    parse_in_section(c, s, |c, section| {
        let val = match safe_atou(c.rvalue) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse packet number. Ignoring assignment: {}",
                    c.rvalue
                );
                return false;
            }
        };
        if c.section == Some("MACsecTransmitAssociation") && val == 0 {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid packet number. Ignoring assignment: {}",
                c.rvalue
            );
            return false;
        }
        section.sa.packet_number = val;
        true
    })
}

pub fn config_parse_macsec_key(c: &ParseContext<'_>, s: &mut Macsec) -> Result<bool> {
    let _ = warn_file_is_world_accessible(c.filename, None);
    parse_in_section(c, s, |c, section| {
        let key = match unhexmem(c.rvalue) {
            Ok(key) => Erased::from(key),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse key. Ignoring assignment"
                );
                return false;
            }
        };
        if key.len() != MACSEC_KEY_LEN {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid key length ({}). Ignoring assignment",
                key.len()
            );
            return false;
        }
        section.sa.key = Some(key);
        true
    })
}

pub fn config_parse_macsec_key_file(c: &ParseContext<'_>, s: &mut Macsec) -> Result<bool> {
    parse_in_section(c, s, |c, section| {
        if c.rvalue.is_empty() {
            section.sa.key_file = None;
            return false;
        }
        let flags =
            PathSimplifyWarnFlags::CHECK_ABSOLUTE | PathSimplifyWarnFlags::CHECK_NON_API_VFS;
        let Ok(path) = path_simplify_and_warn(c.rvalue, flags, c, c.lvalue) else {
            return false;
        };
        section.sa.key_file = Some(path);
        true
    })
}

pub fn config_parse_macsec_key_id(c: &ParseContext<'_>, s: &mut Macsec) -> Result<bool> {
    parse_in_section(c, s, |c, section| {
        let rvalue = c.rvalue;
        let p = match unhexmem(rvalue) {
            Ok(p) => p,
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse KeyId={rvalue}, ignoring assignment"
                );
                return false;
            }
        };
        let mut key_id = [0; MACSEC_KEYID_LEN];
        let Some(start) = key_id.get_mut(..p.len()) else {
            conf_log!(
                c,
                LOG_WARNING,
                "Specified KeyId= is larger then the allowed maximum ({} > {MACSEC_KEYID_LEN}), ignoring: {rvalue}",
                p.len()
            );
            return false;
        };
        start.copy_from_slice(&p);
        section.sa.key_id = key_id;
        true
    })
}

pub fn config_parse_macsec_sa_activate(c: &ParseContext<'_>, s: &mut Macsec) -> Result<bool> {
    parse_in_section(c, s, |c, section| {
        let activate = match parse_tristate(c.rvalue) {
            Ok(v) => v,
            Err(e) => {
                let kind = if c.section == Some("MACsecTransmitAssociation") {
                    "transmit"
                } else {
                    "receive"
                };
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse activation mode of {kind} security association. Ignoring assignment: {}",
                    c.rvalue
                );
                return false;
            }
        };
        section.sa.activate = activate;
        true
    })
}

pub fn config_parse_macsec_use_for_encoding(c: &ParseContext<'_>, s: &mut Macsec) -> Result<bool> {
    parse_in_section(c, s, |c, section| {
        let use_for_encoding = match parse_tristate(c.rvalue) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse {}= setting. Ignoring assignment: {}",
                    c.lvalue,
                    c.rvalue
                );
                return false;
            }
        };
        section.sa.use_for_encoding = use_for_encoding;
        if use_for_encoding == Some(true) {
            section.sa.activate = Some(true);
        }
        true
    })
}

fn macsec_read_key_file(ifname: &Rc<str>, sa: &mut SecurityAssociation) -> Result {
    let Some(key_file) = &sa.key_file else {
        return Ok(());
    };
    let flags = ReadFullFileFlags::SECURE
        | ReadFullFileFlags::UNHEX
        | ReadFullFileFlags::WARN_WORLD_READABLE
        | ReadFullFileFlags::CONNECT_SOCKET
        | ReadFullFileFlags::FAIL_WHEN_LARGER;
    let key = read_full_file_full(
        nix::fcntl::AT_FDCWD,
        key_file,
        None,
        Some(MACSEC_KEY_LEN),
        flags,
        None,
    )
    .map(Erased::from)
    .map_err(|e| {
        log_link_error_errno!(ifname, e, "Failed to read key from '{key_file}', ignoring")
    })?;
    if key.len() != MACSEC_KEY_LEN {
        return Err(log_netdev_synthetic!(
            ifname,
            LOG_ERR,
            Errno::EINVAL,
            "Invalid key length ({} bytes), ignoring.",
            key.len()
        ));
    }
    sa.key = Some(key);
    Ok(())
}

/// Logs why a section is not used, and evaluates to the error.
macro_rules! ignore_section {
    ($ifname:expr, $section:expr, $name:literal, $error:expr, $what:literal) => {
        log_netdev_synthetic!(
            $ifname,
            LOG_ERR,
            $error,
            concat!(
                "{}: ",
                $what,
                " Ignoring [",
                $name,
                "] section from line {}"
            ),
            $section.filename,
            $section.line
        )
    };
}

fn macsec_receive_channel_verify(
    ifname: &Rc<str>,
    section: &ConfigSection,
    c: &MacsecSection,
    receive_channels: &mut IndexMap<MacsecSci, Vec<SecurityAssociation>>,
) -> Result {
    macro_rules! ignore {
        ($error:expr, $what:literal) => {
            Err(ignore_section!(
                ifname,
                section,
                "MACsecReceiveChannel",
                $error,
                $what
            ))
        };
    }
    if c.invalid {
        return Err(Errno::EINVAL);
    }
    if ether_addr_is_null(&c.sci.mac) {
        return ignore!(
            Errno::EINVAL,
            "MACsec receive channel without MAC address configured."
        );
    }
    if c.sci.port == 0 {
        return ignore!(
            Errno::EINVAL,
            "MACsec receive channel without port configured."
        );
    }
    if receive_channels.contains_key(&c.sci) {
        return ignore!(
            Errno::EEXIST,
            "Multiple [MACsecReceiveChannel] sections have same SCI,"
        );
    }
    receive_channels.insert(c.sci, Vec::new());
    Ok(())
}

fn macsec_transmit_association_verify(
    ifname: &Rc<str>,
    section: &ConfigSection,
    t: &mut MacsecSection,
) -> Result {
    macro_rules! ignore {
        ($what:literal) => {
            Err(ignore_section!(
                ifname,
                section,
                "MACsecTransmitAssociation",
                Errno::EINVAL,
                $what
            ))
        };
    }
    if t.invalid {
        return Err(Errno::EINVAL);
    }
    if t.sa.packet_number == 0 {
        return ignore!("MACsec transmit secure association without PacketNumber= configured.");
    }
    macsec_read_key_file(ifname, &mut t.sa)?;
    if t.sa.key.is_none() {
        return ignore!("MACsec transmit secure association without key configured.");
    }
    Ok(())
}

fn macsec_receive_association_verify(
    ifname: &Rc<str>,
    section: &ConfigSection,
    mut a: MacsecSection,
    receive_channels: &mut IndexMap<MacsecSci, Vec<SecurityAssociation>>,
) -> Result {
    macro_rules! ignore {
        ($error:expr, $what:literal) => {
            Err(ignore_section!(
                ifname,
                section,
                "MACsecReceiveAssociation",
                $error,
                $what
            ))
        };
    }
    if a.invalid {
        return Err(Errno::EINVAL);
    }
    macsec_read_key_file(ifname, &mut a.sa)?;
    if a.sa.key.is_none() {
        return ignore!(
            Errno::EINVAL,
            "MACsec receive secure association without key configured."
        );
    }
    if ether_addr_is_null(&a.sci.mac) {
        return ignore!(
            Errno::EINVAL,
            "MACsec receive secure association without MAC address configured."
        );
    }
    if a.sci.port == 0 {
        return ignore!(
            Errno::EINVAL,
            "MACsec receive secure association without port configured."
        );
    }

    // The channel does not need a section of its own.
    let rxsa = receive_channels.entry(a.sci).or_default();
    if rxsa.len() >= MACSEC_MAX_ASSOCIATION_NUMBER {
        return ignore!(
            Errno::ERANGE,
            "Too many [MACsecReceiveAssociation] sections for the same receive channel,"
        );
    }
    a.sa.association_number = rxsa.len() as u8;
    rxsa.push(a.sa);
    Ok(())
}

fn netdev_macsec_verify(_m: &Manager, netdev: &mut NetDev, _filename: &str) -> Result {
    let ifname = &netdev.ifname;
    let v = netdev.data.macsec_mut()?;

    for (section, c) in std::mem::take(&mut v.receive_channels_by_section) {
        let _ = macsec_receive_channel_verify(ifname, &section, &c, &mut v.receive_channels);
    }

    let mut use_for_encoding = false;
    for (section, mut a) in std::mem::take(&mut v.transmit_associations_by_section) {
        if macsec_transmit_association_verify(ifname, &section, &mut a).is_err() {
            continue;
        }
        let an = v.transmit_associations.len();
        if an >= MACSEC_MAX_ASSOCIATION_NUMBER {
            ignore_section!(
                ifname,
                section,
                "MACsecTransmitAssociation",
                (),
                "Too many [MACsecTransmitAssociation] sections configured."
            );
            continue;
        }
        a.sa.association_number = an as u8;

        if a.sa.use_for_encoding == Some(true) {
            if use_for_encoding {
                log_link_warning!(
                    ifname,
                    "{}: Multiple security associations are set to be used for transmit channel.Disabling \
                     UseForEncoding= in [MACsecTransmitAssociation] section from line {}",
                    section.filename,
                    section.line
                );
                a.sa.use_for_encoding = Some(false);
            } else {
                v.encoding_an = a.sa.association_number;
                use_for_encoding = true;
            }
        }
        v.transmit_associations.push(a.sa);
    }

    for (section, a) in std::mem::take(&mut v.receive_associations_by_section) {
        let _ = macsec_receive_association_verify(ifname, &section, a, &mut v.receive_channels);
    }
    Ok(())
}

pub static MACSEC_VTABLE: NetDevVTable = NetDevVTable {
    sections: &[
        "Match",
        "NetDev",
        "MACsec",
        "MACsecReceiveChannel",
        "MACsecTransmitAssociation",
        "MACsecReceiveAssociation",
    ],
    init: |_| NetDevData::Macsec(Macsec::default()),
    fill_message_create: Some(netdev_macsec_fill_message_create),
    post_create: Some(netdev_macsec_configure),
    create_type: NetDevCreateType::Stacked,
    config_verify: Some(netdev_macsec_verify),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    ..NetDevVTable::DEFAULT
};
