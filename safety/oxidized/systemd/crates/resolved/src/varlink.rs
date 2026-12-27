//! `io.systemd.Resolve` and `io.systemd.Resolve.Monitor`

use sd_basic::errno::errno_is_disconnect;
use sd_basic::in_addr_util::{in_addr_family, in_addr_ifindex_to_string};
use sd_basic::log_full_errno;
use sd_basic::socket_netlink::in_addr_ifindex_from_string_auto;
use sd_daemon_shared::bus_polkit::{varlink_dispatch_polkit_only, varlink_verify_polkit_async};
use sd_daemon_shared::{AttachedServer, LinkState, VarlinkServer};
use sd_dns::dns_domain::{
    DnsLabelFlags, dns_name_is_root, dns_name_is_valid, dns_name_normalize,
    dns_service_name_is_valid, dns_service_split, dns_srv_type_is_valid,
};
use sd_dns::dns_packet::{DNS_RCODE_NXDOMAIN, sd_resolved_flags_make};
use sd_dns::dns_question::{
    DnsQuestionFlags, dns_question_add, dns_question_matches_rr, dns_question_new,
    dns_question_new_address, dns_question_new_reverse, dns_question_new_service,
};
use sd_dns::dns_rr::{
    dns_resource_key_new, dns_resource_record_to_json, dns_resource_record_to_wire_format,
};
use sd_dns::dns_type::{
    DNS_CLASS_IN, DNS_TYPE_SRV, DNS_TYPE_TXT, dns_type_is_obsolete, dns_type_is_valid_query,
    dns_type_is_zone_transfer,
};
use sd_dns::resolved_def::{
    SD_RESOLVED_CLAMP_TTL, SD_RESOLVED_NO_ADDRESS, SD_RESOLVED_NO_SEARCH, SD_RESOLVED_NO_TXT,
    SD_RESOLVED_SYNTHETIC,
};
use sd_varlink::interfaces::varlink_io_systemd_resolve::VL_INTERFACE_IO_SYSTEMD_RESOLVE;
use sd_varlink::interfaces::varlink_io_systemd_resolve_monitor::VL_INTERFACE_IO_SYSTEMD_RESOLVE_MONITOR;
use sd_varlink::interfaces::varlink_io_systemd_service::{
    VL_INTERFACE_IO_SYSTEMD_SERVICE, varlink_method_get_environment, varlink_method_get_log_level,
    varlink_method_ping, varlink_method_set_log_level,
};
use sd_varlink::json::{self, Builder, DispatchField, MANDATORY, RELAX, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, MethodFn, ServerFlags, dispatch_table};

use crate::bus::{
    ServiceAddresses, address_bytes, auxiliary_answers, first_match, service_addresses,
};
use crate::dns_browse_services::{dns_service_browser_detach, dns_subscribe_browse_service};
use crate::dns_query::{
    DnsQueryCname, DnsQueryComplete, dns_query_complete, dns_query_free, dns_query_go,
    dns_query_make_auxiliary, dns_query_new, dns_query_process_cname_many,
    dns_query_question_for_protocol, dns_query_reply_flags_make, dns_query_string,
    validate_and_mangle_query_flags,
};
use crate::dns_scope::dns_scope_to_json;
use crate::dns_server::{dns_server_dump_state_to_json, dns_server_reset_accessible_all};
use crate::dns_stream::dns_stream_disconnect_all;
use crate::dns_synthesize::dns_synthesize_protocol;
use crate::manager::{
    VarlinkUserdata, dns_manager_dump_statistics_json, dns_manager_reset_statistics,
    manager_dump_dns_configuration_json, manager_flush_caches, manager_reset_server_features,
    manager_start_dns_configuration_monitor, manager_stop_dns_configuration_monitor,
};
use crate::prelude::*;

const SOCKET_PATH: &str = "/run/systemd/resolve/io.systemd.Resolve";
const MONITOR_SOCKET_PATH: &str = "/run/systemd/resolve/io.systemd.Resolve.Monitor";

struct LookupParameters {
    ifindex: i32,
    flags: u64,
    family: i32,
    address: Vec<u8>,
    name: Option<String>,
    class: u16,
    type_: u16,
}

impl Default for LookupParameters {
    fn default() -> Self {
        Self {
            ifindex: 0,
            flags: 0,
            family: AF_UNSPEC,
            address: Vec::new(),
            name: None,
            class: DNS_CLASS_IN,
            type_: 0,
        }
    }
}

const RESOLVE_HOSTNAME_TABLE: &[DispatchField<LookupParameters>] = dispatch_table! { LookupParameters;
    "ifindex", _, json::dispatch_ifindex, ifindex, RELAX;
    "name", VariantType::String, json::dispatch_string, name, MANDATORY;
    "family", _, json::dispatch_address_family, family, RELAX;
    "flags", _, json::dispatch_uint64, flags, 0;
};

const RESOLVE_ADDRESS_TABLE: &[DispatchField<LookupParameters>] = dispatch_table! { LookupParameters;
    "ifindex", _, json::dispatch_ifindex, ifindex, RELAX;
    "family", _, json::dispatch_address_family, family, MANDATORY;
    "address", VariantType::Array, json::dispatch_byte_array, address, MANDATORY;
    "flags", _, json::dispatch_uint64, flags, 0;
};

const RESOLVE_RECORD_TABLE: &[DispatchField<LookupParameters>] = dispatch_table! { LookupParameters;
    "ifindex", _, json::dispatch_ifindex, ifindex, RELAX;
    "name", VariantType::String, json::dispatch_string, name, MANDATORY;
    "class", _, json::dispatch_uint16, class, 0;
    "type", _, json::dispatch_uint16, type_, MANDATORY;
    "flags", _, json::dispatch_uint64, flags, 0;
};

#[derive(Default)]
struct LookupParametersResolveService {
    name: Option<String>,
    type_: Option<String>,
    domain: Option<String>,
    family: i32,
    ifindex: i32,
    flags: u64,
}

const RESOLVE_SERVICE_TABLE: &[DispatchField<LookupParametersResolveService>] = dispatch_table! { LookupParametersResolveService;
    "name", VariantType::String, json::dispatch_string, name, 0;
    "type", VariantType::String, json::dispatch_string, type_, 0;
    "domain", VariantType::String, json::dispatch_string, domain, MANDATORY;
    "ifindex", _, json::dispatch_ifindex, ifindex, RELAX;
    "family", _, json::dispatch_address_family, family, RELAX;
    "flags", _, json::dispatch_uint64, flags, 0;
};

#[derive(Default)]
struct LookupParametersBrowseServices {
    domain: Option<String>,
    type_: Option<String>,
    ifindex: i32,
    flags: u64,
}

const BROWSE_SERVICES_TABLE: &[DispatchField<LookupParametersBrowseServices>] = dispatch_table! { LookupParametersBrowseServices;
    "domain", VariantType::String, json::dispatch_string, domain, 0;
    "type", VariantType::String, json::dispatch_string, type_, 0;
    "ifindex", _, json::dispatch_int32, ifindex, 0;
    "flags", _, json::dispatch_uint64, flags, 0;
};

/// An error that the client was told of: `Link::error()` always fails, which is no failure of ours if it is the answer.
fn refuse(link: &VarlinkLink, error_id: &str) -> Result<Over> {
    refuse_with(link, error_id, Builder::new())
}

fn refuse_with(link: &VarlinkLink, error_id: &str, parameters: Builder) -> Result<Over> {
    let _ = link.error(error_id, parameters);
    Ok(true)
}

/// If the query was refused the client was told so.
fn dns_query_new_for_varlink(
    m: &mut Manager,
    question_utf8: &DnsQuestion,
    question_idna: &DnsQuestion,
    ifindex: i32,
    flags: u64,
    link: &VarlinkLink,
) -> Result<Rc<DnsQuery>> {
    let r = dns_query_new(m, question_utf8, question_idna, None, ifindex, flags);
    if matches!(r, Err(Errno::ENOANO)) {
        link.error("io.systemd.Resolve.QueryRefused", ())?;
    }
    r
}

fn varlink_request(q: &DnsQuery) -> Result<VarlinkLink> {
    q.varlink_request.borrow().clone().ok_or(Errno::EINVAL)
}

/// The fields for what the server said about its error, if anything.
fn extended_dns_error(q: &DnsQuery, parameters: Builder) -> Builder {
    let rcode = q.answer_ede_rcode.get();
    let message = q.answer_ede_msg.borrow();
    let message = message.as_deref().unwrap_or_default();
    parameters
        .pair_condition(rcode >= 0, "extendedDNSErrorCode", rcode)
        .pair_condition(
            rcode >= 0 && !message.is_empty(),
            "extendedDNSErrorMessage",
            message,
        )
}

fn reply_query_state(q: &DnsQuery) -> Result<Over> {
    use DnsTransactionState as State;

    let link = varlink_request(q)?;
    let query_string = |parameters: Builder| {
        parameters.string_non_empty("queryString", dns_query_string(q).as_deref())
    };
    let error_id = match q.state.get() {
        State::NoServers => "io.systemd.Resolve.NoNameServers",
        State::Timeout => "io.systemd.Resolve.QueryTimedOut",
        State::AttemptsMaxReached => "io.systemd.Resolve.MaxAttemptsReached",
        State::InvalidReply => "io.systemd.Resolve.InvalidReply",
        State::Errno => {
            let _ = link.error_errno(q.answer_errno.get().unwrap_or(Errno::EIO));
            return Ok(true);
        }
        State::Aborted => "io.systemd.Resolve.QueryAborted",
        State::DnssecFailed => {
            let result = q.answer_dnssec_result.get().map(|r| r.as_str());
            return refuse_with(
                &link,
                "io.systemd.Resolve.DNSSECValidationFailed",
                extended_dns_error(q, Builder::new().string("result", result)),
            );
        }
        State::NoTrustAnchor => "io.systemd.Resolve.NoTrustAnchor",
        State::RrTypeUnsupported => "io.systemd.Resolve.ResourceRecordTypeUnsupported",
        State::NetworkDown => "io.systemd.Resolve.NetworkDown",
        State::NoSource => "io.systemd.Resolve.NoSource",
        State::StubLoop => "io.systemd.Resolve.StubLoop",
        // Only if a host does not have LLMNR by TCP, in which case we know quickly that we cannot resolve an address.
        State::NotFound => {
            let parameters = Builder::new().integer("rcode", DNS_RCODE_NXDOMAIN);
            return refuse_with(
                &link,
                "io.systemd.Resolve.DNSError",
                query_string(parameters),
            );
        }
        State::RcodeFailure => {
            let parameters = Builder::new().integer("rcode", q.answer_rcode.get());
            return refuse_with(
                &link,
                "io.systemd.Resolve.DNSError",
                query_string(extended_dns_error(q, parameters)),
            );
        }
        #[expect(
            clippy::unreachable,
            reason = "C has assert_not_reached() here: this is called for queries that failed"
        )]
        State::Null | State::Pending | State::Validating | State::Success => {
            unreachable!("the query did not fail")
        }
    };
    refuse(&link, error_id)
}

fn vl_on_disconnect(m: &mut Manager, link: &VarlinkLink) {
    let q = link.userdata().data.query.clone();
    if let Some(q) = q.filter(|q| q.state.get().is_live()) {
        log_debug!("Client of active query vanished, aborting query.");
        dns_query_complete(m, &q, DnsTransactionState::Aborted);
    }
    if let Some(sb) = m.dns_service_browsers.get(&link.id()).cloned() {
        dns_service_browser_detach(m, &sb);
    }
}

/// Returns whether it was there.
fn remove_link(subscription: &mut Vec<VarlinkLink>, link: &VarlinkLink) -> bool {
    let n = subscription.len();
    subscription.retain(|l| l != link);
    subscription.len() != n
}

fn vl_on_notification_disconnect(m: &mut Manager, link: &VarlinkLink) {
    if remove_link(&mut m.varlink_query_results_subscription, link) {
        log_debug!(
            "{} query result monitor clients remain active",
            m.varlink_query_results_subscription.len()
        );
    }
    if remove_link(&mut m.varlink_dns_configuration_subscription, link) {
        log_debug!(
            "{} DNS monitor clients remain active",
            m.varlink_dns_configuration_subscription.len()
        );
        if m.varlink_dns_configuration_subscription.is_empty() {
            manager_stop_dns_configuration_monitor(m);
        }
    }
}

fn build_address(a: IpAddr, ifindex: i32) -> Value {
    Builder::new()
        .pair_condition(ifindex > 0, "ifindex", ifindex)
        .integer("family", in_addr_family(a))
        .byte_array("address", &address_bytes(a))
        .build()
}

/// Adds the addresses that the answer has for the question, and returns the first record of these.
fn find_addr_records(
    array: &mut Vec<Value>,
    question: &DnsQuestion,
    answer: &DnsAnswer,
    search_domain: Option<&str>,
) -> Result<Option<Rc<DnsResourceRecord>>> {
    let mut canonical = None;
    for item in answer {
        if !dns_question_matches_rr(question, &item.rr, search_domain)? {
            continue;
        }
        let a = item.rr.address().ok_or(Errno::EAFNOSUPPORT)?;
        array.push(build_address(a, item.ifindex));
        canonical.get_or_insert(&item.rr);
    }
    Ok(canonical.cloned())
}

/// Whether the query is over and to be freed.
type Over = bool;

/// What handlers `complete` have in common. `reply` is called if there is an answer. Returns `None` if the query was started again.
fn dns_query_reply(
    m: &mut Manager,
    q: &Rc<DnsQuery>,
    reply: fn(&mut Manager, &Rc<DnsQuery>, &VarlinkLink) -> Result<Over>,
) -> Option<Result<Over>> {
    let link = match varlink_request(q) {
        Ok(link) => link,
        Err(e) => return Some(Err(e)),
    };
    if q.state.get() != DnsTransactionState::Success {
        return Some(reply_query_state(q));
    }
    match dns_query_process_cname_many(m, q) {
        Ok(DnsQueryCname::Cname) => None,
        Ok(_) => Some(reply(m, q, &link)),
        Err(Errno::ELOOP) => Some(refuse(&link, "io.systemd.Resolve.CNAMELoop")),
        Err(e) => Some(Err(e)),
    }
}

/// Clients that are gone are not worth more than a debug message.
fn error_level(e: Errno) -> i32 {
    if errno_is_disconnect(e) {
        LOG_DEBUG
    } else {
        LOG_ERR
    }
}

fn dns_query_finish(
    m: &mut Manager,
    q: &Rc<DnsQuery>,
    r: Result<Over>,
    log_level: fn(Errno) -> i32,
    failure: &str,
) {
    match r {
        Ok(false) => return,
        Ok(true) => (),
        Err(e) => {
            log_full_errno!(log_level(e), e, "{failure}");
            if let Ok(link) = varlink_request(q) {
                let _ = link.error_errno(e);
            }
        }
    }
    dns_query_free(m, q);
}

fn reply_hostname(_: &mut Manager, q: &Rc<DnsQuery>, link: &VarlinkLink) -> Result<Over> {
    let question = dns_query_question_for_protocol(q, q.answer_protocol.get());
    let search_domain = q.answer_search_domain.get();
    let search_domain = search_domain.as_ref().map(|d| d.name.as_str());
    let answer = q.answer.borrow().clone();

    let mut array = Vec::new();
    let canonical = find_addr_records(&mut array, &question, &answer, search_domain)?;
    let Some(canonical) = canonical else {
        return refuse(link, "io.systemd.Resolve.NoSuchResourceRecord");
    };
    let normalized = dns_name_normalize(canonical.key.name(), DnsLabelFlags::empty())?;
    link.reply(
        Builder::new()
            .pair("addresses", array)
            .string("name", normalized.as_str())
            .unsigned("flags", dns_query_reply_flags_make(q)),
    )?;
    Ok(true)
}

fn vl_method_resolve_hostname_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    if let Some(r) = dns_query_reply(m, q, reply_hostname) {
        dns_query_finish(m, q, r, error_level, "Failed to send hostname reply");
    }
}

/// If the name is an address already there is no need to involve the network. Returns whether there was a reply.
fn parse_as_address(link: &VarlinkLink, p: &LookupParameters, name: &str) -> Result<bool> {
    let Ok((parsed, parsed_ifindex)) = in_addr_ifindex_from_string_auto(name) else {
        return Ok(false);
    };
    let ff = in_addr_family(parsed);
    if (p.family != AF_UNSPEC && ff != p.family)
        || (p.ifindex > 0 && parsed_ifindex > 0 && parsed_ifindex != p.ifindex)
    {
        link.error("io.systemd.Resolve.NoSuchResourceRecord", ())?;
    }
    let ifindex = if parsed_ifindex > 0 {
        parsed_ifindex
    } else {
        p.ifindex
    };

    // The canonical name is the address in its canonical form.
    let flags = sd_resolved_flags_make(Some(dns_synthesize_protocol(p.flags)), ff, true, true)
        | SD_RESOLVED_SYNTHETIC;
    link.reply(
        Builder::new()
            .pair("addresses", vec![build_address(parsed, ifindex)])
            .string("name", in_addr_ifindex_to_string(parsed, ifindex).as_str())
            .unsigned("flags", flags),
    )?;
    Ok(true)
}

/// A connection has one query at a time.
fn check_lookup(link: &VarlinkLink, flags: MethodFlags) -> Result {
    if link.userdata().data.query.is_some() {
        return Err(Errno::EBUSY);
    }
    if flags.contains(MethodFlags::ONEWAY) {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

/// If there is something wrong with the flags the client was told so.
fn check_flags(
    m: &Manager,
    link: &VarlinkLink,
    flags: u64,
    name: Option<&str>,
    ok: u64,
) -> Result<u64> {
    let r = validate_and_mangle_query_flags(m, flags, name, ok);
    if r.is_err() {
        link.error_invalid_parameter_name("flags")?;
    }
    r
}

/// The method is done: the reply comes when the query is complete.
fn dns_query_start(
    m: &mut Manager,
    q: &Rc<DnsQuery>,
    link: &VarlinkLink,
    complete: DnsQueryComplete,
) -> Result {
    q.varlink_request.replace(Some(link.clone()));
    link.userdata().data.query = Some(q.clone());
    q.complete.set(Some(complete));

    dns_query_go(m, q)
        .map(drop)
        .inspect_err(|_| dns_query_free(m, q))
}

fn vl_method_resolve_hostname(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    check_lookup(link, flags)?;
    let mut p = LookupParameters::default();
    link.dispatch(parameters, RESOLVE_HOSTNAME_TABLE, &mut p)?;
    let name = p.name.take().unwrap_or_default();

    if !dns_name_is_valid(&name) {
        return link.error_invalid_parameter_name("name");
    }
    p.flags = check_flags(m, link, p.flags, Some(&name), SD_RESOLVED_NO_SEARCH)?;

    if parse_as_address(link, &p, &name)? {
        return Ok(());
    }

    let question_utf8 = dns_question_new_address(p.family, &name, false)?;
    let question_idna = match dns_question_new_address(p.family, &name, true) {
        Err(Errno::EALREADY) => question_utf8.clone(),
        r => r?,
    };

    let q = dns_query_new_for_varlink(m, &question_utf8, &question_idna, p.ifindex, p.flags, link)?;
    q.request_family.set(p.family);
    dns_query_start(m, &q, link, vl_method_resolve_hostname_complete)
}

fn reply_address(_: &mut Manager, q: &Rc<DnsQuery>, link: &VarlinkLink) -> Result<Over> {
    let question = dns_query_question_for_protocol(q, q.answer_protocol.get());
    let answer = q.answer.borrow().clone();

    let mut array = Vec::new();
    for item in &answer {
        if !dns_question_matches_rr(&question, &item.rr, None)? {
            continue;
        }
        let name = item.rr.ptr().ok_or(Errno::EINVAL)?;
        let normalized = dns_name_normalize(name, DnsLabelFlags::empty())?;
        array.push(
            Builder::new()
                .pair_condition(item.ifindex > 0, "ifindex", item.ifindex)
                .string("name", normalized.as_str())
                .build(),
        );
    }
    if array.is_empty() {
        return refuse(link, "io.systemd.Resolve.NoSuchResourceRecord");
    }
    link.reply(
        Builder::new()
            .pair("names", array)
            .unsigned("flags", dns_query_reply_flags_make(q)),
    )?;
    Ok(true)
}

fn vl_method_resolve_address_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    if let Some(r) = dns_query_reply(m, q, reply_address) {
        dns_query_finish(m, q, r, error_level, "Failed to send address reply");
    }
}

/// `None` if the size does not fit the family.
fn address_from_bytes(family: i32, bytes: &[u8]) -> Option<IpAddr> {
    match family {
        AF_INET => <[u8; 4]>::try_from(bytes).ok().map(IpAddr::from),
        AF_INET6 => <[u8; 16]>::try_from(bytes).ok().map(IpAddr::from),
        _ => None,
    }
}

fn vl_method_resolve_address(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    check_lookup(link, flags)?;
    let mut p = LookupParameters::default();
    link.dispatch(parameters, RESOLVE_ADDRESS_TABLE, &mut p)?;

    let Some(a) = address_from_bytes(p.family, &p.address) else {
        return link.error("io.systemd.Resolve.BadAddressSize", ());
    };
    let flags = check_flags(m, link, p.flags, None, 0)?;

    let question = dns_question_new_reverse(a)?;
    let flags = flags | SD_RESOLVED_NO_SEARCH;
    let q = dns_query_new_for_varlink(m, &question, &question, p.ifindex, flags, link)?;
    q.request_family.set(p.family);
    q.request_address.set(Some(a));
    dns_query_start(m, &q, link, vl_method_resolve_address_complete)
}

/// The strings of TXT records.
fn append_txt(txt: &mut Vec<Value>, rr: &DnsResourceRecord) {
    if rr.key.type_ != DNS_TYPE_TXT {
        return;
    }
    let items = rr.txt().unwrap_or_default();
    txt.extend(
        items
            .iter()
            .filter(|item| !item.is_empty())
            .map(|item| json::octescape(item)),
    );
}

/// Returns whether there was something to append: not if it is another kind of record, or if no address of the host is known.
fn append_srv(q: &DnsQuery, rr: &DnsResourceRecord, array: &mut Vec<Value>) -> Result<bool> {
    let Some(srv) = rr.srv() else {
        return Ok(false);
    };
    let with_address = q.flags.get() & SD_RESOLVED_NO_ADDRESS == 0;
    let mut answers = Vec::new();
    let mut canonical = None;
    if with_address {
        answers = auxiliary_answers(q, &srv.name)?;
        let Some(rr) = first_match(&answers)? else {
            return Ok(false);
        };
        canonical = Some(rr);
    }

    let normalized = dns_name_normalize(&srv.name, DnsLabelFlags::empty())?;
    let mut v = Builder::new()
        .unsigned("priority", srv.priority)
        .unsigned("weight", srv.weight)
        .unsigned("port", srv.port)
        .string("hostname", normalized.as_str());
    if let Some(rr) = canonical {
        let normalized = dns_name_normalize(rr.key.name(), DnsLabelFlags::empty())?;
        v = v.string("canonicalName", normalized.as_str());
    }
    if with_address {
        let mut addresses = Vec::new();
        for (question, answer) in &answers {
            find_addr_records(&mut addresses, question, answer, None)?;
        }
        v = v.pair("addresses", addresses);
    }
    array.push(v.build());
    Ok(true)
}

/// Replies with the error of an auxiliary query. The connection is taken from the main one.
fn reply_auxiliary_state(aux: &Rc<DnsQuery>) -> Result<Over> {
    let mut main = aux.clone();
    while let Some(q) = main.auxiliary_for.get() {
        main = q;
    }
    let link = main.varlink_request.take();
    aux.varlink_request.replace(link);
    reply_query_state(aux)
}

fn reply_service(q: &Rc<DnsQuery>) -> Result<Over> {
    match service_addresses(q) {
        ServiceAddresses::Pending => return Ok(false),
        ServiceAddresses::Complete => (),
        ServiceAddresses::Failed(None) => return Err(Errno::EINVAL),
        ServiceAddresses::Failed(Some(bad)) => {
            return match bad.auxiliary_result.get() {
                Some(Errno::ELOOP) => refuse(&varlink_request(q)?, "io.systemd.Resolve.CNAMELoop"),
                Some(e) => Err(e),
                None => reply_auxiliary_state(&bad),
            };
        }
    }

    let link = varlink_request(q)?;
    let question = dns_query_question_for_protocol(q, q.answer_protocol.get());
    let answer = q.answer.borrow().clone();

    let mut srv = Vec::new();
    let mut canonical = None;
    for item in &answer {
        if dns_question_matches_rr(&question, &item.rr, None)? && append_srv(q, &item.rr, &mut srv)?
        {
            canonical.get_or_insert(&item.rr);
        }
    }
    let Some(canonical) = canonical else {
        return refuse(&link, "io.systemd.Resolve.NoSuchResourceRecord");
    };

    let mut txt = Vec::new();
    for item in &answer {
        if dns_question_matches_rr(&question, &item.rr, None)? {
            append_txt(&mut txt, &item.rr);
        }
    }

    let (name, type_, domain) = dns_service_split(canonical.key.name())?;
    if type_.as_deref().unwrap_or_default().is_empty() {
        return refuse(&link, "io.systemd.Resolve.InconsistentServiceRecords");
    }
    let canonical = Builder::new()
        .string("name", name.as_deref())
        .string("type", type_.as_deref())
        .string("domain", domain.as_str());
    link.reply(
        Builder::new()
            .pair("services", srv)
            .non_empty("txt", txt)
            .pair("canonical", canonical)
            .unsigned("flags", dns_query_reply_flags_make(q)),
    )?;
    Ok(true)
}

fn resolve_service_all_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    let r = reply_service(q);
    dns_query_finish(m, q, r, |_| LOG_ERR, "Failed to resolve service");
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
fn resolve_service_hostname(
    m: &mut Manager,
    q: &Rc<DnsQuery>,
    host: &str,
    ifindex: i32,
    link: &VarlinkLink,
) -> Result {
    let question = dns_question_new_address(q.request_family.get(), host, false)?;

    let flags = q.flags.get() | SD_RESOLVED_NO_SEARCH;
    let aux = dns_query_new_for_varlink(m, &question, &question, ifindex, flags, link)?;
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

    // Only the main query is known to the connection.
    dns_query_go(m, &aux)
        .map(drop)
        .inspect_err(|_| dns_query_free(m, &aux))
}

fn reply_service_records(m: &mut Manager, q: &Rc<DnsQuery>, link: &VarlinkLink) -> Result<Over> {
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
            let r = resolve_service_hostname(m, q, &srv.name, item.ifindex, link);
            q.block_all_complete.set(q.block_all_complete.get() - 1);
            r?;
        }
        found += 1;
    }

    if found == 0 {
        // RFC 2782: the root domain as the only host says that the service is not to be had there.
        return refuse(
            link,
            if has_root_domain {
                "io.systemd.Resolve.ServiceNotProvided"
            } else {
                "io.systemd.Resolve.NoSuchResourceRecord"
            },
        );
    }

    // Maybe that is all.
    resolve_service_all_complete(m, q);
    Ok(false)
}

fn vl_method_resolve_service_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    if let Some(r) = dns_query_reply(m, q, reply_service_records) {
        dns_query_finish(m, q, r, |_| LOG_ERR, "Failed to send address reply");
    }
}

fn vl_method_resolve_service(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    check_lookup(link, flags)?;
    let mut p = LookupParametersResolveService::default();
    link.dispatch(parameters, RESOLVE_SERVICE_TABLE, &mut p)?;

    let name = p.name.as_deref().filter(|name| !name.is_empty());
    if name.is_some_and(|name| !dns_service_name_is_valid(name)) {
        return link.error_invalid_parameter_name("name");
    }
    let type_ = p.type_.as_deref().filter(|type_| !type_.is_empty());
    if type_.is_some_and(|type_| !dns_srv_type_is_valid(type_)) {
        return link.error_invalid_parameter_name("type");
    }
    let domain = p.domain.as_deref().unwrap_or_default();
    if !dns_name_is_valid(domain) {
        return link.error_invalid_parameter_name("domain");
    }
    if name.is_some() && type_.is_none() {
        return link.error_invalid_parameter_name("type");
    }
    let ok = SD_RESOLVED_NO_TXT | SD_RESOLVED_NO_ADDRESS;
    let flags = check_flags(m, link, p.flags, name, ok)?;

    if m.refuse_record_types.contains(&DNS_TYPE_SRV) {
        return link.error("io.systemd.Resolve.QueryRefused", ());
    }

    let with_txt = flags & SD_RESOLVED_NO_TXT == 0;
    let question_utf8 = dns_question_new_service(name, type_, Some(domain), with_txt, false)?;
    let question_idna = dns_question_new_service(name, type_, Some(domain), with_txt, true)?;

    let flags = flags | SD_RESOLVED_NO_SEARCH;
    let q = dns_query_new_for_varlink(m, &question_utf8, &question_idna, p.ifindex, flags, link)?;
    q.request_family.set(p.family);
    dns_query_start(m, &q, link, vl_method_resolve_service_complete)
}

fn reply_record(_: &mut Manager, q: &Rc<DnsQuery>, link: &VarlinkLink) -> Result<Over> {
    let question = dns_query_question_for_protocol(q, q.answer_protocol.get());
    let answer = q.answer.borrow().clone();

    let mut array = Vec::new();
    for item in &answer {
        if !dns_question_matches_rr(&question, &item.rr, None)? {
            continue;
        }
        // The canonical format of DNSSEC would have lost the case of letters, which matters for DNS-SD.
        let wire_format = dns_resource_record_to_wire_format(&item.rr, false)?;
        array.push(
            Builder::new()
                .pair_condition(item.ifindex > 0, "ifindex", item.ifindex)
                .non_null("rr", dns_resource_record_to_json(&item.rr))
                .base64("raw", &wire_format.data)
                .build(),
        );
    }
    if array.is_empty() {
        return refuse(link, "io.systemd.Resolve.NoSuchResourceRecord");
    }
    link.reply(
        Builder::new()
            .pair("rrs", array)
            .unsigned("flags", dns_query_reply_flags_make(q)),
    )?;
    Ok(true)
}

fn vl_method_resolve_record_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    if let Some(r) = dns_query_reply(m, q, reply_record) {
        dns_query_finish(m, q, r, error_level, "Failed to send record reply");
    }
}

fn vl_method_resolve_record(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    check_lookup(link, flags)?;
    let mut p = LookupParameters::default();
    link.dispatch(parameters, RESOLVE_RECORD_TABLE, &mut p)?;
    let name = p.name.take().unwrap_or_default();

    if !dns_name_is_valid(&name) {
        return link.error_invalid_parameter_name("name");
    }
    if !dns_type_is_valid_query(p.type_) {
        return link.error("io.systemd.Resolve.ResourceRecordTypeInvalidForQuery", ());
    }
    if dns_type_is_zone_transfer(p.type_) {
        return link.error("io.systemd.Resolve.ZoneTransfersNotPermitted", ());
    }
    if dns_type_is_obsolete(p.type_) {
        return link.error("io.systemd.Resolve.ResourceRecordTypeObsolete", ());
    }
    let flags = check_flags(m, link, p.flags, Some(&name), SD_RESOLVED_NO_SEARCH)?;

    let mut question = dns_question_new(1);
    let key = dns_resource_key_new(p.class, p.type_, name);
    dns_question_add(&mut question, &key, DnsQuestionFlags::empty())?;

    // The TTL is part of the reply, so that of a cached record has to be right.
    let flags = flags | SD_RESOLVED_NO_SEARCH | SD_RESOLVED_CLAMP_TTL;
    let q = dns_query_new_for_varlink(m, &question, &question, p.ifindex, flags, link)?;
    dns_query_start(m, &q, link, vl_method_resolve_record_complete)
}

/// False if polkit is being asked. The method is called again once that has answered.
fn verify_polkit(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    action: &str,
) -> Result<bool> {
    varlink_dispatch_polkit_only(link, parameters)?;
    let bus = m.daemon.bus();
    varlink_verify_polkit_async(m, link, bus.as_ref(), action, &[])
}

fn vl_method_browse_services(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = LookupParametersBrowseServices::default();
    link.dispatch(parameters, BROWSE_SERVICES_TABLE, &mut p)?;
    let flags = check_flags(m, link, p.flags, None, 0)?;

    let (domain, type_) = (p.domain.as_deref(), p.type_.as_deref());
    dns_subscribe_browse_service(m, link, domain, type_, p.ifindex, flags)
        .or_else(|e| link.error_errno(e))
}

fn vl_method_subscribe_query_results(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let action = "org.freedesktop.resolve1.subscribe-query-results";
    if !verify_polkit(m, link, parameters, action)? {
        return Ok(());
    }

    // From here on the client is told about all queries, and can rely on it.
    link.notify(Builder::new().boolean("ready", true))
        .map_err(|e| log_error_errno!(e, "Failed to report monitor to be established"))?;

    if !m.varlink_query_results_subscription.contains(link) {
        m.varlink_query_results_subscription.push(link.clone());
    }
    log_debug!(
        "{} clients now attached for query result varlink notifications",
        m.varlink_query_results_subscription.len()
    );
    Ok(())
}

fn vl_method_dump_cache(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    if !verify_polkit(m, link, parameters, "org.freedesktop.resolve1.dump-cache")? {
        return Ok(());
    }
    let list = m
        .dns_scopes
        .to_vec()
        .iter()
        .map(|s| dns_scope_to_json(s, true))
        .collect::<Result<Vec<Value>>>()?;
    link.reply(Builder::new().pair("dump", list))
}

fn vl_method_dump_server_state(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let action = "org.freedesktop.resolve1.dump-server-state";
    if !verify_polkit(m, link, parameters, action)? {
        return Ok(());
    }
    let mut servers = m.dns_servers.to_vec();
    servers.extend(m.fallback_dns_servers.to_vec());
    servers.extend(m.links().iter().flat_map(|l| l.dns_servers.to_vec()));
    let list = servers
        .iter()
        .map(|s| dns_server_dump_state_to_json(m, s))
        .collect::<Result<Vec<Value>>>()?;
    link.reply(Builder::new().pair("dump", list))
}

fn vl_method_dump_statistics(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let action = "org.freedesktop.resolve1.dump-statistics";
    if !verify_polkit(m, link, parameters, action)? {
        return Ok(());
    }
    link.reply(dns_manager_dump_statistics_json(m)?)
}

fn vl_method_reset_statistics(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let action = "org.freedesktop.resolve1.reset-statistics";
    if !verify_polkit(m, link, parameters, action)? {
        return Ok(());
    }
    dns_manager_reset_statistics(m);
    link.reply(())
}

fn vl_method_flush_caches(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let action = "org.freedesktop.resolve1.flush-caches";
    if !verify_polkit(m, link, parameters, action)? {
        return Ok(());
    }
    manager_flush_caches(m, LOG_INFO);
    link.reply(())
}

fn vl_method_reset_server_features(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let action = "org.freedesktop.resolve1.reset-server-features";
    if !verify_polkit(m, link, parameters, action)? {
        return Ok(());
    }
    let _ = dns_stream_disconnect_all(m);
    manager_reset_server_features(m);
    link.reply(())
}

fn vl_method_subscribe_dns_configuration(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let action = "org.freedesktop.resolve1.subscribe-dns-configuration";
    if !verify_polkit(m, link, parameters, action)? {
        return Ok(());
    }

    if m.varlink_dns_configuration_subscription.is_empty() {
        manager_start_dns_configuration_monitor(m)
            .map_err(|e| log_error_errno!(e, "Failed to start DNS configuration monitor"))?;
    }

    if let Err(e) = link.notify(m.dns_configuration_json.clone().unwrap_or_default()) {
        if m.varlink_dns_configuration_subscription.is_empty() {
            manager_stop_dns_configuration_monitor(m);
        }
        return Err(log_debug_errno!(
            e,
            "Failed to subscribe client to DNS configuration monitor"
        ));
    }

    if !m.varlink_dns_configuration_subscription.contains(link) {
        m.varlink_dns_configuration_subscription.push(link.clone());
    }
    log_debug!(
        "{} clients now attached for link configuration varlink notifications",
        m.varlink_dns_configuration_subscription.len()
    );
    Ok(())
}

fn vl_method_dump_dns_configuration(
    m: &mut Manager,
    link: &VarlinkLink,
    _: &Value,
    _: MethodFlags,
) -> Result {
    // What was known about it could be stale.
    dns_server_reset_accessible_all(&m.dns_servers);
    for l in m.links() {
        dns_server_reset_accessible_all(&l.dns_servers);
    }
    link.reply(manager_dump_dns_configuration_json(m)?)
}

type Methods = &'static [(&'static str, MethodFn<Manager, LinkState<VarlinkUserdata>>)];

const MONITOR_METHODS: Methods = &[
    (
        "io.systemd.Resolve.Monitor.SubscribeQueryResults",
        vl_method_subscribe_query_results,
    ),
    ("io.systemd.Resolve.Monitor.DumpCache", vl_method_dump_cache),
    (
        "io.systemd.Resolve.Monitor.DumpServerState",
        vl_method_dump_server_state,
    ),
    (
        "io.systemd.Resolve.Monitor.DumpStatistics",
        vl_method_dump_statistics,
    ),
    (
        "io.systemd.Resolve.Monitor.ResetStatistics",
        vl_method_reset_statistics,
    ),
    (
        "io.systemd.Resolve.Monitor.SubscribeDNSConfiguration",
        vl_method_subscribe_dns_configuration,
    ),
    (
        "io.systemd.Resolve.Monitor.FlushCaches",
        vl_method_flush_caches,
    ),
    (
        "io.systemd.Resolve.Monitor.ResetServerFeatures",
        vl_method_reset_server_features,
    ),
];

const MAIN_METHODS: Methods = &[
    (
        "io.systemd.Resolve.ResolveHostname",
        vl_method_resolve_hostname,
    ),
    (
        "io.systemd.Resolve.ResolveAddress",
        vl_method_resolve_address,
    ),
    (
        "io.systemd.Resolve.ResolveService",
        vl_method_resolve_service,
    ),
    ("io.systemd.Resolve.ResolveRecord", vl_method_resolve_record),
    ("io.systemd.service.Ping", varlink_method_ping),
    (
        "io.systemd.service.SetLogLevel",
        varlink_method_set_log_level,
    ),
    (
        "io.systemd.service.GetLogLevel",
        varlink_method_get_log_level,
    ),
    (
        "io.systemd.service.GetEnvironment",
        varlink_method_get_environment,
    ),
    (
        "io.systemd.Resolve.BrowseServices",
        vl_method_browse_services,
    ),
    (
        "io.systemd.Resolve.DumpDNSConfiguration",
        vl_method_dump_dns_configuration,
    ),
];

/// Without a socket yet.
fn varlink_monitor_server_new() -> Result<VarlinkServer<Manager>> {
    let server = varlink_server_new(ServerFlags::ACCOUNT_UID | ServerFlags::INHERIT_USERDATA);
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_RESOLVE_MONITOR)
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to add Resolve.Monitor interface to varlink server"
            )
        })?;
    server
        .bind_method_many(MONITOR_METHODS)
        .map_err(|e| log_error_errno!(e, "Failed to register varlink methods"))?;
    Ok(server)
}

fn varlink_main_server_new() -> Result<VarlinkServer<Manager>> {
    let server = varlink_server_new(ServerFlags::ACCOUNT_UID);
    server
        .add_interface_many(&[
            &VL_INTERFACE_IO_SYSTEMD_RESOLVE,
            &VL_INTERFACE_IO_SYSTEMD_SERVICE,
        ])
        .map_err(|e| log_error_errno!(e, "Failed to add Resolve interface to varlink server"))?;
    server
        .bind_method_many(MAIN_METHODS)
        .map_err(|e| log_error_errno!(e, "Failed to register varlink methods"))?;
    Ok(server)
}

/// `n` is how many sockets the service manager passed. If it is none there is one at `path`.
fn varlink_server_listen(server: &VarlinkServer<Manager>, n: Result<usize>, path: &str) -> Result {
    let n = n.map_err(|e| log_error_errno!(e, "Failed to get varlink listen fd"))?;
    if n > 0 {
        return Ok(());
    }
    server
        .listen_address(path, 0o666)
        .map_err(|e| log_error_errno!(e, "Failed to bind to varlink socket '{path}'"))
}

fn varlink_server_attach(
    m: &mut Manager,
    server: VarlinkServer<Manager>,
    disconnect: fn(&mut Manager, &VarlinkLink),
) -> Result<AttachedServer<Manager>> {
    let mut attached = AttachedServer::new(server, sd_event::PRIORITY_NORMAL, Some(disconnect));
    attached
        .watch_sockets(&mut m.daemon.event)
        .and_then(|()| attached.attach_connections(m))
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    Ok(attached)
}

fn varlink_monitor_server_init(m: &mut Manager) -> Result {
    if m.varlink_monitor_server.is_some() {
        return Ok(());
    }
    let server = varlink_monitor_server_new()?;
    let n = server.listen_name("varlink-monitor");
    varlink_server_listen(&server, n, MONITOR_SOCKET_PATH)?;
    let attached = varlink_server_attach(m, server, vl_on_notification_disconnect)?;
    m.varlink_monitor_server = Some(attached);
    Ok(())
}

fn varlink_main_server_init(m: &mut Manager) -> Result {
    if m.varlink_server.is_some() {
        return Ok(());
    }
    let server = varlink_main_server_new()?;
    let n = server.listen_auto();
    varlink_server_listen(&server, n, SOCKET_PATH)?;
    let attached = varlink_server_attach(m, server, vl_on_disconnect)?;
    m.varlink_server = Some(attached);
    Ok(())
}

pub fn manager_varlink_init(m: &mut Manager) -> Result {
    varlink_main_server_init(m)?;
    varlink_monitor_server_init(m)
}

pub fn manager_varlink_done(m: &mut Manager) {
    let servers = [m.varlink_server.take(), m.varlink_monitor_server.take()];
    for server in servers.into_iter().flatten() {
        server.free(m);
    }
}

#[cfg(test)]
#[path = "tests/varlink.rs"]
mod tests;
