//! IPv6 link-local addresses, which the kernel generates, and how it does that.

use sd_basic::conf_parser::config_parse_enum;
use sd_basic::id128::{Id128, sd_id128_get_machine_app_specific};
use sd_basic::in_addr_util::{in_addr_to_string, in6_addr_is_link_local};
use sd_basic::siphash24::siphash24_string;
use sd_basic::socket_address::socket_ipv6_is_supported;
use sd_basic::string_table;
use sd_basic::sysctl_util::sysctl_write_ip_property;
use sd_netlink::linux::{ARPHRD_CAN, IFF_LOOPBACK};
use sd_netlink::netlink_types_rtnl::{IFLA_AF_SPEC, IFLA_INET6_ADDR_GEN_MODE};

use crate::networkd_util::AddressFamily;
use crate::prelude::*;

string_table! {
    /// In the order of the kernel's `IN6_ADDR_GEN_MODE_*`.
    pub enum Ipv6LinkLocalAddressGenMode {
        Eui64 = "eui64",
        None = "none",
        StablePrivacy = "stable-privacy",
        Random = "random",
    }
}

const STABLE_SECRET_APP_ID_1: Id128 = Id128::make("aa051d9443684507b973f1e8e4b73452");
const STABLE_SECRET_APP_ID_2: Id128 = Id128::make("52c440a09f2f4858a93af62925ba7a7d");

pub fn link_ipv6ll_enabled(link: &Link) -> bool {
    if !socket_ipv6_is_supported()
        || link.flags.get() & IFF_LOOPBACK != 0
        || link.iftype == ARPHRD_CAN
    {
        return false;
    }
    if matches!(
        link.kind.as_deref(),
        Some("vrf" | "wireguard" | "ipip" | "gre" | "sit" | "vti" | "nlmon")
    ) {
        return false;
    }
    link.network().is_some_and(|n| {
        n.bond.is_none()
            && n.link_local
                .is_some_and(|f| f.contains(AddressFamily::IPV6))
    })
}

pub fn network_has_static_ipv6ll_address(network: &Network) -> bool {
    network.addresses_by_section.values().any(|a| {
        matches!(a.in_addr, IpAddr::V6(v6) if in6_addr_is_link_local(v6))
            && a.in_addr_peer.get().is_none()
    })
}

/// Also true if there is an address of this kind in the .network file.
pub fn link_ipv6ll_enabled_harder(link: &Link) -> bool {
    link_ipv6ll_enabled(link)
        || link
            .network()
            .is_some_and(|n| network_has_static_ipv6ll_address(&n))
}

pub fn link_get_ipv6ll_addrgen_mode(link: &Link) -> Ipv6LinkLocalAddressGenMode {
    match link.network() {
        Some(network) if link_ipv6ll_enabled(link) => match network.ipv6ll_address_gen_mode {
            Some(mode) => mode,
            None if network.ipv6ll_stable_secret.is_unspecified() => {
                Ipv6LinkLocalAddressGenMode::Eui64
            }
            None => Ipv6LinkLocalAddressGenMode::StablePrivacy,
        },
        _ => Ipv6LinkLocalAddressGenMode::None,
    }
}

pub fn ipv6ll_addrgen_mode_fill_message(
    message: &mut Message,
    mode: Ipv6LinkLocalAddressGenMode,
) -> Result {
    message.open_container(IFLA_AF_SPEC)?;
    message.open_container(AF_INET6 as u16)?;
    message.append_u8(IFLA_INET6_ADDR_GEN_MODE, mode as u8)?;
    message.close_container()?;
    message.close_container()
}

/// Remembers what the kernel says the mode is.
pub fn link_update_ipv6ll_addrgen_mode(link: &Link, message: &mut Message) -> Result {
    if message.rtnl_get_family()? != AF_UNSPEC {
        return Ok(());
    }
    match message.enter_container(IFLA_AF_SPEC) {
        Err(Errno::ENODATA) => return Ok(()),
        r => r?,
    }
    match message.enter_container(AF_INET6 as u16) {
        Err(Errno::ENODATA) => return message.exit_container(),
        r => r?,
    }
    let mode = match message.read_u8(IFLA_INET6_ADDR_GEN_MODE) {
        Ok(mode) => Some(mode),
        Err(Errno::ENODATA) => None,
        Err(e) => return Err(e),
    };
    message.exit_container()?;
    message.exit_container()?;

    let old = link.ipv6ll_address_gen_mode.get();
    let Some(mode) = mode.filter(|mode| old.is_none_or(|old| old as u8 != *mode)) else {
        return Ok(());
    };
    let Some(new) = Ipv6LinkLocalAddressGenMode::ALL
        .get(usize::from(mode))
        .copied()
    else {
        log_link_debug!(
            link,
            "Received invalid IPv6 link-local address generation mode ({mode}), ignoring."
        );
        return Ok(());
    };
    match old {
        None => log_link_debug!(link, "Saved IPv6 link-local address generation mode: {new}"),
        Some(old) => log_link_debug!(
            link,
            "IPv6 link-local address generation mode is changed: {old} -> {new}"
        ),
    }
    link.ipv6ll_address_gen_mode.set(Some(new));
    Ok(())
}

/// Unless one is configured, it depends on the machine and the name of the interface.
fn generate_stable_secret(link: &Link) -> Result<Ipv6Addr> {
    let half = |app_id| -> Result<[u8; 8]> {
        let key = sd_id128_get_machine_app_specific(app_id)
            .map_err(|e| log_link_debug_errno!(link, e, "Failed to generate key"))?;
        Ok(siphash24_string(&link.ifname(), &key.bytes).to_le_bytes())
    };
    let mut a = [0; 16];
    a[..8].copy_from_slice(&half(STABLE_SECRET_APP_ID_1)?);
    a[8..].copy_from_slice(&half(STABLE_SECRET_APP_ID_2)?);
    Ok(a.into())
}

pub fn link_set_ipv6ll_stable_secret(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(network) = link.network() else {
        return Ok(());
    };
    if network.ipv6ll_address_gen_mode != Some(Ipv6LinkLocalAddressGenMode::StablePrivacy) {
        return Ok(());
    }
    let secret = match network.ipv6ll_stable_secret {
        Ipv6Addr::UNSPECIFIED => generate_stable_secret(link)?,
        secret => secret,
    };
    let secret = in_addr_to_string(secret.into());
    sysctl_write_ip_property(
        AF_INET6,
        Some(&link.ifname()),
        "stable_secret",
        &secret,
        Some(&mut m.sysctl_shadow),
    )
}

pub fn link_set_ipv6ll_addrgen_mode(
    m: &mut Manager,
    link: &Rc<Link>,
    mode: Ipv6LinkLocalAddressGenMode,
) -> Result {
    if link.ipv6ll_address_gen_mode.get() == Some(mode) {
        return Ok(());
    }
    let number = (mode as u8).to_string();
    sysctl_write_ip_property(
        AF_INET6,
        Some(&link.ifname()),
        "addr_gen_mode",
        &number,
        Some(&mut m.sysctl_shadow),
    )?;

    // There is no RTM_NEWLINK message about a change by sysctl.
    link.ipv6ll_address_gen_mode.set(Some(mode));
    Ok(())
}

pub fn config_parse_ipv6_link_local_address_gen_mode(
    c: &ParseContext<'_>,
    data: &mut Option<Ipv6LinkLocalAddressGenMode>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        Ipv6LinkLocalAddressGenMode::from_string(s).map(Some)
    })
}

#[cfg(test)]
mod tests {
    use sd_netlink::netlink_types_rtnl::RTM_NEWLINK;

    use super::*;
    use crate::networkd_manager::manager_new;
    use crate::test_util::{new_link, parse_network};
    use Ipv6LinkLocalAddressGenMode as Mode;

    fn link(m: &mut Manager, text: &str) -> Rc<Link> {
        let network = parse_network(m, &format!("[Network]\n{text}\n"));
        new_link(m, 42, "ipv6ll-test", network)
    }

    #[test]
    fn mode() {
        let m = &mut manager_new(true).unwrap();
        for (text, mode, enabled) in [
            ("LinkLocalAddressing=ipv6", Mode::Eui64, true),
            ("LinkLocalAddressing=ipv4", Mode::None, false),
            (
                "LinkLocalAddressing=no\nAddress=fe80::1/64",
                Mode::None,
                true,
            ),
            (
                "LinkLocalAddressing=no\nAddress=2001:db8::1/64",
                Mode::None,
                false,
            ),
            (
                "LinkLocalAddressing=yes\nIPv6LinkLocalAddressGenerationMode=random",
                Mode::Random,
                true,
            ),
            (
                "LinkLocalAddressing=yes\nIPv6LinkLocalAddressGenerationMode=none",
                Mode::None,
                true,
            ),
            (
                "LinkLocalAddressing=yes\nIPv6StableSecretAddress=2001:db8::1",
                Mode::StablePrivacy,
                true,
            ),
        ] {
            let link = link(m, text);
            assert_eq!(
                (
                    link_get_ipv6ll_addrgen_mode(&link),
                    link_ipv6ll_enabled_harder(&link)
                ),
                (mode, enabled),
                "{text}"
            );
        }
    }

    #[test]
    fn from_the_kernel() {
        let m = &mut manager_new(true).unwrap();
        let link = link(m, "");
        let nl = Netlink::open().unwrap();
        let update = |fill: &dyn Fn(&mut Message)| {
            let mut message = Message::new_link(&nl, RTM_NEWLINK, 42).unwrap();
            fill(&mut message);
            message.rewind(&nl).unwrap();
            link_update_ipv6ll_addrgen_mode(&link, &mut message).unwrap();
            link.ipv6ll_address_gen_mode.get()
        };
        assert_eq!(update(&|_| {}), None);
        assert_eq!(
            update(&|message| ipv6ll_addrgen_mode_fill_message(message, Mode::Random).unwrap()),
            Some(Mode::Random)
        );
        // Without the attribute, or with a value that we do not know, nothing changes.
        let with_value = |value: Option<u8>| {
            move |message: &mut Message| {
                message.open_container(IFLA_AF_SPEC).unwrap();
                message.open_container(AF_INET6 as u16).unwrap();
                if let Some(v) = value {
                    message.append_u8(IFLA_INET6_ADDR_GEN_MODE, v).unwrap();
                }
                message.close_container().unwrap();
                message.close_container().unwrap();
            }
        };
        assert_eq!(update(&with_value(None)), Some(Mode::Random));
        assert_eq!(update(&with_value(Some(4))), Some(Mode::Random));
        assert_eq!(update(&with_value(Some(0))), Some(Mode::Eui64));
    }
}
