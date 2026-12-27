//! `src/shared/dns-packet.c`: messages, how to put them together and how to take them apart.
//!
//! A packet is made through `&mut DnsPacket` and then shared as an `Rc`. What reading changes is in cells, so that all
//! functions which read take `&DnsPacket`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::ControlFlow;
use std::rc::Rc;

use sd_basic::bitmap::Bitmap;
use sd_basic::escape::cescape;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::string_util::{MakeCStringMode, make_cstring};
use sd_basic::time::{USEC_PER_SEC, Usec, now, timestamp_is_set};
use sd_basic::utf8::utf8_is_valid;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, string_table};

use crate::dns_answer::{DnsAnswer, DnsAnswerFlags, dns_answer_add, dns_answer_new};
use crate::dns_def::*;
use crate::dns_domain::{
    DnsLabelFlags, dns_label_escape, dns_label_unescape, dns_name_is_root, dns_name_is_valid,
};
use crate::dns_question::{
    DnsQuestion, DnsQuestionFlags, dns_question_add_raw, dns_question_first_key, dns_question_new,
};
use crate::dns_rr::*;
use crate::dns_type::*;
use crate::resolved_def::*;

string_table! {
    pub enum DnsProtocol { Dns = "dns", Mdns = "mdns", Llmnr = "llmnr" }
}

pub const DNS_PACKET_HEADER_SIZE: usize = 12;
pub const UDP4_PACKET_HEADER_SIZE: usize = 20 + 8;
pub const UDP6_PACKET_HEADER_SIZE: usize = 40 + 8;

/// Protocols differ in how large a packet can get, but TCP has a field of 16 bits for the size.
pub const DNS_PACKET_SIZE_MAX: usize = 0xFFFF;
/// To allocate when nobody knows how large it will be.
pub const DNS_PACKET_SIZE_START: usize = 512;
/// For classic unicast DNS by RFC 1035.
pub const DNS_PACKET_UNICAST_SIZE_MAX: usize = 512;
/// With EDNS0 it can be more, and this is what is commonly used.
pub const DNS_PACKET_UNICAST_SIZE_LARGE_MAX: usize = 1232;
/// How many pointers to follow in a single name.
pub const DNS_COMPRESSION_JUMPS_MAX: u32 = 256;

pub const DNS_PACKET_FLAG_CD: u16 = 1 << 4;
pub const DNS_PACKET_FLAG_AD: u16 = 1 << 5;
pub const DNS_PACKET_FLAG_TC: u16 = 1 << 9;

pub const LLMNR_MULTICAST_IPV4_ADDRESS: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 252);
pub const LLMNR_MULTICAST_IPV6_ADDRESS: Ipv6Addr = Ipv6Addr::new(0xFF02, 0, 0, 0, 0, 0, 1, 3);
pub const MDNS_MULTICAST_IPV4_ADDRESS: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const MDNS_MULTICAST_IPV6_ADDRESS: Ipv6Addr = Ipv6Addr::new(0xFF02, 0, 0, 0, 0, 0, 0, 0xFB);

/// Constants with a number each, and their names.
macro_rules! codes {
    ($(#[$meta:meta])* $to_string:ident: $type:ty { $($name:ident = $value:literal, $text:literal;)+ }) => {
        $(pub const $name: $type = $value;)+

        $(#[$meta])*
        pub fn $to_string(i: $type) -> Option<&'static str> {
            match i {
                $($name => Some($text),)+
                _ => None,
            }
        }
    };
}

// https://www.iana.org/assignments/dns-parameters/dns-parameters.xhtml#dns-parameters-6
codes! { dns_rcode_to_string: i32 {
    DNS_RCODE_SUCCESS = 0, "SUCCESS";
    DNS_RCODE_FORMERR = 1, "FORMERR";
    DNS_RCODE_SERVFAIL = 2, "SERVFAIL";
    DNS_RCODE_NXDOMAIN = 3, "NXDOMAIN";
    DNS_RCODE_NOTIMP = 4, "NOTIMP";
    DNS_RCODE_REFUSED = 5, "REFUSED";
    DNS_RCODE_YXDOMAIN = 6, "YXDOMAIN";
    DNS_RCODE_YXRRSET = 7, "YRRSET";
    DNS_RCODE_NXRRSET = 8, "NXRRSET";
    DNS_RCODE_NOTAUTH = 9, "NOTAUTH";
    DNS_RCODE_NOTZONE = 10, "NOTZONE";
    DNS_RCODE_DSOTYPENI = 11, "DSOTYPENI";
    DNS_RCODE_BADVERS = 16, "BADVERS";
    DNS_RCODE_BADKEY = 17, "BADKEY";
    DNS_RCODE_BADTIME = 18, "BADTIME";
    DNS_RCODE_BADMODE = 19, "BADMODE";
    DNS_RCODE_BADNAME = 20, "BADNAME";
    DNS_RCODE_BADALG = 21, "BADALG";
    DNS_RCODE_BADTRUNC = 22, "BADTRUNC";
    DNS_RCODE_BADCOOKIE = 23, "BADCOOKIE";
}}
/// The same number as another one.
pub const DNS_RCODE_BADSIG: i32 = DNS_RCODE_BADVERS;
/// `_DNS_RCODE_MAX_DEFINED`
pub const DNS_RCODE_MAX_DEFINED: i32 = 24;
/// `_DNS_RCODE_MAX`, which is reserved.
pub const DNS_RCODE_MAX: i32 = 65535;

// https://www.iana.org/assignments/dns-parameters/dns-parameters.xhtml#dns-parameters-11
pub const DNS_EDNS_OPT_NSID: u16 = 3;
pub const DNS_EDNS_OPT_DAU: u16 = 5;
pub const DNS_EDNS_OPT_DHU: u16 = 6;
pub const DNS_EDNS_OPT_N3U: u16 = 7;
pub const DNS_EDNS_OPT_CLIENT_SUBNET: u16 = 8;
pub const DNS_EDNS_OPT_COOKIE: u16 = 10;
pub const DNS_EDNS_OPT_TCP_KEEPALIVE: u16 = 11;
pub const DNS_EDNS_OPT_PADDING: u16 = 12;
pub const DNS_EDNS_OPT_EXT_ERROR: u16 = 15;

// https://www.iana.org/assignments/dns-parameters/dns-parameters.xhtml#extended-dns-error-codes
codes! { dns_ede_rcode_to_string: i32 {
    DNS_EDE_RCODE_OTHER = 0, "Other";
    DNS_EDE_RCODE_UNSUPPORTED_DNSKEY_ALG = 1, "Unsupported DNSKEY Algorithm";
    DNS_EDE_RCODE_UNSUPPORTED_DS_DIGEST = 2, "Unsupported DS Digest Type";
    DNS_EDE_RCODE_STALE_ANSWER = 3, "Stale Answer";
    DNS_EDE_RCODE_FORGED_ANSWER = 4, "Forged Answer";
    DNS_EDE_RCODE_DNSSEC_INDETERMINATE = 5, "DNSSEC Indeterminate";
    DNS_EDE_RCODE_DNSSEC_BOGUS = 6, "DNSSEC Bogus";
    DNS_EDE_RCODE_SIG_EXPIRED = 7, "Signature Expired";
    DNS_EDE_RCODE_SIG_NOT_YET_VALID = 8, "Signature Not Yet Valid";
    DNS_EDE_RCODE_DNSKEY_MISSING = 9, "DNSKEY Missing";
    DNS_EDE_RCODE_RRSIG_MISSING = 10, "RRSIG Missing";
    DNS_EDE_RCODE_NO_ZONE_KEY_BIT = 11, "No Zone Key Bit Set";
    DNS_EDE_RCODE_NSEC_MISSING = 12, "NSEC Missing";
    DNS_EDE_RCODE_CACHED_ERROR = 13, "Cached Error";
    DNS_EDE_RCODE_NOT_READY = 14, "Not Ready";
    DNS_EDE_RCODE_BLOCKED = 15, "Blocked";
    DNS_EDE_RCODE_CENSORED = 16, "Censored";
    DNS_EDE_RCODE_FILTERED = 17, "Filtered";
    DNS_EDE_RCODE_PROHIBITED = 18, "Prohibited";
    DNS_EDE_RCODE_STALE_NXDOMAIN_ANSWER = 19, "Stale NXDOMAIN Answer";
    DNS_EDE_RCODE_NOT_AUTHORITATIVE = 20, "Not Authoritative";
    DNS_EDE_RCODE_NOT_SUPPORTED = 21, "Not Supported";
    DNS_EDE_RCODE_UNREACH_AUTHORITY = 22, "No Reachable Authority";
    DNS_EDE_RCODE_NET_ERROR = 23, "Network Error";
    DNS_EDE_RCODE_INVALID_DATA = 24, "Invalid Data";
    DNS_EDE_RCODE_SIG_NEVER = 25, "Signature Never Valid";
    DNS_EDE_RCODE_TOO_EARLY = 26, "Too Early";
    DNS_EDE_RCODE_UNSUPPORTED_NSEC3_ITER = 27, "Unsupported NSEC3 Iterations";
    DNS_EDE_RCODE_TRANSPORT_POLICY = 28, "Impossible Transport Policy";
    DNS_EDE_RCODE_SYNTHESIZED = 29, "Synthesized";
}}
/// `_DNS_EDE_RCODE_INVALID`, for a field that has to be a number.
pub const DNS_EDE_RCODE_INVALID: i32 = -libc::EINVAL;

// https://www.iana.org/assignments/dns-svcb/dns-svcb.xhtml#dns-svcparamkeys
codes! { dns_svc_param_key_to_string: u16 {
    DNS_SVC_PARAM_KEY_MANDATORY = 0, "mandatory";
    DNS_SVC_PARAM_KEY_ALPN = 1, "alpn";
    DNS_SVC_PARAM_KEY_NO_DEFAULT_ALPN = 2, "no-default-alpn";
    DNS_SVC_PARAM_KEY_PORT = 3, "port";
    DNS_SVC_PARAM_KEY_IPV4HINT = 4, "ipv4hint";
    DNS_SVC_PARAM_KEY_ECH = 5, "ech";
    DNS_SVC_PARAM_KEY_IPV6HINT = 6, "ipv6hint";
    DNS_SVC_PARAM_KEY_DOHPATH = 7, "dohpath";
    DNS_SVC_PARAM_KEY_OHTTP = 8, "ohttp";
}}
pub const DNS_SVC_PARAM_KEY_INVALID: u16 = 65535;

pub fn dns_rcode_from_string(s: &str) -> Option<i32> {
    (0..DNS_RCODE_MAX_DEFINED).find(|i| dns_rcode_to_string(*i) == Some(s))
}

/// `FORMAT_DNS_RCODE()`: the name, or else the number.
pub fn format_dns_rcode(i: i32) -> String {
    dns_rcode_to_string(i).map_or_else(|| i.to_string(), str::to_owned)
}

/// `FORMAT_DNS_EDE_RCODE()`
pub fn format_dns_ede_rcode(i: i32) -> String {
    dns_ede_rcode_to_string(i).map_or_else(|| i.to_string(), str::to_owned)
}

/// `FORMAT_DNS_SVC_PARAM_KEY()`
pub fn format_dns_svc_param_key(i: u16) -> String {
    dns_svc_param_key_to_string(i).map_or_else(|| format!("key{i}"), str::to_owned)
}

/// DNSSEC OK, in the flags of an OPT record.
const EDNS0_OPT_DO: u16 = 1 << 15;

/// The fields without `pub` are changed by the functions of this module only.
#[derive(Clone, Debug)]
pub struct DnsPacket {
    pub protocol: DnsProtocol,
    /// Where to read next.
    rindex: Cell<usize>,
    pub max_size: usize,
    /// The size of the largest fragment if it came in several, else 0.
    pub fragsize: usize,
    data: Vec<u8>,
    /// Where to point to for a name. The key is what the name is on the wire, in lower case and without the root.
    names: HashMap<Vec<u8>, usize>,
    /// Where the OPT record is, `None` if there is none.
    opt_start: Cell<Option<usize>>,
    opt_size: Cell<Option<usize>>,

    question: RefCell<DnsQuestion>,
    answer: RefCell<DnsAnswer>,
    opt: RefCell<Option<Rc<DnsResourceRecord>>>,

    /// Of a query in mDNS that did not fit into one packet, the next one.
    more: RefCell<Option<Rc<DnsPacket>>>,

    /// When and where it came from. The time is `CLOCK_BOOTTIME`.
    pub timestamp: Usec,
    pub ifindex: i32,
    pub family: i32,
    pub ipproto: i32,
    pub sender: Option<IpAddr>,
    pub destination: Option<IpAddr>,
    pub sender_port: u16,
    pub destination_port: u16,
    pub ttl: u32,

    extracted: Cell<bool>,
    pub refuse_compression: bool,
    pub canonical_form: bool,
}

/// The fields of the header, in the order of the bytes of the host.
impl DnsPacket {
    fn header(&self, offset: usize) -> u16 {
        self.data
            .get(offset..offset + 2)
            .map_or(0, |b| u16::from_be_bytes([b[0], b[1]]))
    }

    fn set_header(&mut self, offset: usize, v: u16) {
        if let Some(b) = self.data.get_mut(offset..offset + 2) {
            b.copy_from_slice(&v.to_be_bytes());
        }
    }

    fn flag(&self, bit: u32) -> bool {
        self.flags() >> bit & 1 != 0
    }

    /// `DNS_PACKET_ID()`. C leaves it in the order of the network, which only matters for who prints it.
    pub fn id(&self) -> u16 {
        self.header(0)
    }

    pub fn set_id(&mut self, id: u16) {
        self.set_header(0, id);
    }

    pub fn flags(&self) -> u16 {
        self.header(2)
    }

    /// See [`dns_packet_make_flags`].
    pub fn set_flags(&mut self, flags: u16) {
        self.set_header(2, flags);
    }

    pub fn qr(&self) -> bool {
        self.flag(15)
    }

    pub fn opcode(&self) -> u8 {
        (self.flags() >> 11 & 15) as u8
    }

    pub fn aa(&self) -> bool {
        self.flag(10)
    }

    pub fn tc(&self) -> bool {
        self.flag(9)
    }

    pub fn rd(&self) -> bool {
        self.flag(8)
    }

    pub fn ra(&self) -> bool {
        self.flag(7)
    }

    pub fn ad(&self) -> bool {
        self.flag(5)
    }

    pub fn cd(&self) -> bool {
        self.flag(4)
    }

    /// The bit of AA has another meaning in LLMNR.
    pub fn llmnr_c(&self) -> bool {
        self.aa()
    }

    /// The bit of RD has another meaning in LLMNR.
    pub fn llmnr_t(&self) -> bool {
        self.rd()
    }

    pub fn qdcount(&self) -> u16 {
        self.header(4)
    }

    pub fn set_qdcount(&mut self, n: u16) {
        self.set_header(4, n);
    }

    pub fn ancount(&self) -> u16 {
        self.header(6)
    }

    pub fn set_ancount(&mut self, n: u16) {
        self.set_header(6, n);
    }

    pub fn nscount(&self) -> u16 {
        self.header(8)
    }

    pub fn set_nscount(&mut self, n: u16) {
        self.set_header(8, n);
    }

    pub fn arcount(&self) -> u16 {
        self.header(10)
    }

    pub fn set_arcount(&mut self, n: u16) {
        self.set_header(10, n);
    }

    /// `DNS_PACKET_RRCOUNT()`
    pub fn rrcount(&self) -> u32 {
        u32::from(self.ancount()) + u32::from(self.nscount()) + u32::from(self.arcount())
    }
}

impl DnsPacket {
    /// `DNS_PACKET_DATA()`, all `size` bytes of it.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    pub fn size(&self) -> usize {
        self.data.len()
    }

    pub fn rindex(&self) -> usize {
        self.rindex.get()
    }

    /// The question, answer and OPT record are there after [`dns_packet_extract`].
    pub fn question(&self) -> DnsQuestion {
        self.question.borrow().clone()
    }

    pub fn answer(&self) -> DnsAnswer {
        self.answer.borrow().clone()
    }

    pub fn opt(&self) -> Option<Rc<DnsResourceRecord>> {
        self.opt.borrow().clone()
    }

    pub fn opt_start(&self) -> Option<usize> {
        self.opt_start.get()
    }

    pub fn opt_size(&self) -> Option<usize> {
        self.opt_size.get()
    }

    pub fn more(&self) -> Option<Rc<DnsPacket>> {
        self.more.borrow().clone()
    }

    pub fn set_more(&self, more: Option<Rc<DnsPacket>>) {
        self.more.replace(more);
    }

    fn forget_opt(&self) {
        self.opt.replace(None);
        self.opt_start.set(None);
        self.opt_size.set(None);
    }

    /// `DNS_PACKET_IS_FRAGMENTED()`
    pub fn is_fragmented(&self) -> bool {
        self.fragsize != 0
    }
}

/// `dns_packet_equal()` and `dns_packet_hash_ops`: by the bytes.
impl PartialEq for DnsPacket {
    fn eq(&self, other: &Self) -> bool {
        self.data == other.data
    }
}

impl Eq for DnsPacket {}

impl Hash for DnsPacket {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.data.hash(state);
    }
}

/// `DNS_PACKET_MAKE_FLAGS()`. In LLMNR `aa` is C and `rd` is T.
#[expect(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "one for each field of the header, as in C"
)]
pub fn dns_packet_make_flags(
    qr: bool,
    opcode: u8,
    aa: bool,
    tc: bool,
    rd: bool,
    ra: bool,
    ad: bool,
    cd: bool,
    rcode: i32,
) -> u16 {
    u16::from(qr) << 15
        | u16::from(opcode & 15) << 11
        | u16::from(aa) << 10
        | u16::from(tc) << 9
        | u16::from(rd) << 8
        | u16::from(ra) << 7
        | u16::from(ad) << 5
        | u16::from(cd) << 4
        | (rcode & 15) as u16
}

/// Puts the read index back if `f` fails.
fn rewinding<T>(p: &DnsPacket, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let saved_rindex = p.rindex.get();
    f().inspect_err(|_| p.rindex.set(saved_rindex))
}

/// Takes off what `f` has appended if it fails.
fn appending<T>(p: &mut DnsPacket, f: impl FnOnce(&mut DnsPacket) -> Result<T>) -> Result<T> {
    let saved_size = p.size();
    let r = f(p);
    if r.is_err() {
        dns_packet_truncate(p, saved_size);
    }
    r
}

/// With the bits from the OPT record if it is extracted.
pub fn dns_packet_rcode(p: &DnsPacket) -> i32 {
    let extended = p
        .opt
        .borrow()
        .as_ref()
        .map_or(0, |opt| opt.ttl.get() >> 20 & 0xFF0);
    extended as i32 | i32::from(p.flags() & 0xF)
}

/// How large the sender of a query allows the reply to be.
pub fn dns_packet_payload_size_max(p: &DnsPacket) -> usize {
    // Everybody ignores what EDNS says about it in TCP.
    if p.ipproto == libc::IPPROTO_TCP {
        return DNS_PACKET_SIZE_MAX;
    }
    p.opt
        .borrow()
        .as_ref()
        .map_or(DNS_PACKET_UNICAST_SIZE_MAX, |opt| {
            DNS_PACKET_UNICAST_SIZE_MAX.max(opt.key.class.into())
        })
}

/// Whether the DO bit is set.
pub fn dns_packet_do(p: &DnsPacket) -> bool {
    p.opt
        .borrow()
        .as_ref()
        .is_some_and(|opt| opt.ttl.get() & u32::from(EDNS0_OPT_DO) != 0)
}

/// Whether it has no EDNS, or version 0 of it.
pub fn dns_packet_version_supported(p: &DnsPacket) -> bool {
    p.opt
        .borrow()
        .as_ref()
        .is_none_or(|opt| opt.opt_version_supported())
}

/// An empty packet: just the header, all zero.
///
/// # Panics
/// If `max_size` has no room for the header.
#[expect(clippy::panic_in_result_fn, reason = "C asserts this as well")]
pub fn dns_packet_new(
    protocol: DnsProtocol,
    min_alloc_dsize: usize,
    max_size: usize,
) -> Result<DnsPacket> {
    assert!(
        max_size >= DNS_PACKET_HEADER_SIZE,
        "a packet without room for its header"
    );
    let max_size = max_size.min(DNS_PACKET_SIZE_MAX);

    if min_alloc_dsize > DNS_PACKET_SIZE_MAX {
        return Err(sd_shared::log_full_synthetic!(
            LOG_ERR,
            Errno::EFBIG,
            "Requested packet data size too big: {min_alloc_dsize}"
        ));
    }

    let size = if min_alloc_dsize < DNS_PACKET_HEADER_SIZE {
        DNS_PACKET_SIZE_START
    } else {
        min_alloc_dsize
    };
    let mut data = Vec::with_capacity(size.min(max_size));
    data.resize(DNS_PACKET_HEADER_SIZE, 0);
    Ok(new_with_data(protocol, max_size, data))
}

/// What was received. C has the kernel write into an empty packet and then sets its size.
pub fn dns_packet_new_from_data(protocol: DnsProtocol, data: Vec<u8>) -> Result<DnsPacket> {
    if data.len() > DNS_PACKET_SIZE_MAX {
        return Err(Errno::EFBIG);
    }
    Ok(new_with_data(protocol, DNS_PACKET_SIZE_MAX, data))
}

fn new_with_data(protocol: DnsProtocol, max_size: usize, data: Vec<u8>) -> DnsPacket {
    DnsPacket {
        protocol,
        rindex: Cell::new(DNS_PACKET_HEADER_SIZE),
        max_size,
        fragsize: 0,
        data,
        names: HashMap::new(),
        opt_start: Cell::new(None),
        opt_size: Cell::new(None),
        question: RefCell::default(),
        answer: RefCell::default(),
        opt: RefCell::default(),
        more: RefCell::default(),
        timestamp: 0,
        ifindex: 0,
        family: libc::AF_UNSPEC,
        ipproto: 0,
        sender: None,
        destination: None,
        sender_port: 0,
        destination_port: 0,
        ttl: 0,
        extracted: Cell::new(false),
        refuse_compression: false,
        canonical_form: false,
    }
}

pub fn dns_packet_new_query(
    protocol: DnsProtocol,
    min_alloc_dsize: usize,
    dnssec_checking_disabled: bool,
) -> Result<DnsPacket> {
    let mut p = dns_packet_new(protocol, min_alloc_dsize, DNS_PACKET_SIZE_MAX)?;
    // If more packets follow, whoever sends them says that this one is truncated.
    dns_packet_set_flags(&mut p, dnssec_checking_disabled, false);
    Ok(p)
}

/// Only the bytes, nothing that is known about them.
pub fn dns_packet_dup(p: &DnsPacket) -> Result<DnsPacket> {
    dns_packet_validate(p)?;
    Ok(new_with_data(p.protocol, p.max_size, p.data.clone()))
}

/// Those of a query.
///
/// # Panics
/// If it is `truncated` and not of mDNS.
pub fn dns_packet_set_flags(p: &mut DnsPacket, dnssec_checking_disabled: bool, truncated: bool) {
    assert!(
        !truncated || p.protocol == DnsProtocol::Mdns,
        "a truncated query, which only mDNS has"
    );

    // Only unicast DNS has recursion, and a bit to turn off validation.
    let dns = p.protocol == DnsProtocol::Dns;
    p.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        truncated,
        dns,
        false,
        false,
        dns && dnssec_checking_disabled,
        0,
    ));
}

/// `EBADMSG` if the size is not possible.
pub fn dns_packet_validate(p: &DnsPacket) -> Result {
    if (DNS_PACKET_HEADER_SIZE..=DNS_PACKET_SIZE_MAX).contains(&p.size()) {
        Ok(())
    } else {
        Err(Errno::EBADMSG)
    }
}

fn valid_if(valid: bool) -> Result<bool> {
    if valid { Ok(true) } else { Err(Errno::EBADMSG) }
}

/// False if it is a query, `EBADMSG` if it is not valid.
pub fn dns_packet_validate_reply(p: &DnsPacket) -> Result<bool> {
    dns_packet_validate(p)?;
    if !p.qr() {
        return Ok(false);
    }

    valid_if(
        p.opcode() == 0
            && match p.protocol {
                DnsProtocol::Dns => true,
                // RFC 4795, section 2.1.1
                DnsProtocol::Llmnr => p.qdcount() == 1,
                // RFC 6762, section 18
                DnsProtocol::Mdns => dns_packet_rcode(p) == 0,
            },
    )
}

/// False if it is a reply, `EBADMSG` if it is not valid.
pub fn dns_packet_validate_query(p: &DnsPacket) -> Result<bool> {
    dns_packet_validate(p)?;
    if p.qr() {
        return Ok(false);
    }

    valid_if(
        p.opcode() == 0
            && match p.protocol {
                // Some queries, IXFR for example, have something in the authority section.
                DnsProtocol::Dns => !p.tc() && p.qdcount() == 1 && p.ancount() == 0,
                // RFC 4795, section 2.1.1
                DnsProtocol::Llmnr => {
                    !p.tc() && p.qdcount() == 1 && p.ancount() == 0 && p.nscount() == 0
                }
                // RFC 6762, section 18. Queries can be truncated.
                DnsProtocol::Mdns => dns_packet_rcode(p) == 0,
            },
    )
}

/// Whether it has the key as its only question.
pub fn dns_packet_is_reply_for(p: &DnsPacket, key: &DnsResourceKey) -> Result<bool> {
    if !p.qr() {
        return Ok(false);
    }
    dns_packet_extract(p)?;

    let question = p.question.borrow();
    match dns_question_first_key(&question) {
        Some(k) if question.len() == 1 => dns_resource_key_equal(k, key),
        _ => Ok(false),
    }
}

// All functions that append return where that begins. If they fail, the packet is as it was before.

pub fn dns_packet_append_blob(p: &mut DnsPacket, d: &[u8]) -> Result<usize> {
    let start = p.size();
    if start + d.len() > dns_packet_size_max(p) {
        return Err(Errno::EMSGSIZE);
    }
    p.data.extend_from_slice(d);
    Ok(start)
}

pub fn dns_packet_append_uint8(p: &mut DnsPacket, v: u8) -> Result<usize> {
    dns_packet_append_blob(p, &[v])
}

pub fn dns_packet_append_uint16(p: &mut DnsPacket, v: u16) -> Result<usize> {
    dns_packet_append_blob(p, &v.to_be_bytes())
}

pub fn dns_packet_append_uint32(p: &mut DnsPacket, v: u32) -> Result<usize> {
    dns_packet_append_blob(p, &v.to_be_bytes())
}

pub fn dns_packet_append_string(p: &mut DnsPacket, s: &str) -> Result<usize> {
    dns_packet_append_raw_string(p, s.as_bytes())
}

/// With its length before it, `E2BIG` if that is more than 255.
pub fn dns_packet_append_raw_string(p: &mut DnsPacket, s: &[u8]) -> Result<usize> {
    let size = u8::try_from(s.len()).map_err(|_e| Errno::E2BIG)?;
    dns_packet_append_blob(p, &[&[size], s].concat())
}

/// In lower case if `canonical_candidate` and the packet is in canonical form.
pub fn dns_packet_append_label(
    p: &mut DnsPacket,
    d: &[u8],
    canonical_candidate: bool,
) -> Result<usize> {
    if d.len() > DNS_LABEL_MAX {
        return Err(Errno::E2BIG);
    }
    let start = dns_packet_append_raw_string(p, d)?;

    // RFC 4034, section 6.2. Otherwise the case stays as it is, since it matters for DNS-SD.
    if p.canonical_form && canonical_candidate {
        p.data[start + 1..].make_ascii_lowercase();
    }
    Ok(start)
}

/// The labels of a name, as they are and as what [`DnsPacket::names`] has as key.
fn split_name(mut name: &str) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut labels = Vec::new();
    while !dns_name_is_root(name) {
        labels.push(dns_label_unescape(&mut name, DnsLabelFlags::empty())?);
    }

    let mut key = Vec::new();
    let mut split = Vec::with_capacity(labels.len());
    for label in labels.into_iter().rev() {
        let mut k = Vec::with_capacity(1 + label.len() + key.len());
        k.push(label.len() as u8);
        k.extend(label.to_ascii_lowercase());
        k.extend(&key);
        key.clone_from(&k);
        split.push((label, k));
    }
    split.reverse();
    Ok(split)
}

pub fn dns_packet_append_name(
    p: &mut DnsPacket,
    name: &str,
    allow_compression: bool,
    canonical_candidate: bool,
) -> Result<usize> {
    if !dns_name_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    let allow_compression = allow_compression && !p.refuse_compression;
    let saved_size = p.size();

    appending(p, |p| {
        for (label, key) in split_name(name)? {
            if allow_compression
                && let Some(n) = p.names.get(&key).copied()
                // RFC 1035, section 4.1.4 allows pointers to prior occurrences only.
                && (1..=usize::from(DNS_COMPRESSION_OFFSET_MAX)).contains(&n)
                && n < saved_size
            {
                dns_packet_append_uint16(p, DNS_COMPRESSION_POINTER_FLAG | n as u16)?;
                return Ok(());
            }

            let offset = dns_packet_append_label(p, &label, canonical_candidate)?;

            // What no pointer can reach is not remembered, or the next occurrence would be a duplicate.
            if allow_compression
                && offset <= DNS_COMPRESSION_OFFSET_MAX.into()
                && *p.names.entry(key).or_insert(offset) != offset
            {
                return Err(Errno::EEXIST);
            }
        }
        dns_packet_append_uint8(p, 0)?;
        Ok(())
    })?;
    Ok(saved_size)
}

pub fn dns_packet_append_key(
    p: &mut DnsPacket,
    key: &DnsResourceKey,
    flags: DnsAnswerFlags,
) -> Result<usize> {
    // Bit 15 is part of the class but in replies of mDNS, RFC 6762, section 10.2. Flags of our mDNS zone get here for
    // other packets too: replies of the DNS stub, and the authority section of probes.
    let cache_flush =
        p.protocol == DnsProtocol::Mdns && p.qr() && flags.contains(DnsAnswerFlags::CACHE_FLUSH);
    let class = if cache_flush {
        key.class | MDNS_RR_CACHE_FLUSH_OR_QU
    } else {
        key.class
    };

    appending(p, |p| {
        let start = dns_packet_append_name(p, key.name(), true, true)?;
        dns_packet_append_uint16(p, key.type_)?;
        dns_packet_append_uint16(p, class)?;
        Ok(start)
    })
}

/// The bitmaps of RFC 4034, section 4.1.2: one for each block of 256 types that has any.
fn dns_packet_append_types(p: &mut DnsPacket, types: &Bitmap) -> Result {
    let mut windows: Vec<(u8, Vec<u8>)> = Vec::new();
    for n in types.iter() {
        let [window, entry] = (n as u16).to_be_bytes();
        if windows.last().is_none_or(|(w, _)| *w != window) {
            windows.push((window, Vec::new()));
        }
        if let Some((_, bitmap)) = windows.last_mut() {
            bitmap.resize(usize::from(entry / 8) + 1, 0);
            bitmap[usize::from(entry / 8)] |= 1 << (7 - entry % 8);
        }
    }
    for (window, bitmap) in windows {
        dns_packet_append_uint8(p, window)?;
        dns_packet_append_raw_string(p, &bitmap)?;
    }
    Ok(())
}

/// The OPT pseudo record of RFC 6891. `EBUSY` if there is one.
///
/// # Panics
/// If `max_udp_size` is less than what everybody has to accept, or `rcode` is out of range.
#[expect(clippy::panic_in_result_fn, reason = "C asserts this as well")]
pub fn dns_packet_append_opt(
    p: &mut DnsPacket,
    max_udp_size: u16,
    edns0_do: bool,
    include_rfc6975: bool,
    nsid: Option<&str>,
    rcode: i32,
) -> Result<usize> {
    // The algorithms we understand. Only for queries.
    const RFC6975: [u8; 23] = [
        0,
        DNS_EDNS_OPT_DAU as u8,
        0,
        7,
        DNSSEC_ALGORITHM_RSASHA1,
        DNSSEC_ALGORITHM_RSASHA1_NSEC3_SHA1,
        DNSSEC_ALGORITHM_RSASHA256,
        DNSSEC_ALGORITHM_RSASHA512,
        DNSSEC_ALGORITHM_ECDSAP256SHA256,
        DNSSEC_ALGORITHM_ECDSAP384SHA384,
        DNSSEC_ALGORITHM_ED25519,
        0,
        DNS_EDNS_OPT_DHU as u8,
        0,
        3,
        DNSSEC_DIGEST_SHA1,
        DNSSEC_DIGEST_SHA256,
        DNSSEC_DIGEST_SHA384,
        0,
        DNS_EDNS_OPT_N3U as u8,
        0,
        1,
        NSEC3_ALGORITHM_SHA1,
    ];

    assert!(
        usize::from(max_udp_size) >= DNS_PACKET_UNICAST_SIZE_MAX,
        "a size below that of DNS without EDNS"
    );
    assert!(
        (0..=DNS_RCODE_MAX).contains(&rcode),
        "a response code that does not exist"
    );

    if p.opt_start.get().is_some() {
        return Err(Errno::EBUSY);
    }

    let start = appending(p, |p| {
        let start = dns_packet_append_uint8(p, 0)?;
        dns_packet_append_uint16(p, DNS_TYPE_OPT)?;
        // What the class and the TTL are in other records.
        dns_packet_append_uint16(p, max_udp_size)?;
        dns_packet_append_uint16(p, (rcode as u16 & 0x0FF0) << 4)?;
        dns_packet_append_uint16(p, if edns0_do { EDNS0_OPT_DO } else { 0 })?;

        if edns0_do && include_rfc6975 {
            dns_packet_append_uint16(p, RFC6975.len() as u16)?;
            dns_packet_append_blob(p, &RFC6975)?;
        } else if let Some(nsid) = nsid {
            let length = u16::try_from(nsid.len())
                .ok()
                .filter(|l| *l <= u16::MAX - 4)
                .ok_or(Errno::E2BIG)?;
            dns_packet_append_uint16(p, 4 + length)?;
            dns_packet_append_uint16(p, DNS_EDNS_OPT_NSID)?;
            dns_packet_append_uint16(p, length)?;
            dns_packet_append_blob(p, nsid.as_bytes())?;
        } else {
            dns_packet_append_uint16(p, 0)?;
        }
        Ok(start)
    })?;

    p.set_arcount(p.arcount().wrapping_add(1));
    p.opt_start.set(Some(start));
    p.opt_size.set(Some(p.size() - start));
    Ok(start)
}

/// False if there is no OPT record, `EBUSY` if it is not at the end.
///
/// # Panics
/// If there is one, but the header says that there are no additional records.
#[expect(clippy::panic_in_result_fn, reason = "C asserts this as well")]
pub fn dns_packet_truncate_opt(p: &mut DnsPacket) -> Result<bool> {
    let (Some(start), Some(size)) = (p.opt_start.get(), p.opt_size.get()) else {
        return Ok(false);
    };
    assert!(p.arcount() > 0, "an OPT record that is not counted");

    if start + size != p.size() {
        return Err(Errno::EBUSY);
    }
    dns_packet_truncate(p, start);
    p.set_arcount(p.arcount() - 1);
    p.opt_start.set(None);
    p.opt_size.set(None);
    Ok(true)
}

/// Cuts after the last record that fits. With `reserve_opt` the OPT record is moved there.
///
/// What is left is valid, since names only point backwards.
#[expect(
    clippy::missing_panics_doc,
    clippy::panic_in_result_fn,
    reason = "C asserts this as well, and the loop above it makes sure of it"
)]
pub fn dns_packet_truncate_rrs(p: &mut DnsPacket, max_size: usize, reserve_opt: bool) -> Result {
    // Of the name of the root, type, class, TTL and length.
    const OPT_MIN_SIZE: usize = 1 + 2 + 2 + 4 + 2;

    dns_packet_rewind(p, DNS_PACKET_HEADER_SIZE);
    for _ in 0..p.qdcount() {
        dns_packet_read_key(p)?;
    }

    let mut end = p.rindex();
    if end > max_size {
        return Err(Errno::EMSGSIZE);
    }

    let opt = p.opt_start.get().zip(p.opt_size.get());
    // A name that is a pointer to a root elsewhere could point to what is cut off.
    let opt_move_size = match opt {
        Some((start, size)) if reserve_opt && p.data.get(start) == Some(&0) => {
            if end + size <= max_size {
                size
            } else if end + OPT_MIN_SIZE <= max_size {
                // Then without the options. The size of packets, the extended rcode and the flags are left.
                OPT_MIN_SIZE
            } else {
                0
            }
        }
        _ => 0,
    };

    let (mut n_rr, mut opt_kept) = (0, false);
    for _ in 0..p.rrcount() {
        let start = p.rindex();
        if start >= p.size() {
            break;
        }
        dns_packet_read_rr(p)?;

        let is_opt = opt.is_some_and(|(opt_start, _)| opt_start == start);
        let reserved = if opt_kept || is_opt { 0 } else { opt_move_size };
        if p.rindex() + reserved > max_size {
            break;
        }
        opt_kept |= is_opt;
        end = p.rindex();
        n_rr += 1;
    }

    let n_an = n_rr.min(p.ancount().into());
    let n_ns = (n_rr - n_an).min(p.nscount().into());
    let mut n_ar = n_rr - n_an - n_ns;

    match opt {
        _ if opt_kept => {}
        Some((opt_start, opt_size)) if opt_move_size > 0 => {
            assert!(
                end + opt_move_size <= max_size,
                "the room for the OPT record is used up"
            );

            p.data
                .copy_within(opt_start..opt_start + opt_move_size, end);
            if opt_move_size < opt_size {
                p.data[end + OPT_MIN_SIZE - 2..end + OPT_MIN_SIZE].fill(0);
            }
            p.opt_start.set(Some(end));
            p.opt_size.set(Some(opt_move_size));
            end += opt_move_size;
            n_ar += 1;
        }
        _ => p.forget_opt(),
    }

    dns_packet_truncate(p, end);
    dns_packet_rewind(p, DNS_PACKET_HEADER_SIZE);

    p.set_ancount(n_an as u16);
    p.set_nscount(n_ns as u16);
    p.set_arcount(n_ar as u16);
    Ok(())
}

/// Returns where its data begins as well, counted from the beginning of the record.
pub fn dns_packet_append_rr(
    p: &mut DnsPacket,
    rr: &DnsResourceRecord,
    flags: DnsAnswerFlags,
) -> Result<(usize, usize)> {
    appending(p, |p| {
        let start = dns_packet_append_key(p, &rr.key, flags)?;
        let ttl = if flags.contains(DnsAnswerFlags::GOODBYE) {
            0
        } else {
            rr.ttl.get()
        };
        dns_packet_append_uint32(p, ttl)?;
        let rdlength_offset = dns_packet_append_uint16(p, 0)?;
        let rdata_offset = p.size();

        append_rdata(p, &rr.rdata)?;

        let rdlength = u16::try_from(p.size() - rdata_offset).map_err(|_e| Errno::ENOSPC)?;
        p.data[rdlength_offset..rdata_offset].copy_from_slice(&rdlength.to_be_bytes());
        Ok((start, rdata_offset - start))
    })
}

fn append_rdata(p: &mut DnsPacket, rdata: &DnsRData) -> Result {
    match rdata {
        DnsRData::Srv(d) => {
            dns_packet_append_uint16(p, d.priority)?;
            dns_packet_append_uint16(p, d.weight)?;
            dns_packet_append_uint16(p, d.port)?;
            // RFC 2782 does not allow compression here.
            dns_packet_append_name(p, &d.name, false, true)?;
        }
        DnsRData::Ptr(name) => {
            dns_packet_append_name(p, name, true, true)?;
        }
        DnsRData::Hinfo(d) => {
            dns_packet_append_string(p, &d.cpu)?;
            dns_packet_append_string(p, &d.os)?;
        }
        DnsRData::Txt(items) => {
            // RFC 6763, section 6.1 suggests an empty string in place of none.
            if items.is_empty() {
                dns_packet_append_raw_string(p, b"")?;
            }
            for i in items {
                dns_packet_append_raw_string(p, i)?;
            }
        }
        DnsRData::A(a) => {
            dns_packet_append_blob(p, &a.octets())?;
        }
        DnsRData::Aaaa(a) => {
            dns_packet_append_blob(p, &a.octets())?;
        }
        DnsRData::Soa(d) => {
            dns_packet_append_name(p, &d.mname, true, true)?;
            dns_packet_append_name(p, &d.rname, true, true)?;
            for v in [d.serial, d.refresh, d.retry, d.expire, d.minimum] {
                dns_packet_append_uint32(p, v)?;
            }
        }
        DnsRData::Mx(d) => {
            dns_packet_append_uint16(p, d.priority)?;
            dns_packet_append_name(p, &d.exchange, true, true)?;
        }
        DnsRData::Loc(d) => {
            dns_packet_append_blob(p, &[d.version, d.size, d.horiz_pre, d.vert_pre])?;
            for v in [d.latitude, d.longitude, d.altitude] {
                dns_packet_append_uint32(p, v)?;
            }
        }
        DnsRData::Ds(d) => {
            dns_packet_append_uint16(p, d.key_tag)?;
            dns_packet_append_blob(p, &[d.algorithm, d.digest_type])?;
            dns_packet_append_blob(p, &d.digest)?;
        }
        DnsRData::Sshfp(d) => {
            dns_packet_append_blob(p, &[d.algorithm, d.fptype])?;
            dns_packet_append_blob(p, &d.fingerprint)?;
        }
        DnsRData::Dnskey(d) => {
            dns_packet_append_uint16(p, d.flags)?;
            dns_packet_append_blob(p, &[d.protocol, d.algorithm])?;
            dns_packet_append_blob(p, &d.key)?;
        }
        DnsRData::Rrsig(d) => {
            dns_packet_append_uint16(p, d.type_covered)?;
            dns_packet_append_blob(p, &[d.algorithm, d.labels])?;
            for v in [d.original_ttl, d.expiration, d.inception] {
                dns_packet_append_uint32(p, v)?;
            }
            dns_packet_append_uint16(p, d.key_tag)?;
            dns_packet_append_name(p, &d.signer, false, true)?;
            dns_packet_append_blob(p, &d.signature)?;
        }
        DnsRData::Nsec(d) => {
            dns_packet_append_name(p, &d.next_domain_name, false, false)?;
            dns_packet_append_types(p, &d.types)?;
        }
        DnsRData::Nsec3(d) => {
            dns_packet_append_blob(p, &[d.algorithm, d.flags])?;
            dns_packet_append_uint16(p, d.iterations)?;
            dns_packet_append_raw_string(p, &d.salt)?;
            dns_packet_append_raw_string(p, &d.next_hashed_name)?;
            dns_packet_append_types(p, &d.types)?;
        }
        DnsRData::Tlsa(d) => {
            dns_packet_append_blob(p, &[d.cert_usage, d.selector, d.matching_type])?;
            dns_packet_append_blob(p, &d.data)?;
        }
        DnsRData::Svcb(d) => {
            dns_packet_append_uint16(p, d.priority)?;
            dns_packet_append_name(p, &d.target_name, false, false)?;
            for i in &d.params {
                let length = u16::try_from(i.value.len()).map_err(|_e| Errno::EMSGSIZE)?;
                dns_packet_append_uint16(p, i.key)?;
                dns_packet_append_uint16(p, length)?;
                dns_packet_append_blob(p, &i.value)?;
            }
        }
        DnsRData::Caa(d) => {
            dns_packet_append_uint8(p, d.flags)?;
            dns_packet_append_string(p, &d.tag)?;
            dns_packet_append_blob(p, &d.value)?;
        }
        DnsRData::Naptr(d) => {
            dns_packet_append_uint16(p, d.order)?;
            dns_packet_append_uint16(p, d.preference)?;
            dns_packet_append_string(p, &d.flags)?;
            dns_packet_append_string(p, &d.services)?;
            dns_packet_append_string(p, &d.regexp)?;
            dns_packet_append_name(p, &d.replacement, false, true)?;
        }
        DnsRData::Generic(data) => {
            dns_packet_append_blob(p, data)?;
        }
    }
    Ok(())
}

pub fn dns_packet_append_question(p: &mut DnsPacket, q: &DnsQuestion) -> Result {
    for key in q.keys() {
        dns_packet_append_key(p, key, DnsAnswerFlags::empty())?;
    }
    Ok(())
}

/// `completed` counts the records that are in the packet, also if it fails.
pub fn dns_packet_append_answer(p: &mut DnsPacket, a: &DnsAnswer, completed: &mut u32) -> Result {
    for i in a {
        dns_packet_append_rr(p, &i.rr, i.flags)?;
        *completed += 1;
    }
    Ok(())
}

/// False if there is no OPT record.
///
/// # Panics
/// If `max_udp_size` is less than what everybody has to accept.
#[expect(clippy::panic_in_result_fn, reason = "C asserts this as well")]
pub fn dns_packet_patch_max_udp_size(p: &mut DnsPacket, max_udp_size: u16) -> Result<bool> {
    assert!(
        usize::from(max_udp_size) >= DNS_PACKET_UNICAST_SIZE_MAX,
        "a size below that of DNS without EDNS"
    );

    let Some(start) = p.opt_start.get() else {
        return Ok(false);
    };
    p.set_header(start + 3, max_udp_size);
    Ok(true)
}

/// Subtracts the time that went by since `timestamp`.
///
/// # Panics
/// If `timestamp` is not set.
#[expect(clippy::panic_in_result_fn, reason = "C asserts this as well")]
pub fn dns_packet_patch_ttls(p: &mut DnsPacket, timestamp: Usec) -> Result {
    assert!(
        timestamp_is_set(timestamp),
        "a packet that was received at no time"
    );
    let k = now(libc::CLOCK_BOOTTIME);
    assert!(k >= timestamp, "a packet from the future");
    let age = k - timestamp;

    let saved_rindex = p.rindex();
    let r = patch_rrs(p, age);
    p.rindex.set(saved_rindex);
    r
}

fn patch_rrs(p: &mut DnsPacket, age: Usec) -> Result {
    dns_packet_rewind(p, DNS_PACKET_HEADER_SIZE);
    for _ in 0..p.qdcount() {
        dns_packet_read_key(p)?;
    }
    for _ in 0..p.rrcount() {
        // Many servers count wrong.
        if p.rindex() == p.size() {
            break;
        }

        dns_packet_read_name(p, true)?;
        let type_ = dns_packet_read_uint16(p)?;
        dns_packet_read_uint16(p)?;
        let ttl_index = p.rindex();
        let ttl = dns_packet_read_uint32(p)?;
        // What OPT has there is something else.
        if type_ != DNS_TYPE_OPT {
            let ttl = (u64::from(ttl) * USEC_PER_SEC).saturating_sub(age) / USEC_PER_SEC;
            p.data[ttl_index..ttl_index + 4].copy_from_slice(&(ttl as u32).to_be_bytes());
        }
        let rdlength = dns_packet_read_uint16(p)?;
        dns_packet_read(p, rdlength.into())?;
    }
    Ok(())
}

pub fn dns_packet_truncate(p: &mut DnsPacket, sz: usize) {
    if p.size() > sz {
        p.names.retain(|_, n| *n < sz);
        p.data.truncate(sz);
    }
}

// All functions that read begin at `p.rindex()` and leave it behind what they read, or where it was if they fail.
// `EMSGSIZE` is for a packet that ends too early, `EBADMSG` for one that is not valid.

pub fn dns_packet_read(p: &DnsPacket, sz: usize) -> Result<&[u8]> {
    let start = p.rindex.get();
    let d = p.data.get(start..start + sz).ok_or(Errno::EMSGSIZE)?;
    p.rindex.set(start + sz);
    Ok(d)
}

pub fn dns_packet_read_blob(p: &DnsPacket, d: &mut [u8]) -> Result {
    d.copy_from_slice(dns_packet_read(p, d.len())?);
    Ok(())
}

fn read_array<const N: usize>(p: &DnsPacket) -> Result<[u8; N]> {
    let mut d = [0; N];
    dns_packet_read_blob(p, &mut d)?;
    Ok(d)
}

pub fn dns_packet_read_uint8(p: &DnsPacket) -> Result<u8> {
    read_array(p).map(u8::from_be_bytes)
}

pub fn dns_packet_read_uint16(p: &DnsPacket) -> Result<u16> {
    read_array(p).map(u16::from_be_bytes)
}

pub fn dns_packet_read_uint32(p: &DnsPacket) -> Result<u32> {
    read_array(p).map(u32::from_be_bytes)
}

pub fn dns_packet_read_string(p: &DnsPacket) -> Result<String> {
    rewinding(p, || {
        let s = dns_packet_read_raw_string(p)?;
        let s = make_cstring(s, MakeCStringMode::RefuseTrailingNul)?;
        if !utf8_is_valid(s) {
            return Err(Errno::EBADMSG);
        }
        String::from_utf8(s.to_vec()).map_err(|_e| Errno::EBADMSG)
    })
}

pub fn dns_packet_read_raw_string(p: &DnsPacket) -> Result<&[u8]> {
    rewinding(p, || {
        let size = dns_packet_read_uint8(p)?;
        dns_packet_read(p, size.into())
    })
}

pub fn dns_packet_read_name(p: &DnsPacket, allow_compression: bool) -> Result<String> {
    const POINTER: u8 = (DNS_COMPRESSION_POINTER_FLAG >> 8) as u8;

    let allow_compression = allow_compression && !p.refuse_compression;

    rewinding(p, || {
        let mut name = String::new();
        // Without escapes.
        let mut length = 0;
        let mut jumps = 0;
        let mut jump_barrier = p.rindex();
        let mut after_rindex = None;

        loop {
            let c = dns_packet_read_uint8(p)?;
            if c == 0 {
                break;
            } else if usize::from(c) <= DNS_LABEL_MAX {
                let label = dns_packet_read(p, c.into())?;
                if !name.is_empty() {
                    name.push('.');
                    length += 1;
                }
                name.push_str(&dns_label_escape(label)?);
                length += label.len();
                if length > DNS_HOSTNAME_MAX {
                    return Err(Errno::EBADMSG);
                }
            } else if allow_compression && c & POINTER == POINTER {
                let d = dns_packet_read_uint8(p)?;
                let ptr = usize::from(u16::from_be_bytes([c & !POINTER, d]));

                // RFC 1035, section 4.1.4: only to a prior occurrence, which also rules out loops.
                if ptr < DNS_PACKET_HEADER_SIZE || ptr >= jump_barrier {
                    return Err(Errno::EBADMSG);
                }
                jumps += 1;
                if jumps > DNS_COMPRESSION_JUMPS_MAX {
                    return Err(Errno::EBADMSG);
                }

                after_rindex.get_or_insert(p.rindex());
                jump_barrier = ptr;
                p.rindex.set(ptr);
            } else {
                return Err(Errno::EBADMSG);
            }
        }

        if let Some(after_rindex) = after_rindex {
            p.rindex.set(after_rindex);
        }
        Ok(name)
    })
}

fn dns_packet_read_type_window(p: &DnsPacket, types: &mut Bitmap) -> Result {
    let window = dns_packet_read_uint8(p)?;
    let length = dns_packet_read_uint8(p)?;
    if length == 0 || length > 32 {
        return Err(Errno::EBADMSG);
    }
    let bitmap = dns_packet_read(p, length.into())?;

    for (i, byte) in bitmap.iter().enumerate() {
        for k in (0..8).filter(|k| byte & (0x80 >> k) != 0) {
            let n = u16::from(window) << 8 | (i as u16 * 8 + k);
            // RFC 4034, section 4.1.2 says to ignore those.
            if !dns_type_is_pseudo(n) {
                types.set(n.into())?;
            }
        }
    }

    // The last byte must not be empty, it would have to be left out.
    if bitmap.last() == Some(&0) {
        return Err(Errno::EBADMSG);
    }
    Ok(())
}

fn dns_packet_read_type_windows(p: &DnsPacket, size: usize) -> Result<Bitmap> {
    let mut types = Bitmap::new();
    let end = p.rindex() + size;
    while p.rindex() < end {
        dns_packet_read_type_window(p, &mut types)?;
    }
    if p.rindex() != end {
        return Err(Errno::EBADMSG);
    }
    Ok(types)
}

/// With whether the highest bit of the class was set, which has a meaning in mDNS.
pub fn dns_packet_read_key(p: &DnsPacket) -> Result<(Rc<DnsResourceKey>, bool)> {
    rewinding(p, || {
        let name = dns_packet_read_name(p, true)?;
        let type_ = dns_packet_read_uint16(p)?;
        let mut class = dns_packet_read_uint16(p)?;

        // RFC 6762, sections 5.4 and 10.2
        let cache_flush_or_qu = p.protocol == DnsProtocol::Mdns
            && type_ != DNS_TYPE_OPT
            && class & MDNS_RR_CACHE_FLUSH_OR_QU != 0;
        if cache_flush_or_qu {
            class &= !MDNS_RR_CACHE_FLUSH_OR_QU;
        }
        Ok((dns_resource_key_new(class, type_, name), cache_flush_or_qu))
    })
}

fn loc_size_ok(size: u8) -> bool {
    let (m, e) = (size >> 4, size & 0xF);
    m <= 9 && e <= 9 && (m > 0 || e == 0)
}

/// By RFC 9460, section 7
fn dns_svc_param_is_valid(i: &DnsSvcParam) -> bool {
    let length = i.value.len();
    match i.key {
        // The strings have to fill it exactly.
        DNS_SVC_PARAM_KEY_ALPN => {
            let mut sz = 0;
            while let Some(l) = i.value.get(sz) {
                sz += 1 + usize::from(*l);
            }
            length > 0 && sz == length
        }
        DNS_SVC_PARAM_KEY_NO_DEFAULT_ALPN => length == 0,
        DNS_SVC_PARAM_KEY_PORT => length == 2,
        DNS_SVC_PARAM_KEY_IPV4HINT => length > 0 && length.is_multiple_of(4),
        DNS_SVC_PARAM_KEY_IPV6HINT => length > 0 && length.is_multiple_of(16),
        _ => true,
    }
}

/// What is left of the record. `EBADMSG` if there is nothing: how much there should be depends on an algorithm, but it is
/// never nothing.
fn read_rest(p: &DnsPacket, end: usize) -> Result<Vec<u8>> {
    let size = end.checked_sub(p.rindex()).ok_or(Errno::EBADMSG)?;
    let d = dns_packet_read(p, size)?;
    if d.is_empty() {
        return Err(Errno::EBADMSG);
    }
    Ok(d.to_vec())
}

/// With whether to flush the cache.
pub fn dns_packet_read_rr(p: &DnsPacket) -> Result<(Rc<DnsResourceRecord>, bool)> {
    rewinding(p, || {
        let (key, cache_flush) = dns_packet_read_key(p)?;
        if !dns_class_is_valid_rr(key.class) || !dns_type_is_valid_rr(key.type_) {
            return Err(Errno::EBADMSG);
        }

        let mut ttl = dns_packet_read_uint32(p)?;
        // RFC 2181, section 8. OPT has the extended rcode there.
        if key.type_ != DNS_TYPE_OPT && ttl & 0x8000_0000 != 0 {
            ttl = 0;
        }

        let rdlength = usize::from(dns_packet_read_uint16(p)?);
        let end = p.rindex() + rdlength;
        if end > p.size() {
            return Err(Errno::EBADMSG);
        }

        let rdata = read_rdata(p, key.type_, end)?;
        if p.rindex() != end {
            return Err(Errno::EBADMSG);
        }

        let mut rr = DnsResourceRecord::new(key, rdata);
        rr.unparsable = rr.key.type_ == DNS_TYPE_LOC && rr.loc().is_none();
        rr.ttl.set(ttl);
        Ok((Rc::new(rr), cache_flush))
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm per type, like the switch in dns_packet_read_rr() of C, which is as long"
)]
fn read_rdata(p: &DnsPacket, type_: u16, end: usize) -> Result<DnsRData> {
    let generic = || {
        let d = dns_packet_read(p, end - p.rindex())?;
        Ok(DnsRData::Generic(d.to_vec()))
    };
    let bitmap = || {
        let size = end.checked_sub(p.rindex()).ok_or(Errno::EBADMSG)?;
        dns_packet_read_type_windows(p, size)
    };

    Ok(match type_ {
        // RFC 2782 does not allow a compressed name, but there are implementations that do it, and we were one of them:
        // https://github.com/systemd/systemd/issues/9793
        DNS_TYPE_SRV => DnsRData::Srv(Srv {
            priority: dns_packet_read_uint16(p)?,
            weight: dns_packet_read_uint16(p)?,
            port: dns_packet_read_uint16(p)?,
            name: dns_packet_read_name(p, true)?,
        }),
        DNS_TYPE_PTR | DNS_TYPE_NS | DNS_TYPE_CNAME | DNS_TYPE_DNAME => {
            DnsRData::Ptr(dns_packet_read_name(p, true)?)
        }
        DNS_TYPE_HINFO => DnsRData::Hinfo(Hinfo {
            cpu: dns_packet_read_string(p)?,
            os: dns_packet_read_string(p)?,
        }),
        DNS_TYPE_SPF | DNS_TYPE_TXT if p.rindex() == end => DnsRData::Txt(dns_txt_item_new_empty()),
        DNS_TYPE_SPF | DNS_TYPE_TXT => {
            let mut items = Vec::new();
            while p.rindex() < end {
                items.push(dns_packet_read_raw_string(p)?.to_vec());
            }
            DnsRData::Txt(items)
        }
        DNS_TYPE_A => DnsRData::A(read_array::<4>(p)?.into()),
        DNS_TYPE_AAAA => DnsRData::Aaaa(read_array::<16>(p)?.into()),
        DNS_TYPE_SOA => DnsRData::Soa(Soa {
            mname: dns_packet_read_name(p, true)?,
            rname: dns_packet_read_name(p, true)?,
            serial: dns_packet_read_uint32(p)?,
            refresh: dns_packet_read_uint32(p)?,
            retry: dns_packet_read_uint32(p)?,
            expire: dns_packet_read_uint32(p)?,
            minimum: dns_packet_read_uint32(p)?,
        }),
        DNS_TYPE_MX => DnsRData::Mx(Mx {
            priority: dns_packet_read_uint16(p)?,
            exchange: dns_packet_read_name(p, true)?,
        }),
        DNS_TYPE_LOC => {
            let pos = p.rindex();
            let version = dns_packet_read_uint8(p)?;
            if version != 0 {
                dns_packet_rewind(p, pos);
                return generic();
            }
            let size_ok = || {
                dns_packet_read_uint8(p).and_then(|size| {
                    if loc_size_ok(size) {
                        Ok(size)
                    } else {
                        Err(Errno::EBADMSG)
                    }
                })
            };
            DnsRData::Loc(Loc {
                version,
                size: size_ok()?,
                horiz_pre: size_ok()?,
                vert_pre: size_ok()?,
                latitude: dns_packet_read_uint32(p)?,
                longitude: dns_packet_read_uint32(p)?,
                altitude: dns_packet_read_uint32(p)?,
            })
        }
        DNS_TYPE_DS => DnsRData::Ds(Ds {
            key_tag: dns_packet_read_uint16(p)?,
            algorithm: dns_packet_read_uint8(p)?,
            digest_type: dns_packet_read_uint8(p)?,
            digest: read_rest(p, end)?,
        }),
        DNS_TYPE_SSHFP => DnsRData::Sshfp(Sshfp {
            algorithm: dns_packet_read_uint8(p)?,
            fptype: dns_packet_read_uint8(p)?,
            fingerprint: read_rest(p, end)?,
        }),
        DNS_TYPE_DNSKEY => DnsRData::Dnskey(Dnskey {
            flags: dns_packet_read_uint16(p)?,
            protocol: dns_packet_read_uint8(p)?,
            algorithm: dns_packet_read_uint8(p)?,
            key: read_rest(p, end)?,
        }),
        DNS_TYPE_RRSIG => DnsRData::Rrsig(Rrsig {
            type_covered: dns_packet_read_uint16(p)?,
            algorithm: dns_packet_read_uint8(p)?,
            labels: dns_packet_read_uint8(p)?,
            original_ttl: dns_packet_read_uint32(p)?,
            expiration: dns_packet_read_uint32(p)?,
            inception: dns_packet_read_uint32(p)?,
            key_tag: dns_packet_read_uint16(p)?,
            signer: dns_packet_read_name(p, false)?,
            signature: read_rest(p, end)?,
        }),
        // RFC 6762, section 18.14 has compression here, unlike RFC 3845, section 2.1.1. The bitmap may be empty, RFC 4956
        // makes use of a record without the bit for itself.
        DNS_TYPE_NSEC => DnsRData::Nsec(Nsec {
            next_domain_name: dns_packet_read_name(p, p.protocol == DnsProtocol::Mdns)?,
            types: bitmap()?,
        }),
        DNS_TYPE_NSEC3 => DnsRData::Nsec3(Nsec3 {
            algorithm: dns_packet_read_uint8(p)?,
            flags: dns_packet_read_uint8(p)?,
            iterations: dns_packet_read_uint16(p)?,
            salt: dns_packet_read_raw_string(p)?.to_vec(),
            next_hashed_name: match dns_packet_read_raw_string(p)? {
                [] => return Err(Errno::EBADMSG),
                name => name.to_vec(),
            },
            // Empty for names that have no records but only names below them.
            types: bitmap()?,
        }),
        DNS_TYPE_TLSA => DnsRData::Tlsa(Tlsa {
            cert_usage: dns_packet_read_uint8(p)?,
            selector: dns_packet_read_uint8(p)?,
            matching_type: dns_packet_read_uint8(p)?,
            data: read_rest(p, end)?,
        }),
        DNS_TYPE_SVCB | DNS_TYPE_HTTPS => {
            let priority = dns_packet_read_uint16(p)?;
            let target_name = dns_packet_read_name(p, false)?;
            let mut params: Vec<DnsSvcParam> = Vec::new();
            while p.rindex() < end {
                let key = dns_packet_read_uint16(p)?;
                // RFC 9460, section 2.2: the order has to be strictly increasing.
                if params.last().is_some_and(|last| last.key >= key) {
                    return Err(Errno::EBADMSG);
                }
                let length = dns_packet_read_uint16(p)?;
                let param = DnsSvcParam {
                    key,
                    value: dns_packet_read(p, length.into())?.to_vec(),
                };
                if !dns_svc_param_is_valid(&param) {
                    return Err(Errno::EBADMSG);
                }
                params.push(param);
            }
            DnsRData::Svcb(Svcb {
                priority,
                target_name,
                params,
            })
        }
        DNS_TYPE_CAA => DnsRData::Caa(Caa {
            flags: dns_packet_read_uint8(p)?,
            tag: dns_packet_read_string(p)?,
            value: {
                let size = end.checked_sub(p.rindex()).ok_or(Errno::EBADMSG)?;
                dns_packet_read(p, size)?.to_vec()
            },
        }),
        DNS_TYPE_NAPTR => DnsRData::Naptr(Naptr {
            order: dns_packet_read_uint16(p)?,
            preference: dns_packet_read_uint16(p)?,
            flags: dns_packet_read_string(p)?,
            services: dns_packet_read_string(p)?,
            regexp: dns_packet_read_string(p)?,
            replacement: dns_packet_read_name(p, false)?,
        }),
        _ => return generic(),
    })
}

/// # Panics
/// If `idx` is in the header or behind the end.
pub fn dns_packet_rewind(p: &DnsPacket, idx: usize) {
    assert!(
        (DNS_PACKET_HEADER_SIZE..=p.size()).contains(&idx),
        "an index outside of the sections"
    );
    p.rindex.set(idx);
}

/// The options of an OPT record: code and data, or what is wrong with the rest of them.
fn opt_options(
    mut d: &[u8],
) -> impl Iterator<Item = std::result::Result<(u16, &[u8]), &'static str>> {
    std::iter::from_fn(move || {
        if d.is_empty() {
            return None;
        }
        // Nothing is left after an error.
        let Some(([c0, c1, l0, l1], rest)) = std::mem::take(&mut d).split_first_chunk() else {
            return Some(Err("EDNS0 variable part has invalid size."));
        };
        let length = u16::from_be_bytes([*l0, *l1]);
        let Some((data, rest)) = rest.split_at_checked(length.into()) else {
            return Some(Err("Truncated option in EDNS0 variable part."));
        };
        d = rest;
        Some(Ok((u16::from_be_bytes([*c0, *c1]), data)))
    })
}

/// Whether there is RFC 6975 data in it, which has no place in a reply. `EBADMSG` if the record is not well-formed.
fn opt_has_rfc6975(rr: &DnsResourceRecord) -> Result<bool> {
    // We do not look into versions we do not know.
    if !rr.opt_version_supported() {
        return Ok(false);
    }
    let mut found = false;
    for option in opt_options(rr.generic().unwrap_or_default()) {
        let (code, _) = option.map_err(|_e| Errno::EBADMSG)?;
        found |= matches!(code, DNS_EDNS_OPT_DAU | DNS_EDNS_OPT_DHU | DNS_EDNS_OPT_N3U);
    }
    Ok(found)
}

fn dns_packet_extract_question(p: &DnsPacket) -> Result<DnsQuestion> {
    let n = usize::from(p.qdcount());
    if n == 0 {
        return Ok(DnsQuestion::default());
    }

    // A question takes at least the root as name, type and class.
    let n_max = (p.size() - p.rindex()) / (1 + 2 + 2);
    if n_max == 0 {
        return Err(Errno::EMSGSIZE);
    }

    let mut question = dns_question_new(n);
    let mut keys = HashSet::with_capacity(n.min(n_max));
    for _ in 0..n {
        let (key, qu) = dns_packet_read_key(p)?;
        if !dns_type_is_valid_query(key.type_) {
            return Err(Errno::EBADMSG);
        }
        if !keys.insert(key.clone()) {
            continue;
        }
        let flags = if qu {
            DnsQuestionFlags::WANTS_UNICAST_REPLY
        } else {
            DnsQuestionFlags::empty()
        };
        dns_question_add_raw(&mut question, &key, flags)?;
    }
    Ok(question)
}

fn dns_packet_extract_answer(p: &DnsPacket) -> Result<DnsAnswer> {
    let n = p.rrcount();
    if n == 0 {
        return Ok(DnsAnswer::default());
    }

    // A record takes at least the root as name, type, class, TTL and length.
    let n_max = (p.size() - p.rindex()) / (1 + 2 + 2 + 4 + 2);
    if n_max == 0 {
        return Err(Errno::EMSGSIZE);
    }

    let n_answer = u32::from(p.ancount());
    let n_authority = n_answer + u32::from(p.nscount());
    let mut answer = dns_answer_new(n_max.min(n as usize));
    let mut previous: Option<Rc<DnsResourceKey>> = None;
    let mut bad_opt = false;

    for i in 0..n {
        if p.rindex() == p.size() && p.opt.borrow().is_some() {
            // Common in routers, thus accepted. But a server which cannot count records does not get EDNS right either.
            log_debug!("More resource records declared in packet than included, suppressing OPT.");
            bad_opt = true;
            break;
        }

        let start = p.rindex();
        let (mut rr, cache_flush) = dns_packet_read_rr(p)?;

        // To save memory.
        if let Some(previous) = &previous
            && dns_resource_key_equal(&rr.key, previous) == Ok(true)
        {
            Rc::make_mut(&mut rr).key = previous.clone();
        }

        if rr.key.type_ == DNS_TYPE_OPT {
            if p.opt.borrow().is_some() || bad_opt {
                // If one of them is valid, nobody knows which.
                log_debug!("Multiple OPT RRs detected, ignoring all.");
                bad_opt = true;
                continue;
            }
            if !dns_name_is_root(rr.key.name()) {
                log_debug!("OPT RR is not owned by root domain, ignoring.");
                bad_opt = true;
                continue;
            }
            if i < n_authority {
                // Some Belkin routers do this, whose EDNS is broken.
                log_debug!("OPT RR in wrong section, ignoring.");
                bad_opt = true;
                continue;
            }
            let Ok(has_rfc6975) = opt_has_rfc6975(&rr) else {
                log_debug!("Malformed OPT RR, ignoring.");
                bad_opt = true;
                continue;
            };
            if p.qr() {
                if !rr.opt_version_supported() {
                    return Err(sd_shared::log_full_synthetic!(
                        LOG_DEBUG,
                        Errno::EBADMSG,
                        "EDNS version newer that our request, bad server."
                    ));
                }
                if has_rfc6975 {
                    // Only we send that. A server that copies it into its reply does not understand EDNS, so that it is
                    // better to do without.
                    log_debug!("OPT RR contains RFC6975 data, ignoring.");
                    bad_opt = true;
                    continue;
                }
            }

            p.opt.replace(Some(rr.clone()));
            p.opt_start.set(Some(start));
            p.opt_size.set(Some(p.rindex() - start));
        } else {
            let mdns = p.protocol == DnsProtocol::Mdns;
            let mut flags = DnsAnswerFlags::empty();
            flags.set(DnsAnswerFlags::REFUSE_TTL_NO_MATCH, mdns);
            flags.set(DnsAnswerFlags::SHARED_OWNER, mdns && !cache_flush);

            // RFC 4795, section 2.9 has only the records of the answer section cached. RFC 6762 has no such rule.
            flags |= if i < n_answer {
                DnsAnswerFlags::CACHEABLE | DnsAnswerFlags::SECTION_ANSWER
            } else if i < n_authority {
                DnsAnswerFlags::SECTION_AUTHORITY
            } else if mdns {
                DnsAnswerFlags::SECTION_ADDITIONAL | DnsAnswerFlags::CACHEABLE
            } else {
                DnsAnswerFlags::SECTION_ADDITIONAL
            };

            dns_answer_add(&mut answer, &rr, p.ifindex, flags, None)?;
        }

        previous = Some(rr.key.clone());
    }

    if bad_opt {
        p.forget_opt();
    }
    Ok(answer)
}

/// Reads all of it, once.
pub fn dns_packet_extract(p: &DnsPacket) -> Result {
    if p.extracted.get() {
        return Ok(());
    }

    let saved_rindex = p.rindex();
    dns_packet_rewind(p, DNS_PACKET_HEADER_SIZE);
    let r = dns_packet_extract_question(p)
        .and_then(|question| Ok((question, dns_packet_extract_answer(p)?)));
    let trailing_garbage = p.rindex() < p.size();
    p.rindex.set(saved_rindex);
    let (question, answer) = r?;

    if trailing_garbage {
        log_debug!("Trailing garbage in packet, suppressing OPT.");
        p.forget_opt();
    }

    p.question.replace(question);
    p.answer.replace(answer);
    p.extracted.set(true);
    Ok(())
}

/// The options of the OPT record, if it was extracted.
fn read_options<T>(
    p: &DnsPacket,
    mut f: impl FnMut(u16, &[u8]) -> Result<ControlFlow<T>>,
) -> Result<Option<T>> {
    let opt = p.opt.borrow();
    for option in opt_options(
        opt.as_ref()
            .and_then(|opt| opt.generic())
            .unwrap_or_default(),
    ) {
        let (code, data) = option.map_err(|e| log_debug_errno!(Errno::EBADMSG, "{e}"))?;
        if let ControlFlow::Break(r) = f(code, data)? {
            return Ok(Some(r));
        }
    }
    Ok(None)
}

/// The extended error, RFC 8914, and its text. `ENOENT` if there is none.
pub fn dns_packet_ede_rcode(p: &DnsPacket) -> Result<(i32, String)> {
    read_options(p, |code, data| {
        if code != DNS_EDNS_OPT_EXT_ERROR {
            return Ok(ControlFlow::Continue(()));
        }
        let Some((rcode, msg)) = data.split_first_chunk() else {
            return Err(sd_shared::log_full_synthetic!(
                LOG_DEBUG,
                Errno::EBADMSG,
                "EDNS0 truncated EDE info code."
            ));
        };
        let msg = make_cstring(msg, MakeCStringMode::AllowTrailingNul).map_err(|e| {
            sd_basic::log_full_errno_field!(LOG_DEBUG, e, "Invalid EDE text in opt.")
        })?;
        let msg = match str::from_utf8(msg) {
            Ok(s) if utf8_is_valid(s) => s.to_owned(),
            _ => cescape(msg),
        };
        Ok(ControlFlow::Break((u16::from_be_bytes(*rcode).into(), msg)))
    })?
    .ok_or(Errno::ENOENT)
}

pub fn dns_ede_rcode_is_dnssec(ede_rcode: i32) -> bool {
    matches!(
        ede_rcode,
        DNS_EDE_RCODE_UNSUPPORTED_DNSKEY_ALG
            | DNS_EDE_RCODE_UNSUPPORTED_DS_DIGEST
            | DNS_EDE_RCODE_DNSSEC_INDETERMINATE
            | DNS_EDE_RCODE_DNSSEC_BOGUS
            | DNS_EDE_RCODE_SIG_EXPIRED
            | DNS_EDE_RCODE_SIG_NOT_YET_VALID
            | DNS_EDE_RCODE_DNSKEY_MISSING
            | DNS_EDE_RCODE_RRSIG_MISSING
            | DNS_EDE_RCODE_NO_ZONE_KEY_BIT
            | DNS_EDE_RCODE_NSEC_MISSING
    )
}

/// `EBADMSG` for a request that is not one: several, or one that has data already.
pub fn dns_packet_has_nsid_request(p: &DnsPacket) -> Result<bool> {
    let mut has_nsid = false;
    read_options::<()>(p, |code, data| {
        if code == DNS_EDNS_OPT_NSID {
            if has_nsid {
                return Err(sd_shared::log_full_synthetic!(
                    LOG_DEBUG,
                    Errno::EBADMSG,
                    "Duplicate NSID option in EDNS0 variable part."
                ));
            }
            if !data.is_empty() {
                return Err(sd_shared::log_full_synthetic!(
                    LOG_DEBUG,
                    Errno::EBADMSG,
                    "Non-empty NSID option in DNS request."
                ));
            }
            has_nsid = true;
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(has_nsid)
}

/// `SD_RESOLVED_FLAGS_MAKE()`: how queries and replies name a protocol and a family.
pub fn sd_resolved_flags_make(
    protocol: Option<DnsProtocol>,
    family: i32,
    authenticated: bool,
    confidential: bool,
) -> u64 {
    let v6 = family == libc::AF_INET6;
    let f = match protocol {
        Some(DnsProtocol::Dns) => SD_RESOLVED_DNS,
        Some(DnsProtocol::Llmnr) if v6 => SD_RESOLVED_LLMNR_IPV6,
        Some(DnsProtocol::Llmnr) => SD_RESOLVED_LLMNR_IPV4,
        Some(DnsProtocol::Mdns) if v6 => SD_RESOLVED_MDNS_IPV6,
        Some(DnsProtocol::Mdns) => SD_RESOLVED_MDNS_IPV4,
        None => 0,
    };
    f | if authenticated {
        SD_RESOLVED_AUTHENTICATED
    } else {
        0
    } | if confidential {
        SD_RESOLVED_CONFIDENTIAL
    } else {
        0
    }
}

pub fn dns_packet_size_max(p: &DnsPacket) -> usize {
    match p.max_size {
        0 => DNS_PACKET_SIZE_MAX,
        n => n,
    }
}

/// Of IP and UDP.
pub fn udp_header_size(af: i32) -> Result<usize> {
    match af {
        libc::AF_INET => Ok(UDP4_PACKET_HEADER_SIZE),
        libc::AF_INET6 => Ok(UDP6_PACKET_HEADER_SIZE),
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

/// The size of the packet, or if it was fragmented the size which would not have been.
pub fn dns_packet_size_unfragmented(p: &DnsPacket) -> usize {
    if p.fragsize == 0 {
        return p.size();
    }
    // Fragments are counted with their headers. Whatever was received has a family.
    p.fragsize
        .saturating_sub(udp_header_size(p.family).unwrap_or_default())
}

#[cfg(test)]
#[path = "tests/dns_packet.rs"]
mod tests;
