//! What nearly every module needs.

pub use std::cell::{Cell, RefCell};
pub use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
pub use std::rc::Rc;

pub use indexmap::{IndexMap, IndexSet};
pub use libc::{AF_INET, AF_INET6, AF_UNSPEC};
pub use sd_basic::conf_parser::{ConfigSection, ParseContext};
pub use sd_basic::ether_addr_util::{EtherAddr, HwAddrData};
pub use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
pub use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec};
pub use sd_basic::{
    Errno, Result, conf_log, conf_log_errno, log_debug, log_debug_errno, log_error,
    log_error_errno, log_info, log_notice, log_warning, log_warning_errno,
};
pub use sd_netlink::{EventNetlink, Message, Netlink};

pub use crate::netdev::{NetDev, NetDevKind, NetDevLocalAddressType, NetDevState};
pub use crate::networkd_link::{Link, LinkState};
pub use crate::networkd_manager::{Manager, ManagerState};
pub use crate::networkd_network::Network;
pub use crate::networkd_queue::{
    Counter, Request, RequestObject, RequestType, link_queue_request, link_queue_request_full,
    manager_queue_request_full, request_call_netlink_async, request_detach,
};
pub use crate::networkd_util::{ConfigObject, NetworkConfigSource, NetworkConfigState};
