//! The state machine of a DHCPv4 client, RFC 2131 section 4.4.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::rc::Rc;

use sd_basic::errno::{errno_is_disconnect, errno_is_resource, errno_is_transient};
use sd_basic::ether_addr_util::{
    ETH_ALEN, HwAddrData, INFINIBAND_ALEN, hw_addr_ensure_broadcast, hw_addr_is_null,
};
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::random_util::{random_u32, random_u64};
use sd_basic::socket_util::{
    IfnameValidFlags, cmsg_space, ifname_valid_full, next_datagram_size_fd, recvmsg_safe,
    tos_to_priority,
};
use sd_basic::time::{
    TripleTimestamp, USEC_INFINITY, USEC_PER_MINUTE, USEC_PER_MSEC, USEC_PER_SEC, Usec,
    format_timespan, now, usec_sub_signed, usec_sub_unsigned,
};
use sd_basic::web_util::http_url_is_valid;
use sd_basic::{Errno, Result};
use sd_device::Device;
use sd_event::{HasEventLoop, SourceId};

use crate::dhcp_protocol::*;
use crate::dns_domain::dns_name_is_valid;
use crate::event_util::{
    event_reset_time, event_reset_time_relative, event_source_disable, event_source_disable_unref,
    event_source_get_io_fd, weak_handler,
};
use crate::ip_util::udp_packet_verify;
use crate::network_common::{Ifname, triple_timestamp_from_cmsg};
use crate::sd_dhcp_client_id::DhcpClientId;
use crate::sd_dhcp_duid::{DhcpDuid, dhcp_identifier_set_iaid};
use crate::sd_dhcp_lease::{DhcpLease, DhcpReply, dhcp_client_parse_message};
use crate::tlv_util::Tlv;

macro_rules! log_dhcp_client {
    ($client:expr, $($arg:tt)+) => { $crate::log_interface_prefix_full!("DHCPv4 client: ", $client, $($arg)+) };
}
/// The description of the error is appended.
macro_rules! log_dhcp_client_errno {
    ($client:expr, $error:expr, $($arg:tt)+) => {
        $crate::log_interface_prefix_full_errno!("DHCPv4 client: ", $client, $error, $($arg)+)
    };
}
/// For errors that no system call reported: evaluates to the error, which is not part of the message.
macro_rules! log_dhcp_client_synthetic {
    ($client:expr, $error:expr, $($arg:tt)+) => {{
        $crate::sd_dhcp_client::log_dhcp_client!($client, $($arg)+);
        $error
    }};
}
pub(crate) use {log_dhcp_client, log_dhcp_client_errno, log_dhcp_client_synthetic};

const RESTART_AFTER_NAK_MIN_USEC: Usec = USEC_PER_SEC;
const RESTART_AFTER_NAK_MAX_USEC: Usec = 30 * USEC_PER_MINUTE;

const MAX_REQUEST_ATTEMPTS_ON_REBOOTING: u64 = 2;
const MAX_REQUEST_ATTEMPTS: u64 = 5;
/// After how many attempts without an answer to tell about it.
const TRANSIENT_FAILURE_ATTEMPTS: u64 = 3;

const IPV4_MIN_MTU: u32 = 68;
const ARPHRD_RAWIP: u16 = 519;
const IPTOS_CLASS_CS6: u8 = 0xc0;

const DEFAULT_REQ_OPTS: [u8; 5] = [
    SD_DHCP_OPTION_SUBNET_MASK,
    SD_DHCP_OPTION_ROUTER,
    SD_DHCP_OPTION_HOST_NAME,
    SD_DHCP_OPTION_DOMAIN_NAME,
    SD_DHCP_OPTION_DOMAIN_NAME_SERVER,
];

/// `SD_DHCP_CLIENT_EVENT_*`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhcpClientEvent {
    Stop,
    IpAcquire,
    IpChange,
    Expired,
    Renew,
    /// An offer has come in. If the callback fails, the client waits for another one.
    Selecting,
    /// There was no reply to the first attempts. The client goes on, but the interface may need another address meanwhile.
    TransientFailure,
    /// The client stops because of this. Upstream has negative numbers for that.
    Error(Errno),
}

pub type DhcpClientCallback<M> = Rc<dyn Fn(&mut M, &Rc<DhcpClient<M>>, DhcpClientEvent) -> Result>;
pub type DhcpClientStateCallback<M> = Rc<dyn Fn(&mut M, &Rc<DhcpClient<M>>, DhcpState)>;

/// `sd_dhcp_client`. Most setters return `EBUSY` while it runs.
pub struct DhcpClient<M> {
    pub(crate) state: Cell<DhcpState>,
    pub(crate) event_priority: Cell<Option<i64>>,
    pub(crate) timeout_resend: Cell<Option<SourceId>>,

    pub(crate) ifindex: Cell<i32>,
    ifname: Ifname,
    dev: RefCell<Option<Device>>,

    pub(crate) port: Cell<u16>,
    pub(crate) server_port: Cell<u16>,
    pub(crate) receive_message: Cell<Option<SourceId>>,
    pub(crate) request_broadcast: Cell<bool>,
    pub(crate) req_opts: RefCell<BTreeSet<u8>>,
    pub(crate) anonymize: Cell<bool>,
    pub(crate) rapid_commit: Cell<bool>,
    /// 0.0.0.0 if there is none.
    pub(crate) last_addr: Cell<Ipv4Addr>,
    pub(crate) hw_addr: RefCell<HwAddrData>,
    pub(crate) bcast_addr: RefCell<HwAddrData>,
    pub(crate) arp_type: Cell<u16>,
    pub(crate) client_id: RefCell<DhcpClientId>,
    pub(crate) hostname: RefCell<Option<String>>,
    pub(crate) vendor_class_identifier: RefCell<Option<String>>,
    pub(crate) mudurl: RefCell<Option<String>>,
    pub(crate) user_class: RefCell<Vec<Vec<u8>>>,
    pub(crate) mtu: Cell<u32>,
    /// 0 if leases need a lifetime.
    pub(crate) fallback_lease_lifetime: Cell<Usec>,
    pub(crate) xid: Cell<u32>,
    pub(crate) start_time: Cell<Usec>,
    t1_time: Cell<Usec>,
    t2_time: Cell<Usec>,
    expire_time: Cell<Usec>,
    pub(crate) discover_attempt: Cell<u64>,
    pub(crate) request_attempt: Cell<u64>,
    max_discover_attempts: Cell<u64>,
    pub(crate) extra_options: RefCell<Option<Rc<Tlv>>>,
    pub(crate) vendor_options: RefCell<Option<Rc<Tlv>>>,
    pub(crate) timeout_t1: Cell<Option<SourceId>>,
    pub(crate) timeout_t2: Cell<Option<SourceId>>,
    pub(crate) timeout_expire: Cell<Option<SourceId>>,
    callback: RefCell<Option<DhcpClientCallback<M>>>,
    state_callback: RefCell<Option<DhcpClientStateCallback<M>>>,
    pub(crate) lease: RefCell<Option<Rc<DhcpLease>>>,
    start_delay: Cell<Usec>,
    pub(crate) ip_service_type: Cell<u8>,
    pub(crate) socket_priority: Cell<i32>,
    ipv6_acquired: Cell<bool>,
    pub(crate) bootp: Cell<bool>,
    send_release: Cell<bool>,

    #[cfg(test)]
    pub(crate) test_socket: RefCell<Option<std::os::fd::OwnedFd>>,
}

/// RFC 2131, section 4.1: up to one second more or less.
fn random_fuzz() -> i64 {
    (random_u64() % (2 * USEC_PER_SEC)) as i64 - USEC_PER_SEC as i64
}

/// RFC 2131, section 4.1: 4 seconds after the first attempt, and twice as long after each further one, up to 64.
fn client_compute_request_timeout(attempt: u64) -> Usec {
    usec_sub_signed(
        (1 << attempt.saturating_add(1).min(6)) * USEC_PER_SEC,
        random_fuzz(),
    )
}

/// RFC 2131, section 4.4.5: half of the time that is left, but at least a minute.
fn client_compute_reacquisition_timeout(now: Usec, expire: Usec) -> Usec {
    (usec_sub_unsigned(expire, now) / 2).max(USEC_PER_MINUTE)
}

impl<M: HasEventLoop + 'static> DhcpClient<M> {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            state: Cell::new(DhcpState::Stopped),
            event_priority: Cell::new(None),
            timeout_resend: Cell::new(None),
            ifindex: Cell::new(-1),
            ifname: Ifname::default(),
            dev: RefCell::new(None),
            port: Cell::new(DHCP_PORT_CLIENT),
            server_port: Cell::new(DHCP_PORT_SERVER),
            receive_message: Cell::new(None),
            request_broadcast: Cell::new(false),
            req_opts: RefCell::new(DEFAULT_REQ_OPTS.into()),
            anonymize: Cell::new(false),
            rapid_commit: Cell::new(false),
            last_addr: Cell::new(Ipv4Addr::UNSPECIFIED),
            hw_addr: RefCell::default(),
            bcast_addr: RefCell::default(),
            arp_type: Cell::new(0),
            client_id: RefCell::default(),
            hostname: RefCell::new(None),
            vendor_class_identifier: RefCell::new(None),
            mudurl: RefCell::new(None),
            user_class: RefCell::default(),
            mtu: Cell::new(0),
            fallback_lease_lifetime: Cell::new(0),
            xid: Cell::new(0),
            start_time: Cell::new(0),
            t1_time: Cell::new(0),
            t2_time: Cell::new(0),
            expire_time: Cell::new(0),
            discover_attempt: Cell::new(0),
            request_attempt: Cell::new(0),
            max_discover_attempts: Cell::new(u64::MAX),
            extra_options: RefCell::new(None),
            vendor_options: RefCell::new(None),
            timeout_t1: Cell::new(None),
            timeout_t2: Cell::new(None),
            timeout_expire: Cell::new(None),
            callback: RefCell::new(None),
            state_callback: RefCell::new(None),
            lease: RefCell::new(None),
            start_delay: Cell::new(0),
            ip_service_type: Cell::new(IPTOS_CLASS_CS6),
            socket_priority: Cell::new(tos_to_priority(IPTOS_CLASS_CS6)),
            ipv6_acquired: Cell::new(false),
            bootp: Cell::new(false),
            send_release: Cell::new(false),
            #[cfg(test)]
            test_socket: RefCell::new(None),
        })
    }

    fn assert_stopped(&self) -> Result {
        if self.is_running() {
            Err(Errno::EBUSY)
        } else {
            Ok(())
        }
    }

    /// Is called whenever the state has changed.
    pub fn set_state_callback(&self, callback: Option<DhcpClientStateCallback<M>>) {
        *self.state_callback.borrow_mut() = callback;
    }

    pub fn set_callback(&self, callback: Option<DhcpClientCallback<M>>) {
        *self.callback.borrow_mut() = callback;
    }

    /// Sends as little as possible about the host, RFC 7844.
    pub fn set_anonymize(&self, b: bool) -> Result {
        self.assert_stopped()?;
        self.anonymize.set(b);
        Ok(())
    }

    pub fn set_request_broadcast(&self, broadcast: bool) -> Result {
        self.assert_stopped()?;
        self.request_broadcast.set(broadcast);
        Ok(())
    }

    /// `EINVAL` for options that are not for data.
    pub fn set_request_option(&self, option: u8) -> Result {
        self.assert_stopped()?;
        if matches!(
            option,
            SD_DHCP_OPTION_PAD
                | SD_DHCP_OPTION_OVERLOAD
                | SD_DHCP_OPTION_MESSAGE_TYPE
                | SD_DHCP_OPTION_PARAMETER_REQUEST_LIST
                | SD_DHCP_OPTION_END
        ) {
            return Err(Errno::EINVAL);
        }
        self.req_opts.borrow_mut().insert(option);
        Ok(())
    }

    /// The address that the host had before, which it asks for again.
    pub fn set_request_address(&self, last_addr: Option<Ipv4Addr>) -> Result {
        self.assert_stopped()?;
        self.last_addr
            .set(last_addr.unwrap_or(Ipv4Addr::UNSPECIFIED));
        Ok(())
    }

    pub fn set_ifindex(&self, ifindex: i32) -> Result {
        self.assert_stopped()?;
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

    /// `sd_dhcp_client_get_ifname()`
    pub fn ifname(&self) -> Result<String> {
        self.ifname.get(self.ifindex.get())
    }

    /// Both addresses have the same length. Without `bcast_addr` it is the default of the type, one of the `ARPHRD_` constants.
    pub fn set_mac(&self, hw_addr: &[u8], bcast_addr: Option<&[u8]>, arp_type: u16) -> Result {
        self.assert_stopped()?;
        let len = hw_addr.len();
        let (hw_addr, bcast_addr, arp_type) = match arp_type {
            libc::ARPHRD_ETHER if len == ETH_ALEN => (hw_addr, bcast_addr, arp_type),
            libc::ARPHRD_INFINIBAND if len == INFINIBAND_ALEN => (hw_addr, bcast_addr, arp_type),
            // Cellular modems have interfaces of these types, which are none of DHCP. Some servers want the one of Ethernet for
            // them. See https://lore.kernel.org/netdev/cover.1228948072.git.inaky@linux.intel.com/.
            ARPHRD_RAWIP | libc::ARPHRD_NONE if len == 0 => {
                (&[0; ETH_ALEN][..], None, libc::ARPHRD_ETHER)
            }
            ARPHRD_RAWIP | libc::ARPHRD_NONE if len == ETH_ALEN || bcast_addr.is_some() => {
                (hw_addr, bcast_addr, libc::ARPHRD_ETHER)
            }
            _ => return Err(Errno::EINVAL),
        };
        if bcast_addr.is_some_and(|a| a.len() != hw_addr.len()) {
            return Err(Errno::EINVAL);
        }
        let hw_addr = HwAddrData::new(hw_addr)?;
        let mut bcast_addr = HwAddrData::new(bcast_addr.unwrap_or_default())?;
        hw_addr_ensure_broadcast(&mut bcast_addr, arp_type)?;
        self.arp_type.set(arp_type);
        *self.hw_addr.borrow_mut() = hw_addr;
        *self.bcast_addr.borrow_mut() = bcast_addr;
        Ok(())
    }

    pub fn get_client_id(&self) -> Result<DhcpClientId> {
        let client_id = self.client_id.borrow();
        if client_id.is_set() {
            Ok(client_id.clone())
        } else {
            Err(Errno::ENODATA)
        }
    }

    pub fn set_client_id(&self, id_type: u8, data: &[u8]) -> Result {
        self.assert_stopped()?;
        // Only the last 8 bytes of the address are good for this in case of InfiniBand, as the others can change.
        let expected = match id_type.into() {
            libc::ARPHRD_ETHER => ETH_ALEN,
            libc::ARPHRD_INFINIBAND => 8,
            _ => data.len(),
        };
        let mut client_id = DhcpClientId::default();
        client_id.set(id_type, data)?;
        if data.len() != expected {
            log_dhcp_client!(
                self,
                "Changing client ID to hardware type {} with unexpected address length {}",
                id_type,
                data.len()
            );
        }
        *self.client_id.borrow_mut() = client_id;
        Ok(())
    }

    fn set_iaid_duid(&self, iaid: Option<u32>, duid: &DhcpDuid) -> Result {
        let iaid = iaid.unwrap_or_else(|| {
            u32::from_be(dhcp_identifier_set_iaid(
                self.dev.borrow().as_ref(),
                &self.hw_addr.borrow(),
                true,
            ))
        });
        self.client_id.borrow_mut().set_iaid_duid(iaid, duid)
    }

    /// Without an `iaid`, here and below, it is made from the name or the address of the interface.
    pub fn set_iaid_duid_llt(&self, iaid: Option<u32>, llt_time: Usec) -> Result {
        self.assert_stopped()?;
        let mut duid = DhcpDuid::default();
        duid.set_llt(self.hw_addr.borrow().bytes(), self.arp_type.get(), llt_time)?;
        self.set_iaid_duid(iaid, &duid)
    }

    pub fn set_iaid_duid_ll(&self, iaid: Option<u32>) -> Result {
        self.assert_stopped()?;
        let mut duid = DhcpDuid::default();
        duid.set_ll(self.hw_addr.borrow().bytes(), self.arp_type.get())?;
        self.set_iaid_duid(iaid, &duid)
    }

    pub fn set_iaid_duid_en(&self, iaid: Option<u32>) -> Result {
        self.assert_stopped()?;
        let mut duid = DhcpDuid::default();
        duid.set_en()?;
        self.set_iaid_duid(iaid, &duid)
    }

    pub fn set_iaid_duid_uuid(&self, iaid: Option<u32>) -> Result {
        self.assert_stopped()?;
        let mut duid = DhcpDuid::default();
        duid.set_uuid()?;
        self.set_iaid_duid(iaid, &duid)
    }

    pub fn set_iaid_duid_raw(&self, iaid: Option<u32>, duid_type: u16, duid_data: &[u8]) -> Result {
        self.assert_stopped()?;
        let mut duid = DhcpDuid::default();
        duid.set(duid_type, duid_data)?;
        self.set_iaid_duid(iaid, &duid)
    }

    /// Accepts a lease right after the first message. Has no effect on an anonymous client.
    pub fn set_rapid_commit(&self, rapid_commit: bool) {
        self.rapid_commit.set(!self.anonymize.get() && rapid_commit);
    }

    pub fn set_hostname(&self, hostname: Option<&str>) -> Result {
        self.assert_stopped()?;
        let valid =
            |h: &str| hostname_is_valid(h, ValidHostnameFlags::empty()) && dns_name_is_valid(h);
        if hostname.is_some_and(|h| !valid(h)) {
            return Err(Errno::EINVAL);
        }
        *self.hostname.borrow_mut() = hostname.map(Into::into);
        Ok(())
    }

    pub fn set_vendor_class_identifier(&self, vci: Option<&str>) -> Result {
        self.assert_stopped()?;
        *self.vendor_class_identifier.borrow_mut() = vci.map(Into::into);
        Ok(())
    }

    /// Where a description of the device is, RFC 8520.
    pub fn set_mud_url(&self, mudurl: &str) -> Result {
        self.assert_stopped()?;
        if mudurl.len() > 255 || !http_url_is_valid(mudurl) {
            return Err(Errno::EINVAL);
        }
        *self.mudurl.borrow_mut() = Some(mudurl.into());
        Ok(())
    }

    /// Each with a length of 1 to 255.
    pub fn set_user_class<T: AsRef<[u8]>>(&self, user_class: &[T]) -> Result {
        self.assert_stopped()?;
        if user_class
            .iter()
            .any(|c| !(1..=255).contains(&c.as_ref().len()))
        {
            return Err(Errno::EINVAL);
        }
        *self.user_class.borrow_mut() = user_class.iter().map(|c| c.as_ref().to_vec()).collect();
        Ok(())
    }

    pub fn set_client_port(&self, port: u16) -> Result {
        self.assert_stopped()?;
        self.port.set(port);
        Ok(())
    }

    /// Of the server.
    pub fn set_port(&self, port: u16) -> Result {
        self.assert_stopped()?;
        self.server_port.set(port);
        Ok(())
    }

    /// Is possible at any time, as the lease may change it.
    pub fn set_mtu(&self, mtu: u32) -> Result {
        if mtu < IPV4_MIN_MTU {
            return Err(Errno::ERANGE);
        }
        self.mtu.set(mtu);
        Ok(())
    }

    /// How often to ask for an offer. `u64::MAX` for no limit.
    pub fn set_max_attempts(&self, max_attempts: u64) -> Result {
        self.assert_stopped()?;
        self.max_discover_attempts.set(max_attempts);
        Ok(())
    }

    /// Are added to all requests as they are.
    pub fn set_extra_options(&self, options: Option<Rc<Tlv>>) -> Result {
        self.assert_stopped()?;
        *self.extra_options.borrow_mut() = options;
        Ok(())
    }

    /// The content of the option VENDOR_SPECIFIC_INFORMATION.
    pub fn set_vendor_options(&self, options: Option<Rc<Tlv>>) -> Result {
        self.assert_stopped()?;
        *self.vendor_options.borrow_mut() = options;
        Ok(())
    }

    /// `EADDRNOTAVAIL` if there is none.
    pub fn get_lease(&self) -> Result<Rc<DhcpLease>> {
        self.lease.borrow().clone().ok_or(Errno::EADDRNOTAVAIL)
    }

    pub fn set_ip_service_type(&self, service_type: u8) -> Result {
        self.assert_stopped()?;
        self.ip_service_type.set(service_type);
        Ok(())
    }

    pub fn set_socket_priority(&self, socket_priority: i32) -> Result {
        self.assert_stopped()?;
        self.socket_priority.set(socket_priority);
        Ok(())
    }

    /// For servers that do not send one.
    pub fn set_fallback_lease_lifetime(&self, fallback_lease_lifetime: Usec) -> Result {
        self.assert_stopped()?;
        if fallback_lease_lifetime == 0 {
            return Err(Errno::EINVAL);
        }
        self.fallback_lease_lifetime.set(fallback_lease_lifetime);
        Ok(())
    }

    pub fn set_bootp(&self, bootp: bool) -> Result {
        self.assert_stopped()?;
        self.bootp.set(bootp);
        Ok(())
    }

    /// Whether to tell the server when the client is stopped.
    pub fn set_send_release(&self, enable: bool) {
        self.send_release.set(enable);
    }

    fn client_set_state(self: &Rc<Self>, m: &mut M, state: DhcpState) {
        if self.state.get() == state {
            return;
        }
        log_dhcp_client!(self, "State changed: {} -> {}", self.state.get(), state);
        self.state.set(state);
        match state {
            // The next DHCPDISCOVER is the first of a new cycle.
            DhcpState::Stopped | DhcpState::Bound => self.discover_attempt.set(0),
            // The next DHCPREQUEST is the first in this state.
            DhcpState::Rebooting
            | DhcpState::Requesting
            | DhcpState::Renewing
            | DhcpState::Rebinding => {
                self.request_attempt.set(0);
            }
            _ => {}
        }
        let callback = self.state_callback.borrow().clone();
        if let Some(callback) = callback {
            callback(m, self, state);
        }
    }

    pub fn get_state(&self) -> DhcpState {
        self.state.get()
    }

    fn client_notify(self: &Rc<Self>, m: &mut M, event: DhcpClientEvent) -> Result {
        let callback = self.callback.borrow().clone();
        callback.map_or(Ok(()), |callback| callback(m, self, event))
    }

    fn client_disable_event_sources(&self, m: &mut M) {
        let e = m.event_loop();
        event_source_disable_unref(e, &self.receive_message);
        for timer in [
            &self.timeout_resend,
            &self.timeout_t1,
            &self.timeout_t2,
            &self.timeout_expire,
        ] {
            event_source_disable(e, timer);
        }
    }

    fn client_initialize(self: &Rc<Self>, m: &mut M) {
        let e = m.event_loop();
        let timers = [
            &self.timeout_resend,
            &self.timeout_t1,
            &self.timeout_t2,
            &self.timeout_expire,
        ];
        for source in timers.into_iter().chain([&self.receive_message]) {
            event_source_disable_unref(e, source);
        }
        self.client_set_state(m, DhcpState::Stopped);
        self.xid.set(0);
        self.lease.take();
    }

    fn client_stop(self: &Rc<Self>, m: &mut M, error: Option<Errno>) {
        if self.is_running() {
            match error {
                Some(e) => {
                    log_dhcp_client_errno!(self, e, "STOPPED");
                }
                None => log_dhcp_client!(self, "STOPPED"),
            }
            let _ = self.client_notify(
                m,
                error.map_or(DhcpClientEvent::Stop, DhcpClientEvent::Error),
            );
        } else if let Some(e) = error {
            log_dhcp_client_errno!(self, e, "FAILED");
            let _ = self.client_notify(m, DhcpClientEvent::Error(e));
        }
        self.client_initialize(m);
    }

    fn client_timeout_resend(self: &Rc<Self>, m: &mut M) -> Result {
        if let Err(e) = self.client_resend(m) {
            self.client_stop(m, Some(e));
        }
        Ok(())
    }

    /// Sends the message of the state, and prepares to do it again. An error means that the client has to stop.
    fn client_resend(self: &Rc<Self>, m: &mut M) -> Result {
        let time_now = m.event_loop().now(libc::CLOCK_BOOTTIME);

        let state = match self.state.get() {
            DhcpState::Init => DhcpState::Selecting,
            DhcpState::InitReboot => DhcpState::Rebooting,
            state => state,
        };
        self.client_set_state(m, state);

        let next_timeout = match state {
            DhcpState::Renewing => {
                client_compute_reacquisition_timeout(time_now, self.t2_time.get())
            }
            DhcpState::Rebinding => {
                client_compute_reacquisition_timeout(time_now, self.expire_time.get())
            }
            DhcpState::Selecting => {
                if self.discover_attempt.get() >= self.max_discover_attempts.get() {
                    return Err(Errno::ETIMEDOUT);
                }
                self.discover_attempt.set(self.discover_attempt.get() + 1);
                client_compute_request_timeout(self.discover_attempt.get())
            }
            DhcpState::Rebooting => {
                if self.request_attempt.get() >= MAX_REQUEST_ATTEMPTS_ON_REBOOTING {
                    return self.client_restart_after_requests(m);
                }
                self.request_attempt.set(self.request_attempt.get() + 1);
                // There is nothing about this in the RFC. Shorter, to boot faster.
                client_compute_request_timeout(self.request_attempt.get()) / 4
            }
            DhcpState::Requesting => {
                if self.request_attempt.get() >= MAX_REQUEST_ATTEMPTS {
                    return self.client_restart_after_requests(m);
                }
                self.request_attempt.set(self.request_attempt.get() + 1);
                client_compute_request_timeout(self.request_attempt.get())
            }
            // There are no timers in the other ones.
            _ => return Ok(()),
        };
        self.reset_resend_timer(m, next_timeout, 10 * USEC_PER_MSEC)?;

        match self.state.get() {
            DhcpState::Selecting => {
                let r = self.dhcp_client_send_message(m, DHCP_DISCOVER);
                if self.discover_attempt.get() >= self.max_discover_attempts.get() {
                    r?;
                }
                if self.discover_attempt.get() >= TRANSIENT_FAILURE_ATTEMPTS {
                    let _ = self.client_notify(m, DhcpClientEvent::TransientFailure);
                }
            }
            state @ (DhcpState::Rebooting
            | DhcpState::Requesting
            | DhcpState::Renewing
            | DhcpState::Rebinding) => {
                let max = if state == DhcpState::Rebooting {
                    MAX_REQUEST_ATTEMPTS_ON_REBOOTING
                } else {
                    MAX_REQUEST_ATTEMPTS
                };
                let r = self.dhcp_client_send_message(m, DHCP_REQUEST);
                if r.is_err() && self.request_attempt.get() >= max {
                    return self.client_restart_after_requests(m);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// RFC 2131, section 3.1.5: without an answer the client starts again from the beginning.
    fn client_restart_after_requests(self: &Rc<Self>, m: &mut M) -> Result {
        log_dhcp_client!(self, "Max REQUEST attempts reached. Restarting...");
        self.client_restart(m)
    }

    fn reset_resend_timer(self: &Rc<Self>, m: &mut M, usec: Usec, accuracy: Usec) -> Result {
        event_reset_time_relative(
            m.event_loop(),
            &self.timeout_resend,
            libc::CLOCK_BOOTTIME,
            usec,
            accuracy,
            weak_handler(self, Self::client_timeout_resend),
            self.event_priority.get().unwrap_or_default(),
            "dhcp4-resend-timer",
        )
        .map(drop)
    }

    fn client_initialize_time_events(self: &Rc<Self>, m: &mut M) -> Result {
        self.reset_resend_timer(m, self.start_delay.get(), 0)
    }

    fn client_start_delayed(self: &Rc<Self>, m: &mut M) -> Result {
        self.client_disable_event_sources(m);
        self.lease.take();

        self.xid.set(random_u32());
        self.start_time.set(now(libc::CLOCK_BOOTTIME));

        if self.state.get() != DhcpState::InitReboot {
            self.client_set_state(m, DhcpState::Init);
        }
        self.client_initialize_time_events(m)
    }

    fn client_start(self: &Rc<Self>, m: &mut M) -> Result {
        self.start_delay.set(0);
        self.client_start_delayed(m)
    }

    /// After a DHCPNAK, or if there was no reply at all.
    fn client_restart(self: &Rc<Self>, m: &mut M) -> Result {
        if matches!(
            self.state.get(),
            DhcpState::Bound | DhcpState::Renewing | DhcpState::Rebinding
        ) {
            let _ = self.client_notify(m, DhcpClientEvent::Expired);
            // The callback may have stopped the client.
            if !self.is_running() {
                return Ok(());
            }
        }

        // The host is in another network than before, or somebody else has the address now. There is no reason to wait.
        if self.state.get() == DhcpState::Rebooting {
            return self.client_start(m);
        }

        let delay = self.start_delay.get().saturating_mul(2);
        self.start_delay
            .set(delay.clamp(RESTART_AFTER_NAK_MIN_USEC, RESTART_AFTER_NAK_MAX_USEC));
        log_dhcp_client!(
            self,
            "REBOOT in {}",
            format_timespan(self.start_delay.get(), USEC_PER_SEC)
        );
        self.client_start_delayed(m)
    }

    fn client_timeout_expire(self: &Rc<Self>, m: &mut M) -> Result {
        log_dhcp_client!(self, "EXPIRED");
        let _ = self.client_notify(m, DhcpClientEvent::Expired);
        // The callback may have stopped the client.
        if self.is_running()
            && let Err(e) = self.client_start(m)
        {
            self.client_stop(m, Some(e));
        }
        Ok(())
    }

    fn client_timeout_t2(self: &Rc<Self>, m: &mut M) -> Result {
        // Replies to the requests to one server are ignored from now on, even if no request to all can be sent.
        event_source_disable_unref(m.event_loop(), &self.receive_message);
        self.client_set_state(m, DhcpState::Rebinding);
        self.client_timeout_resend(m)
    }

    fn client_timeout_t1(self: &Rc<Self>, m: &mut M) -> Result {
        self.client_set_state(m, DhcpState::Renewing);
        self.client_timeout_resend(m)
    }

    fn client_enter_requesting(self: &Rc<Self>, m: &mut M) -> Result {
        self.client_disable_event_sources(m);
        self.client_set_state(m, DhcpState::Requesting);

        let delay = self.get_lease()?.ipv6_only_preferred_usec;
        if self.is_waiting_for_ipv6_connectivity() {
            if self.ipv6_acquired.get() {
                log_dhcp_client!(
                    self,
                    "Received an OFFER with IPv6-only preferred option, and the host already acquired IPv6 connectivity, stopping DHCPv4 client."
                );
                self.stop(m);
                return Ok(());
            }
            log_dhcp_client!(
                self,
                "Received an OFFER with IPv6-only preferred option, delaying to send REQUEST with {}.",
                format_timespan(delay, USEC_PER_SEC)
            );
        }
        self.reset_resend_timer(m, delay, 0)
    }

    fn client_set_lease_timeouts(self: &Rc<Self>, m: &mut M, lease: &DhcpLease) -> Result {
        let e = m.event_loop();
        if lease.get_lifetime()? == USEC_INFINITY {
            for timer in [&self.timeout_t1, &self.timeout_t2, &self.timeout_expire] {
                event_source_disable(e, timer);
            }
            return Ok(());
        }

        let clock = libc::CLOCK_BOOTTIME;
        let time_now = e.now(clock);
        let expire_time = lease.get_lifetime_timestamp(clock)?;
        // RFC 2131, section 4.4.5: these should not be the same for all hosts.
        let t1_time = usec_sub_signed(lease.get_t1_timestamp(clock)?, random_fuzz());
        let t2_time = usec_sub_signed(lease.get_t2_timestamp(clock)?, random_fuzz()).max(t1_time);
        self.expire_time.set(expire_time);
        self.t1_time.set(t1_time);
        self.t2_time.set(t2_time);

        let priority = self.event_priority.get().unwrap_or_default();
        let accuracy = 10 * USEC_PER_MSEC;
        let left = |t: Usec| format_timespan(usec_sub_unsigned(t, time_now), USEC_PER_SEC);

        // Of those that have passed already, only the last one matters.
        let handler = weak_handler(self, Self::client_timeout_expire);
        event_reset_time(
            e,
            &self.timeout_expire,
            clock,
            expire_time,
            accuracy,
            handler,
            priority,
            "dhcp4-lifetime",
        )?;
        if expire_time <= time_now {
            return Ok(());
        }
        log_dhcp_client!(self, "lease expires in {}", left(expire_time));

        let handler = weak_handler(self, Self::client_timeout_t2);
        event_reset_time(
            e,
            &self.timeout_t2,
            clock,
            t2_time,
            accuracy,
            handler,
            priority,
            "dhcp4-t2-timeout",
        )?;
        if t2_time <= time_now {
            return Ok(());
        }
        log_dhcp_client!(self, "T2 expires in {}", left(t2_time));

        let handler = weak_handler(self, Self::client_timeout_t1);
        event_reset_time(
            e,
            &self.timeout_t1,
            clock,
            t1_time,
            accuracy,
            handler,
            priority,
            "dhcp4-t1-timer",
        )?;
        if t1_time > time_now {
            log_dhcp_client!(self, "T1 expires in {}", left(t1_time));
        }
        Ok(())
    }

    fn client_enter_bound(self: &Rc<Self>, m: &mut M, lease: DhcpLease) -> Result {
        let lease = Rc::new(lease);
        let old = self.lease.replace(Some(lease.clone()));
        let event = match (self.state.get(), old) {
            (DhcpState::Renewing | DhcpState::Rebinding, Some(old)) if old.equal(&lease) => {
                DhcpClientEvent::Renew
            }
            (DhcpState::Renewing | DhcpState::Rebinding, _) => DhcpClientEvent::IpChange,
            _ => DhcpClientEvent::IpAcquire,
        };

        self.client_disable_event_sources(m);
        self.start_delay.set(0);
        self.client_set_state(m, DhcpState::Bound);
        self.last_addr.set(lease.address);
        self.client_set_lease_timeouts(m, &lease)
            .map_err(|e| log_dhcp_client_errno!(self, e, "Failed to set lease timeouts"))?;

        let _ = self.client_notify(m, event);
        Ok(())
    }

    fn client_handle_message(
        self: &Rc<Self>,
        m: &mut M,
        message: &[u8],
        timestamp: TripleTimestamp,
    ) -> Result {
        match dhcp_client_parse_message(self, message) {
            Err(e) if errno_is_resource(e) => Err(e),
            Err(_) => Ok(()),
            Ok(DhcpReply::Offer(mut lease)) => {
                lease.set_timestamp(timestamp);
                self.lease.replace(Some(Rc::new(lease)));
                // The callback may refuse the server, or have stopped the client.
                if self.client_notify(m, DhcpClientEvent::Selecting).is_err() || !self.is_running()
                {
                    return Ok(());
                }
                self.client_enter_requesting(m)
            }
            Ok(DhcpReply::Ack(mut lease)) => {
                lease.set_timestamp(timestamp);
                self.client_enter_bound(m, lease)
            }
            Ok(DhcpReply::Nak) => self.client_restart(m),
        }
    }

    /// Reads from the socket, which is a packet socket if `raw`.
    pub(crate) fn client_receive_message(self: &Rc<Self>, m: &mut M, raw: bool) -> Result {
        let ignore = |e| errno_is_transient(e) || errno_is_disconnect(e);
        let kind = if raw { "RAW" } else { "UDP" };

        let fd = event_source_get_io_fd(m.event_loop(), &self.receive_message)?;
        let buflen = match next_datagram_size_fd(fd) {
            Ok(n) => n,
            Err(e) if ignore(e) => return Ok(()),
            Err(e) => {
                log_dhcp_client_errno!(
                    self,
                    e,
                    "Failed to determine datagram size to read, ignoring"
                );
                return Ok(());
            }
        };
        let mut buf = vec![0; buflen];
        let control_size =
            cmsg_space(size_of::<libc::timeval>()) + cmsg_space(size_of::<libc::tpacket_auxdata>());
        let received = match recvmsg_safe(fd, &mut buf, control_size, libc::MSG_DONTWAIT) {
            Ok(r) => r,
            Err(e) if ignore(e) => return Ok(()),
            Err(e) => {
                log_dhcp_client_errno!(
                    self,
                    e,
                    "Could not receive message from {} socket, ignoring",
                    kind
                );
                return Ok(());
            }
        };
        buf.truncate(received.size);

        let mut payload = buf.as_slice();
        if raw {
            // The status is the first member of struct tpacket_auxdata. Packets from the same machine may not have a checksum yet.
            let status = received
                .find(libc::SOL_PACKET, libc::PACKET_AUXDATA)
                .and_then(|data| data.first_chunk());
            let status = status.map_or(0, |s| u32::from_ne_bytes(*s));
            let checksum = status & libc::TP_STATUS_CSUMNOTREADY == 0;
            match udp_packet_verify(payload, self.port.get(), checksum) {
                Ok(p) => payload = p,
                Err(_) => return Ok(()),
            }
        }

        log_dhcp_client!(self, "Received message from {} socket, processing.", kind);
        if let Err(e) =
            self.client_handle_message(m, payload, triple_timestamp_from_cmsg(&received))
        {
            self.client_stop(m, Some(e));
        }
        Ok(())
    }

    /// Does nothing unless there is a lease from DHCP.
    pub fn send_renew(self: &Rc<Self>, m: &mut M) -> Result {
        if self.state.get() != DhcpState::Bound || self.bootp.get() {
            return Ok(());
        }
        self.client_set_state(m, DhcpState::Renewing);
        self.start_delay.set(0);
        self.client_initialize_time_events(m)
    }

    pub fn is_running(&self) -> bool {
        self.state.get() != DhcpState::Stopped
    }

    pub fn start(self: &Rc<Self>, m: &mut M) -> Result {
        if self.event_priority.get().is_none()
            || self.ifindex.get() <= 0
            || hw_addr_is_null(&self.bcast_addr.borrow())
        {
            return Err(Errno::EINVAL);
        }
        if !self.client_id.borrow().is_set() {
            self.set_iaid_duid_en(None)?;
        }

        // RFC 7844, section 3.3: a client that does not want to be recognized has to ask for a new address.
        if !self.last_addr.get().is_unspecified() && !self.anonymize.get() && !self.bootp.get() {
            self.client_set_state(m, DhcpState::InitReboot);
        }

        // The RFC wants a random delay of up to ten seconds here, which would make booting slow.
        self.client_start(m)?;
        log_dhcp_client!(self, "STARTED on ifindex {}", self.ifindex.get());
        Ok(())
    }

    /// Tells the server that some other host has the address, and starts again to get a different one.
    pub fn send_decline(self: &Rc<Self>, m: &mut M) -> Result {
        if !self.is_running() || self.lease.borrow().is_none() || self.bootp.get() {
            return Ok(());
        }
        self.dhcp_client_send_message(m, DHCP_DECLINE)?;
        self.client_restart(m)
    }

    fn client_send_release(self: &Rc<Self>, m: &mut M) -> Result {
        if !self.send_release.get()
            || !self.is_running()
            || self.lease.borrow().is_none()
            || self.bootp.get()
        {
            return Ok(());
        }
        self.dhcp_client_send_message(m, DHCP_RELEASE)
    }

    /// Removes all sources from the loop as well.
    pub fn stop(self: &Rc<Self>, m: &mut M) {
        let _ = self.client_send_release(m);
        self.client_stop(m, None);
    }

    /// `sd_dhcp_client_unref()` of the last reference: stops without telling the server or the callback, only that for the state.
    pub fn free(self: &Rc<Self>, m: &mut M) {
        log_dhcp_client!(self, "FREE");
        self.client_initialize(m);
    }

    /// Whether the request is delayed as the server prefers hosts to have no IPv4, RFC 8925. Upstream does not do that for an address
    /// that the host had before or has already, since the lease would have to be renewed and released without it.
    pub fn is_waiting_for_ipv6_connectivity(&self) -> bool {
        self.state.get() == DhcpState::Requesting
            && self.request_attempt.get() == 0
            && self
                .lease
                .borrow()
                .as_ref()
                .is_some_and(|lease| lease.ipv6_only_preferred_usec > 0)
    }

    /// Tells the client whether the host has IPv6, in which case it stops if it waits for that.
    pub fn set_ipv6_connectivity(self: &Rc<Self>, m: &mut M, have: bool) {
        self.ipv6_acquired.set(have);
        if have && self.is_waiting_for_ipv6_connectivity() {
            log_dhcp_client!(
                self,
                "Acquired IPv6 connectivity before sending REQUEST, stopping DHCPv4 client."
            );
            self.stop(m);
        }
    }

    pub fn attach_event(&self, priority: i64) -> Result {
        self.assert_stopped()?;
        if self.event_priority.get().is_some() {
            return Err(Errno::EBUSY);
        }
        self.event_priority.set(Some(priority));
        Ok(())
    }

    pub fn detach_event(&self) -> Result {
        self.assert_stopped()?;
        self.event_priority.set(None);
        Ok(())
    }

    pub fn attach_device(&self, dev: Option<Device>) {
        *self.dev.borrow_mut() = dev;
    }
}
