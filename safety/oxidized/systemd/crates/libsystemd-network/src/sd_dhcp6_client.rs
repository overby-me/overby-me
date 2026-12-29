//! The client of DHCPv6, RFC 8415. It gets addresses and prefixes, or only information such as DNS servers.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::net::Ipv6Addr;
use std::rc::Rc;

use indexmap::IndexMap;
use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::ether_addr_util::{ETH_ALEN, HwAddrData, INFINIBAND_ALEN};
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::in_addr_util::in6_addr_is_link_local;
use sd_basic::random_util::{random_bytes, random_u64_range};
use sd_basic::socket_address::Sockaddr;
use sd_basic::socket_util::{
    IfnameValidFlags, cmsg_space, ifname_valid_full, next_datagram_size_fd, recvmsg_safe,
};
use sd_basic::time::{
    TripleTimestamp, USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan, now,
    usec_add, usec_sub_unsigned,
};
use sd_basic::web_util::http_url_is_valid;
use sd_basic::{Errno, Result};
use sd_device::Device;
use sd_event::{Enabled, HasEventLoop, SourceId};

use crate::dhcp6_network::{dhcp6_network_bind_udp_socket, dhcp6_network_send_udp_socket};
use crate::dhcp6_option::*;
use crate::dhcp6_protocol::*;
use crate::dns_domain::dns_name_is_valid;
use crate::event_util::{
    event_reset_time, event_reset_time_relative, event_source_disable, event_source_disable_unref,
    event_source_get_io_fd, weak_handler,
};
use crate::network_common::{Ifname, triple_timestamp_from_cmsg};
use crate::sd_dhcp_duid::{DhcpDuid, dhcp_identifier_set_iaid};
use crate::sd_dhcp6_lease::Dhcp6Lease;
use crate::sd_dhcp6_protocol::*;

macro_rules! log_dhcp6_client {
    ($client:expr, $($arg:tt)+) => { $crate::log_interface_prefix_full!("DHCPv6 client: ", $client, $($arg)+) };
}
/// The description of the error is appended.
macro_rules! log_dhcp6_client_errno {
    ($client:expr, $error:expr, $($arg:tt)+) => {
        $crate::log_interface_prefix_full_errno!("DHCPv6 client: ", $client, $error, $($arg)+)
    };
}
/// For errors that no system call reported: evaluates to the error, which is not part of the message.
macro_rules! log_dhcp6_client_synthetic {
    ($client:expr, $error:expr, $($arg:tt)+) => {{
        $crate::sd_dhcp6_client::log_dhcp6_client!($client, $($arg)+);
        $error
    }};
}
/// Only sets `ERRNO=`, for messages that do not say what the error is.
macro_rules! log_dhcp6_client_errno_field {
    ($client:expr, $error:expr, $format:literal $($arg:tt)*) => {{
        let error = $error;
        $crate::network_common::log_interface(
            $client.ifname(), sd_basic::log::Cause::Field(error), (file!(), line!(), module_path!()),
            format_args!(concat!("DHCPv6 client: ", $format) $($arg)*));
        error
    }};
}
pub(crate) use {
    log_dhcp6_client, log_dhcp6_client_errno, log_dhcp6_client_errno_field,
    log_dhcp6_client_synthetic,
};

bitflags::bitflags! {
    /// What to ask the server for: addresses and prefixes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Dhcp6RequestIa: u32 {
        const NA = 1 << 0;
        const PD = 1 << 2;
    }
}

/// `SD_DHCP6_CLIENT_EVENT_*`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dhcp6ClientEvent {
    Stop,
    /// The lease has expired, or the server does not know it any more.
    ResendExpire,
    RetransMax,
    IpAcquire,
    InformationRequest,
    /// Upstream has negative numbers for that.
    Error(Errno),
}

pub type Dhcp6ClientCallback<M> = Rc<dyn Fn(&mut M, &Rc<Dhcp6Client<M>>, Dhcp6ClientEvent)>;
pub type Dhcp6ClientStateCallback<M> = Rc<dyn Fn(&mut M, &Rc<Dhcp6Client<M>>, Dhcp6State)>;

pub struct Dhcp6Client<M> {
    ifindex: Cell<i32>,
    ifname: Ifname,
    local_address: Cell<Ipv6Addr>,
    hw_addr: RefCell<HwAddrData>,
    arp_type: Cell<u16>,

    event_priority: Cell<Option<i64>>,
    receive_message: Cell<Option<SourceId>>,
    timeout_resend: Cell<Option<SourceId>>,
    timeout_expire: Cell<Option<SourceId>>,
    timeout_t1: Cell<Option<SourceId>>,
    timeout_t2: Cell<Option<SourceId>>,

    dev: RefCell<Option<Device>>,

    pub(crate) state: Cell<Dhcp6State>,
    information_request: Cell<bool>,
    information_request_time_usec: Cell<Usec>,
    pub(crate) information_refresh_time_usec: Cell<Usec>,
    transaction_id: Cell<[u8; 3]>,
    transaction_start: Cell<Usec>,
    retransmit_time: Cell<Usec>,
    retransmit_count: Cell<u8>,

    iaid_set: Cell<bool>,
    pub(crate) ia_na: RefCell<Dhcp6Ia>,
    pub(crate) ia_pd: RefCell<Dhcp6Ia>,
    request_ia: Cell<Dhcp6RequestIa>,
    pub(crate) duid: RefCell<DhcpDuid>,
    req_opts: RefCell<BTreeSet<u16>>,
    fqdn: RefCell<Option<String>>,
    mudurl: RefCell<Option<String>>,
    user_class: RefCell<Vec<String>>,
    vendor_class: RefCell<Vec<String>>,
    extra_options: RefCell<IndexMap<u16, Rc<Dhcp6Option>>>,
    vendor_options: RefCell<Vec<Rc<Dhcp6Option>>>,
    rapid_commit: Cell<bool>,

    lease: RefCell<Option<Rc<Dhcp6Lease>>>,

    callback: RefCell<Option<Dhcp6ClientCallback<M>>>,
    state_callback: RefCell<Option<Dhcp6ClientStateCallback<M>>>,
    send_release: Cell<bool>,
}

fn client_timeout_compute_random(val: Usec) -> Usec {
    usec_sub_unsigned(val, random_u64_range(val / 10))
}

fn check_class(class: &[String]) -> Result {
    let valid = |s: &String| !s.is_empty() && s.len() <= u16::MAX.into();
    if class.is_empty() || !class.iter().all(valid) {
        Err(Errno::EINVAL)
    } else {
        Ok(())
    }
}

impl<M: HasEventLoop + 'static> Dhcp6Client<M> {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            ifindex: Cell::new(-1),
            ifname: Ifname::default(),
            local_address: Cell::new(Ipv6Addr::UNSPECIFIED),
            hw_addr: RefCell::default(),
            arp_type: Cell::new(0),
            event_priority: Cell::new(None),
            receive_message: Cell::new(None),
            timeout_resend: Cell::new(None),
            timeout_expire: Cell::new(None),
            timeout_t1: Cell::new(None),
            timeout_t2: Cell::new(None),
            dev: RefCell::new(None),
            state: Cell::new(Dhcp6State::Stopped),
            information_request: Cell::new(false),
            information_request_time_usec: Cell::new(0),
            information_refresh_time_usec: Cell::new(0),
            transaction_id: Cell::new([0; 3]),
            transaction_start: Cell::new(0),
            retransmit_time: Cell::new(0),
            retransmit_count: Cell::new(0),
            iaid_set: Cell::new(false),
            ia_na: RefCell::new(Dhcp6Ia::new(SD_DHCP6_OPTION_IA_NA)),
            ia_pd: RefCell::new(Dhcp6Ia::new(SD_DHCP6_OPTION_IA_PD)),
            request_ia: Cell::new(Dhcp6RequestIa::NA | Dhcp6RequestIa::PD),
            duid: RefCell::default(),
            req_opts: RefCell::default(),
            fqdn: RefCell::new(None),
            mudurl: RefCell::new(None),
            user_class: RefCell::default(),
            vendor_class: RefCell::default(),
            extra_options: RefCell::default(),
            vendor_options: RefCell::default(),
            rapid_commit: Cell::new(true),
            lease: RefCell::new(None),
            callback: RefCell::new(None),
            state_callback: RefCell::new(None),
            send_release: Cell::new(false),
        })
    }

    pub fn set_callback(&self, callback: Option<Dhcp6ClientCallback<M>>) {
        *self.callback.borrow_mut() = callback;
    }

    /// `dhcp6_client_set_state_callback()`
    pub fn set_state_callback(&self, callback: Option<Dhcp6ClientStateCallback<M>>) {
        *self.state_callback.borrow_mut() = callback;
    }

    /// Most of the settings can only be changed while the client is stopped.
    fn assert_stopped(&self) -> Result {
        if self.is_running() {
            Err(Errno::EBUSY)
        } else {
            Ok(())
        }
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

    /// `sd_dhcp6_client_get_ifname()`
    pub fn ifname(&self) -> Result<String> {
        self.ifname.get(self.ifindex.get())
    }

    pub fn set_local_address(&self, local_address: Ipv6Addr) -> Result {
        self.assert_stopped()?;
        if !in6_addr_is_link_local(local_address) {
            return Err(Errno::EINVAL);
        }
        self.local_address.set(local_address);
        Ok(())
    }

    /// The address is used only when the DUID or the IAID is set, so it may change while the client is running.
    pub fn set_mac(&self, addr: &[u8], arp_type: u16) -> Result {
        let expected = match arp_type {
            libc::ARPHRD_ETHER => ETH_ALEN,
            libc::ARPHRD_INFINIBAND => INFINIBAND_ALEN,
            _ => {
                self.arp_type.set(libc::ARPHRD_NONE);
                *self.hw_addr.borrow_mut() = HwAddrData::default();
                return Ok(());
            }
        };
        if addr.len() != expected {
            return Err(Errno::EINVAL);
        }
        self.arp_type.set(arp_type);
        *self.hw_addr.borrow_mut() = HwAddrData::new(addr)?;
        Ok(())
    }

    /// Adds a prefix that we would like to get. Without one, those that were added are forgotten.
    pub fn set_prefix_delegation_hint(&self, prefixlen: u8, pd_prefix: Option<Ipv6Addr>) -> Result {
        self.assert_stopped()?;
        let Some(address) = pd_prefix else {
            self.ia_pd.borrow_mut().addresses.clear();
            return Ok(());
        };
        if !(1..=128).contains(&prefixlen) {
            return Err(Errno::EINVAL);
        }
        let prefix = Dhcp6Address {
            address,
            prefixlen,
            lifetime_preferred: 0,
            lifetime_valid: 0,
        };
        self.ia_pd.borrow_mut().addresses.push_front(prefix);
        Ok(())
    }

    /// Without an option, those that were added are forgotten.
    pub fn add_vendor_option(&self, v: Option<&Rc<Dhcp6Option>>) -> Result {
        self.assert_stopped()?;
        let mut options = self.vendor_options.borrow_mut();
        match v {
            None => options.clear(),
            Some(v) if options.iter().any(|o| Rc::ptr_eq(o, v)) => {}
            Some(v) => options.push(v.clone()),
        }
        Ok(())
    }

    fn client_ensure_duid(&self) -> Result {
        if self.duid.borrow().is_set() {
            Ok(())
        } else {
            self.set_duid_en()
        }
    }

    pub fn set_duid_llt(&self, llt_time: Usec) -> Result {
        self.assert_stopped()?;
        let r = self.duid.borrow_mut().set_llt(
            self.hw_addr.borrow().bytes(),
            self.arp_type.get(),
            llt_time,
        );
        r.map_err(|e| log_dhcp6_client_errno!(self, e, "Failed to set DUID-LLT"))
    }

    pub fn set_duid_ll(&self) -> Result {
        self.assert_stopped()?;
        let r = self
            .duid
            .borrow_mut()
            .set_ll(self.hw_addr.borrow().bytes(), self.arp_type.get());
        r.map_err(|e| log_dhcp6_client_errno!(self, e, "Failed to set DUID-LL"))
    }

    pub fn set_duid_en(&self) -> Result {
        self.assert_stopped()?;
        let r = self.duid.borrow_mut().set_en();
        r.map_err(|e| log_dhcp6_client_errno!(self, e, "Failed to set DUID-EN"))
    }

    pub fn set_duid_uuid(&self) -> Result {
        self.assert_stopped()?;
        let r = self.duid.borrow_mut().set_uuid();
        r.map_err(|e| log_dhcp6_client_errno!(self, e, "Failed to set DUID-UUID"))
    }

    pub fn set_duid_raw(&self, duid_type: u16, duid: &[u8]) -> Result {
        self.assert_stopped()?;
        let r = self.duid.borrow_mut().set(duid_type, duid);
        r.map_err(|e| log_dhcp6_client_errno!(self, e, "Failed to set DUID"))
    }

    pub fn set_duid(&self, duid: &DhcpDuid) -> Result {
        self.assert_stopped()?;
        if !duid.is_set() {
            return Err(Errno::EINVAL);
        }
        *self.duid.borrow_mut() = duid.clone();
        Ok(())
    }

    pub fn get_duid(&self) -> Result<DhcpDuid> {
        let duid = self.duid.borrow();
        if duid.is_set() {
            Ok(duid.clone())
        } else {
            Err(Errno::ENODATA)
        }
    }

    pub fn get_duid_as_string(&self) -> Result<String> {
        self.get_duid()?.to_string()
    }

    pub fn set_iaid(&self, iaid: u32) -> Result {
        self.assert_stopped()?;
        self.ia_na.borrow_mut().id = iaid;
        self.ia_pd.borrow_mut().id = iaid;
        self.iaid_set.set(true);
        Ok(())
    }

    fn client_ensure_iaid(&self) -> Result {
        if self.iaid_set.get() {
            return Ok(());
        }
        let iaid =
            dhcp_identifier_set_iaid(self.dev.borrow().as_ref(), &self.hw_addr.borrow(), true);
        self.set_iaid(u32::from_be(iaid))
    }

    pub fn get_iaid(&self) -> Result<u32> {
        if self.iaid_set.get() {
            Ok(self.ia_na.borrow().id)
        } else {
            Err(Errno::ENODATA)
        }
    }

    pub fn set_fqdn(&self, fqdn: Option<&str>) -> Result {
        self.assert_stopped()?;
        if fqdn.is_some_and(|f| {
            !hostname_is_valid(f, ValidHostnameFlags::empty()) || !dns_name_is_valid(f)
        }) {
            return Err(Errno::EINVAL);
        }
        *self.fqdn.borrow_mut() = fqdn.map(Into::into);
        Ok(())
    }

    pub fn set_information_request(&self, enabled: bool) -> Result {
        self.assert_stopped()?;
        self.information_request.set(enabled);
        Ok(())
    }

    pub fn get_information_request(&self) -> bool {
        self.information_request.get()
    }

    /// `EEXIST` if it is requested already.
    pub fn set_request_option(&self, option: u16) -> Result {
        self.assert_stopped()?;
        if !dhcp6_option_can_request(option) {
            return Err(Errno::EINVAL);
        }
        if self.req_opts.borrow_mut().insert(option) {
            Ok(())
        } else {
            Err(Errno::EEXIST)
        }
    }

    pub fn set_request_mud_url(&self, mudurl: &str) -> Result {
        self.assert_stopped()?;
        if mudurl.len() > u8::MAX.into() || !http_url_is_valid(mudurl) {
            return Err(Errno::EINVAL);
        }
        *self.mudurl.borrow_mut() = Some(mudurl.into());
        Ok(())
    }

    pub fn set_request_user_class(&self, user_class: &[String]) -> Result {
        self.assert_stopped()?;
        check_class(user_class)?;
        *self.user_class.borrow_mut() = user_class.to_vec();
        Ok(())
    }

    pub fn set_request_vendor_class(&self, vendor_class: &[String]) -> Result {
        self.assert_stopped()?;
        check_class(vendor_class)?;
        *self.vendor_class.borrow_mut() = vendor_class.to_vec();
        Ok(())
    }

    fn set_request_ia(&self, what: Dhcp6RequestIa, enabled: bool) -> Result {
        self.assert_stopped()?;
        let mut request_ia = self.request_ia.get();
        request_ia.set(what, enabled);
        self.request_ia.set(request_ia);
        Ok(())
    }

    pub fn get_prefix_delegation(&self) -> bool {
        self.request_ia.get().contains(Dhcp6RequestIa::PD)
    }

    pub fn set_prefix_delegation(&self, delegation: bool) -> Result {
        self.set_request_ia(Dhcp6RequestIa::PD, delegation)
    }

    pub fn get_address_request(&self) -> bool {
        self.request_ia.get().contains(Dhcp6RequestIa::NA)
    }

    pub fn set_address_request(&self, request: bool) -> Result {
        self.set_request_ia(Dhcp6RequestIa::NA, request)
    }

    /// `dhcp6_client_set_transaction_id()`, with the first four bytes of a message.
    #[cfg(test)]
    pub(crate) fn set_transaction_id(&self, message: &[u8]) {
        self.transaction_id
            .set(*message[1..].first_chunk().unwrap());
    }

    pub fn set_rapid_commit(&self, enable: bool) -> Result {
        self.assert_stopped()?;
        self.rapid_commit.set(enable);
        Ok(())
    }

    pub fn set_send_release(&self, enable: bool) {
        self.send_release.set(enable);
    }

    /// `ENOMSG` if there is none.
    pub fn get_lease(&self) -> Result<Rc<Dhcp6Lease>> {
        self.lease.borrow().clone().ok_or(Errno::ENOMSG)
    }

    /// `EEXIST` if there is another one with the same code.
    pub fn add_option(&self, v: &Rc<Dhcp6Option>) -> Result {
        match self.extra_options.borrow_mut().entry(v.option) {
            indexmap::map::Entry::Occupied(e) if Rc::ptr_eq(e.get(), v) => Ok(()),
            indexmap::map::Entry::Occupied(_) => Err(Errno::EEXIST),
            indexmap::map::Entry::Vacant(e) => {
                e.insert(v.clone());
                Ok(())
            }
        }
    }

    fn client_set_state(self: &Rc<Self>, m: &mut M, state: Dhcp6State) {
        let old = self.state.get();
        if old == state {
            return;
        }
        log_dhcp6_client!(self, "State changed: {} -> {}", old, state);
        self.state.set(state);

        let callback = self.state_callback.borrow().clone();
        if let Some(callback) = callback {
            callback(m, self, state);
        }
    }

    pub fn get_state(&self) -> Dhcp6State {
        self.state.get()
    }

    fn client_notify(self: &Rc<Self>, m: &mut M, event: Dhcp6ClientEvent) {
        let callback = self.callback.borrow().clone();
        if let Some(callback) = callback {
            callback(m, self, event);
        }
    }

    fn client_cleanup(self: &Rc<Self>, m: &mut M) {
        self.lease.take();

        // Otherwise the client could not be started again to request information, although there is no lease any more.
        self.information_request_time_usec.set(0);
        self.information_refresh_time_usec.set(0);

        event_source_disable(m.event_loop(), &self.receive_message);
        for timer in [
            &self.timeout_resend,
            &self.timeout_expire,
            &self.timeout_t1,
            &self.timeout_t2,
        ] {
            event_source_disable_unref(m.event_loop(), timer);
        }

        self.client_set_state(m, Dhcp6State::Stopped);
    }

    fn client_stop(self: &Rc<Self>, m: &mut M, event: Dhcp6ClientEvent) {
        self.client_notify(m, event);
        self.client_cleanup(m);
    }

    fn client_append_common_options_in_managed_mode(
        &self,
        buf: &mut Vec<u8>,
        ia_na: Option<&Dhcp6Ia>,
        ia_pd: Option<&Dhcp6Ia>,
    ) -> Result {
        if let Some(ia_na) = ia_na.filter(|_| self.get_address_request()) {
            dhcp6_option_append_ia(buf, ia_na)?;
        }
        if let Some(ia_pd) = ia_pd.filter(|_| self.get_prefix_delegation()) {
            dhcp6_option_append_ia(buf, ia_pd)?;
        }
        if self.state.get() != Dhcp6State::Stopping {
            dhcp6_option_append_fqdn(buf, self.fqdn.borrow().as_deref())?;
        }
        dhcp6_option_append_user_class(buf, &self.user_class.borrow())?;
        dhcp6_option_append_vendor_class(buf, &self.vendor_class.borrow())?;
        dhcp6_option_append_vendor_option(buf, &self.vendor_options.borrow())
    }

    fn client_message_type_from_state(&self) -> Result<u8> {
        Ok(match self.state.get() {
            Dhcp6State::InformationRequest => DHCP6_MESSAGE_INFORMATION_REQUEST,
            Dhcp6State::Solicitation => DHCP6_MESSAGE_SOLICIT,
            Dhcp6State::Request => DHCP6_MESSAGE_REQUEST,
            Dhcp6State::Renew => DHCP6_MESSAGE_RENEW,
            Dhcp6State::Rebind => DHCP6_MESSAGE_REBIND,
            Dhcp6State::Stopping => DHCP6_MESSAGE_RELEASE,
            Dhcp6State::Stopped | Dhcp6State::Bound => return Err(Errno::EINVAL),
        })
    }

    fn client_append_oro(&self, buf: &mut Vec<u8>) -> Result {
        let mut req_opts = self.req_opts.borrow().clone();
        match self.state.get() {
            // RFC 8415, sections 21.23 to 21.25: these have to be requested.
            Dhcp6State::InformationRequest => {
                req_opts.extend([
                    SD_DHCP6_OPTION_INFORMATION_REFRESH_TIME,
                    SD_DHCP6_OPTION_INF_MAX_RT,
                ]);
            }
            Dhcp6State::Solicitation => {
                req_opts.insert(SD_DHCP6_OPTION_SOL_MAX_RT);
            }
            Dhcp6State::Stopping => return Ok(()),
            _ => {}
        }
        if req_opts.is_empty() {
            return Ok(());
        }
        let req_opts: Vec<u8> = req_opts.into_iter().flat_map(u16::to_be_bytes).collect();
        dhcp6_option_append(buf, SD_DHCP6_OPTION_ORO, &req_opts)
    }

    fn client_append_mudurl(&self, buf: &mut Vec<u8>) -> Result {
        match &*self.mudurl.borrow() {
            Some(mudurl) if self.state.get() != Dhcp6State::Stopping => {
                dhcp6_option_append(buf, SD_DHCP6_OPTION_MUD_URL_V6, mudurl.as_bytes())
            }
            _ => Ok(()),
        }
    }

    /// `dhcp6_client_send_message()`
    pub(crate) fn send_message(&self, m: &mut M) -> Result {
        let time_now = m.event_loop().now(libc::CLOCK_BOOTTIME);
        let message_type = self.client_message_type_from_state()?;
        let mut buf = vec![message_type];
        buf.extend(self.transaction_id.get());

        match self.state.get() {
            Dhcp6State::InformationRequest => {}
            Dhcp6State::Solicitation => {
                if self.rapid_commit.get() {
                    dhcp6_option_append(&mut buf, SD_DHCP6_OPTION_RAPID_COMMIT, &[])?;
                }
                let (ia_na, ia_pd) = (self.ia_na.borrow(), self.ia_pd.borrow());
                self.client_append_common_options_in_managed_mode(
                    &mut buf,
                    Some(&ia_na),
                    Some(&ia_pd),
                )?;
            }
            state => {
                let lease = self.get_lease()?;
                if state != Dhcp6State::Rebind {
                    let serverid = lease.serverid.as_deref().unwrap_or_default();
                    dhcp6_option_append(&mut buf, SD_DHCP6_OPTION_SERVERID, serverid)?;
                }
                self.client_append_common_options_in_managed_mode(
                    &mut buf,
                    lease.ia_na.as_ref(),
                    lease.ia_pd.as_ref(),
                )?;
            }
        }

        self.client_append_mudurl(&mut buf)?;
        self.client_append_oro(&mut buf)?;
        dhcp6_option_append(
            &mut buf,
            SD_DHCP6_OPTION_CLIENTID,
            self.duid.borrow().get_raw()?,
        )?;
        for j in self.extra_options.borrow().values() {
            dhcp6_option_append(&mut buf, j.option, &j.data)?;
        }

        // RFC 8415, section 21.9: for how long we have been trying, in hundredths of a second.
        let elapsed =
            usec_sub_unsigned(time_now, self.transaction_start.get()) / USEC_PER_MSEC / 10;
        let elapsed = u16::try_from(elapsed).unwrap_or(u16::MAX);
        dhcp6_option_append(
            &mut buf,
            SD_DHCP6_OPTION_ELAPSED_TIME,
            &elapsed.to_be_bytes(),
        )?;

        let fd = event_source_get_io_fd(m.event_loop(), &self.receive_message)?;
        dhcp6_network_send_udp_socket(fd, IN6_ADDR_ALL_DHCP6_RELAY_AGENTS_AND_SERVERS, &buf)?;

        log_dhcp6_client!(
            self,
            "Sent {}",
            dhcp6_message_type_to_string(message_type).unwrap_or("n/a")
        );
        Ok(())
    }

    fn client_timeout_resend(self: &Rc<Self>, m: &mut M) -> Result {
        let state = self.state.get();
        let (init_retransmit_time, max_retransmit_time) = match state {
            Dhcp6State::InformationRequest => (DHCP6_INF_TIMEOUT, DHCP6_INF_MAX_RT),
            Dhcp6State::Solicitation => {
                if self.retransmit_count.get() > 0 && self.lease.borrow().is_some() {
                    let _ = self.client_start_transaction(m, Dhcp6State::Request);
                    return Ok(());
                }
                (DHCP6_SOL_TIMEOUT, DHCP6_SOL_MAX_RT)
            }
            Dhcp6State::Request => {
                if self.retransmit_count.get() >= DHCP6_REQ_MAX_RC {
                    self.client_stop(m, Dhcp6ClientEvent::RetransMax);
                    return Ok(());
                }
                (DHCP6_REQ_TIMEOUT, DHCP6_REQ_MAX_RT)
            }
            // For how long to try is limited by the timers for T2 and for the end of the lease.
            Dhcp6State::Renew => (DHCP6_REN_TIMEOUT, DHCP6_REN_MAX_RT),
            Dhcp6State::Rebind => (DHCP6_REB_TIMEOUT, DHCP6_REB_MAX_RT),
            Dhcp6State::Stopped | Dhcp6State::Stopping | Dhcp6State::Bound => return Ok(()),
        };

        if self.send_message(m).is_ok() {
            self.retransmit_count
                .set(self.retransmit_count.get().wrapping_add(1));
        }

        let mut retransmit_time = self.retransmit_time.get();
        if retransmit_time == 0 {
            retransmit_time = client_timeout_compute_random(init_retransmit_time);
            if state == Dhcp6State::Solicitation {
                retransmit_time += init_retransmit_time / 10;
            }
        } else if retransmit_time > max_retransmit_time / 2 {
            retransmit_time = client_timeout_compute_random(max_retransmit_time);
        } else {
            retransmit_time += client_timeout_compute_random(retransmit_time);
        }
        self.retransmit_time.set(retransmit_time);

        log_dhcp6_client!(
            self,
            "Next retransmission in {}",
            format_timespan(retransmit_time, USEC_PER_SEC)
        );

        let r = event_reset_time_relative(
            m.event_loop(),
            &self.timeout_resend,
            libc::CLOCK_BOOTTIME,
            retransmit_time,
            10 * USEC_PER_MSEC,
            weak_handler(self, Self::client_timeout_resend),
            self.event_priority.get().unwrap_or(0),
            "dhcp6-resend-timer",
        );
        if let Err(e) = r {
            self.client_stop(m, Dhcp6ClientEvent::Error(e));
        }
        Ok(())
    }

    fn client_start_transaction(self: &Rc<Self>, m: &mut M, state: Dhcp6State) -> Result {
        use Dhcp6State::*;
        let valid = matches!(
            (self.state.get(), state),
            (Stopped, InformationRequest | Solicitation)
                | (Solicitation, Request)
                | (Bound, Renew)
                | (Bound | Renew, Rebind)
        );
        // Can happen if a callback has started or stopped the client.
        if !valid {
            return Err(Errno::EBUSY);
        }

        self.client_set_state(m, state);

        self.retransmit_time.set(0);
        self.retransmit_count.set(0);
        let mut transaction_id = [0; 3];
        random_bytes(&mut transaction_id);
        self.transaction_id.set(transaction_id);
        self.transaction_start
            .set(m.event_loop().now(libc::CLOCK_BOOTTIME));

        let r = event_reset_time(
            m.event_loop(),
            &self.timeout_resend,
            libc::CLOCK_BOOTTIME,
            0,
            0,
            weak_handler(self, Self::client_timeout_resend),
            self.event_priority.get().unwrap_or(0),
            "dhcp6-resend-timeout",
        )
        .and_then(|_| {
            let id = self.receive_message.get().ok_or(Errno::EINVAL)?;
            m.event_loop().set_enabled(id, Enabled::On)
        });
        r.inspect_err(|e| self.client_stop(m, Dhcp6ClientEvent::Error(*e)))
    }

    fn client_timeout_expire(self: &Rc<Self>, m: &mut M) -> Result {
        for timer in [&self.timeout_expire, &self.timeout_t2, &self.timeout_t1] {
            event_source_disable(m.event_loop(), timer);
        }
        let state = self.state.get();
        self.client_stop(m, Dhcp6ClientEvent::ResendExpire);
        // Maybe there is another server now.
        if state == Dhcp6State::Rebind {
            let _ = self.client_start_transaction(m, Dhcp6State::Solicitation);
        }
        Ok(())
    }

    fn client_timeout_t2(self: &Rc<Self>, m: &mut M) -> Result {
        event_source_disable(m.event_loop(), &self.timeout_t2);
        event_source_disable(m.event_loop(), &self.timeout_t1);
        log_dhcp6_client!(self, "Timeout T2");
        let _ = self.client_start_transaction(m, Dhcp6State::Rebind);
        Ok(())
    }

    fn client_timeout_t1(self: &Rc<Self>, m: &mut M) -> Result {
        event_source_disable(m.event_loop(), &self.timeout_t1);
        log_dhcp6_client!(self, "Timeout T1");
        let _ = self.client_start_transaction(m, Dhcp6State::Renew);
        Ok(())
    }

    fn arm_lease_timers(self: &Rc<Self>, m: &mut M) -> Result {
        let lease = self.get_lease()?;
        let lifetime_t2 = client_timeout_compute_random(lease.get_t2()?);
        let lifetime_t1 = client_timeout_compute_random(lease.get_t1()?.min(lifetime_t2));
        let lifetime_valid = lease.get_valid_lifetime()?;
        let priority = self.event_priority.get().unwrap_or(0);

        if lifetime_t1 == USEC_INFINITY {
            log_dhcp6_client!(self, "Infinite T1");
            event_source_disable(m.event_loop(), &self.timeout_t1);
        } else {
            log_dhcp6_client!(
                self,
                "T1 expires in {}",
                format_timespan(lifetime_t1, USEC_PER_SEC)
            );
            event_reset_time_relative(
                m.event_loop(),
                &self.timeout_t1,
                libc::CLOCK_BOOTTIME,
                lifetime_t1,
                10 * USEC_PER_SEC,
                weak_handler(self, Self::client_timeout_t1),
                priority,
                "dhcp6-t1-timeout",
            )?;
        }

        if lifetime_t2 == USEC_INFINITY {
            log_dhcp6_client!(self, "Infinite T2");
            event_source_disable(m.event_loop(), &self.timeout_t2);
        } else {
            log_dhcp6_client!(
                self,
                "T2 expires in {}",
                format_timespan(lifetime_t2, USEC_PER_SEC)
            );
            event_reset_time_relative(
                m.event_loop(),
                &self.timeout_t2,
                libc::CLOCK_BOOTTIME,
                lifetime_t2,
                10 * USEC_PER_SEC,
                weak_handler(self, Self::client_timeout_t2),
                priority,
                "dhcp6-t2-timeout",
            )?;
        }

        if lifetime_valid == USEC_INFINITY {
            log_dhcp6_client!(self, "Infinite valid lifetime");
            event_source_disable(m.event_loop(), &self.timeout_expire);
        } else {
            log_dhcp6_client!(
                self,
                "Valid lifetime expires in {}",
                format_timespan(lifetime_valid, USEC_PER_SEC)
            );
            event_reset_time_relative(
                m.event_loop(),
                &self.timeout_expire,
                libc::CLOCK_BOOTTIME,
                lifetime_valid,
                USEC_PER_SEC,
                weak_handler(self, Self::client_timeout_expire),
                priority,
                "dhcp6-lease-expire",
            )?;
        }
        Ok(())
    }

    fn client_enter_bound_state(self: &Rc<Self>, m: &mut M) -> Result {
        event_source_disable(m.event_loop(), &self.receive_message);
        event_source_disable(m.event_loop(), &self.timeout_resend);

        if let Err(e) = self.arm_lease_timers(m) {
            self.client_stop(m, Dhcp6ClientEvent::Error(e));
            return Err(e);
        }

        self.client_set_state(m, Dhcp6State::Bound);
        self.client_notify(m, Dhcp6ClientEvent::IpAcquire);
        Ok(())
    }

    fn log_invalid_message_type(&self, message_type: u8) -> Errno {
        match dhcp6_message_type_to_string(message_type) {
            Some(s) => {
                log_dhcp6_client_synthetic!(
                    self,
                    Errno::EINVAL,
                    "Received unexpected {} message, ignoring.",
                    s
                )
            }
            None => log_dhcp6_client_synthetic!(
                self,
                Errno::EINVAL,
                "Received unsupported message type {}, ignoring.",
                message_type
            ),
        }
    }

    fn client_process_information(
        self: &Rc<Self>,
        m: &mut M,
        message: &ReceivedDhcp6Message<'_>,
    ) -> Result {
        if message.message_type != DHCP6_MESSAGE_REPLY {
            return Err(self.log_invalid_message_type(message.message_type));
        }
        let lease = message.lease(self).map_err(|e| {
            log_dhcp6_client_errno!(
                self,
                e,
                "Failed to process received reply message, ignoring"
            )
        })?;
        log_dhcp6_client!(self, "Processed {} message", message.type_string());
        self.lease.replace(Some(Rc::new(lease)));

        // The lease is kept, so this is not client_stop().
        event_source_disable(m.event_loop(), &self.receive_message);
        event_source_disable(m.event_loop(), &self.timeout_resend);
        self.client_set_state(m, Dhcp6State::Stopped);

        self.client_notify(m, Dhcp6ClientEvent::InformationRequest);
        Ok(())
    }

    fn client_process_reply(
        self: &Rc<Self>,
        m: &mut M,
        message: &ReceivedDhcp6Message<'_>,
    ) -> Result {
        if message.message_type != DHCP6_MESSAGE_REPLY {
            return Err(self.log_invalid_message_type(message.message_type));
        }
        let lease = match message.lease(self) {
            Err(Errno::EADDRNOTAVAIL) => {
                // The server has no binding, so asking for the same addresses again is of no use.
                if self.state.get() == Dhcp6State::Request {
                    // Nobody knows about the lease yet.
                    self.client_cleanup(m);
                } else {
                    self.client_stop(m, Dhcp6ClientEvent::ResendExpire);
                }
                return self.client_start_transaction(m, Dhcp6State::Solicitation);
            }
            r => r.map_err(|e| {
                log_dhcp6_client_errno!(
                    self,
                    e,
                    "Failed to process received reply message, ignoring"
                )
            })?,
        };
        log_dhcp6_client!(self, "Processed {} message", message.type_string());
        self.lease.replace(Some(Rc::new(lease)));
        self.client_enter_bound_state(m)
    }

    fn client_process_advertise_or_rapid_commit_reply(
        self: &Rc<Self>,
        m: &mut M,
        message: &ReceivedDhcp6Message<'_>,
    ) -> Result {
        if !matches!(
            message.message_type,
            DHCP6_MESSAGE_ADVERTISE | DHCP6_MESSAGE_REPLY
        ) {
            return Err(self.log_invalid_message_type(message.message_type));
        }
        let type_string = message.type_string();
        let lease = message.lease(self).map_err(|e| {
            log_dhcp6_client_errno!(
                self,
                e,
                "Failed to process received {} message, ignoring",
                type_string
            )
        })?;

        if message.message_type == DHCP6_MESSAGE_REPLY {
            if !self.rapid_commit.get() {
                return Err(log_dhcp6_client_synthetic!(
                    self,
                    Errno::EINVAL,
                    "Received unexpected reply message, even we sent a solicit message without the rapid commit option, ignoring."
                ));
            }
            if !lease.rapid_commit {
                return Err(log_dhcp6_client_synthetic!(
                    self,
                    Errno::EINVAL,
                    "Received reply message without rapid commit flag, ignoring."
                ));
            }
            log_dhcp6_client!(self, "Processed {} message", type_string);
            self.lease.replace(Some(Rc::new(lease)));
            return self.client_enter_bound_state(m);
        }

        let pref_advertise = lease.preference;
        let pref_lease = self.lease.borrow().as_ref().map(|l| l.preference);
        log_dhcp6_client!(self, "Processed {} message", type_string);
        if pref_lease.is_none_or(|pref_lease| pref_advertise > pref_lease) {
            self.lease.replace(Some(Rc::new(lease)));
        }

        if pref_advertise == 255 || self.retransmit_count.get() > 1 {
            let _ = self.client_start_transaction(m, Dhcp6State::Request);
        }
        Ok(())
    }

    fn client_receive_message(self: &Rc<Self>, m: &mut M) -> Result {
        let fd = event_source_get_io_fd(m.event_loop(), &self.receive_message)?;
        let mut message = match next_datagram_size_fd(fd) {
            Ok(n) => vec![0; n],
            Err(e) if errno_is_transient(e) || errno_is_disconnect(e) => return Ok(()),
            Err(e) => {
                log_dhcp6_client_errno!(
                    self,
                    e,
                    "Failed to determine datagram size to read, ignoring"
                );
                return Ok(());
            }
        };
        let msg = match recvmsg_safe(
            fd,
            &mut message,
            cmsg_space(size_of::<libc::timeval>()),
            libc::MSG_DONTWAIT,
        ) {
            Ok(msg) => msg,
            Err(e) if errno_is_transient(e) || errno_is_disconnect(e) => return Ok(()),
            Err(e) => {
                log_dhcp6_client_errno!(
                    self,
                    e,
                    "Could not receive message from UDP socket, ignoring"
                );
                return Ok(());
            }
        };
        message.truncate(msg.size);
        let Some(([message_type, transaction_id @ ..], _)) =
            message.split_first_chunk::<DHCP6_MESSAGE_HEADER_SIZE>()
        else {
            log_dhcp6_client!(self, "Too small to be DHCPv6 message: ignoring");
            return Ok(());
        };
        let server_address = match &msg.sender {
            // The socket pairs of the tests have no addresses.
            None => None,
            Some(Sockaddr::Inet6(sa)) => Some(*sa.ip()),
            Some(_) => {
                log_dhcp6_client!(self, "Received message from invalid source, ignoring.");
                return Ok(());
            }
        };
        if *transaction_id != self.transaction_id.get() {
            return Ok(());
        }

        let received = ReceivedDhcp6Message {
            message_type: *message_type,
            message: &message,
            timestamp: triple_timestamp_from_cmsg(&msg),
            server_address,
        };
        let _ = match self.state.get() {
            Dhcp6State::InformationRequest => self.client_process_information(m, &received),
            Dhcp6State::Solicitation => {
                self.client_process_advertise_or_rapid_commit_reply(m, &received)
            }
            Dhcp6State::Request | Dhcp6State::Renew | Dhcp6State::Rebind => {
                self.client_process_reply(m, &received)
            }
            Dhcp6State::Bound | Dhcp6State::Stopped | Dhcp6State::Stopping => Ok(()),
        };
        Ok(())
    }

    fn client_send_release(self: &Rc<Self>, m: &mut M) -> Result {
        if !self.send_release.get() {
            return Ok(());
        }
        let Ok(lease) = self.get_lease() else {
            return Ok(());
        };
        if !lease.has_address() && !lease.has_pd_prefix() {
            return Ok(());
        }
        self.client_set_state(m, Dhcp6State::Stopping);
        self.send_message(m)
    }

    /// Closes the socket and forgets the lease, which is given back to the server if that is enabled.
    pub fn stop(self: &Rc<Self>, m: &mut M) {
        // The socket is about to be closed no matter what.
        if let Err(e) = self.client_send_release(m) {
            log_dhcp6_client_errno!(self, e, "Failed to send DHCPv6 release message, ignoring");
        }
        self.client_stop(m, Dhcp6ClientEvent::Stop);
        event_source_disable_unref(m.event_loop(), &self.receive_message);
    }

    /// Before the last reference is dropped. Unlike `stop()`, this tells nobody.
    pub fn free(&self, m: &mut M) {
        let timers = [
            &self.timeout_resend,
            &self.timeout_expire,
            &self.timeout_t1,
            &self.timeout_t2,
        ];
        for source in timers.into_iter().chain([&self.receive_message]) {
            event_source_disable_unref(m.event_loop(), source);
        }
    }

    pub fn is_running(&self) -> bool {
        self.state.get() != Dhcp6State::Stopped
    }

    /// Does nothing if the information that was requested before does not have to be refreshed yet.
    pub fn start(self: &Rc<Self>, m: &mut M) -> Result {
        let priority = self.event_priority.get().ok_or(Errno::EINVAL)?;
        if self.ifindex.get() <= 0 || !in6_addr_is_link_local(self.local_address.get()) {
            return Err(Errno::EINVAL);
        }
        self.assert_stopped()?;
        if !self.information_request.get() && self.request_ia.get().is_empty() {
            return Err(Errno::EINVAL);
        }

        // From an information request before, which stops with a lease.
        self.lease.take();

        self.client_ensure_iaid()?;
        self.client_ensure_duid()?;

        if self.receive_message.get().is_none() {
            let local_address = self.local_address.get();
            let fd =
                dhcp6_network_bind_udp_socket(self.ifindex.get(), local_address).map_err(|e| {
                    log_dhcp6_client_errno!(
                        self,
                        e,
                        "Failed to bind to UDP socket at address {}",
                        local_address
                    )
                })?;
            let e = m.event_loop();
            let id = e.add_io_owned(
                fd,
                libc::EPOLLIN as u32,
                weak_handler(self, Self::client_receive_message),
            )?;
            self.receive_message.set(Some(id));
            e.set_priority(id, priority)?;
            e.set_description(id, "dhcp6-receive-message");
        }

        let mut state = Dhcp6State::Solicitation;
        if self.information_request.get() {
            let t = now(libc::CLOCK_MONOTONIC);
            if t < usec_add(
                self.information_request_time_usec.get(),
                self.information_refresh_time_usec.get(),
            ) {
                return Ok(());
            }
            self.information_request_time_usec.set(t);
            state = Dhcp6State::InformationRequest;
        }

        log_dhcp6_client!(
            self,
            "Starting in {} mode",
            if self.information_request.get() {
                "Information request"
            } else {
                "Solicit"
            }
        );
        self.client_start_transaction(m, state)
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

struct ReceivedDhcp6Message<'a> {
    message_type: u8,
    message: &'a [u8],
    timestamp: TripleTimestamp,
    server_address: Option<Ipv6Addr>,
}

impl ReceivedDhcp6Message<'_> {
    fn type_string(&self) -> &'static str {
        dhcp6_message_type_to_string(self.message_type).unwrap_or("n/a")
    }

    fn lease<M: HasEventLoop + 'static>(&self, client: &Dhcp6Client<M>) -> Result<Dhcp6Lease> {
        Dhcp6Lease::new_from_message(
            client,
            self.message,
            Some(self.timestamp),
            self.server_address,
        )
    }
}
