//! `src/shared/resolved-def.h`: the flags of queries and replies that clients of resolved see.

use sd_basic::time::{USEC_PER_SEC, Usec};

/// Input and output: the protocols that may be used.
pub const SD_RESOLVED_DNS: u64 = 1 << 0;
pub const SD_RESOLVED_LLMNR_IPV4: u64 = 1 << 1;
pub const SD_RESOLVED_LLMNR_IPV6: u64 = 1 << 2;
pub const SD_RESOLVED_MDNS_IPV4: u64 = 1 << 3;
pub const SD_RESOLVED_MDNS_IPV6: u64 = 1 << 4;

/// Input: do not follow CNAMEs and DNAMEs.
pub const SD_RESOLVED_NO_CNAME: u64 = 1 << 5;
/// Input: do not look for the TXT records of a service.
pub const SD_RESOLVED_NO_TXT: u64 = 1 << 6;
/// Input: do not look for the addresses of the host a service is on.
pub const SD_RESOLVED_NO_ADDRESS: u64 = 1 << 7;
pub const SD_RESOLVED_NO_SEARCH: u64 = 1 << 8;
/// Output
pub const SD_RESOLVED_AUTHENTICATED: u64 = 1 << 9;
/// Input: no DNSSEC validation.
pub const SD_RESOLVED_NO_VALIDATE: u64 = 1 << 10;
/// Input: nothing made up locally, which includes `/etc/hosts`.
pub const SD_RESOLVED_NO_SYNTHESIZE: u64 = 1 << 11;
pub const SD_RESOLVED_NO_CACHE: u64 = 1 << 12;
/// Input: no records that were registered locally for LLMNR and mDNS.
pub const SD_RESOLVED_NO_ZONE: u64 = 1 << 13;
pub const SD_RESOLVED_NO_TRUST_ANCHOR: u64 = 1 << 14;
pub const SD_RESOLVED_NO_NETWORK: u64 = 1 << 15;
/// Input: no records that were only seen in the reply to another query.
pub const SD_RESOLVED_REQUIRE_PRIMARY: u64 = 1 << 16;
/// Input: subtract the age of a cache entry from the TTLs.
pub const SD_RESOLVED_CLAMP_TTL: u64 = 1 << 17;
/// Output: was sent through encrypted channels only, or never left this system.
pub const SD_RESOLVED_CONFIDENTIAL: u64 = 1 << 18;
/// Output: at least in part from there. The same goes for the next ones.
pub const SD_RESOLVED_SYNTHETIC: u64 = 1 << 19;
pub const SD_RESOLVED_FROM_CACHE: u64 = 1 << 20;
pub const SD_RESOLVED_FROM_ZONE: u64 = 1 << 21;
pub const SD_RESOLVED_FROM_TRUST_ANCHOR: u64 = 1 << 22;
pub const SD_RESOLVED_FROM_NETWORK: u64 = 1 << 23;
/// Input
pub const SD_RESOLVED_NO_STALE: u64 = 1 << 24;
/// Input: names with a single label may be sent to DNS servers.
pub const SD_RESOLVED_RELAX_SINGLE_LABEL: u64 = 1 << 25;
/// Input: tells a continuous query from a probe.
pub const SD_RESOLVED_QUERY_CONTINUOUS: u64 = 1 << 26;
/// Output
pub const SD_RESOLVED_FROM_HOOK: u64 = 1 << 27;

pub const SD_RESOLVED_LLMNR: u64 = SD_RESOLVED_LLMNR_IPV4 | SD_RESOLVED_LLMNR_IPV6;
pub const SD_RESOLVED_MDNS: u64 = SD_RESOLVED_MDNS_IPV4 | SD_RESOLVED_MDNS_IPV6;
pub const SD_RESOLVED_PROTOCOLS_ALL: u64 = SD_RESOLVED_MDNS | SD_RESOLVED_LLMNR | SD_RESOLVED_DNS;

pub const SD_RESOLVED_FROM_MASK: u64 = SD_RESOLVED_FROM_CACHE
    | SD_RESOLVED_FROM_ZONE
    | SD_RESOLVED_FROM_TRUST_ANCHOR
    | SD_RESOLVED_FROM_NETWORK
    | SD_RESOLVED_FROM_HOOK;

pub const SD_RESOLVED_QUERY_TIMEOUT_USEC: Usec = 120 * USEC_PER_SEC;
