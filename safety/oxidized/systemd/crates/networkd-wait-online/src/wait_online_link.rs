use indexmap::IndexMap;
use libsystemd_network::dns_configuration::DnsConfiguration;
use libsystemd_network::network_util::{
    AddressFamily, LinkAddressState, LinkOperationalState, LinkOperationalStateRange,
    link_required_address_family_from_string, network_link_get_operational_state,
    parse_operational_state_range,
};
use libsystemd_network::sd_network::*;
use sd_basic::format_ifname::format_ifname;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::{Errno, Result, log_debug, log_warning, log_warning_errno};
use sd_net_shared::{
    log_link_debug, log_link_debug_errno, log_link_full_errno, log_link_warning_errno,
};
use sd_netlink::Message;
use sd_netlink::netlink_types_rtnl::{
    IFLA_ALT_IFNAME, IFLA_IFNAME, IFLA_PROP_LIST, RTM_DELLINK, RTM_NEWLINK,
};

use crate::wait_online_manager::Manager;

pub struct Link {
    pub ifindex: i32,
    pub ifname: String,
    pub altnames: Vec<String>,
    pub flags: u32,

    pub required_for_online: bool,
    pub required_operstate: LinkOperationalStateRange,
    pub operational_state: LinkOperationalState,
    pub required_family: AddressFamily,
    pub ipv4_address_state: LinkAddressState,
    pub ipv6_address_state: LinkAddressState,
    /// None before networkd has detected the interface.
    pub state: Option<String>,
    pub dns_configuration: Option<DnsConfiguration>,
}

/// The interfaces by name and alternative name. `EEXIST` if another interface has the name.
type LinksByName = IndexMap<String, i32>;

fn put_name(links_by_name: &mut LinksByName, name: &str, ifindex: i32) -> Result {
    if *links_by_name.entry(name.into()).or_insert(ifindex) == ifindex {
        Ok(())
    } else {
        Err(Errno::EEXIST)
    }
}

fn link_free(m: &mut Manager, ifindex: i32) {
    let Some(l) = m.links_by_index.shift_remove(&ifindex) else {
        return;
    };
    for name in std::iter::once(&l.ifname).chain(&l.altnames) {
        m.links_by_name.shift_remove(name);
    }
}

fn link_new(m: &mut Manager, ifindex: i32, ifname: &str) -> Result {
    let l = Link {
        ifindex,
        ifname: ifname.into(),
        altnames: Vec::new(),
        flags: 0,
        required_for_online: false,
        required_operstate: LinkOperationalStateRange::default(),
        operational_state: LinkOperationalState::Missing,
        required_family: AddressFamily::NO,
        ipv4_address_state: LinkAddressState::Off,
        ipv6_address_state: LinkAddressState::Off,
        state: None,
        dns_configuration: m.dns_configuration_by_link_index.shift_remove(&ifindex),
    };
    m.links_by_index.insert(ifindex, l);
    put_name(&mut m.links_by_name, ifname, ifindex).inspect_err(|_| link_free(m, ifindex))
}

impl Link {
    fn update_name(&mut self, links_by_name: &mut LinksByName, m: &Message) -> Result {
        let ifname = match m.read_string(IFLA_IFNAME) {
            // Hmm? But ok.
            Err(Errno::ENODATA) => return Ok(()),
            r => r?,
        };
        if ifname == self.ifname {
            return Ok(());
        }

        // The kernel sometimes sends wrong ifname change. Let's confirm the received name.
        let ifname_from_index = format_ifname(self.ifindex)?;
        if ifname != ifname_from_index {
            log_link_debug!(
                self,
                "New interface name '{ifname}' received from the kernel does not correspond \
                 with the name currently configured on the actual interface '{ifname_from_index}'. Ignoring."
            );
            return Ok(());
        }

        links_by_name.shift_remove(&self.ifname);
        self.ifname = ifname;
        put_name(links_by_name, &self.ifname, self.ifindex)
    }

    fn update_altnames(&mut self, links_by_name: &mut LinksByName, m: &Message) -> Result {
        let altnames = match m.read_strv(IFLA_PROP_LIST, IFLA_ALT_IFNAME) {
            // This does not mean that the interface has no alternative name.
            Err(Errno::ENODATA) => return Ok(()),
            r => r?,
        };
        if altnames == self.altnames {
            return Ok(());
        }
        for name in &self.altnames {
            links_by_name.shift_remove(name);
        }
        self.altnames = altnames;
        self.altnames
            .iter()
            .try_for_each(|name| put_name(links_by_name, name, self.ifindex))
    }

    fn update_rtnl(&mut self, links_by_name: &mut LinksByName, m: &Message) -> Result {
        self.flags = m.link_get_flags()?;
        self.update_name(links_by_name, m)?;
        self.update_altnames(links_by_name, m)
    }

    /// `link_update_monitor()`, with a message if that fails.
    pub fn update_monitor_or_warn(&mut self) {
        if let Err(e) = self.update_monitor() {
            let level = if matches!(e, Errno::ENODATA | Errno::ENOENT) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_link_full_errno!(self, level, e, "Failed to update link state, ignoring");
        }
    }

    /// Reads what networkd says. The error is the last one of possibly several.
    fn update_monitor(&mut self) -> Result {
        let mut ret = Ok(());

        let required = sd_network_link_get_required_for_online(self.ifindex);
        if let Err(e) = required
            && e != Errno::ENODATA
        {
            ret = Err(log_link_debug_errno!(
                self,
                e,
                "Failed to determine whether the link is required for online or not, assuming required"
            ));
        }
        self.required_for_online = required != Ok(false);

        let required_operstate = sd_network_link_get_required_operstate_for_online(self.ifindex)
            .unwrap_or_else(|e| {
                if e != Errno::ENODATA {
                    ret = Err(log_link_debug_errno!(
                        self,
                        e,
                        "Failed to get required operational state, ignoring"
                    ));
                }
                String::new()
            });
        if required_operstate.is_empty() {
            self.required_operstate = LinkOperationalStateRange::default();
        } else {
            match parse_operational_state_range(&required_operstate) {
                Ok(range) => self.required_operstate = range,
                Err(e) => {
                    ret = Err(log_link_debug_errno!(
                        self,
                        e,
                        "Failed to parse required operational state, ignoring"
                    ));
                }
            }
        }

        match network_link_get_operational_state(self.ifindex) {
            Ok(state) => self.operational_state = state,
            Err(e) => {
                ret = Err(log_link_debug_errno!(
                    self,
                    e,
                    "Failed to get operational state, ignoring"
                ))
            }
        }

        let required_family = sd_network_link_get_required_family_for_online(self.ifindex)
            .unwrap_or_else(|e| {
                if e != Errno::ENODATA {
                    ret = Err(log_link_debug_errno!(
                        self,
                        e,
                        "Failed to get required address family, ignoring"
                    ));
                }
                String::new()
            });
        if required_family.is_empty() {
            self.required_family = AddressFamily::NO;
        } else {
            match link_required_address_family_from_string(&required_family) {
                Some(family) => self.required_family = family,
                None => {
                    ret = Err(log_link_debug_errno!(
                        self,
                        Errno::EINVAL,
                        "Failed to parse required address family, ignoring"
                    ));
                }
            }
        }

        for (name, state, target) in [
            (
                "IPv4",
                sd_network_link_get_ipv4_address_state(self.ifindex),
                &mut self.ipv4_address_state,
            ),
            (
                "IPv6",
                sd_network_link_get_ipv6_address_state(self.ifindex),
                &mut self.ipv6_address_state,
            ),
        ] {
            match state.map(|s| LinkAddressState::from_string(&s)) {
                Ok(Some(state)) => *target = state,
                Ok(None) => {
                    ret = Err(log_link_debug_errno!(
                        self,
                        Errno::EINVAL,
                        "Failed to parse {name} address state, ignoring"
                    ));
                }
                Err(e) => {
                    ret = Err(log_link_debug_errno!(
                        self,
                        e,
                        "Failed to get {name} address state, ignoring"
                    ));
                }
            }
        }

        match sd_network_link_get_setup_state(self.ifindex) {
            Ok(state) => self.state = Some(state),
            Err(e) => {
                ret = Err(log_link_debug_errno!(
                    self,
                    e,
                    "Failed to get setup state, ignoring"
                ))
            }
        }
        ret
    }
}

/// Takes over what a message says about an interface.
pub fn rtnl_process_link(m: &mut Manager, message: &Message) {
    let ifindex = match message.link_get_ifindex() {
        Err(e) => {
            log_warning_errno!(e, "rtnl: Could not get ifindex from link, ignoring");
            return;
        }
        Ok(ifindex) if ifindex <= 0 => {
            log_warning!("rtnl: received link message with invalid ifindex {ifindex}, ignoring");
            return;
        }
        Ok(ifindex) => ifindex,
    };
    let ifname = match message.read_string(IFLA_IFNAME) {
        Err(e) => {
            log_warning_errno!(e, "rtnl: Received link message without ifname, ignoring");
            return;
        }
        Ok(ifname) => ifname,
    };

    match message.message_type() {
        RTM_NEWLINK => {
            if !m.links_by_index.contains_key(&ifindex) {
                log_debug!("Found link {ifname}({ifindex})");
                if let Err(e) = link_new(m, ifindex, &ifname) {
                    log_warning_errno!(
                        e,
                        "Failed to create link object for {ifname}({ifindex}), ignoring"
                    );
                    return;
                }
            }
            let Some(l) = m.links_by_index.get_mut(&ifindex) else {
                return;
            };
            if let Err(e) = l.update_rtnl(&mut m.links_by_name, message) {
                log_link_warning_errno!(l, e, "Failed to process RTNL link message, ignoring");
            }
            l.update_monitor_or_warn();
        }
        RTM_DELLINK => {
            if let Some(l) = m.links_by_index.get(&ifindex) {
                log_link_debug!(l, "Removing link");
                link_free(m, ifindex);
            }
        }
        _ => {}
    }
}
