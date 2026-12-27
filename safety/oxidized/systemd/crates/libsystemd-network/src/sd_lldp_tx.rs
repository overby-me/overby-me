//! Announces the host to its neighbors with LLDP.

use std::cell::{Cell, RefCell};
use std::os::fd::AsFd;
use std::rc::Rc;

use sd_basic::env_util::secure_getenv_bool;
use sd_basic::ether_addr_util::{ETHER_ADDR_NULL, EtherAddr, ether_addr_is_null};
use sd_basic::hostname_setup::gethostname_strict;
use sd_basic::hostname_util::{ValidHostnameFlags, get_pretty_hostname, hostname_is_valid};
use sd_basic::id128::{Id128, sd_id128_get_machine, sd_id128_get_machine_app_specific};
use sd_basic::random_util::random_u64;
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full, sendmsg_fds, socket};
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC, Usec, usec_add};
use sd_basic::web_util::http_url_is_valid;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_event::{Enabled, HasEventLoop, SourceId};
use sd_varlink::json::{Builder, Value};

use crate::event_util::{event_source_disable_unref, weak_handler};
use crate::lldp_network::ETH_P_LLDP;
use crate::log_interface_prefix_full_errno;
use crate::network_common::Ifname;
use crate::sd_lldp::*;
use crate::socket_util::sockaddr_ll;

const LLDP_APP_ID: Id128 = Id128::make("073a43bf54de408d8ec496edfd9472dc");

/// "txFastInit" in the specification, see 9.2.5.19.
const LLDP_FAST_TX_INIT: u32 = 4;
/// "msgTxHold", see 9.2.5.6.
const LLDP_TX_HOLD: Usec = 4;
/// See 9.2.2.
const LLDP_TX_JITTER_USEC: Usec = 400 * USEC_PER_MSEC;
/// "msgTxInterval", less half the jitter.
const LLDP_TX_INTERVAL_USEC: Usec = 30 * USEC_PER_SEC - LLDP_TX_JITTER_USEC / 2;
/// "msgFastTx", less half the jitter.
const LLDP_FAST_TX_INTERVAL_USEC: Usec = USEC_PER_SEC - LLDP_TX_JITTER_USEC / 2;
const LLDP_TX_TTL: u16 = (LLDP_TX_INTERVAL_USEC * LLDP_TX_HOLD + 1).div_ceil(USEC_PER_SEC) as u16;

macro_rules! log_lldp_tx_errno {
    ($lldp_tx:expr, $($arg:tt)*) => { log_interface_prefix_full_errno!("LLDP Tx: ", $lldp_tx, $($arg)*) };
}

sd_basic::string_table! {
    /// How far the frames get. With the names that `EmitLLDP=` takes.
    pub enum LldpMulticastMode {
        NearestBridge = "nearest-bridge",
        NonTpmrBridge = "non-tpmr-bridge",
        CustomerBridge = "customer-bridge",
    }
}

fn lldp_multicast_addr(mode: LldpMulticastMode) -> EtherAddr {
    let last = match mode {
        LldpMulticastMode::NearestBridge => 0x0e,
        LldpMulticastMode::NonTpmrBridge => 0x03,
        LldpMulticastMode::CustomerBridge => 0x00,
    };
    [0x01, 0x80, 0xc2, 0x00, 0x00, last]
}

pub struct LldpTx<M> {
    ifindex: Cell<i32>,
    ifname: Ifname,
    /// Set while an event loop is attached.
    event_priority: Cell<Option<i64>>,
    /// Exists while this is running.
    timer_event_source: Cell<Option<SourceId>>,
    fast_tx: Cell<u32>,
    mode: Cell<Option<LldpMulticastMode>>,
    hwaddr: Cell<EtherAddr>,
    port_description: RefCell<Option<String>>,
    hostname: RefCell<Option<String>>,
    pretty_hostname: RefCell<Option<String>>,
    mud_url: RefCell<Option<String>>,
    supported_capabilities: Cell<u16>,
    enabled_capabilities: Cell<u16>,
    vlan_id: Cell<u16>,
    _state: std::marker::PhantomData<fn(&mut M)>,
}

/// A header with 7 bits for the type and 9 for the length, and then the parts of the value.
fn packet_append_tlv(packet: &mut Vec<u8>, tlv_type: u8, value: &[&[u8]]) -> Result {
    let len: usize = value.iter().map(|v| v.len()).sum();
    if tlv_type >= 128 || len >= 512 {
        return Err(Errno::EINVAL);
    }
    packet.extend((u16::from(tlv_type) << 9 | len as u16).to_be_bytes());
    packet.extend(value.concat());
    Ok(())
}

/// Nothing for an empty string.
fn packet_append_prefixed_string(
    packet: &mut Vec<u8>,
    tlv_type: u8,
    prefix: &[u8],
    s: Option<&str>,
) -> Result {
    match s {
        None | Some("") => Ok(()),
        Some(s) => packet_append_tlv(packet, tlv_type, &[prefix, s.as_bytes()]),
    }
}

fn get_machine_id() -> Result<Id128> {
    // The machine ID itself used to be sent, but it is better not exposed.
    match secure_getenv_bool("SYSTEMD_LLDP_SEND_MACHINE_ID") {
        Ok(true) => return sd_id128_get_machine(),
        Ok(false) | Err(Errno::ENXIO) => {}
        Err(r) => {
            log_debug_errno!(r, "Failed to parse $SYSTEMD_LLDP_SEND_MACHINE_ID, ignoring");
        }
    }
    sd_id128_get_machine_app_specific(LLDP_APP_ID)
}

fn non_empty(s: Option<&str>) -> Option<String> {
    s.filter(|s| !s.is_empty()).map(Into::into)
}

impl<M: HasEventLoop + 'static> LldpTx<M> {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            ifindex: Cell::new(0),
            ifname: Ifname::default(),
            event_priority: Cell::new(None),
            timer_event_source: Cell::new(None),
            fast_tx: Cell::new(0),
            mode: Cell::new(None),
            hwaddr: Cell::new(ETHER_ADDR_NULL),
            port_description: RefCell::default(),
            hostname: RefCell::default(),
            pretty_hostname: RefCell::default(),
            mud_url: RefCell::default(),
            supported_capabilities: Cell::new(0),
            enabled_capabilities: Cell::new(0),
            vlan_id: Cell::new(0),
            _state: std::marker::PhantomData,
        })
    }

    pub fn set_ifindex(&self, ifindex: i32) -> Result {
        if ifindex <= 0 {
            return Err(Errno::EINVAL);
        }
        self.ifindex.set(ifindex);
        Ok(())
    }

    pub fn set_ifname(&self, ifname: &str) -> Result {
        if !ifname_valid_full(ifname, IfnameValidFlags::ALTERNATIVE) {
            return Err(Errno::EINVAL);
        }
        self.ifname.set(Some(ifname.into()));
        Ok(())
    }

    /// `sd_lldp_tx_get_ifname()`
    pub fn ifname(&self) -> Result<String> {
        self.ifname.get(self.ifindex.get())
    }

    pub fn set_multicast_mode(&self, mode: LldpMulticastMode) {
        self.mode.set(Some(mode));
    }

    pub fn set_hwaddr(&self, hwaddr: EtherAddr) -> Result {
        if ether_addr_is_null(&hwaddr) {
            return Err(Errno::EINVAL);
        }
        self.hwaddr.set(hwaddr);
        Ok(())
    }

    /// `SD_LLDP_SYSTEM_CAPABILITIES_*`
    pub fn set_capabilities(&self, supported: u16, enabled: u16) -> Result {
        if enabled & !supported != 0 {
            return Err(Errno::EINVAL);
        }
        self.supported_capabilities.set(supported);
        self.enabled_capabilities.set(enabled);
        Ok(())
    }

    /// In this and the following functions an empty string is the same as `None`.
    pub fn set_port_description(&self, port_description: Option<&str>) -> Result {
        if port_description.is_some_and(|s| s.len() >= 512) {
            return Err(Errno::EINVAL);
        }
        *self.port_description.borrow_mut() = non_empty(port_description);
        Ok(())
    }

    /// Without it, the current one is sent.
    pub fn set_hostname(&self, hostname: Option<&str>) -> Result {
        let hostname = non_empty(hostname);
        if hostname
            .as_deref()
            .is_some_and(|s| !hostname_is_valid(s, ValidHostnameFlags::empty()))
        {
            return Err(Errno::EINVAL);
        }
        *self.hostname.borrow_mut() = hostname;
        Ok(())
    }

    /// Without it, the one in /etc/machine-info is sent.
    pub fn set_pretty_hostname(&self, pretty_hostname: Option<&str>) -> Result {
        if pretty_hostname.is_some_and(|s| s.len() >= 512) {
            return Err(Errno::EINVAL);
        }
        *self.pretty_hostname.borrow_mut() = non_empty(pretty_hostname);
        Ok(())
    }

    pub fn set_mud_url(&self, mud_url: Option<&str>) -> Result {
        let mud_url = non_empty(mud_url);
        // The limit is that of RFC 8520, other values can have up to 511 bytes.
        if mud_url
            .as_deref()
            .is_some_and(|s| s.len() >= 256 || !http_url_is_valid(s))
        {
            return Err(Errno::EINVAL);
        }
        *self.mud_url.borrow_mut() = mud_url;
        Ok(())
    }

    /// 0 is for none.
    pub fn set_vlan_id(&self, vlan_id: u16) {
        self.vlan_id.set(vlan_id);
    }

    fn hostname(&self) -> Option<String> {
        self.hostname
            .borrow()
            .clone()
            .or_else(|| gethostname_strict().ok())
    }

    fn pretty_hostname(&self) -> Option<String> {
        self.pretty_hostname
            .borrow()
            .clone()
            .or_else(|| get_pretty_hostname().ok())
    }

    pub(crate) fn create_packet(
        &self,
        mode: LldpMulticastMode,
        machine_id: Id128,
    ) -> Result<Vec<u8>> {
        let ifname = self.ifname()?;

        let mut packet = lldp_multicast_addr(mode).to_vec();
        packet.extend(self.hwaddr.get());
        packet.extend(ETH_P_LLDP.to_be_bytes());

        // These three have to be the first, in this order.
        let chassis_id = [SD_LLDP_CHASSIS_SUBTYPE_LOCALLY_ASSIGNED];
        packet_append_prefixed_string(
            &mut packet,
            SD_LLDP_TYPE_CHASSIS_ID,
            &chassis_id,
            Some(&machine_id.to_string()),
        )?;
        let port_id = [SD_LLDP_PORT_SUBTYPE_INTERFACE_NAME];
        packet_append_prefixed_string(&mut packet, SD_LLDP_TYPE_PORT_ID, &port_id, Some(&ifname))?;
        packet_append_tlv(&mut packet, SD_LLDP_TYPE_TTL, &[&LLDP_TX_TTL.to_be_bytes()])?;

        for (tlv_type, s) in [
            (
                SD_LLDP_TYPE_PORT_DESCRIPTION,
                self.port_description.borrow().as_deref(),
            ),
            (SD_LLDP_TYPE_SYSTEM_NAME, self.hostname().as_deref()),
            (
                SD_LLDP_TYPE_SYSTEM_DESCRIPTION,
                self.pretty_hostname().as_deref(),
            ),
        ] {
            packet_append_prefixed_string(&mut packet, tlv_type, &[], s)?;
        }
        let supported = self.supported_capabilities.get().to_be_bytes();
        let enabled = self.enabled_capabilities.get().to_be_bytes();
        packet_append_tlv(
            &mut packet,
            SD_LLDP_TYPE_SYSTEM_CAPABILITIES,
            &[&supported, &enabled],
        )?;
        // See section 12 of RFC 8520.
        packet_append_prefixed_string(
            &mut packet,
            SD_LLDP_TYPE_PRIVATE,
            &SD_LLDP_OUI_IANA_MUD,
            self.mud_url.borrow().as_deref(),
        )?;
        if self.vlan_id.get() > 0 {
            let vlan_id = self.vlan_id.get().to_be_bytes();
            packet_append_tlv(
                &mut packet,
                SD_LLDP_TYPE_PRIVATE,
                &[&SD_LLDP_OUI_802_1_VLAN_ID, &vlan_id],
            )?;
        }
        packet_append_tlv(&mut packet, SD_LLDP_TYPE_END, &[])?;
        Ok(packet)
    }

    fn send(&self) -> Result {
        let mode = self.mode.get().ok_or(Errno::EINVAL)?;
        let packet = self.create_packet(mode, get_machine_id()?)?;
        let sa = sockaddr_ll(
            ETH_P_LLDP,
            self.ifindex.get(),
            0,
            &lldp_multicast_addr(mode),
        );
        let fd = socket(
            libc::AF_PACKET,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::IPPROTO_RAW,
        )?;
        let l = sendmsg_fds(fd.as_fd(), &[&packet], &[], Some(&sa), libc::MSG_NOSIGNAL)?;
        if l == packet.len() {
            Ok(())
        } else {
            Err(Errno::EIO)
        }
    }

    pub fn attach_event(&self, priority: i64) -> Result {
        if self.event_priority.get().is_some() {
            return Err(Errno::EBUSY);
        }
        self.event_priority.set(Some(priority));
        Ok(())
    }

    pub fn detach_event(&self, m: &mut M) {
        self.stop(m);
        self.event_priority.set(None);
    }

    fn get_delay(&self) -> Usec {
        let interval = if self.fast_tx.get() > 0 {
            LLDP_FAST_TX_INTERVAL_USEC
        } else {
            LLDP_TX_INTERVAL_USEC
        };
        usec_add(interval, random_u64() % LLDP_TX_JITTER_USEC)
    }

    fn on_timer_event(self: &Rc<Self>, m: &mut M) -> Result {
        if let Err(r) = self.send() {
            log_lldp_tx_errno!(self, r, "Failed to send packet, ignoring");
        }
        self.fast_tx.set(self.fast_tx.get().saturating_sub(1));

        let Some(id) = self.timer_event_source.get() else {
            return Ok(());
        };
        let e = m.event_loop();
        let r = e
            .set_time_relative(id, self.get_delay())
            .and_then(|()| e.set_enabled(id, Enabled::OneShot));
        if let Err(r) = r {
            log_lldp_tx_errno!(self, r, "Failed to reset timer");
            self.stop(m);
        }
        Ok(())
    }

    pub fn is_running(&self) -> bool {
        self.timer_event_source.get().is_some()
    }

    pub fn stop(&self, m: &mut M) {
        event_source_disable_unref(m.event_loop(), &self.timer_event_source);
    }

    /// Starts with some announcements in quick succession.
    pub fn start(self: &Rc<Self>, m: &mut M) -> Result {
        let priority = self.event_priority.get().ok_or(Errno::EINVAL)?;
        if self.ifindex.get() <= 0
            || self.mode.get().is_none()
            || ether_addr_is_null(&self.hwaddr.get())
        {
            return Err(Errno::EINVAL);
        }
        if self.is_running() {
            return Ok(());
        }
        self.fast_tx.set(LLDP_FAST_TX_INIT);
        let e = m.event_loop();
        let handler = weak_handler(self, Self::on_timer_event);
        let id = e.add_time_relative(libc::CLOCK_BOOTTIME, self.get_delay(), 0, handler)?;
        e.set_description(id, "lldp-tx-timer");
        let _ = e.set_priority(id, priority);
        self.timer_event_source.set(Some(id));
        Ok(())
    }

    /// What is sent, in the form that [`crate::lldp_neighbor::LldpNeighbor::build_json`] has for neighbors.
    pub fn describe(&self) -> Result<Value> {
        let ifname = self.ifname()?;
        let machine_id = get_machine_id()?;
        let port_id = [&[SD_LLDP_PORT_SUBTYPE_INTERFACE_NAME], ifname.as_bytes()].concat();
        let chassis_id = [
            &[SD_LLDP_CHASSIS_SUBTYPE_LOCALLY_ASSIGNED],
            machine_id.to_string().as_bytes(),
        ]
        .concat();
        Ok(Builder::new()
            .id128("ChassisID", &machine_id.bytes)
            .byte_array("RawChassisID", &chassis_id)
            .string("PortID", ifname.as_str())
            .byte_array("RawPortID", &port_id)
            .string_non_empty("PortDescription", self.port_description.borrow().as_deref())
            .string_non_empty("SystemName", self.hostname().as_deref())
            .string_non_empty("SystemDescription", self.pretty_hostname().as_deref())
            .unsigned("EnabledCapabilities", self.enabled_capabilities.get())
            .string_non_empty("MUDURL", self.mud_url.borrow().as_deref())
            .unsigned_non_zero("VlanID", self.vlan_id.get())
            .build())
    }
}
