//! `org.freedesktop.resolve1.Manager`: lookups for clients on the bus, the global settings, and the methods of links that take an
//! index.

use sd_basic::errno::errno_to_string;
use sd_basic::in_addr_util::{in_addr_family, in_addr_ifindex_to_string, in_addr_to_string};
use sd_basic::log_notice_errno;
use sd_basic::path_util::filename_part_is_valid;
use sd_basic::socket_netlink::in_addr_ifindex_from_string_auto;
use sd_basic::utf8::ascii_is_valid;
use sd_bus::bus_creds::{
    SD_BUS_CREDS_AUGMENT, SD_BUS_CREDS_COMM, SD_BUS_CREDS_EUID, SD_BUS_CREDS_PID, SD_BUS_CREDS_UID,
};
use sd_bus::bus_internal::{bus_path_decode, bus_path_encode};
use sd_bus::bus_message_util::{bus_message_read_ifindex, bus_message_read_in_addr_auto};
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::bus_type::{SD_BUS_TYPE_ARRAY, SD_BUS_TYPE_DICT_ENTRY};
use sd_bus::bus_util::{bus_log_parse_error, bus_open_system_watch_bind_with_description};
use sd_bus::names::{
    BUS_ERROR_ABORTED, BUS_ERROR_CNAME_LOOP, BUS_ERROR_DNS_NXDOMAIN, BUS_ERROR_DNS_REFUSED,
    BUS_ERROR_DNSSD_SERVICE_EXISTS, BUS_ERROR_DNSSEC_FAILED,
    BUS_ERROR_INCONSISTENT_SERVICE_RECORDS, BUS_ERROR_INVALID_REPLY, BUS_ERROR_NETWORK_DOWN,
    BUS_ERROR_NO_NAME_SERVERS, BUS_ERROR_NO_SOURCE, BUS_ERROR_NO_SUCH_DELEGATE,
    BUS_ERROR_NO_SUCH_DNSSD_SERVICE, BUS_ERROR_NO_SUCH_LINK, BUS_ERROR_NO_SUCH_RR,
    BUS_ERROR_NO_SUCH_SERVICE, BUS_ERROR_NO_TRUST_ANCHOR, BUS_ERROR_RR_TYPE_UNSUPPORTED,
    BUS_ERROR_STUB_LOOP, SD_BUS_ERROR_INVALID_ARGS, SD_BUS_ERROR_NOT_SUPPORTED,
    SD_BUS_ERROR_TIMEOUT,
};
use sd_bus::{BusResult, Error, ObjectPath, Vtable};
use sd_bus_shared::bus_locator::{BUS_LOGIN_MGR, BusLocator};
use sd_daemon_shared::bus_event::{
    BusMatchHandler, bus_attach_event, bus_match_signal_async_floating, bus_request_name_async,
};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;
use sd_dns::dns_domain::{
    DnsLabelFlags, dns_name_equal, dns_name_is_root, dns_name_is_valid, dns_name_normalize,
    dns_service_name_is_valid, dns_service_split, dns_srv_type_is_valid, dnssd_srv_type_is_valid,
};
use sd_dns::dns_packet::{
    DNS_RCODE_NXDOMAIN, format_dns_ede_rcode, format_dns_rcode, sd_resolved_flags_make,
};
use sd_dns::dns_question::{
    DnsQuestionFlags, dns_question_add, dns_question_first_name, dns_question_matches_rr,
    dns_question_new, dns_question_new_address, dns_question_new_reverse, dns_question_new_service,
};
use sd_dns::dns_rr::{
    dns_resource_key_new, dns_resource_record_to_wire_format, dns_txt_item_new_empty,
};
use sd_dns::dns_type::{
    DNS_TYPE_SRV, dns_type_is_obsolete, dns_type_is_valid_query, dns_type_is_zone_transfer,
};
use sd_dns::resolved_def::{
    SD_RESOLVED_CLAMP_TTL, SD_RESOLVED_NO_ADDRESS, SD_RESOLVED_NO_SEARCH, SD_RESOLVED_NO_TXT,
    SD_RESOLVED_SYNTHETIC,
};

use crate::conf::ResolveConfigSource;
use crate::dns_cache::dns_cache_size;
use crate::dns_delegate_bus::{DNS_DELEGATE_OBJECT, dns_delegate_bus_path};
use crate::dns_query::{
    DnsQueryCname, DnsQueryComplete, dns_query_complete, dns_query_free, dns_query_go,
    dns_query_make_auxiliary, dns_query_new, dns_query_process_cname_many,
    dns_query_question_for_protocol, dns_query_reply_flags_make, dns_query_string,
    validate_and_mangle_query_flags,
};
use crate::dns_server::dns_server_ifindex;
use crate::dns_stream::dns_stream_disconnect_all;
use crate::dns_synthesize::dns_synthesize_protocol;
use crate::dnssd::{
    DnssdRegisteredService, DnssdTxtData, dnssd_registered_service_unregister,
    dnssd_render_instance_name, dnssd_txt_item_new_from_data,
};
use crate::dnssd_bus::{DNSSD_OBJECT, DNSSD_PATH, bus_dnssd_method_unregister};
use crate::link_bus::*;
use crate::manager::{
    BusObject, dns_manager_reset_statistics, manager_dnssec_supported, manager_flush_caches,
    manager_get_dns_over_tls_mode, manager_get_dnssec_mode, manager_refresh_rrs,
    manager_reset_server_features, manager_verify_all,
};
use crate::prelude::*;
use crate::resolv_conf::resolv_conf_mode;

const MANAGER_PATH: &str = "/org/freedesktop/resolve1";
const MANAGER_INTERFACE: &str = "org.freedesktop.resolve1.Manager";

/// `_BUS_ERROR_DNS`
const BUS_ERROR_DNS_PREFIX: &str = "org.freedesktop.resolve1.DnsError.";

pub(crate) fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

/// In network byte order.
pub(crate) fn address_bytes(a: IpAddr) -> Vec<u8> {
    match a {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}

/// What was found out about the addresses of `host`, which a service is on, with the question for each.
pub(crate) fn auxiliary_answers(q: &DnsQuery, host: &str) -> Result<Vec<(DnsQuestion, DnsAnswer)>> {
    let mut answers = Vec::new();
    for aux in q.auxiliary_queries.to_vec() {
        if aux.state.get() != DnsTransactionState::Success || aux.auxiliary_result.get().is_some() {
            continue;
        }
        let question = dns_query_question_for_protocol(&aux, aux.answer_protocol.get());
        if dns_name_equal(dns_question_first_name(&question).unwrap_or_default(), host)? {
            let answer = aux.answer.borrow().clone();
            answers.push((question, answer));
        }
    }
    Ok(answers)
}

/// The first record that answers one of the questions.
pub(crate) fn first_match(
    answers: &[(DnsQuestion, DnsAnswer)],
) -> Result<Option<Rc<DnsResourceRecord>>> {
    for (question, answer) in answers {
        for item in answer {
            if dns_question_matches_rr(question, &item.rr, None)? {
                return Ok(Some(item.rr.clone()));
            }
        }
    }
    Ok(None)
}

fn dns_query_new_for_bus(
    m: &mut Manager,
    question_utf8: &DnsQuestion,
    question_idna: &DnsQuestion,
    ifindex: i32,
    flags: u64,
) -> BusResult<Rc<DnsQuery>> {
    dns_query_new(m, question_utf8, question_idna, None, ifindex, flags).map_err(|e| {
        if e == Errno::ENOANO {
            return Error::new(BUS_ERROR_DNS_REFUSED, "DNS query type refused.");
        }
        e.into()
    })
}

fn query_on_bus_track(m: &mut Manager, q: &Rc<DnsQuery>) {
    if !q.state.get().is_live() {
        return;
    }
    log_debug!("Client of active query vanished, aborting query.");
    dns_query_complete(m, q, DnsTransactionState::Aborted);
}

fn dns_query_bus_track(m: &mut Manager, q: &Rc<DnsQuery>, message: &BusMessage) -> Result {
    let track = q.bus_track.borrow().clone();
    let track = match track {
        Some(track) => track,
        None => {
            let bus = message.bus().ok_or(Errno::ENOTCONN)?;
            let weak = Rc::downgrade(q);
            let handler = move |m: &mut Manager, _: &BusTrack| {
                if let Some(q) = weak.upgrade() {
                    query_on_bus_track(m, &q);
                }
            };
            BusTrack::new(m, &bus, Some(Rc::new(handler)))?
        }
    };
    q.bus_track.replace(Some(track.clone()));
    track.add_sender(m, message).map(drop)
}

/// The method is done: the reply comes when the query is complete.
fn dns_query_start(
    m: &mut Manager,
    q: &Rc<DnsQuery>,
    message: &BusMessage,
    complete: DnsQueryComplete,
) -> BusResult {
    q.bus_request.replace(Some(message.clone()));
    q.complete.set(Some(complete));

    dns_query_bus_track(m, q, message)
        .and_then(|()| dns_query_go(m, q))
        .inspect_err(|_| dns_query_free(m, q))?;
    Ok(())
}

/// The message is taken out of the main query, so that nobody gets two replies.
fn dns_query_steal_request(q: &Rc<DnsQuery>) -> Option<BusMessage> {
    let mut q = q.clone();
    while let Some(main) = q.auxiliary_for.get() {
        q = main;
    }
    q.bus_request.take()
}

/// `reply_method_errorf()`. Does nothing if there was a reply already.
fn reply_method_error(q: &Rc<DnsQuery>, name: &str, message: impl Into<String>) -> Result {
    dns_query_steal_request(q).map_or(Ok(()), |request| {
        request.reply_method_error(&Error::new(name, message))
    })
}

/// The name that was asked for.
fn query_string(q: &DnsQuery) -> String {
    dns_query_string(q).unwrap_or_default()
}

fn reply_cname_loop(q: &Rc<DnsQuery>, about: &DnsQuery) -> Result {
    let message = format!(
        "CNAME loop detected, or CNAME resolving disabled on '{}'",
        query_string(about)
    );
    reply_method_error(q, BUS_ERROR_CNAME_LOOP, message)
}

fn reply_no_such_rr(q: &Rc<DnsQuery>) -> Result {
    let message = format!(
        "'{}' does not have any RR of the requested type",
        query_string(q)
    );
    reply_method_error(q, BUS_ERROR_NO_SUCH_RR, message)
}

/// What the server said about its error, in brackets, if anything.
fn extended_dns_error(q: &DnsQuery) -> String {
    let rcode = q.answer_ede_rcode.get();
    if rcode < 0 {
        return String::new();
    }
    let rcode = format_dns_ede_rcode(rcode);
    match q.answer_ede_msg.borrow().as_deref() {
        None | Some("") => format!(" ({rcode})"),
        Some(message) => format!(" ({rcode}: {message})"),
    }
}

fn reply_query_state(q: &Rc<DnsQuery>) -> Result {
    use DnsTransactionState as State;

    match q.state.get() {
        State::NoServers => reply_method_error(
            q,
            BUS_ERROR_NO_NAME_SERVERS,
            "No appropriate name servers or networks for name found",
        ),
        State::Timeout => reply_method_error(q, SD_BUS_ERROR_TIMEOUT, "Query timed out"),
        State::AttemptsMaxReached => reply_method_error(
            q,
            SD_BUS_ERROR_TIMEOUT,
            "All attempts to contact name servers or networks failed",
        ),
        State::InvalidReply => {
            reply_method_error(q, BUS_ERROR_INVALID_REPLY, "Received invalid reply")
        }
        State::Errno => {
            let Some(request) = dns_query_steal_request(q) else {
                return Ok(());
            };
            let e = q.answer_errno.get().unwrap_or(Errno::EIO);
            let message = format!(
                "Lookup failed due to system error: {}",
                errno_to_string(e as i32)
            );
            request.reply_method_error(&Error::from_errno(e, message))
        }
        State::Aborted => reply_method_error(q, BUS_ERROR_ABORTED, "Query aborted"),
        State::DnssecFailed => {
            let result = q.answer_dnssec_result.get().map_or("n/a", |r| r.as_str());
            let message = format!(
                "DNSSEC validation failed: {result}{}",
                extended_dns_error(q)
            );
            reply_method_error(q, BUS_ERROR_DNSSEC_FAILED, message)
        }
        State::NoTrustAnchor => reply_method_error(
            q,
            BUS_ERROR_NO_TRUST_ANCHOR,
            "No suitable trust anchor known",
        ),
        State::RrTypeUnsupported => reply_method_error(
            q,
            BUS_ERROR_RR_TYPE_UNSUPPORTED,
            "Server does not support requested resource record type",
        ),
        State::NetworkDown => reply_method_error(q, BUS_ERROR_NETWORK_DOWN, "Network is down"),
        // Only if a host does not have LLMNR by TCP, in which case we know quickly that we cannot resolve an address.
        State::NotFound => {
            let message = format!("'{}' not found", query_string(q));
            reply_method_error(q, BUS_ERROR_DNS_NXDOMAIN, message)
        }
        State::NoSource => reply_method_error(
            q,
            BUS_ERROR_NO_SOURCE,
            "All suitable resolution sources turned off",
        ),
        State::StubLoop => reply_method_error(
            q,
            BUS_ERROR_STUB_LOOP,
            "Configured DNS server loops back to us",
        ),
        State::RcodeFailure if q.answer_rcode.get() == DNS_RCODE_NXDOMAIN => {
            let message = format!("Name '{}' not found", query_string(q));
            reply_method_error(q, BUS_ERROR_DNS_NXDOMAIN, message)
        }
        State::RcodeFailure => {
            let rcode = format_dns_rcode(q.answer_rcode.get());
            let message = format!(
                "Could not resolve '{}', server or network returned error: {rcode}{}",
                query_string(q),
                extended_dns_error(q)
            );
            reply_method_error(q, &format!("{BUS_ERROR_DNS_PREFIX}{rcode}"), message)
        }
        #[expect(
            clippy::unreachable,
            reason = "C has assert_not_reached() here: this is called for queries that failed"
        )]
        State::Null | State::Pending | State::Validating | State::Success => {
            unreachable!("the query did not fail")
        }
    }
}

/// Whether the query is over and to be freed.
type Over = bool;

/// What handlers `complete` have in common. `reply` is called if there is an answer.
fn dns_query_reply(
    m: &mut Manager,
    q: &Rc<DnsQuery>,
    what: &str,
    reply: fn(&mut Manager, &Rc<DnsQuery>) -> Result<Over>,
) {
    let r = if q.state.get() != DnsTransactionState::Success {
        reply_query_state(q).map(|()| true)
    } else {
        match dns_query_process_cname_many(m, q) {
            // The query was started again.
            Ok(DnsQueryCname::Cname) => return,
            Ok(_) => reply(m, q),
            Err(Errno::ELOOP) => reply_cname_loop(q, q).map(|()| true),
            Err(e) => Err(e),
        }
    };
    dns_query_finish(m, q, what, r);
}

fn dns_query_finish(m: &mut Manager, q: &Rc<DnsQuery>, what: &str, r: Result<Over>) {
    match r {
        Ok(false) => return,
        Ok(true) => (),
        Err(e) => {
            log_error_errno!(e, "Failed to send {what} reply");
            if let Some(request) = dns_query_steal_request(q) {
                let _ = request.reply_method_errno(e);
            }
        }
    }
    dns_query_free(m, q);
}

fn new_reply(q: &DnsQuery) -> Result<BusMessage> {
    q.bus_request
        .borrow()
        .as_ref()
        .ok_or(Errno::EINVAL)?
        .new_method_return()
}

fn send_reply(q: &DnsQuery, reply: BusMessage) -> Result<Over> {
    q.bus_request.take();
    reply.send().map(|()| true)
}

/// `(iiay)`. EAFNOSUPPORT if the record is not about an address.
fn append_address(reply: &mut BusMessage, rr: &DnsResourceRecord, ifindex: i32) -> Result {
    let a = rr.address().ok_or(Errno::EAFNOSUPPORT)?;
    reply.append(&(ifindex, in_addr_family(a), address_bytes(a)))
}

fn reply_hostname(_: &mut Manager, q: &Rc<DnsQuery>) -> Result<Over> {
    let mut reply = new_reply(q)?;
    let question = dns_query_question_for_protocol(q, q.answer_protocol.get());
    let search_domain = q.answer_search_domain.get();
    let search_domain = search_domain.as_ref().map(|d| d.name.as_str());
    let answer = q.answer.borrow().clone();

    let mut canonical = None;
    reply.open_container(SD_BUS_TYPE_ARRAY, "(iiay)")?;
    for item in &answer {
        if !dns_question_matches_rr(&question, &item.rr, search_domain)? {
            continue;
        }
        append_address(&mut reply, &item.rr, item.ifindex)?;
        canonical.get_or_insert(&item.rr);
    }
    let Some(canonical) = canonical else {
        return reply_no_such_rr(q).map(|()| true);
    };
    reply.close_container()?;

    // Clients get normalized names, but in the spelling of the server.
    let normalized = dns_name_normalize(canonical.key.name(), DnsLabelFlags::empty())?;
    reply.append_args(&(normalized, dns_query_reply_flags_make(q)))?;
    send_reply(q, reply)
}

fn bus_method_resolve_hostname_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    dns_query_reply(m, q, "hostname", reply_hostname);
}

/// If the hostname is an address already there is no need to look anything up. Returns whether there was a reply.
fn parse_as_address(
    message: &BusMessage,
    mut ifindex: i32,
    hostname: &str,
    family: i32,
    flags: u64,
) -> Result<bool> {
    let Ok((parsed, parsed_ifindex)) = in_addr_ifindex_from_string_auto(hostname) else {
        return Ok(false);
    };
    let ff = in_addr_family(parsed);
    let refuse = |text| {
        message
            .reply_method_error(&Error::new(BUS_ERROR_NO_SUCH_RR, text))
            .map(|()| true)
    };
    if family != AF_UNSPEC && ff != family {
        return refuse("The specified address is not of the requested family.");
    }
    if ifindex > 0 && parsed_ifindex > 0 && parsed_ifindex != ifindex {
        return refuse("The specified address interface index does not match requested interface.");
    }
    if parsed_ifindex > 0 {
        ifindex = parsed_ifindex;
    }

    // The canonical name is the address in its canonical form, to do without a lookup.
    let flags = sd_resolved_flags_make(Some(dns_synthesize_protocol(flags)), ff, true, true)
        | SD_RESOLVED_SYNTHETIC;
    message.reply_method_return(&(
        [(ifindex, ff, address_bytes(parsed))],
        in_addr_ifindex_to_string(parsed, ifindex),
        flags,
    ))?;
    Ok(true)
}

pub fn bus_client_log(m: &BusMessage, what: &str) {
    if !sd_basic::log::log_enabled(LOG_DEBUG) {
        return;
    }
    let mask = SD_BUS_CREDS_PID | SD_BUS_CREDS_UID | SD_BUS_CREDS_COMM | SD_BUS_CREDS_AUGMENT;
    let creds = match m.query_sender_creds(mask) {
        Ok(creds) => creds,
        Err(e) => {
            log_debug_errno!(e.errno(), "Failed to query client credentials, ignoring");
            return;
        }
    };
    log_debug!(
        "D-Bus {what} request from client PID {} ({}) with UID {}",
        creds.pid().unwrap_or(0),
        creds.comm().unwrap_or("n/a"),
        creds.uid().unwrap_or(libc::uid_t::MAX)
    );
}

fn check_ifindex(ifindex: i32) -> BusResult {
    if ifindex < 0 {
        return Err(invalid_args("Invalid interface index"));
    }
    Ok(())
}

fn check_family(family: i32) -> BusResult {
    if !matches!(family, AF_INET | AF_INET6 | AF_UNSPEC) {
        return Err(invalid_args(format!("Unknown address family {family}")));
    }
    Ok(())
}

fn check_flags(m: &Manager, flags: u64, name: Option<&str>, ok: u64) -> BusResult<u64> {
    validate_and_mangle_query_flags(m, flags, name, ok)
        .map_err(|_e| invalid_args("Invalid flags parameter"))
}

fn bus_method_resolve_hostname(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let (ifindex, hostname, family, flags) = message.read_args::<(i32, &str, i32, u64)>()?;
    check_ifindex(ifindex)?;
    check_family(family)?;
    let flags = check_flags(m, flags, Some(hostname), SD_RESOLVED_NO_SEARCH)?;

    if parse_as_address(message, ifindex, hostname, family, flags)? {
        return Ok(());
    }
    if !dns_name_is_valid(hostname) {
        return Err(invalid_args(format!("Invalid hostname '{hostname}'")));
    }

    let question_utf8 = dns_question_new_address(family, hostname, false)?;
    let question_idna = match dns_question_new_address(family, hostname, true) {
        Err(Errno::EALREADY) => question_utf8.clone(),
        r => r?,
    };

    bus_client_log(message, "hostname resolution");

    let q = dns_query_new_for_bus(m, &question_utf8, &question_idna, ifindex, flags)?;
    q.request_family.set(family);
    dns_query_start(m, &q, message, bus_method_resolve_hostname_complete)
}

fn reply_address(_: &mut Manager, q: &Rc<DnsQuery>) -> Result<Over> {
    let mut reply = new_reply(q)?;
    let question = dns_query_question_for_protocol(q, q.answer_protocol.get());
    let answer = q.answer.borrow().clone();

    let mut added = 0;
    reply.open_container(SD_BUS_TYPE_ARRAY, "(is)")?;
    for item in &answer {
        if !dns_question_matches_rr(&question, &item.rr, None)? {
            continue;
        }
        let name = item.rr.ptr().ok_or(Errno::EINVAL)?;
        reply.append(&(
            item.ifindex,
            dns_name_normalize(name, DnsLabelFlags::empty())?,
        ))?;
        added += 1;
    }
    if added == 0 {
        let message = format!(
            "Address {} does not have any RR of requested type",
            q.request_address
                .get()
                .map(in_addr_to_string)
                .unwrap_or_default()
        );
        return reply_method_error(q, BUS_ERROR_NO_SUCH_RR, message).map(|()| true);
    }
    reply.close_container()?;

    reply.append(&dns_query_reply_flags_make(q))?;
    send_reply(q, reply)
}

fn bus_method_resolve_address_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    dns_query_reply(m, q, "address", reply_address);
}

fn bus_method_resolve_address(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let ifindex: i32 = message.read()?;
    let a = bus_message_read_in_addr_auto(message)?;
    let flags: u64 = message.read()?;
    check_ifindex(ifindex)?;
    let flags = check_flags(m, flags, None, 0)?;

    let question = dns_question_new_reverse(a)?;

    bus_client_log(message, "address resolution");

    let flags = flags | SD_RESOLVED_NO_SEARCH;
    let q = dns_query_new_for_bus(m, &question, &question, ifindex, flags)?;
    q.request_family.set(in_addr_family(a));
    q.request_address.set(Some(a));
    dns_query_start(m, &q, message, bus_method_resolve_address_complete)
}

/// `(iqqay)`
fn bus_message_append_rr(reply: &mut BusMessage, rr: &DnsResourceRecord, ifindex: i32) -> Result {
    let wire_format = dns_resource_record_to_wire_format(rr, false)?;
    reply.append(&(
        ifindex,
        rr.key.class,
        rr.key.type_,
        wire_format.data.as_slice(),
    ))
}

fn reply_record(_: &mut Manager, q: &Rc<DnsQuery>) -> Result<Over> {
    let mut reply = new_reply(q)?;
    let question = dns_query_question_for_protocol(q, q.answer_protocol.get());
    let answer = q.answer.borrow().clone();

    let mut added = 0;
    reply.open_container(SD_BUS_TYPE_ARRAY, "(iqqay)")?;
    for item in &answer {
        if !dns_question_matches_rr(&question, &item.rr, None)? {
            continue;
        }
        bus_message_append_rr(&mut reply, &item.rr, item.ifindex)?;
        added += 1;
    }
    if added == 0 {
        let message = format!(
            "Name '{}' does not have any RR of the requested type",
            query_string(q)
        );
        return reply_method_error(q, BUS_ERROR_NO_SUCH_RR, message).map(|()| true);
    }
    reply.close_container()?;

    reply.append(&dns_query_reply_flags_make(q))?;
    send_reply(q, reply)
}

fn bus_method_resolve_record_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    dns_query_reply(m, q, "record", reply_record);
}

fn bus_method_resolve_record(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let (ifindex, name, class, type_, flags) = message.read_args::<(i32, &str, u16, u16, u64)>()?;
    check_ifindex(ifindex)?;
    if !dns_name_is_valid(name) {
        return Err(invalid_args(format!("Invalid name '{name}'")));
    }
    if !dns_type_is_valid_query(type_) {
        return Err(invalid_args(format!(
            "Specified resource record type {type_} may not be used in a query."
        )));
    }
    if dns_type_is_zone_transfer(type_) {
        return Err(Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Zone transfers not permitted via this programming interface.",
        ));
    }
    if dns_type_is_obsolete(type_) {
        return Err(Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            format!("Specified DNS resource record type {type_} is obsolete."),
        ));
    }
    let flags = check_flags(m, flags, Some(name), SD_RESOLVED_NO_SEARCH)?;

    let mut question = dns_question_new(1);
    let key = dns_resource_key_new(class, type_, name);
    dns_question_add(&mut question, &key, DnsQuestionFlags::empty())?;

    bus_client_log(message, "resource record resolution");

    // The TTL is part of the reply, so that of a cached record has to be right.
    let flags = flags | SD_RESOLVED_NO_SEARCH | SD_RESOLVED_CLAMP_TTL;
    let q = dns_query_new_for_bus(m, &question, &question, ifindex, flags)?;
    dns_query_start(m, &q, message, bus_method_resolve_record_complete)
}

/// `(qqqsa(iiay)s)`. Returns whether there was something to append: not if it is another kind of record, or if no address of the
/// host is known.
fn append_srv(q: &DnsQuery, reply: &mut BusMessage, rr: &DnsResourceRecord) -> Result<bool> {
    let Some(srv) = rr.srv() else {
        return Ok(false);
    };

    let mut addresses = Vec::new();
    let mut canonical = None;
    if q.flags.get() & SD_RESOLVED_NO_ADDRESS == 0 {
        let answers = auxiliary_answers(q, &srv.name)?;
        let Some(rr) = first_match(&answers)? else {
            return Ok(false);
        };
        canonical = Some(rr);

        for (question, answer) in &answers {
            for item in answer {
                if dns_question_matches_rr(question, &item.rr, None)? {
                    let a = item.rr.address().ok_or(Errno::EAFNOSUPPORT)?;
                    addresses.push((item.ifindex, in_addr_family(a), address_bytes(a)));
                }
            }
        }
    }

    // First the host as the record has it, then the one that this leads to.
    let normalized = dns_name_normalize(&srv.name, DnsLabelFlags::empty())?;
    let canonical = match canonical {
        Some(rr) => dns_name_normalize(rr.key.name(), DnsLabelFlags::empty())?,
        None => normalized.clone(),
    };
    reply.append(&(
        srv.priority,
        srv.weight,
        srv.port,
        normalized,
        addresses,
        canonical,
    ))?;
    Ok(true)
}

/// An `ay` for each string.
fn append_txt(reply: &mut BusMessage, rr: &DnsResourceRecord) -> Result {
    if rr.key.type_ != sd_dns::dns_type::DNS_TYPE_TXT {
        return Ok(());
    }
    rr.txt()
        .unwrap_or_default()
        .iter()
        .filter(|item| !item.is_empty())
        .try_for_each(|item| reply.append(item.as_slice()))
}

/// What is missing before a query for a service can be replied to.
pub(crate) enum ServiceAddresses {
    /// Nothing.
    Complete,
    Pending,
    /// None of the hosts could be looked up. This is the query for the last one, `None` if there was none.
    Failed(Option<Rc<DnsQuery>>),
}

/// Looks at the queries for the hosts that the service is on.
pub(crate) fn service_addresses(q: &DnsQuery) -> ServiceAddresses {
    if q.hook_query.is_some() || q.block_all_complete.get() > 0 {
        return ServiceAddresses::Pending;
    }
    if q.flags.get() & SD_RESOLVED_NO_ADDRESS != 0 {
        return ServiceAddresses::Complete;
    }

    let mut bad = None;
    let mut have_success = false;
    for aux in q.auxiliary_queries.to_vec() {
        if aux.hook_query.is_some() {
            return ServiceAddresses::Pending;
        }
        match aux.state.get() {
            DnsTransactionState::Pending => return ServiceAddresses::Pending,
            DnsTransactionState::Success if aux.auxiliary_result.get().is_none() => {
                have_success = true;
            }
            _ => bad = Some(aux),
        }
    }
    if have_success {
        ServiceAddresses::Complete
    } else {
        ServiceAddresses::Failed(bad)
    }
}

fn reply_service(q: &Rc<DnsQuery>) -> Result<Over> {
    match service_addresses(q) {
        ServiceAddresses::Pending => return Ok(false),
        ServiceAddresses::Complete => (),
        // C has an assertion here. This happens if the query for the only host was refused, which was replied already.
        ServiceAddresses::Failed(None) => return Ok(true),
        ServiceAddresses::Failed(Some(bad)) => {
            return match bad.auxiliary_result.get() {
                Some(Errno::ELOOP) => reply_cname_loop(q, &bad).map(|()| true),
                Some(e) => Err(e),
                None => reply_query_state(&bad).map(|()| true),
            };
        }
    }

    let mut reply = new_reply(q)?;
    let question = dns_query_question_for_protocol(q, q.answer_protocol.get());
    let answer = q.answer.borrow().clone();

    let mut canonical = None;
    reply.open_container(SD_BUS_TYPE_ARRAY, "(qqqsa(iiay)s)")?;
    for item in &answer {
        if dns_question_matches_rr(&question, &item.rr, None)?
            && append_srv(q, &mut reply, &item.rr)?
        {
            canonical.get_or_insert(&item.rr);
        }
    }
    let Some(canonical) = canonical else {
        return reply_no_such_rr(q).map(|()| true);
    };
    reply.close_container()?;

    reply.open_container(SD_BUS_TYPE_ARRAY, "ay")?;
    for item in &answer {
        if dns_question_matches_rr(&question, &item.rr, None)? {
            append_txt(&mut reply, &item.rr)?;
        }
    }
    reply.close_container()?;

    let (name, type_, domain) = dns_service_split(canonical.key.name())?;
    if type_.as_deref().unwrap_or_default().is_empty() {
        let message = format!(
            "'{}' does not provide a consistent set of service resource records",
            query_string(q)
        );
        return reply_method_error(q, BUS_ERROR_INCONSISTENT_SERVICE_RECORDS, message)
            .map(|()| true);
    }
    reply.append_args(&(name, type_, domain, dns_query_reply_flags_make(q)))?;
    send_reply(q, reply)
}

fn resolve_service_all_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    let r = reply_service(q);
    dns_query_finish(m, q, "service", r);
}

fn resolve_service_hostname_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    let Some(main) = q.auxiliary_for.get() else {
        return;
    };
    if q.state.get() == DnsTransactionState::Success {
        q.auxiliary_result
            .set(match dns_query_process_cname_many(m, q) {
                // The query was started again.
                Ok(DnsQueryCname::Cname) => return,
                r => r.err(),
            });
    }
    // Maybe this was the last one.
    resolve_service_all_complete(m, &main);
}

/// Looks up the host that a record says the service is on.
fn resolve_service_hostname(m: &mut Manager, q: &Rc<DnsQuery>, host: &str, ifindex: i32) -> Result {
    let question = dns_question_new_address(q.request_family.get(), host, false)?;

    let flags = q.flags.get() | SD_RESOLVED_NO_SEARCH;
    let aux = match dns_query_new(m, &question, &question, None, ifindex, flags) {
        Err(Errno::ENOANO) => {
            return reply_method_error(q, BUS_ERROR_DNS_REFUSED, "DNS query type refused.");
        }
        r => r?,
    };
    aux.request_family.set(q.request_family.get());
    aux.complete.set(Some(resolve_service_hostname_complete));

    match dns_query_make_auxiliary(&aux, q) {
        // There are more than enough of them already, no need to complain.
        Err(Errno::EAGAIN) => {
            dns_query_free(m, &aux);
            return Ok(());
        }
        r => r.inspect_err(|_| dns_query_free(m, &aux))?,
    }

    // Only the main query tracks the client.
    dns_query_go(m, &aux)
        .map(drop)
        .inspect_err(|_| dns_query_free(m, &aux))
}

fn reply_service_records(m: &mut Manager, q: &Rc<DnsQuery>) -> Result<Over> {
    let question = dns_query_question_for_protocol(q, q.answer_protocol.get());
    let answer = q.answer.borrow().clone();

    let mut has_root_domain = false;
    let mut found = 0;
    for item in &answer {
        if !dns_question_matches_rr(&question, &item.rr, None)? {
            continue;
        }
        let Some(srv) = item.rr.srv() else { continue };
        if dns_name_is_root(&srv.name) {
            has_root_domain = true;
            continue;
        }
        if q.flags.get() & SD_RESOLVED_NO_ADDRESS == 0 {
            q.block_all_complete.set(q.block_all_complete.get() + 1);
            let r = resolve_service_hostname(m, q, &srv.name, item.ifindex);
            q.block_all_complete.set(q.block_all_complete.get() - 1);
            r?;
        }
        found += 1;
    }

    if has_root_domain && found == 0 {
        // RFC 2782: the root domain as the only host says that the service is not to be had there.
        let message = format!(
            "'{}' does not provide the requested service",
            query_string(q)
        );
        return reply_method_error(q, BUS_ERROR_NO_SUCH_SERVICE, message).map(|()| true);
    }
    if found == 0 {
        return reply_no_such_rr(q).map(|()| true);
    }

    // Maybe that is all.
    resolve_service_all_complete(m, q);
    Ok(false)
}

fn bus_method_resolve_service_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    dns_query_reply(m, q, "service", reply_service_records);
}

fn bus_method_resolve_service(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let (ifindex, name, type_, domain, family, flags) =
        message.read_args::<(i32, &str, &str, &str, i32, u64)>()?;
    check_ifindex(ifindex)?;
    check_family(family)?;

    let name = Some(name).filter(|name| !name.is_empty());
    if let Some(name) = name.filter(|name| !dns_service_name_is_valid(name)) {
        return Err(invalid_args(format!("Invalid service name '{name}'")));
    }
    let type_ = Some(type_).filter(|type_| !type_.is_empty());
    if let Some(type_) = type_.filter(|type_| !dns_srv_type_is_valid(type_)) {
        return Err(invalid_args(format!("Invalid SRV service type '{type_}'")));
    }
    if !dns_name_is_valid(domain) {
        return Err(invalid_args(format!("Invalid domain '{domain}'")));
    }
    if name.is_some() && type_.is_none() {
        return Err(invalid_args(
            "Service name cannot be specified without service type.",
        ));
    }
    let ok = SD_RESOLVED_NO_TXT | SD_RESOLVED_NO_ADDRESS;
    let flags = check_flags(m, flags, name, ok)?;

    if m.refuse_record_types.contains(&DNS_TYPE_SRV) {
        return Err(Error::new(BUS_ERROR_DNS_REFUSED, "DNS query type refused."));
    }

    let with_txt = flags & SD_RESOLVED_NO_TXT == 0;
    let question_utf8 = dns_question_new_service(name, type_, Some(domain), with_txt, false)?;
    let question_idna = dns_question_new_service(name, type_, Some(domain), with_txt, true)?;

    bus_client_log(message, "service resolution");

    let flags = flags | SD_RESOLVED_NO_SEARCH;
    let q = dns_query_new_for_bus(m, &question_utf8, &question_idna, ifindex, flags)?;
    q.request_family.set(family);
    dns_query_start(m, &q, message, bus_method_resolve_service_complete)
}

/// Without a server the fields are zero and empty. `extended` ones have the port and the name of the server, too.
pub fn bus_dns_server_append(
    reply: &mut BusMessage,
    s: Option<&DnsServer>,
    with_ifindex: bool,
    extended: bool,
) -> Result {
    let ifindex = s.filter(|_| with_ifindex).map_or(0, dns_server_ifindex);
    let family = s.map_or(AF_UNSPEC, |s| in_addr_family(s.address));
    let address = s.map(|s| address_bytes(s.address)).unwrap_or_default();
    let port = s.map_or(0, |s| s.port);
    let server_name = s.and_then(|s| s.server_name.as_deref());

    match (with_ifindex, extended) {
        (true, true) => reply.append(&(ifindex, family, address, port, server_name)),
        (true, false) => reply.append(&(ifindex, family, address)),
        (false, true) => reply.append(&(family, address, port, server_name)),
        (false, false) => reply.append(&(family, address)),
    }
}

/// The array of what [`bus_dns_server_append`] makes of each.
pub fn bus_dns_servers_append(
    reply: &mut BusMessage,
    servers: &[Rc<DnsServer>],
    with_ifindex: bool,
    extended: bool,
) -> Result {
    let contents = match (with_ifindex, extended) {
        (true, true) => "(iiayqs)",
        (true, false) => "(iiay)",
        (false, true) => "(iayqs)",
        (false, false) => "(iay)",
    };
    reply.with_container(SD_BUS_TYPE_ARRAY, contents, |reply| {
        servers
            .iter()
            .try_for_each(|s| bus_dns_server_append(reply, Some(s), with_ifindex, extended))
    })
}

fn bus_property_get_dns_servers_internal(
    m: &Manager,
    reply: &mut BusMessage,
    extended: bool,
) -> BusResult {
    let mut servers = m.dns_servers.to_vec();
    servers.extend(m.links().iter().flat_map(|l| l.dns_servers.to_vec()));
    Ok(bus_dns_servers_append(reply, &servers, true, extended)?)
}

fn bus_property_get_domains(m: &mut Manager, _: &BusObject, reply: &mut BusMessage) -> BusResult {
    let mut domains: Vec<(i32, String, bool)> = m
        .search_domains
        .to_vec()
        .iter()
        .map(|d| (0, d.name.clone(), d.route_only.get()))
        .collect();
    for l in m.links() {
        for d in l.search_domains.to_vec() {
            domains.push((l.ifindex, d.name.clone(), d.route_only.get()));
        }
    }
    Ok(reply.append(&domains)?)
}

fn bus_property_get_transaction_statistics(
    m: &mut Manager,
    _: &BusObject,
    reply: &mut BusMessage,
) -> BusResult {
    let current = m.dns_transactions.len() as u64;
    Ok(reply.append(&(current, u64::from(m.n_transactions_total)))?)
}

fn bus_property_get_cache_statistics(
    m: &mut Manager,
    _: &BusObject,
    reply: &mut BusMessage,
) -> BusResult {
    let (mut size, mut hit, mut miss) = (0, 0, 0);
    for s in m.dns_scopes.to_vec() {
        let cache = s.cache.borrow();
        size += dns_cache_size(&cache) as u64;
        hit += u64::from(cache.n_hit);
        miss += u64::from(cache.n_miss);
    }
    Ok(reply.append(&(size, hit, miss))?)
}

fn bus_property_get_dnssec_statistics(
    m: &mut Manager,
    _: &BusObject,
    reply: &mut BusMessage,
) -> BusResult {
    let n = |verdict: DnssecVerdict| u64::from(m.n_dnssec_verdict[verdict as usize]);
    Ok(reply.append(&(
        n(DnssecVerdict::Secure),
        n(DnssecVerdict::Insecure),
        n(DnssecVerdict::Bogus),
        n(DnssecVerdict::Indeterminate),
    ))?)
}

/// `bus_property_get_string_set()`
pub(crate) fn append_names(reply: &mut BusMessage, names: &IndexSet<DnsName>) -> Result {
    let names: Vec<&str> = names.iter().map(|name| &**name).collect();
    reply.append(&names)
}

fn bus_property_get_resolv_conf_mode(
    _: &mut Manager,
    _: &BusObject,
    reply: &mut BusMessage,
) -> BusResult {
    let mode = resolv_conf_mode()
        .map_err(|e| {
            log_warning_errno!(e, "Failed to test /etc/resolv.conf mode, ignoring");
        })
        .ok();
    Ok(reply.append(&mode.map(|mode| mode.as_str()))?)
}

fn bus_method_reset_statistics(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let action = "org.freedesktop.resolve1.reset-statistics";
    if !bus_verify_polkit_async(m, message, action, &[])? {
        return Ok(());
    }
    bus_client_log(message, "statistics reset");

    dns_manager_reset_statistics(m);
    Ok(message.reply_method_return(&())?)
}

/// Reads the index that calls about a link begin with.
fn read_link(m: &Manager, message: &BusMessage) -> BusResult<Rc<Link>> {
    let ifindex = bus_message_read_ifindex(message)?;
    m.links
        .get(&ifindex)
        .cloned()
        .ok_or_else(|| Error::new(BUS_ERROR_NO_SUCH_LINK, format!("Link {ifindex} not known")))
}

fn call_link_method(
    m: &mut Manager,
    message: &BusMessage,
    handler: LinkMethodHandler,
) -> BusResult {
    let link = read_link(m, message)?;
    handler(m, &link, message)
}

fn bus_method_get_link(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let link = read_link(m, message)?;
    Ok(message.reply_method_return(&(ObjectPath::from(link_bus_path(&link)),))?)
}

fn bus_method_flush_caches(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    if !bus_verify_polkit_async(m, message, "org.freedesktop.resolve1.flush-caches", &[])? {
        return Ok(());
    }
    bus_client_log(message, "cache flush");

    manager_flush_caches(m, LOG_INFO);
    Ok(message.reply_method_return(&())?)
}

fn bus_method_reset_server_features(
    m: &mut Manager,
    _: &BusObject,
    message: &BusMessage,
) -> BusResult {
    let action = "org.freedesktop.resolve1.reset-server-features";
    if !bus_verify_polkit_async(m, message, action, &[])? {
        return Ok(());
    }
    bus_client_log(message, "server feature reset");

    let _ = dns_stream_disconnect_all(m);
    manager_reset_server_features(m);
    Ok(message.reply_method_return(&())?)
}

/// Reads `aa{say}`: the keys and values of each TXT record.
fn read_txt_datas(message: &BusMessage) -> BusResult<Vec<DnssdTxtData>> {
    let mut txt_data_items = Vec::new();
    if !message.enter_container(SD_BUS_TYPE_ARRAY, Some("a{say}"))? {
        return Err(Errno::ENXIO.into());
    }
    while message.enter_container(SD_BUS_TYPE_ARRAY, Some("{say}"))? {
        let mut txts = Vec::new();
        while message.enter_container(SD_BUS_TYPE_DICT_ENTRY, Some("say"))? {
            let key: &str = message.read()?;
            if key.is_empty() {
                return Err(invalid_args("Keys in DNS-SD TXT RRs can't be empty"));
            }
            if !ascii_is_valid(key) {
                return Err(invalid_args(format!(
                    "TXT key '{key}' contains non-ASCII symbols"
                )));
            }
            let value: &[u8] = message.read()?;
            txts.push(dnssd_txt_item_new_from_data(key, value));
            message.exit_container()?;
        }
        message.exit_container()?;

        if !txts.is_empty() {
            // The last one comes first.
            txt_data_items.insert(
                0,
                DnssdTxtData {
                    txts,
                    ..DnssdTxtData::default()
                },
            );
        }
    }
    message.exit_container()?;
    Ok(txt_data_items)
}

/// The service that a call describes. Fails if there is one with its ID.
fn read_service(m: &Manager, message: &BusMessage) -> BusResult<DnssdRegisteredService> {
    let originator = message.query_sender_creds(SD_BUS_CREDS_EUID)?.euid()?;

    let (id, name_template, type_, port, priority, weight) =
        message.read_args::<(&str, &str, &str, u16, u16, u16)>()?;
    if !filename_part_is_valid(id) {
        return Err(invalid_args(format!(
            "DNS-SD service identifier '{id}' is invalid"
        )));
    }
    if !dnssd_srv_type_is_valid(type_) {
        return Err(invalid_args(format!(
            "DNS-SD service type '{type_}' is invalid"
        )));
    }
    if m.dnssd_registered_services.contains_key(id) {
        return Err(Error::new(
            BUS_ERROR_DNSSD_SERVICE_EXISTS,
            format!("DNS-SD service '{id}' exists already"),
        ));
    }

    let mut service = DnssdRegisteredService {
        id: id.into(),
        name_template: RefCell::new(Some(name_template.into())),
        type_: Some(type_.into()),
        port,
        priority,
        weight,
        config_source: ResolveConfigSource::Dbus,
        originator,
        ..DnssdRegisteredService::default()
    };
    dnssd_render_instance_name(m, &service)?;

    service.txt_data_items = read_txt_datas(message)?;
    if service.txt_data_items.is_empty() {
        service.txt_data_items.push(DnssdTxtData {
            txts: dns_txt_item_new_empty(),
            ..DnssdTxtData::default()
        });
    }
    Ok(service)
}

fn dnssd_registered_service_on_bus_track(m: &mut Manager, s: &Rc<DnssdRegisteredService>) {
    log_debug!(
        "Client of DNS-SD service '{}' vanished, unregistering.",
        s.id
    );
    dnssd_registered_service_unregister(m, s);
}

fn bus_method_register_service(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    if m.mdns_support != ResolveSupport::Yes {
        return Err(Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Support for MulticastDNS is disabled",
        ));
    }
    let service = read_service(m, message)?;
    let path = bus_path_encode(DNSSD_PATH, &service.id)?;

    let action = "org.freedesktop.resolve1.register-service";
    if !bus_verify_polkit_async(m, message, action, &[])? {
        return Ok(());
    }

    let service = Rc::new(service);
    let bus = message.bus().ok_or(Errno::ENOTCONN)?;
    let weak = Rc::downgrade(&service);
    let handler = move |m: &mut Manager, _: &BusTrack| {
        if let Some(s) = weak.upgrade() {
            dnssd_registered_service_on_bus_track(m, &s);
        }
    };
    let bus_track = BusTrack::new(m, &bus, Some(Rc::new(handler)))?;
    bus_track.add_sender(m, message)?;
    service.bus_track.replace(Some(bus_track));

    m.dnssd_registered_services
        .insert(service.id.clone(), service);
    manager_refresh_rrs(m);
    Ok(message.reply_method_return(&(ObjectPath::from(path),))?)
}

fn bus_method_unregister_service(
    m: &mut Manager,
    _: &BusObject,
    message: &BusMessage,
) -> BusResult {
    let path: ObjectPath<'_> = message.read()?;
    let name = bus_path_decode(&path, DNSSD_PATH)?.ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_SUCH_DNSSD_SERVICE,
            format!("DNS-SD service with object path '{path}' does not exist"),
        )
    })?;
    let s = m.dnssd_registered_services.get(&name).cloned();
    let s = s.ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_SUCH_DNSSD_SERVICE,
            format!("DNS-SD service '{name}' not known"),
        )
    })?;
    bus_dnssd_method_unregister(m, &s, message)
}

fn bus_method_get_delegate(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let id: &str = message.read()?;
    let d = m.delegates.get(id).ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_SUCH_DELEGATE,
            format!("Delegate '{id}' not known"),
        )
    })?;
    Ok(message.reply_method_return(&(ObjectPath::from(dns_delegate_bus_path(d)),))?)
}

fn bus_method_list_delegates(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let delegates: Vec<(&str, ObjectPath<'_>)> = m
        .delegates
        .values()
        .map(|d| (d.id.as_str(), dns_delegate_bus_path(d).into()))
        .collect();
    Ok(message.reply_method_return(&(delegates,))?)
}

macro_rules! link_method {
    ($handler:expr) => {
        |m, _, message| call_link_method(m, message, $handler)
    };
}

static RESOLVE_VTABLE: Vtable<Manager, BusObject> = Vtable::new(
    0,
    &[
        Vtable::property(
            "LLMNRHostname",
            "s",
            |m, _, reply| Ok(reply.append(&m.llmnr_hostname)?),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "LLMNR",
            "s",
            |m, _, reply| Ok(reply.append(m.llmnr_support.as_str())?),
            0,
        ),
        Vtable::property(
            "MulticastDNS",
            "s",
            |m, _, reply| Ok(reply.append(m.mdns_support.as_str())?),
            0,
        ),
        Vtable::property(
            "DNSOverTLS",
            "s",
            |m, _, reply| Ok(reply.append(manager_get_dns_over_tls_mode(m).as_str())?),
            0,
        ),
        Vtable::property(
            "DNS",
            "a(iiay)",
            |m, _, reply| bus_property_get_dns_servers_internal(m, reply, false),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "DNSEx",
            "a(iiayqs)",
            |m, _, reply| bus_property_get_dns_servers_internal(m, reply, true),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "FallbackDNS",
            "a(iiay)",
            |m, _, reply| {
                let servers = m.fallback_dns_servers.to_vec();
                Ok(bus_dns_servers_append(reply, &servers, true, false)?)
            },
            CONST,
        ),
        Vtable::property(
            "FallbackDNSEx",
            "a(iiayqs)",
            |m, _, reply| {
                let servers = m.fallback_dns_servers.to_vec();
                Ok(bus_dns_servers_append(reply, &servers, true, true)?)
            },
            CONST,
        ),
        Vtable::property(
            "CurrentDNSServer",
            "(iiay)",
            |m, _, reply| {
                let s = m.current_dns_server.as_deref();
                Ok(bus_dns_server_append(reply, s, true, false)?)
            },
            EMITS_CHANGE,
        ),
        Vtable::property(
            "CurrentDNSServerEx",
            "(iiayqs)",
            |m, _, reply| {
                let s = m.current_dns_server.as_deref();
                Ok(bus_dns_server_append(reply, s, true, true)?)
            },
            EMITS_CHANGE,
        ),
        Vtable::property("Domains", "a(isb)", bus_property_get_domains, 0),
        Vtable::property(
            "TransactionStatistics",
            "(tt)",
            bus_property_get_transaction_statistics,
            0,
        ),
        Vtable::property(
            "CacheStatistics",
            "(ttt)",
            bus_property_get_cache_statistics,
            0,
        ),
        Vtable::property(
            "DNSSEC",
            "s",
            |m, _, reply| Ok(reply.append(manager_get_dnssec_mode(m).as_str())?),
            0,
        ),
        Vtable::property(
            "DNSSECStatistics",
            "(tttt)",
            bus_property_get_dnssec_statistics,
            0,
        ),
        Vtable::property(
            "DNSSECSupported",
            "b",
            |m, _, reply| Ok(reply.append(&manager_dnssec_supported(m))?),
            0,
        ),
        Vtable::property(
            "DNSSECNegativeTrustAnchors",
            "as",
            |m, _, reply| Ok(append_names(reply, &m.trust_anchor.negative_by_name)?),
            0,
        ),
        Vtable::property(
            "DNSStubListener",
            "s",
            |m, _, reply| Ok(reply.append(m.dns_stub_listener_mode.as_str())?),
            0,
        ),
        Vtable::property("ResolvConfMode", "s", bus_property_get_resolv_conf_mode, 0),
        Vtable::method(
            "ResolveHostname",
            &[
                ("i", "ifindex"),
                ("s", "name"),
                ("i", "family"),
                ("t", "flags"),
            ],
            &[("a(iiay)", "addresses"), ("s", "canonical"), ("t", "flags")],
            bus_method_resolve_hostname,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ResolveAddress",
            &[
                ("i", "ifindex"),
                ("i", "family"),
                ("ay", "address"),
                ("t", "flags"),
            ],
            &[("a(is)", "names"), ("t", "flags")],
            bus_method_resolve_address,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ResolveRecord",
            &[
                ("i", "ifindex"),
                ("s", "name"),
                ("q", "class"),
                ("q", "type"),
                ("t", "flags"),
            ],
            &[("a(iqqay)", "records"), ("t", "flags")],
            bus_method_resolve_record,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ResolveService",
            &[
                ("i", "ifindex"),
                ("s", "name"),
                ("s", "type"),
                ("s", "domain"),
                ("i", "family"),
                ("t", "flags"),
            ],
            &[
                ("a(qqqsa(iiay)s)", "srv_data"),
                ("aay", "txt_data"),
                ("s", "canonical_name"),
                ("s", "canonical_type"),
                ("s", "canonical_domain"),
                ("t", "flags"),
            ],
            bus_method_resolve_service,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetLink",
            &[("i", "ifindex")],
            &[("o", "path")],
            bus_method_get_link,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDNS",
            &[("i", "ifindex"), ("a(iay)", "addresses")],
            &[],
            link_method!(bus_link_method_set_dns_servers),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDNSEx",
            &[("i", "ifindex"), ("a(iayqs)", "addresses")],
            &[],
            link_method!(bus_link_method_set_dns_servers_ex),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDomains",
            &[("i", "ifindex"), ("a(sb)", "domains")],
            &[],
            link_method!(bus_link_method_set_domains),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDefaultRoute",
            &[("i", "ifindex"), ("b", "enable")],
            &[],
            link_method!(bus_link_method_set_default_route),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkLLMNR",
            &[("i", "ifindex"), ("s", "mode")],
            &[],
            link_method!(bus_link_method_set_llmnr),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkMulticastDNS",
            &[("i", "ifindex"), ("s", "mode")],
            &[],
            link_method!(bus_link_method_set_mdns),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDNSOverTLS",
            &[("i", "ifindex"), ("s", "mode")],
            &[],
            link_method!(bus_link_method_set_dns_over_tls),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDNSSEC",
            &[("i", "ifindex"), ("s", "mode")],
            &[],
            link_method!(bus_link_method_set_dnssec),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDNSSECNegativeTrustAnchors",
            &[("i", "ifindex"), ("as", "names")],
            &[],
            link_method!(bus_link_method_set_dnssec_negative_trust_anchors),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "RevertLink",
            &[("i", "ifindex")],
            &[],
            link_method!(bus_link_method_revert),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "RegisterService",
            &[
                ("s", "id"),
                ("s", "name_template"),
                ("s", "type"),
                ("q", "service_port"),
                ("q", "service_priority"),
                ("q", "service_weight"),
                ("aa{say}", "txt_datas"),
            ],
            &[("o", "service_path")],
            bus_method_register_service,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "UnregisterService",
            &[("o", "service_path")],
            &[],
            bus_method_unregister_service,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ResetStatistics",
            &[],
            &[],
            bus_method_reset_statistics,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "FlushCaches",
            &[],
            &[],
            bus_method_flush_caches,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ResetServerFeatures",
            &[],
            &[],
            bus_method_reset_server_features,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetDelegate",
            &[("s", "id")],
            &[("o", "path")],
            bus_method_get_delegate,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ListDelegates",
            &[],
            &[("a(so)", "delegates")],
            bus_method_list_delegates,
            UNPRIVILEGED,
        ),
    ],
);

pub const MANAGER_OBJECT: BusObjectImplementation<Manager, BusObject> = BusObjectImplementation {
    vtables: &[&RESOLVE_VTABLE],
    children: &[LINK_OBJECT, DNSSD_OBJECT, DNS_DELEGATE_OBJECT],
    ..BusObjectImplementation::new(MANAGER_PATH, MANAGER_INTERFACE)
};

/// All that is on the bus, also for `--bus-introspect=`.
pub static BUS_OBJECTS: [BusObjectImplementation<Manager, BusObject>; 2] =
    [MANAGER_OBJECT, log_control_object()];

fn match_prepare_for_sleep(m: &mut Manager, message: &BusMessage) {
    match message.read::<bool>() {
        Err(e) => {
            bus_log_parse_error(e);
            return;
        }
        Ok(true) => return,
        Ok(false) => (),
    }

    log_debug!("Coming back from suspend, closing all TCP connections...");
    let _ = dns_stream_disconnect_all(m);

    log_debug!("Coming back from suspend, resetting all probed server features...");
    manager_reset_server_features(m);

    log_debug!("Coming back from suspend, verifying all RRs...");
    manager_verify_all(m);
}

pub fn manager_connect_bus(m: &mut Manager) -> Result {
    if m.daemon.bus().is_some() {
        return Ok(());
    }

    let bus = bus_open_system_watch_bind_with_description(Some("bus-api-resolve"))
        .map_err(|e| log_error_errno!(e, "Failed to connect to system bus"))?;

    let objects = m.daemon.bus_event.objects.clone();
    BUS_OBJECTS
        .iter()
        .try_for_each(|i| bus_add_implementation(&objects, i, &BusObject::Manager))?;

    // Before the name is requested, unlike in C, since replies are for the event loop to pass on.
    bus_attach_event(m, &bus, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
    bus_request_name_async(m, &bus, "org.freedesktop.resolve1", 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))?;

    let sleep: BusMatchHandler<Manager> = Rc::new(|m, message| {
        match_prepare_for_sleep(m, message);
        false
    });
    let BusLocator {
        destination,
        path,
        interface,
    } = BUS_LOGIN_MGR;
    if let Err(e) = bus_match_signal_async_floating(
        m,
        &bus,
        Some(destination),
        Some(path),
        Some(interface),
        Some("PrepareForSleep"),
        sleep,
    ) {
        log_warning_errno!(e, "Failed to request match for PrepareForSleep, ignoring");
    }
    Ok(())
}

/// `manager_send_changed()` and `manager_send_changed_strv()`. Does nothing without a bus.
pub fn manager_send_changed(m: &mut Manager, properties: &[&str]) -> Result {
    let Some(bus) = m.daemon.bus().filter(|bus| bus.is_ready()) else {
        return Ok(());
    };
    let objects = m.daemon.bus_event.objects.clone();
    objects
        .emit_properties_changed(m, &bus, MANAGER_PATH, MANAGER_INTERFACE, Some(properties))
        .map_err(|e| {
            log_notice_errno!(
                e.errno(),
                "Failed to emit notification about changed properties"
            )
        })
}

#[cfg(test)]
#[path = "tests/bus.rs"]
pub mod tests;
