//! The Varlink servers, with a client that is connected to them already.

use std::os::unix::net::UnixStream;

use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add};
use sd_dns::dns_packet::{DNS_EDE_RCODE_DNSSEC_BOGUS, DNS_EDE_RCODE_INVALID, DNS_RCODE_SERVFAIL};
use sd_dns::dns_rr::{DnsRData, Srv, dns_resource_record_new, dns_resource_record_new_address};
use sd_dns::dns_type::{DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_PTR};
use sd_dns::resolved_def::{SD_RESOLVED_AUTHENTICATED, SD_RESOLVED_CONFIDENTIAL, SD_RESOLVED_DNS};
use sd_varlink::{ERROR_EXPECTED_MORE, ERROR_INVALID_PARAMETER, Reply, Step, Varlink};

use super::*;

/// The error, if it is one, and the parameters.
type Answer = (Option<String>, String);

struct Client {
    m: Manager,
    server: VarlinkServer<Manager>,
    varlink: Varlink,
}

/// Has a method that nobody replies to, for tests that do so themselves.
const WAIT: &str = "org.example.Wait";

fn connect(server: VarlinkServer<Manager>, disconnect: fn(&mut Manager, &VarlinkLink)) -> Client {
    let mut m = Manager::new_for_test();
    let (ours, theirs) = UnixStream::pair().unwrap();
    server
        .bind_method(WAIT, |_, link, _, _| {
            link.defer();
            Ok(())
        })
        .unwrap();
    server.add_connection(ours.into()).unwrap();
    let attached = varlink_server_attach(&mut m, server.clone(), disconnect).unwrap();
    m.varlink_server = Some(attached);
    let varlink = Varlink::connect_fd(theirs.into()).unwrap();
    Client { m, server, varlink }
}

fn connect_main() -> Client {
    connect(varlink_main_server_new().unwrap(), vl_on_disconnect)
}

fn connect_monitor() -> Client {
    connect(
        varlink_monitor_server_new().unwrap(),
        vl_on_notification_disconnect,
    )
}

fn answer(reply: Reply) -> Answer {
    (reply.error_id, reply.parameters.to_string())
}

fn ok(parameters: &str) -> Answer {
    (None, parameters.into())
}

fn error(error_id: &str, parameters: &str) -> Answer {
    (Some(error_id.into()), parameters.into())
}

fn invalid(parameter: &str) -> Answer {
    let parameters = format!("{{\"parameter\":\"{parameter}\"}}");
    error(ERROR_INVALID_PARAMETER, &parameters)
}

impl Client {
    /// Lets both sides work until neither has anything to do.
    fn pump(&mut self) -> Vec<Reply> {
        let (mut replies, mut idle) = (Vec::new(), 0);
        while idle < 2 {
            idle = if sd_event::run(&mut self.m, 0).unwrap() {
                0
            } else {
                idle + 1
            };
            while self.varlink.is_connected() {
                match self.varlink.process().unwrap() {
                    Step::Reply(r) => replies.push(r),
                    Step::Progress => (),
                    Step::Idle if self.varlink.wait(0).unwrap() => (),
                    Step::Idle => break,
                }
                idle = 0;
            }
        }
        replies
    }

    fn reply(&mut self) -> Answer {
        let mut replies = self.pump();
        assert_eq!(replies.len(), 1);
        answer(replies.remove(0))
    }

    fn call(&mut self, method: &str, parameters: &str) -> Answer {
        let parameters = json::parse(parameters, json::ParseFlags::empty()).unwrap();
        self.varlink.invoke(method, parameters).unwrap();
        self.reply()
    }

    /// The connection with a call that waits for a reply.
    fn waiting(&mut self) -> VarlinkLink {
        self.varlink.invoke(WAIT, ()).unwrap();
        assert!(self.pump().is_empty());
        self.server.links().remove(0)
    }

    /// A query of the client that was answered with these records.
    fn answered_query(
        &mut self,
        question: &DnsQuestion,
        flags: u64,
        records: &[(i32, Rc<DnsResourceRecord>)],
    ) -> Rc<DnsQuery> {
        let link = self.waiting();
        let q = dns_query_new(&mut self.m, question, question, None, 0, flags).unwrap();
        q.varlink_request.replace(Some(link.clone()));
        link.userdata().data.query = Some(q.clone());
        q.request_family.set(AF_INET);
        answer_query(&q, records);
        q
    }
}

fn answer_query(q: &DnsQuery, records: &[(i32, Rc<DnsResourceRecord>)]) {
    q.state.set(DnsTransactionState::Success);
    q.answer_protocol.set(Some(DnsProtocol::Dns));
    q.answer_family.set(AF_INET);
    let mut answer = q.answer.borrow_mut();
    for (ifindex, rr) in records {
        dns_answer_add(&mut answer, rr, *ifindex, DnsAnswerFlags::empty(), None).unwrap();
    }
}

fn address(address: &str, name: &str) -> Rc<DnsResourceRecord> {
    dns_resource_record_new_address(address.parse().unwrap(), name)
}

fn srv(service: &str, host: &str, port: u16) -> Rc<DnsResourceRecord> {
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_SRV, service);
    let srv = Srv {
        name: host.into(),
        priority: 1,
        weight: 2,
        port,
    };
    dns_resource_record_new(&key, DnsRData::Srv(srv))
}

#[test]
fn parameters() {
    let mut c = connect_main();
    let long = format!("{{\"name\":\"{}\",\"domain\":\"local\"}}", "x".repeat(64));
    for (method, parameters, parameter) in [
        ("ResolveHostname", "{}", "name"),
        ("ResolveHostname", r#"{"name":1}"#, "name"),
        ("ResolveHostname", r#"{"name":"a","nope":1}"#, "nope"),
        ("ResolveHostname", r#"{"name":"a..b"}"#, "name"),
        ("ResolveHostname", r#"{"name":"a","family":1}"#, "family"),
        ("ResolveHostname", r#"{"name":"a","ifindex":-1}"#, "ifindex"),
        ("ResolveHostname", r#"{"name":"a","flags":-1}"#, "flags"),
        // SD_RESOLVED_NO_TXT is not for hostnames.
        ("ResolveHostname", r#"{"name":"a","flags":64}"#, "flags"),
        ("ResolveAddress", r#"{"address":[1,2,3,4]}"#, "family"),
        ("ResolveAddress", r#"{"family":2}"#, "address"),
        (
            "ResolveAddress",
            r#"{"family":0,"address":[1,2,3,4]}"#,
            "family",
        ),
        (
            "ResolveAddress",
            r#"{"family":2,"address":[256,2,3,4]}"#,
            "address",
        ),
        // SD_RESOLVED_NO_SEARCH, though there is nothing to search for.
        (
            "ResolveAddress",
            r#"{"family":2,"address":[1,2,3,4],"flags":256}"#,
            "flags",
        ),
        ("ResolveRecord", r#"{"name":"a"}"#, "type"),
        ("ResolveRecord", r#"{"name":"a..b","type":1}"#, "name"),
        ("ResolveRecord", r#"{"name":"a","type":65536}"#, "type"),
        (
            "ResolveRecord",
            r#"{"name":"a","type":1,"class":-1}"#,
            "class",
        ),
        (
            "ResolveRecord",
            r#"{"name":"a","type":1,"flags":128}"#,
            "flags",
        ),
        ("ResolveService", "{}", "domain"),
        ("ResolveService", r#"{"domain":"a..b"}"#, "domain"),
        ("ResolveService", &long, "name"),
        (
            "ResolveService",
            r#"{"domain":"local","type":"ipp"}"#,
            "type",
        ),
        // A name needs a type.
        (
            "ResolveService",
            r#"{"domain":"local","name":"Printer","type":""}"#,
            "type",
        ),
        (
            "ResolveService",
            r#"{"domain":"local","type":"_ipp._tcp","flags":256}"#,
            "flags",
        ),
    ] {
        assert_eq!(
            c.call(&format!("io.systemd.Resolve.{method}"), parameters),
            invalid(parameter),
            "{method} {parameters}"
        );
    }
}

#[test]
fn refused_lookups() {
    let mut c = connect_main();
    for (method, parameters, name) in [
        (
            "ResolveAddress",
            r#"{"family":10,"address":[1,2,3,4]}"#,
            "BadAddressSize",
        ),
        // OPT, AXFR and MD
        (
            "ResolveRecord",
            r#"{"name":"a","type":41}"#,
            "ResourceRecordTypeInvalidForQuery",
        ),
        (
            "ResolveRecord",
            r#"{"name":"a","type":252}"#,
            "ZoneTransfersNotPermitted",
        ),
        (
            "ResolveRecord",
            r#"{"name":"a","type":3}"#,
            "ResourceRecordTypeObsolete",
        ),
        (
            "ResolveHostname",
            r#"{"name":"192.0.2.1","family":10}"#,
            "NoSuchResourceRecord",
        ),
        (
            "ResolveHostname",
            r#"{"name":"fe80::1%1","ifindex":2}"#,
            "NoSuchResourceRecord",
        ),
    ] {
        assert_eq!(
            c.call(&format!("io.systemd.Resolve.{method}"), parameters),
            error(&format!("io.systemd.Resolve.{name}"), "{}"),
            "{method} {parameters}"
        );
    }

    c.m.refuse_record_types
        .extend([DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_SRV]);
    for (method, parameters) in [
        ("ResolveHostname", r#"{"name":"example.com"}"#),
        ("ResolveRecord", r#"{"name":"example.com","type":1}"#),
        (
            "ResolveService",
            r#"{"type":"_ipp._tcp","domain":"example.com"}"#,
        ),
    ] {
        assert_eq!(
            c.call(&format!("io.systemd.Resolve.{method}"), parameters),
            error("io.systemd.Resolve.QueryRefused", "{}"),
            "{method}"
        );
    }
    assert!(c.m.dns_queries.is_empty());
}

#[test]
fn literal_addresses() {
    let mut c = connect_main();
    let flags = SD_RESOLVED_DNS
        | SD_RESOLVED_SYNTHETIC
        | SD_RESOLVED_AUTHENTICATED
        | SD_RESOLVED_CONFIDENTIAL;
    let method = "io.systemd.Resolve.ResolveHostname";
    let expect = format!(
        "{{\"addresses\":[{{\"family\":2,\"address\":[192,0,2,1]}}],\"name\":\"192.0.2.1\",\"flags\":{flags}}}"
    );
    assert_eq!(c.call(method, r#"{"name":"192.0.2.1"}"#), ok(&expect));

    let zeros = "0,".repeat(13);
    let expect = format!(
        "{{\"addresses\":[{{\"ifindex\":1,\"family\":10,\"address\":[254,128,{zeros}1]}}],\"name\":\"fe80::1%1\",\"flags\":{flags}}}"
    );
    let parameters = r#"{"name":"FE80:0::1%1","family":10,"ifindex":0}"#;
    assert_eq!(c.call(method, parameters), ok(&expect));
}

/// One query for each connection.
#[test]
fn busy() {
    let mut c = connect_main();
    let question = dns_question_new_address(AF_INET, "example.com", false).unwrap();
    let q = c.answered_query(&question, SD_RESOLVED_DNS, &[]);
    let link = c.server.links().remove(0);
    assert_eq!(check_lookup(&link, MethodFlags::empty()), Err(Errno::EBUSY));
    dns_query_free(&mut c.m, &q);
    assert_eq!(check_lookup(&link, MethodFlags::empty()), Ok(()));
    // Nobody would get the reply.
    assert_eq!(check_lookup(&link, MethodFlags::ONEWAY), Err(Errno::EINVAL));
}

#[test]
fn reply_with_addresses() {
    let mut c = connect_main();
    let question = dns_question_new_address(AF_INET, "Foo.example.com", false).unwrap();
    let records = [
        (2, address("192.0.2.1", "foo.EXAMPLE.com")),
        (0, address("192.0.2.2", "foo.EXAMPLE.com")),
        (0, address("192.0.2.3", "bar.example.com")),
    ];
    let q = c.answered_query(&question, SD_RESOLVED_DNS, &records);
    let flags = dns_query_reply_flags_make(&q);
    vl_method_resolve_hostname_complete(&mut c.m, &q);
    let expect = format!(
        "{{\"addresses\":[{{\"ifindex\":2,\"family\":2,\"address\":[192,0,2,1]}},{{\"family\":2,\"address\":[192,0,2,2]}}],\
         \"name\":\"foo.EXAMPLE.com\",\"flags\":{flags}}}"
    );
    assert_eq!(c.reply(), ok(&expect));
    assert!(c.m.dns_queries.is_empty());

    // The connection can be used for the next one.
    let link = c.waiting();
    assert!(link.userdata().data.query.is_none());
}

#[test]
fn reply_with_names_and_records() {
    let mut c = connect_main();
    let question = dns_question_new_reverse("192.0.2.1".parse().unwrap()).unwrap();
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_PTR, "1.2.0.192.in-addr.arpa");
    let rr = dns_resource_record_new(&key, DnsRData::Ptr("foo.example.com.".into()));
    let q = c.answered_query(&question, SD_RESOLVED_DNS, &[(3, rr)]);
    let flags = dns_query_reply_flags_make(&q);
    vl_method_resolve_address_complete(&mut c.m, &q);
    let expect =
        format!("{{\"names\":[{{\"ifindex\":3,\"name\":\"foo.example.com\"}}],\"flags\":{flags}}}");
    assert_eq!(c.reply(), ok(&expect));

    let question = dns_question_new_address(AF_INET, "a.b", false).unwrap();
    let rr = address("192.0.2.1", "a.b");
    rr.ttl.set(258);
    let q = c.answered_query(&question, SD_RESOLVED_DNS, &[(1, rr)]);
    let flags = dns_query_reply_flags_make(&q);
    vl_method_resolve_record_complete(&mut c.m, &q);
    let expect = format!(
        "{{\"rrs\":[{{\"ifindex\":1,\"rr\":{{\"key\":{{\"class\":1,\"type\":1,\"name\":\"a.b\"}},\"address\":[192,0,2,1]}},\
         \"raw\":\"AWEBYgAAAQABAAABAgAEwAACAQ==\"}}],\"flags\":{flags}}}"
    );
    assert_eq!(c.reply(), ok(&expect));
}

#[test]
fn reply_without_records() {
    let mut c = connect_main();
    let question = dns_question_new_address(AF_INET, "example.com", false).unwrap();
    let complete: [DnsQueryComplete; 4] = [
        vl_method_resolve_hostname_complete,
        vl_method_resolve_address_complete,
        vl_method_resolve_record_complete,
        vl_method_resolve_service_complete,
    ];
    for complete in complete {
        let q = c.answered_query(&question, SD_RESOLVED_DNS, &[]);
        complete(&mut c.m, &q);
        assert_eq!(
            c.reply(),
            error("io.systemd.Resolve.NoSuchResourceRecord", "{}")
        );
    }
    assert!(c.m.dns_queries.is_empty());
}

#[test]
fn reply_with_service() {
    let mut c = connect_main();
    let service = "Printer._ipp._tcp.example.com";
    let domain = Some("example.com");
    let question =
        dns_question_new_service(Some("Printer"), Some("_ipp._tcp"), domain, true, false).unwrap();
    let host_question = dns_question_new_address(AF_INET, "host.example.com", false).unwrap();
    let txt_key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_TXT, service);
    let txt = DnsRData::Txt(vec![b"a=1\n".to_vec(), Vec::new(), b"b".to_vec()]);
    let records = [
        (0, srv(service, "host.example.com", 631)),
        (0, dns_resource_record_new(&txt_key, txt)),
    ];
    let expect = |addresses: &str, flags: u64| {
        format!(
            "{{\"services\":[{{\"priority\":1,\"weight\":2,\"port\":631,\"hostname\":\"host.example.com\"{addresses}}}],\
             \"txt\":[\"a=1\\\\012\",\"b\"],\
             \"canonical\":{{\"name\":\"Printer\",\"type\":\"_ipp._tcp\",\"domain\":\"example.com\"}},\"flags\":{flags}}}"
        )
    };

    // Without looking for addresses.
    let flags = SD_RESOLVED_DNS | SD_RESOLVED_NO_ADDRESS;
    let q = c.answered_query(&question, flags, &records);
    let flags = dns_query_reply_flags_make(&q);
    vl_method_resolve_service_complete(&mut c.m, &q);
    assert_eq!(c.reply(), ok(&expect("", flags)));

    // With them, once the query for the host is complete.
    let q = c.answered_query(&question, SD_RESOLVED_DNS, &records);
    let flags = dns_query_reply_flags_make(&q);
    let aux = dns_query_new(&mut c.m, &host_question, &host_question, None, 0, 0).unwrap();
    dns_query_make_auxiliary(&aux, &q).unwrap();
    aux.state.set(DnsTransactionState::Pending);
    resolve_service_all_complete(&mut c.m, &q);
    assert!(c.pump().is_empty() && c.m.dns_queries.len() == 2);

    answer_query(&aux, &[(2, address("192.0.2.1", "HOST.example.com"))]);
    resolve_service_hostname_complete(&mut c.m, &aux);
    let addresses = ",\"canonicalName\":\"HOST.example.com\",\"addresses\":[{\"ifindex\":2,\"family\":2,\"address\":[192,0,2,1]}]";
    assert_eq!(c.reply(), ok(&expect(addresses, flags)));
    assert!(c.m.dns_queries.is_empty());

    // If that fails there is nothing to reply but its error.
    for (state, result, name) in [
        (DnsTransactionState::Timeout, None, "QueryTimedOut"),
        (
            DnsTransactionState::Success,
            Some(Errno::ELOOP),
            "CNAMELoop",
        ),
    ] {
        let q = c.answered_query(&question, SD_RESOLVED_DNS, &records);
        let aux = dns_query_new(&mut c.m, &host_question, &host_question, None, 0, 0).unwrap();
        dns_query_make_auxiliary(&aux, &q).unwrap();
        aux.state.set(state);
        aux.auxiliary_result.set(result);
        resolve_service_all_complete(&mut c.m, &q);
        let expect = error(&format!("io.systemd.Resolve.{name}"), "{}");
        assert_eq!(c.reply(), expect);
        assert!(c.m.dns_queries.is_empty());
        let link = c.server.links().remove(0);
        assert!(link.userdata().data.query.is_none());
    }

    // RFC 2782
    let q = c.answered_query(&question, SD_RESOLVED_DNS, &[(0, srv(service, ".", 0))]);
    vl_method_resolve_service_complete(&mut c.m, &q);
    assert_eq!(
        c.reply(),
        error("io.systemd.Resolve.ServiceNotProvided", "{}")
    );
}

#[test]
fn reply_with_state() {
    use DnsTransactionState as State;

    let mut c = connect_main();
    let question = dns_question_new_address(AF_INET, "example.com", false).unwrap();
    let mut reply = |state, set: fn(&DnsQuery)| {
        let q = c.answered_query(&question, SD_RESOLVED_DNS, &[]);
        q.state.set(state);
        q.answer_ede_rcode.set(DNS_EDE_RCODE_INVALID);
        set(&q);
        vl_method_resolve_hostname_complete(&mut c.m, &q);
        c.reply()
    };

    for (state, name) in [
        (State::NoServers, "NoNameServers"),
        (State::Timeout, "QueryTimedOut"),
        (State::AttemptsMaxReached, "MaxAttemptsReached"),
        (State::InvalidReply, "InvalidReply"),
        (State::Aborted, "QueryAborted"),
        (State::NoTrustAnchor, "NoTrustAnchor"),
        (State::RrTypeUnsupported, "ResourceRecordTypeUnsupported"),
        (State::NetworkDown, "NetworkDown"),
        (State::NoSource, "NoSource"),
        (State::StubLoop, "StubLoop"),
    ] {
        let expect = error(&format!("io.systemd.Resolve.{name}"), "{}");
        assert_eq!(reply(state, |_| ()), expect);
    }

    let system_error = "{\"origin\":\"linux\",\"errno\":101,\"errnoName\":\"ENETUNREACH\"}";
    assert_eq!(
        reply(State::Errno, |q| q
            .answer_errno
            .set(Some(Errno::ENETUNREACH))),
        error("io.systemd.System", system_error)
    );

    let name = "io.systemd.Resolve.DNSSECValidationFailed";
    assert_eq!(
        reply(State::DnssecFailed, |q| {
            q.answer_dnssec_result.set(Some(DnssecResult::NoSignature));
        }),
        error(name, "{\"result\":\"no-signature\"}")
    );
    let bogus = "\"extendedDNSErrorCode\":6,\"extendedDNSErrorMessage\":\"bad key\"";
    assert_eq!(
        reply(State::DnssecFailed, |q| {
            q.answer_dnssec_result
                .set(Some(DnssecResult::UpstreamFailure));
            q.answer_ede_rcode.set(DNS_EDE_RCODE_DNSSEC_BOGUS);
            q.answer_ede_msg.replace(Some("bad key".into()));
        }),
        error(
            name,
            &format!("{{\"result\":\"upstream-failure\",{bogus}}}")
        )
    );

    let name = "io.systemd.Resolve.DNSError";
    assert_eq!(
        reply(State::NotFound, |_| ()),
        error(name, "{\"rcode\":3,\"queryString\":\"example.com\"}")
    );
    assert_eq!(
        reply(State::RcodeFailure, |q| {
            q.answer_rcode.set(DNS_RCODE_SERVFAIL);
            q.answer_ede_rcode.set(DNS_EDE_RCODE_DNSSEC_BOGUS);
            q.answer_ede_msg.replace(Some(String::new()));
        }),
        error(
            name,
            "{\"rcode\":2,\"extendedDNSErrorCode\":6,\"queryString\":\"example.com\"}"
        )
    );
    assert!(c.m.dns_queries.is_empty());
}

#[test]
fn client_vanishes() {
    let mut c = connect_main();
    let question = dns_question_new_address(AF_INET, "example.com", false).unwrap();
    let q = c.answered_query(&question, SD_RESOLVED_DNS, &[]);
    q.state.set(DnsTransactionState::Pending);
    q.complete.set(Some(vl_method_resolve_hostname_complete));
    c.varlink.close();
    c.pump();
    assert_eq!(q.state.get(), DnsTransactionState::Aborted);
    assert!(c.m.dns_queries.is_empty() && c.server.links().is_empty());
}

#[test]
fn browse_services() {
    let mut c = connect_main();
    let method = "io.systemd.Resolve.BrowseServices";
    // It has to be clear that there will be more than one reply.
    assert_eq!(
        c.call(method, r#"{"type":"_ipp._tcp"}"#).0.as_deref(),
        Some(ERROR_EXPECTED_MORE)
    );
    for (parameters, parameter) in [
        (r#"{"flags":256}"#, "flags"),
        (r#"{"ifindex":-1}"#, "ifindex"),
        (r#"{"type":"ipp"}"#, "type"),
        (r#"{"domain":"a..b"}"#, "domain"),
    ] {
        let parameters = json::parse(parameters, json::ParseFlags::empty()).unwrap();
        c.varlink.observe(method, parameters).unwrap();
        assert_eq!(c.reply(), invalid(parameter));
    }
    assert!(c.m.dns_service_browsers.is_empty());
}

#[test]
fn monitor() {
    let mut c = connect_monitor();
    c.m.n_transactions_total = 7;
    let statistics = |total: u32| {
        format!(
            "{{\"transactions\":{{\"currentTransactions\":0,\"totalTransactions\":{total},\"totalTimeouts\":0,\
             \"totalTimeoutsServedStale\":0,\"totalFailedResponses\":0,\"totalFailedResponsesServedStale\":0}},\
             \"cache\":{{\"size\":0,\"hits\":0,\"misses\":0}},\
             \"dnssec\":{{\"secure\":0,\"insecure\":0,\"bogus\":0,\"indeterminate\":0}}}}"
        )
    };
    let dump = "io.systemd.Resolve.Monitor.DumpStatistics";
    assert_eq!(c.call(dump, "{}"), ok(&statistics(7)));
    let reset = "io.systemd.Resolve.Monitor.ResetStatistics";
    // All methods take this, whether polkit has to be asked or not.
    let interactive = r#"{"allowInteractiveAuthentication":true}"#;
    assert_eq!(c.call(reset, interactive), ok("{}"));
    assert_eq!(c.call(dump, "{}"), ok(&statistics(0)));
    assert_eq!(c.call(reset, r#"{"nope":1}"#), invalid("nope"));

    for method in ["DumpCache", "DumpServerState"] {
        let method = format!("io.systemd.Resolve.Monitor.{method}");
        assert_eq!(c.call(&method, "{}"), ok("{\"dump\":[]}"));
    }
    for method in ["FlushCaches", "ResetServerFeatures"] {
        let method = format!("io.systemd.Resolve.Monitor.{method}");
        assert_eq!(c.call(&method, "{}"), ok("{}"));
    }
}

#[test]
fn subscribe_query_results() {
    let mut c = connect_monitor();
    let method = "io.systemd.Resolve.Monitor.SubscribeQueryResults";
    assert_eq!(c.call(method, "{}").0.as_deref(), Some(ERROR_EXPECTED_MORE));

    c.varlink.observe(method, ()).unwrap();
    let mut replies = c.pump();
    assert_eq!(replies.len(), 1);
    assert!(replies[0].continues());
    assert_eq!(answer(replies.remove(0)), ok("{\"ready\":true}"));
    assert_eq!(c.m.varlink_query_results_subscription.len(), 1);

    c.varlink.close();
    c.pump();
    assert!(c.m.varlink_query_results_subscription.is_empty());
}

#[test]
fn close_servers() {
    let mut c = connect_main();
    manager_varlink_done(&mut c.m);
    assert!(c.m.varlink_server.is_none());
    c.pump();
    assert!(!c.varlink.is_connected());
}
