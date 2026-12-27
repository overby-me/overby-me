//! How long to wait, and how often to try.

use sd_dns::resolved_def::{SD_RESOLVED_QUERY_CONTINUOUS, SD_RESOLVED_QUERY_TIMEOUT_USEC};

use crate::prelude::*;

/// RFC 4795 Section 7
pub const LLMNR_JITTER_INTERVAL_USEC: Usec = 100 * USEC_PER_MSEC;

/// RFC 6762 Section 8.1
pub const MDNS_PROBING_INTERVAL_USEC: Usec = 250 * USEC_PER_MSEC;

/// Across all servers.
pub const DNS_TRANSACTION_ATTEMPTS_MAX: u32 = 24;

/// RFC 4795 Section 2.7
pub const LLMNR_TRANSACTION_ATTEMPTS_MAX: u32 = 3;

/// RFC 6762 Section 8.1
pub const MDNS_TRANSACTION_ATTEMPTS_MAX: u32 = 3;

/// RFC 6762 Section 5.2 wants at least a second between the first two queries, and at least twice the time between any two that
/// follow. Whoever asks continuously looks after that, so that there is only one attempt.
pub const MDNS_TRANSACTION_CONTINUOUS_QUERY_MAX: u32 = 1;

pub fn dns_transaction_attempts_max(p: DnsProtocol, query_flags: u64) -> u32 {
    match p {
        DnsProtocol::Llmnr => LLMNR_TRANSACTION_ATTEMPTS_MAX,
        DnsProtocol::Mdns if query_flags & SD_RESOLVED_QUERY_CONTINUOUS != 0 => {
            MDNS_TRANSACTION_CONTINUOUS_QUERY_MAX
        }
        DnsProtocol::Mdns => MDNS_TRANSACTION_ATTEMPTS_MAX,
        DnsProtocol::Dns => DNS_TRANSACTION_ATTEMPTS_MAX,
    }
}

/// After how much time to repeat classic DNS requests.
pub const TRANSACTION_UDP_TIMEOUT_USEC: Usec =
    SD_RESOLVED_QUERY_TIMEOUT_USEC / DNS_TRANSACTION_ATTEMPTS_MAX as Usec;

/// Much longer, since the kernel does the resending for TCP.
pub const TRANSACTION_TCP_TIMEOUT_USEC: Usec = 10 * USEC_PER_SEC;

/// Longer than the timeout of a transaction by UDP, so that there is at least one retry before the candidate is given up.
pub const CANDIDATE_EXPEDITED_TIMEOUT_USEC: Usec = TRANSACTION_UDP_TIMEOUT_USEC + USEC_PER_SEC;
