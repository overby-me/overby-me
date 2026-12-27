//! What nearly every module needs.

pub use std::cell::{Cell, RefCell};
pub use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
pub use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
pub use std::rc::Rc;

pub use indexmap::{IndexMap, IndexSet};
pub use libc::{AF_INET, AF_INET6, AF_UNSPEC, CLOCK_BOOTTIME};
pub use libsystemd_network::event_util::{
    event_reset_time, event_reset_time_relative, event_source_disable, event_source_disable_unref,
};
pub use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE, LOG_WARNING};
pub use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, Usec};
pub use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_info, log_notice,
    log_warning, log_warning_errno,
};
pub use sd_event::{Fired, HasEventLoop, SourceId};

pub use sd_dns::dns_answer::DnsAnswer;
pub use sd_dns::dns_packet::{DnsPacket, DnsProtocol};
pub use sd_dns::dns_question::DnsQuestion;
pub use sd_dns::dns_rr::{DnsResourceKey, DnsResourceRecord};
pub use sd_dns::resolve_util::{DnsCacheMode, DnsOverTlsMode, DnssecMode, ResolveSupport};

pub use crate::forward::*;
pub use crate::list::{List, Ptr, PtrSet, same};

pub use crate::dns_delegate::DnsDelegate;
pub use crate::dns_dnssec::{DnssecResult, DnssecVerdict};
pub use crate::dns_query::DnsQuery;
pub use crate::dns_scope::DnsScope;
pub use crate::dns_search_domain::DnsSearchDomain;
pub use crate::dns_server::DnsServer;
pub use crate::dns_stream::DnsStream;
pub use crate::dns_transaction::{DnsTransaction, DnsTransactionState};
pub use crate::link::{Link, LinkAddress};
pub use crate::manager::Manager;
