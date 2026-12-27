//! The DHCPv4 server, RFC 2131.

use std::cell::{Cell, RefCell};
use std::net::Ipv4Addr;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::OFlag;
use sd_basic::fd_util::fd_reopen;
use sd_basic::path_util::path_is_safe;
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full};
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::time::{USEC_PER_HOUR, Usec, timezone_is_valid};
use sd_basic::{Errno, Result};
use sd_event::{HasEventLoop, SourceId};

use crate::dhcp_protocol::MIN_V6ONLY_WAIT_USEC;
use crate::dns_domain::{dns_name_equal, dns_name_is_valid};
use crate::event_util::event_source_disable_unref;
use crate::network_common::{Ifname, network_test_mode_enabled};
use crate::sd_dhcp_lease::DhcpLeaseServerType;
use crate::sd_dhcp_server_lease::{DhcpServerLease, LeaseFile, Leases};
use crate::tlv_util::Tlv;

macro_rules! log_dhcp_server {
    ($server:expr, $($arg:tt)+) => { $crate::log_interface_prefix_full!("DHCPv4 server: ", $server, $($arg)+) };
}
/// The description of the error is appended.
macro_rules! log_dhcp_server_errno {
    ($server:expr, $error:expr, $($arg:tt)+) => {
        $crate::log_interface_prefix_full_errno!("DHCPv4 server: ", $server, $error, $($arg)+)
    };
}
pub(crate) use {log_dhcp_server, log_dhcp_server_errno};

const DHCP_DEFAULT_LEASE_TIME_USEC: Usec = USEC_PER_HOUR;
const DHCP_MAX_LEASE_TIME_USEC: Usec = 12 * USEC_PER_HOUR;

const IPTOS_CLASS_CS6: u8 = 0xc0;

/// `SD_DHCP_SERVER_EVENT_*`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhcpServerEvent {
    LeaseChanged,
}

pub type DhcpServerCallback<M> = Rc<dyn Fn(&mut M, &Rc<DhcpServer<M>>, DhcpServerEvent)>;

pub struct DhcpServer<M> {
    pub(crate) event_priority: Cell<Option<i64>>,
    pub(crate) io_event_source: Cell<Option<SourceId>>,
    pub(crate) ip_service_type: Cell<u8>,
    /// What the tests want to be used for everything.
    #[cfg(test)]
    pub(crate) socket_fd: RefCell<Option<Rc<OwnedFd>>>,
    /// Only for sending packets to hardware addresses.
    pub(crate) raw_socket_fd: RefCell<Option<Rc<OwnedFd>>>,

    pub(crate) ifindex: i32,
    ifname: Ifname,
    pub(crate) address: Cell<Ipv4Addr>,
    pub(crate) netmask: Cell<Ipv4Addr>,
    pub(crate) subnet: Cell<Ipv4Addr>,
    pub(crate) pool_offset: Cell<u32>,
    pub(crate) pool_size: Cell<u32>,

    pub(crate) timezone: RefCell<Option<String>>,
    pub(crate) domain_name: RefCell<Option<String>>,

    /// By [`DhcpLeaseServerType`].
    pub(crate) servers: RefCell<[Vec<Ipv4Addr>; DhcpLeaseServerType::ALL.len()]>,
    pub(crate) boot_server_address: Cell<Ipv4Addr>,
    pub(crate) boot_server_name: RefCell<Option<String>>,
    pub(crate) boot_filename: RefCell<Option<String>>,

    pub(crate) extra_options: RefCell<Option<Tlv>>,
    pub(crate) vendor_options: RefCell<Option<Tlv>>,

    /// Our own address if it is unspecified.
    pub(crate) router_address: Cell<Option<Ipv4Addr>>,

    pub(crate) bound_leases: RefCell<Leases>,
    pub(crate) static_leases: RefCell<Leases>,

    pub(crate) max_lease_time: Cell<Usec>,
    pub(crate) default_lease_time: Cell<Usec>,
    pub(crate) ipv6_only_preferred_usec: Cell<Usec>,
    pub(crate) rapid_commit: Cell<bool>,

    callback: RefCell<Option<DhcpServerCallback<M>>>,

    pub(crate) lease_file: RefCell<Option<LeaseFile>>,
}

/// `free_and_strdup()`: whether it was another one before.
fn replace(field: &RefCell<Option<String>>, value: Option<&str>) -> bool {
    let changed = field.borrow().as_deref() != value;
    if changed {
        *field.borrow_mut() = value.map(Into::into);
    }
    changed
}

fn find_lease_address(leases: &Leases, name: &str) -> Option<Ipv4Addr> {
    let has_name = |lease: &&DhcpServerLease| {
        lease
            .hostname
            .as_ref()
            .is_some_and(|hostname| dns_name_equal(hostname, name) == Ok(true))
    };
    leases.iter().find(has_name).map(|lease| lease.address)
}

impl<M: HasEventLoop + 'static> DhcpServer<M> {
    pub fn new(ifindex: i32) -> Result<Rc<Self>> {
        if ifindex <= 0 {
            return Err(Errno::EINVAL);
        }
        Ok(Rc::new(Self {
            event_priority: Cell::new(None),
            io_event_source: Cell::new(None),
            ip_service_type: Cell::new(IPTOS_CLASS_CS6),
            #[cfg(test)]
            socket_fd: RefCell::new(None),
            raw_socket_fd: RefCell::new(None),
            ifindex,
            ifname: Ifname::default(),
            address: Cell::new(Ipv4Addr::UNSPECIFIED),
            netmask: Cell::new(Ipv4Addr::UNSPECIFIED),
            subnet: Cell::new(Ipv4Addr::UNSPECIFIED),
            pool_offset: Cell::new(0),
            pool_size: Cell::new(0),
            timezone: RefCell::new(None),
            domain_name: RefCell::new(None),
            servers: RefCell::default(),
            boot_server_address: Cell::new(Ipv4Addr::UNSPECIFIED),
            boot_server_name: RefCell::new(None),
            boot_filename: RefCell::new(None),
            extra_options: RefCell::new(None),
            vendor_options: RefCell::new(None),
            router_address: Cell::new(None),
            bound_leases: RefCell::default(),
            static_leases: RefCell::default(),
            max_lease_time: Cell::new(DHCP_MAX_LEASE_TIME_USEC),
            default_lease_time: Cell::new(DHCP_DEFAULT_LEASE_TIME_USEC),
            ipv6_only_preferred_usec: Cell::new(0),
            rapid_commit: Cell::new(true),
            callback: RefCell::new(None),
            lease_file: RefCell::new(None),
        }))
    }

    pub(crate) fn on_lease_change(self: &Rc<Self>, m: &mut M) {
        if let Err(e) = self.save_leases(m.event_loop()) {
            log_dhcp_server_errno!(self, e, "Failed to save leases, ignoring");
        }
        let callback = self.callback.borrow().clone();
        if let Some(callback) = callback {
            callback(m, self, DhcpServerEvent::LeaseChanged);
        }
    }

    /// Sets the address of the server, its subnet, and which part of that is for clients. By default this is everything
    /// but the first address, which is that of the subnet, and the last one, which is for broadcasts. Neither can be in
    /// the pool. The address of the server can, but it is not given to clients.
    pub fn configure_pool(
        &self,
        address: Ipv4Addr,
        prefixlen: u8,
        offset: u32,
        size: u32,
    ) -> Result {
        if address.is_unspecified() {
            return Err(Errno::EINVAL);
        }
        if prefixlen > 32 {
            return Err(Errno::ERANGE);
        }
        let netmask = Ipv4Addr::from(u32::MAX.checked_shl(32 - u32::from(prefixlen)).unwrap_or(0));
        let server_off = u32::from(address & !netmask);
        let broadcast_off = u32::from(!netmask);
        if server_off == 0 || server_off == broadcast_off {
            return Err(Errno::ERANGE);
        }

        let offset = offset.max(1);
        let size_max = broadcast_off
            .checked_sub(offset)
            .filter(|size| *size > 0)
            .ok_or(Errno::ERANGE)?;
        if size > size_max {
            return Err(Errno::ERANGE);
        }

        self.pool_offset.set(offset);
        self.pool_size.set(if size == 0 { size_max } else { size });
        self.address.set(address);
        self.netmask.set(netmask);
        self.subnet.set(address & netmask);
        Ok(())
    }

    pub fn pool_offset(&self) -> u32 {
        self.pool_offset.get()
    }

    pub fn pool_size(&self) -> u32 {
        self.pool_size.get()
    }

    /// Those that clients have got, by the time they got them first.
    pub fn get_bound_leases(&self) -> Vec<DhcpServerLease> {
        self.bound_leases.borrow().iter().cloned().collect()
    }

    pub fn is_running(&self) -> bool {
        self.io_event_source.get().is_some()
    }

    /// Some of the settings can only be changed while the server is stopped.
    pub(crate) fn assert_stopped(&self) -> Result {
        if self.is_running() {
            Err(Errno::EBUSY)
        } else {
            Ok(())
        }
    }

    pub fn set_ifname(&self, ifname: &str) -> Result {
        if !ifname_valid_full(ifname, IfnameValidFlags::ALTERNATIVE) {
            return Err(Errno::EINVAL);
        }
        self.ifname.set(Some(ifname.into()));
        Ok(())
    }

    /// `sd_dhcp_server_get_ifname()`
    pub fn ifname(&self) -> Result<String> {
        self.ifname.get(self.ifindex)
    }

    pub fn attach_event(&self, priority: i64) -> Result {
        if self.event_priority.get().is_some() {
            return Err(Errno::EBUSY);
        }
        self.event_priority.set(Some(priority));
        Ok(())
    }

    pub fn detach_event(&self) {
        self.event_priority.set(None);
    }

    pub fn set_ip_service_type(&self, service_type: u8) -> Result {
        self.assert_stopped()?;
        self.ip_service_type.set(service_type);
        Ok(())
    }

    /// Unspecified if there is none.
    pub fn set_boot_server_address(&self, address: Ipv4Addr) {
        self.boot_server_address.set(address);
    }

    /// Returns whether it was another one before.
    pub fn set_boot_server_name(&self, name: Option<&str>) -> Result<bool> {
        if name.is_some_and(|n| !dns_name_is_valid(n)) {
            return Err(Errno::EINVAL);
        }
        Ok(replace(&self.boot_server_name, name))
    }

    /// Returns whether it was another one before.
    pub fn set_boot_filename(&self, filename: Option<&str>) -> Result<bool> {
        let filename = filename.filter(|f| !f.is_empty());
        if filename.is_some_and(|f| {
            !string_is_safe(f, StringSafeFlags::ASCII | StringSafeFlags::ALLOW_GLOBS)
        }) {
            return Err(Errno::EINVAL);
        }
        Ok(replace(&self.boot_filename, filename))
    }

    pub fn stop(&self, m: &mut M) {
        let running = self.is_running();
        self.raw_socket_fd.take();
        event_source_disable_unref(m.event_loop(), &self.io_event_source);
        if running {
            log_dhcp_server!(self, "STOPPED");
        }
    }

    /// Before the last reference is dropped.
    pub fn free(&self, m: &mut M) {
        self.stop(m);
    }

    pub(crate) fn address_is_in_pool(&self, address: Ipv4Addr) -> bool {
        let (subnet, offset, size) = (
            u32::from(self.subnet.get()),
            self.pool_offset.get(),
            self.pool_size.get(),
        );
        size != 0
            && address != self.address.get()
            && (subnet | offset..subnet | (offset + size)).contains(&u32::from(address))
            && self
                .static_leases
                .borrow()
                .get_by_address(address)
                .is_none()
    }

    pub(crate) fn address_available(&self, address: Ipv4Addr) -> bool {
        self.bound_leases.borrow().get_by_address(address).is_none()
            && self
                .static_leases
                .borrow()
                .get_by_address(address)
                .is_none()
            && address != self.address.get()
    }

    /// `EUNATCH` if there is no pool.
    pub fn start(self: &Rc<Self>, m: &mut M) -> Result {
        if self.event_priority.get().is_none() {
            return Err(Errno::EINVAL);
        }
        if self.address.get().is_unspecified() {
            return Err(Errno::EUNATCH);
        }
        if self.is_running() {
            return Ok(());
        }

        // An unspecified address stands for our own.
        for address in self
            .servers
            .borrow_mut()
            .iter_mut()
            .flatten()
            .filter(|a| a.is_unspecified())
        {
            *address = self.address.get();
        }

        self.setup_io_event_source(m)?;

        if let Err(e) = self.load_leases(m.event_loop()) {
            let lease_file = self.lease_file.borrow();
            let path = lease_file.as_ref().map_or("n/a", |f| &f.path);
            log_dhcp_server_errno!(self, e, "Failed to load lease file {}, ignoring", path);
        }

        log_dhcp_server!(self, "STARTED");
        Ok(())
    }

    /// Returns whether it was another one before.
    pub fn set_timezone(&self, tz: &str) -> Result<bool> {
        if !timezone_is_valid(tz) {
            return Err(Errno::EINVAL);
        }
        Ok(replace(&self.timezone, Some(tz)))
    }

    /// Returns whether it was another one before.
    pub fn set_domain_name(&self, domain_name: Option<&str>) -> Result<bool> {
        if domain_name.is_some_and(|d| !dns_name_is_valid(d)) {
            return Err(Errno::EINVAL);
        }
        Ok(replace(&self.domain_name, domain_name))
    }

    /// 0 for no limit.
    pub fn set_max_lease_time(&self, t: Usec) {
        self.max_lease_time.set(t);
    }

    pub fn set_default_lease_time(&self, t: Usec) {
        self.default_lease_time.set(t);
    }

    /// How long clients that can do without IPv4 are to do that. 0 if they should not.
    pub fn set_ipv6_only_preferred_usec(&self, t: Usec) -> Result {
        if t > 0 && t < MIN_V6ONLY_WAIT_USEC && !network_test_mode_enabled() {
            return Err(Errno::EINVAL);
        }
        self.ipv6_only_preferred_usec.set(t);
        Ok(())
    }

    pub fn set_rapid_commit(&self, enabled: bool) {
        self.rapid_commit.set(enabled);
    }

    /// Returns whether these were others before.
    pub fn set_servers(&self, what: DhcpLeaseServerType, addresses: &[Ipv4Addr]) -> Result<bool> {
        self.assert_stopped()?;
        let mut servers = self.servers.borrow_mut();
        let Some(servers) = servers.get_mut(what as usize) else {
            return Err(Errno::EINVAL);
        };
        if servers == addresses {
            return Ok(false);
        }
        *servers = addresses.to_vec();
        Ok(true)
    }

    /// `None` to not mention any, unspecified for our own address.
    pub fn set_router(&self, router: Option<Ipv4Addr>) {
        self.router_address.set(router);
    }

    pub fn set_extra_options(&self, options: Option<Tlv>) {
        *self.extra_options.borrow_mut() = options;
    }

    pub fn set_vendor_options(&self, options: Option<Tlv>) {
        *self.vendor_options.borrow_mut() = options;
    }

    pub fn set_callback(&self, callback: Option<DhcpServerCallback<M>>) {
        *self.callback.borrow_mut() = callback;
    }

    /// Where to remember leases, relative to a directory unless that is `None`. Without a path, they are not saved.
    pub fn set_lease_file(&self, dir_fd: Option<BorrowedFd<'_>>, path: Option<&str>) -> Result {
        self.assert_stopped()?;
        let Some(path) = path else {
            self.lease_file.take();
            return Ok(());
        };
        if !path_is_safe(path) {
            return Err(Errno::EINVAL);
        }
        let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH;
        let dir_fd = dir_fd.map(|fd| fd_reopen(fd, flags)).transpose()?;
        *self.lease_file.borrow_mut() = Some(LeaseFile {
            dir_fd,
            path: path.into(),
        });
        Ok(())
    }

    /// `ENOENT` if there is no lease with the name.
    pub fn get_lease_address_by_name(&self, name: &str) -> Result<Ipv4Addr> {
        if !dns_name_is_valid(name) {
            return Err(Errno::EINVAL);
        }
        find_lease_address(&self.static_leases.borrow(), name)
            .or_else(|| find_lease_address(&self.bound_leases.borrow(), name))
            .ok_or(Errno::ENOENT)
    }
}
