//! The DHCPv4 relay agent, RFC 1542 and RFC 3046: it forwards messages between clients and a server that is in another
//! network.

use std::cell::{Cell, RefCell};
use std::net::Ipv4Addr;
use std::rc::{Rc, Weak};

use indexmap::IndexMap;
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

pub use crate::dhcp_relay_interface::{DHCP_RELAY_IFINDEX_UNBOUND, DhcpRelayInterface};

use crate::dhcp_protocol::DHCP_PORT_SERVER;
use crate::dhcp_relay_downstream::DownstreamKey;
use crate::tlv_util::Tlv;

/// The interfaces keep the relay alive, not the other way around.
pub struct DhcpRelay<M> {
    pub(crate) event_priority: Cell<Option<i64>>,

    /// All of them, by their index.
    pub(crate) interfaces: RefCell<IndexMap<i32, Weak<DhcpRelayInterface<M>>>>,
    /// Only those that are running.
    pub(crate) upstream_interfaces: RefCell<Vec<Weak<DhcpRelayInterface<M>>>>,
    pub(crate) downstream_interfaces: RefCell<IndexMap<DownstreamKey, Weak<DhcpRelayInterface<M>>>>,

    pub(crate) server_address: Cell<Ipv4Addr>,
    pub(crate) server_port: Cell<u16>,

    // For the option RELAY_AGENT_INFORMATION, along with what each interface has.
    pub(crate) remote_id: RefCell<Vec<u8>>,
    pub(crate) server_identifier_override: Cell<bool>,
    pub(crate) extra_options: RefCell<Option<Tlv>>,
}

impl<M: HasEventLoop + 'static> DhcpRelay<M> {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            event_priority: Cell::new(None),
            interfaces: RefCell::default(),
            upstream_interfaces: RefCell::default(),
            downstream_interfaces: RefCell::default(),
            server_address: Cell::new(Ipv4Addr::UNSPECIFIED),
            server_port: Cell::new(DHCP_PORT_SERVER),
            remote_id: RefCell::default(),
            server_identifier_override: Cell::new(false),
            extra_options: RefCell::new(None),
        })
    }

    /// Whether any interface is.
    pub fn is_running(&self) -> bool {
        !self.upstream_interfaces.borrow().is_empty()
            || !self.downstream_interfaces.borrow().is_empty()
    }

    fn assert_stopped(&self) -> Result {
        if self.is_running() {
            Err(Errno::EBUSY)
        } else {
            Ok(())
        }
    }

    pub fn attach_event(&self, priority: i64) -> Result {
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

    pub fn set_server_address(&self, address: Ipv4Addr) -> Result {
        self.assert_stopped()?;
        self.server_address.set(address);
        Ok(())
    }

    /// Unspecified if it is not set.
    pub fn get_server_address(&self) -> Ipv4Addr {
        self.server_address.get()
    }

    pub fn set_server_port(&self, port: u16) -> Result {
        self.assert_stopped()?;
        self.server_port.set(port);
        Ok(())
    }

    /// Empty for none.
    pub fn set_remote_id(&self, id: &[u8]) {
        *self.remote_id.borrow_mut() = id.to_vec();
    }

    /// Whether clients should renew their leases through us rather than with the server.
    pub fn set_server_identifier_override(&self, b: bool) {
        self.server_identifier_override.set(b);
    }

    pub fn set_extra_options(&self, options: Option<Tlv>) {
        *self.extra_options.borrow_mut() = options;
    }
}
