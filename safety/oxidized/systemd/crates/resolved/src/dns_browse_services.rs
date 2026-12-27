//! Clients by Varlink that want to hear continuously which services there are, by mDNS.

use sd_basic::af_list::{af_to_ipv4_ipv6, af_to_name};
use sd_basic::random_util::random_u64_range;
use sd_basic::string_util::strna;
use sd_basic::time::{now, usec_add, usec_sub_unsigned};
use sd_dns::dns_answer::{DnsAnswerItem, dns_answer_add_full, dns_answer_match_key};
use sd_dns::dns_domain::{dns_name_is_valid, dns_service_split, dnssd_srv_type_is_valid};
use sd_dns::dns_question::{dns_question_first_key, dns_question_new_service_pointer};
use sd_dns::dns_rr::dns_resource_record_equal;
use sd_dns::resolved_def::{
    SD_RESOLVED_FROM_CACHE, SD_RESOLVED_MDNS, SD_RESOLVED_NO_CACHE, SD_RESOLVED_QUERY_CONTINUOUS,
};
use sd_varlink::json::{Builder, Value};

use crate::dns_cache::{dns_cache_lookup, dns_cache_prune};
use crate::dns_query::{dns_query_complete, dns_query_free, dns_query_go, dns_query_new};
use crate::dns_scope::dns_scope_ifname;
use crate::manager::manager_find_scope_from_protocol;
use crate::prelude::*;

const USEC_PER_HOUR: Usec = 60 * 60 * USEC_PER_SEC;

/// How much of the lifetime of a record is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DnsRecordTtlState {
    Percent80,
    Percent85,
    Percent90,
    Percent95,
    Percent100,
}

/// RFC 6762 section 5.2: The querier should plan to issue a query at 80% of the record lifetime, and then if no answer is
/// received, at 85%, 90%, and 95%.
impl DnsRecordTtlState {
    fn percent(self) -> u64 {
        match self {
            Self::Percent80 => 80,
            Self::Percent85 => 85,
            Self::Percent90 => 90,
            Self::Percent95 => 95,
            Self::Percent100 => 100,
        }
    }

    fn next(self) -> Option<Self> {
        match self {
            Self::Percent80 => Some(Self::Percent85),
            Self::Percent85 => Some(Self::Percent90),
            Self::Percent90 => Some(Self::Percent95),
            Self::Percent95 => Some(Self::Percent100),
            Self::Percent100 => None,
        }
    }
}

pub struct DnssdDiscoveredService {
    /// Whoever keeps one calls [`dnssd_discovered_service_ref`] and [`dnssd_discovered_service_unref`], as in C. Other clones of the
    /// `Rc` do not count.
    pub n_ref: Cell<u32>,
    /// Gone once it is detached.
    pub service_browser: Ptr<DnsServiceBrowser>,
    pub schedule_event: Cell<Option<SourceId>>,
    pub rr: Ptr<DnsResourceRecord>,
    pub family: i32,
    pub ifindex: i32,
    pub until: Cell<Usec>,
    pub rr_ttl_state: Cell<DnsRecordTtlState>,
}

pub struct DnsServiceBrowser {
    /// As above, with [`dns_service_browser_ref`] and [`dns_service_browser_unref`].
    pub n_ref: Cell<u32>,
    /// Gone once it is detached.
    pub link: RefCell<Option<VarlinkLink>>,
    pub question_idna: DnsQuestion,
    pub question_utf8: DnsQuestion,
    pub flags: Cell<u64>,
    pub schedule_event: Cell<Option<SourceId>>,
    pub delay: Cell<Usec>,
    pub key: Rc<DnsResourceKey>,
    pub ifindex: i32,
    pub token: Cell<u64>,
    pub dns_services: List<DnssdDiscoveredService>,
}

impl DnsServiceBrowser {
    fn link(&self) -> Option<VarlinkLink> {
        self.link.borrow().clone()
    }
}

/// RFC 6762 section 5.2: The intervals between successive queries MUST increase by at least a factor of two. When the interval
/// between queries reaches or exceeds 60 minutes, perform subsequent queries at a steady-state rate of one query per hour.
fn mdns_calculate_next_query_delay(current_delay: Usec) -> Usec {
    match current_delay {
        0 => USEC_PER_SEC,
        delay => (delay * 2).min(USEC_PER_HOUR),
    }
}

fn mdns_maintenance_next_time(until: Usec, ttl: u32, ttl_state: DnsRecordTtlState) -> Usec {
    let left = (100 - ttl_state.percent()) * u64::from(ttl) * USEC_PER_SEC / 100;
    usec_sub_unsigned(until, left)
}

/// RFC 6762 section 5.2: A random variation of 2% of the record TTL should be added to maintenance queries.
fn mdns_maintenance_jitter(ttl: u32) -> Usec {
    random_u64_range(2 * u64::from(ttl) * USEC_PER_SEC / 100)
}

/// The handler of a query is responsible for it, and frees it in any case.
fn mdns_maintenance_query_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    maintenance_query_complete(m, q);
    dns_query_free(m, q);
}

fn maintenance_query_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    if q.state.get() != DnsTransactionState::Success {
        return;
    }

    let Some(service) = q.dnsservice_request.get() else {
        return;
    };
    let Some(sb) = service.service_browser.get() else {
        return;
    };

    // The query, which has references to both, may be freed while this goes on.
    let service = dnssd_discovered_service_ref(&service);
    let sb = dns_service_browser_ref(&sb);
    let family = q.answer_family.get();
    if let Err(r) = mdns_browser_revisit_cache(m, &sb, family) {
        log_error_errno!(
            r,
            "Failed to revisit cache for family {}",
            af_to_name(family).unwrap_or_default()
        );
    }
    dns_service_browser_unref(m, sb);
    dnssd_discovered_service_unref(m, service);
}

fn mdns_maintenance_query(m: &mut Manager, service: &Rc<DnssdDiscoveredService>) -> Result {
    let (Some(sb), Some(rr)) = (service.service_browser.get(), service.rr.get()) else {
        return Ok(());
    };

    // The lifetime is over.
    let Some(ttl_state) = service.rr_ttl_state.get().next() else {
        return mdns_browser_revisit_cache(m, &sb, service.family);
    };
    service.rr_ttl_state.set(ttl_state);

    // Create a new DNS query
    let q = dns_query_new(
        m,
        &sb.question_utf8,
        &sb.question_idna,
        None,
        service.ifindex,
        sb.flags.get(),
    )
    .map_err(|r| log_error_errno!(r, "Failed to create mDNS query for maintenance"))?;

    q.complete.set(Some(mdns_maintenance_query_complete));
    q.service_browser_request
        .set(Some(dns_service_browser_ref(&sb)));
    q.dnsservice_request
        .set(Some(dnssd_discovered_service_ref(service)));

    // Schedule the next maintenance query based on the TTL
    let next_time = mdns_maintenance_next_time(service.until.get(), rr.ttl.get(), ttl_state);

    if let Err(r) = event_reset_time(
        m.event_loop(),
        &service.schedule_event,
        CLOCK_BOOTTIME,
        next_time,
        0,
        maintenance_handler(service),
        0,
        "mdns-next-query-schedule",
    ) {
        dns_query_free(m, &q);
        return Err(log_error_errno!(
            r,
            "Failed to schedule next mDNS maintenance query"
        ));
    }

    // Perform the query
    if let Err(r) = dns_query_go(m, &q) {
        dns_query_free(m, &q);
        return Err(log_error_errno!(r, "Failed to send mDNS maintenance query"));
    }

    Ok(())
}

fn maintenance_handler(service: &Rc<DnssdDiscoveredService>) -> sd_event::Handler<Manager> {
    let service = service.clone();
    Rc::new(move |m, _, _| mdns_maintenance_query(m, &service))
}

pub fn dns_add_new_service(
    m: &mut Manager,
    sb: &Rc<DnsServiceBrowser>,
    rr: &Rc<DnsResourceRecord>,
    owner_family: i32,
    ifindex: i32,
    until: Usec,
) -> Result {
    let usec = now(CLOCK_BOOTTIME);
    let ttl = rr.ttl.get();

    // Schedule the first cache maintenance query at 80% of the record's TTL. Subsequent queries issued at 5% increments until
    // 100% of the TTL. RFC 6762 section 5.2. If service is being added after 80% of the TTL has already elapsed, schedule the
    // next query at the next 5% increment.
    let mut ttl_state = DnsRecordTtlState::Percent80;
    let next_time = loop {
        let next_time = mdns_maintenance_next_time(until, ttl, ttl_state);
        if next_time >= usec {
            break next_time;
        }

        match ttl_state.next() {
            Some(next) => ttl_state = next,
            // The service is being added after it has already expired. Just schedule a 100% maintenance query.
            None => break usec_add(usec, USEC_PER_SEC),
        }
    };

    let s = Rc::new(DnssdDiscoveredService {
        n_ref: Cell::new(1),
        service_browser: Ptr::default(),
        schedule_event: Cell::new(None),
        // A copy, since its TTL is going to be changed.
        rr: Some(Rc::new(DnsResourceRecord::clone(rr))).into(),
        family: owner_family,
        ifindex,
        until: Cell::new(until),
        rr_ttl_state: Cell::new(ttl_state),
    });

    let source = m
        .event_loop()
        .add_time(
            CLOCK_BOOTTIME,
            usec_add(next_time, mdns_maintenance_jitter(ttl)),
            0,
            maintenance_handler(&s),
        )
        .map_err(|r| {
            log_error_errno!(
                r,
                "Failed to schedule mDNS maintenance query for DNS service"
            )
        })?;
    s.schedule_event.set(Some(source));

    sb.dns_services.prepend(&s);
    s.service_browser.set(Some(sb.clone()));
    Ok(())
}

/// False if it was detached already.
fn dnssd_discovered_service_detach_impl(
    m: &mut Manager,
    service: &Rc<DnssdDiscoveredService>,
) -> bool {
    event_source_disable_unref(m.event_loop(), &service.schedule_event);

    let Some(sb) = service.service_browser.take() else {
        return false;
    };

    sb.dns_services.remove(service);
    true
}

fn dnssd_discovered_service_detach(m: &mut Manager, service: &Rc<DnssdDiscoveredService>) {
    if dnssd_discovered_service_detach_impl(m, service) {
        dnssd_discovered_service_unref(m, service.clone());
    }
}

pub fn dnssd_discovered_service_ref(
    service: &Rc<DnssdDiscoveredService>,
) -> Rc<DnssdDiscoveredService> {
    service.n_ref.set(service.n_ref.get() + 1);
    service.clone()
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the caller gives its reference back and must not go on with it"
)]
pub fn dnssd_discovered_service_unref(m: &mut Manager, service: Rc<DnssdDiscoveredService>) {
    debug_assert!(service.n_ref.get() > 0, "the service has no reference left");
    service.n_ref.set(service.n_ref.get() - 1);
    if service.n_ref.get() > 0 {
        return;
    }

    dnssd_discovered_service_detach_impl(m, &service);
    service.rr.take();
}

pub fn mdns_service_update(
    m: &mut Manager,
    service: &DnssdDiscoveredService,
    rr: &DnsResourceRecord,
    until: Usec,
) -> Result {
    service.until.set(until);
    if let Some(own) = service.rr.get() {
        own.ttl.set(rr.ttl.get());
    }

    // Update the 80% TTL maintenance event based on new record received from the network. RFC 6762 section 5.2
    if let Some(source) = service.schedule_event.get() {
        let ttl = rr.ttl.get();
        let next_time = mdns_maintenance_next_time(until, ttl, DnsRecordTtlState::Percent80);
        let next_time = usec_add(next_time, mdns_maintenance_jitter(ttl));
        m.event_loop().set_time(source, next_time)?;
    }

    Ok(())
}

fn mdns_answer_item_ifindex(sb: &DnsServiceBrowser, item: &DnsAnswerItem) -> i32 {
    if item.ifindex > 0 {
        item.ifindex
    } else {
        sb.ifindex
    }
}

fn dns_service_matches(
    service: &DnssdDiscoveredService,
    rr: &DnsResourceRecord,
    owner_family: i32,
    ifindex: i32,
) -> Result<bool> {
    let Some(own) = service.rr.get() else {
        return Ok(false);
    };

    Ok(dns_resource_record_equal(&own, rr)?
        && service.family == owner_family
        && service.ifindex == ifindex)
}

/// Whether there is a service for the record, the family of the owner's address and the interface. If so it expires at `until`
/// if that is later than before, unless the TTL is at most 1, which is a goodbye.
pub fn dns_service_match_and_update(
    m: &mut Manager,
    services: &List<DnssdDiscoveredService>,
    rr: &DnsResourceRecord,
    owner_family: i32,
    ifindex: i32,
    until: Usec,
) -> Result<bool> {
    for service in services.to_vec() {
        if !dns_service_matches(&service, rr, owner_family, ifindex)? {
            continue;
        }

        if rr.ttl.get() > 1 && service.until.get() < until {
            let _ = mdns_service_update(m, &service, rr, until);
        }

        return Ok(true);
    }

    Ok(false)
}

pub fn mdns_answer_contains_service(
    sb: &DnsServiceBrowser,
    answer: &DnsAnswer,
    service: &DnssdDiscoveredService,
) -> Result<bool> {
    for item in answer {
        let ifindex = mdns_answer_item_ifindex(sb, item);
        if dns_service_matches(service, &item.rr, service.family, ifindex)? {
            return Ok(true);
        }
    }

    Ok(false)
}

fn dns_service_browsers(m: &Manager) -> Vec<Rc<DnsServiceBrowser>> {
    m.dns_service_browsers.values().cloned().collect()
}

/// Called after caches are flushed. Clears local service records and notifies the clients.
pub fn dns_browse_services_purge(m: &mut Manager, family: i32) {
    for sb in dns_service_browsers(m) {
        event_source_disable(m.event_loop(), &sb.schedule_event);

        for (f, what) in [(AF_INET, "IPv4"), (AF_INET6, "IPv6")] {
            if (family == f || family == AF_UNSPEC)
                && let Err(r) = mdns_browser_revisit_cache(m, &sb, f)
            {
                log_error_errno!(r, "Failed to revisit cache for {what}, ignoring");
            }
        }
    }
}

/// The name of the service, its type and its domain, from what the record points to, or else from its key.
fn split_service_name(
    rr: &DnsResourceRecord,
    suffix: &str,
) -> Result<(Option<String>, Option<String>, String)> {
    let split = dns_service_split(rr.ptr().unwrap_or_default())
        .map_err(|r| log_error_errno!(r, "Failed to split DNS service name{suffix}"))?;
    if split.0.is_some() {
        return Ok(split);
    }

    dns_service_split(rr.key.name())
        .map_err(|r| log_error_errno!(r, "Failed to split DNS service name (fallback){suffix}"))
}

/// Compares the answer with the services that the client knows, and tells it about the difference.
pub fn mdns_manage_services_answer(
    m: &mut Manager,
    sb: &Rc<DnsServiceBrowser>,
    answer: &DnsAnswer,
    owner_family: i32,
) -> Result {
    let Some(link) = sb.link() else {
        return Err(Errno::EINVAL);
    };

    update_services(m, sb, answer, owner_family)
        .and_then(|array| {
            if array.is_empty() {
                return Ok(());
            }
            link.notify(Builder::new().pair("browserServiceData", array))
                .map_err(|r| log_error_errno!(r, "Failed to notify via varlink"))
        })
        .or_else(|r| link.error_errno(r))
}

fn update_services(
    m: &mut Manager,
    sb: &Rc<DnsServiceBrowser>,
    answer: &DnsAnswer,
    owner_family: i32,
) -> Result<Vec<Value>> {
    let mut array = Vec::new();

    // Check for new service added
    for item in answer {
        let ifindex = mdns_answer_item_ifindex(sb, item);

        if dns_service_match_and_update(
            m,
            &sb.dns_services,
            &item.rr,
            owner_family,
            ifindex,
            item.until,
        )
        .map_err(|r| log_error_errno!(r, "Failed to match DNS service"))?
        {
            continue;
        }

        let (name, type_, domain) = split_service_name(&item.rr, "")?;

        if type_.is_none() {
            continue;
        }

        dns_add_new_service(m, sb, &item.rr, owner_family, ifindex, item.until)
            .map_err(|r| log_error_errno!(r, "Failed to add new DNS service"))?;

        log_debug!(
            "Add into the list {}, {}, {domain}, {}, {ifindex}",
            strna(name.as_deref()),
            strna(type_.as_deref()),
            strna(af_to_ipv4_ipv6(owner_family)),
        );

        array.push(
            Builder::new()
                .string("updateFlag", "added")
                .integer("family", owner_family)
                .string_non_empty("name", name.as_deref())
                .string_non_empty("type", type_.as_deref())
                .string_non_empty("domain", &*domain)
                .integer("ifindex", ifindex)
                .build(),
        );
    }

    // Check for services removed
    for service in sb.dns_services.to_vec() {
        if service.family != owner_family {
            continue;
        }

        if mdns_answer_contains_service(sb, answer, &service)
            .map_err(|r| log_error_errno!(r, "Failed to match DNS answer against service list"))?
        {
            continue;
        }

        let Some(rr) = service.rr.get() else { continue };
        let (name, type_, domain) = split_service_name(&rr, " from list")?;

        dnssd_discovered_service_detach(m, &service);

        log_debug!(
            "Remove from the list {}, {}, {domain}, {}, {}",
            strna(name.as_deref()),
            strna(type_.as_deref()),
            strna(af_to_ipv4_ipv6(owner_family)),
            service.ifindex
        );

        array.push(
            Builder::new()
                .string("updateFlag", "removed")
                .integer("family", owner_family)
                .string("name", name.as_deref().unwrap_or_default())
                .string("type", type_.as_deref().unwrap_or_default())
                .string("domain", &*domain)
                .integer("ifindex", service.ifindex)
                .build(),
        );
    }

    Ok(array)
}

fn cached_answer(sb: &DnsServiceBrowser, scope: &DnsScope) -> Result<DnsAnswer> {
    let mut cache = scope.cache.borrow_mut();
    dns_cache_prune(&mut cache);

    let found = dns_cache_lookup(&mut cache, &sb.key, sb.flags.get())?;
    Ok(found.map(|found| found.answer).unwrap_or_default())
}

pub fn mdns_browser_revisit_cache(
    m: &mut Manager,
    sb: &Rc<DnsServiceBrowser>,
    owner_family: i32,
) -> Result {
    // ifindex=0 means "all interfaces". This needs the answers of all scopes at once: mdns_manage_services_answer() takes
    // services that are not in the answer it gets for removed, and would tell so, though they are there on other interfaces.
    if sb.ifindex == 0 {
        let mut combined = DnsAnswer::default();

        for scope in m.dns_scopes.to_vec() {
            if scope.protocol != DnsProtocol::Mdns {
                continue;
            }

            if scope.family != owner_family {
                continue;
            }

            let ifname = dns_scope_ifname(&scope);
            let ifname = ifname.as_deref().unwrap_or("global");
            let answer = cached_answer(sb, &scope).map_err(|r| {
                log_error_errno!(
                    r,
                    "Failed to look up DNS cache for service browser key on scope {ifname}"
                )
            })?;

            // dns_answer_extend() would forget `until`, which the times of the maintenance queries depend on.
            for item in &answer {
                dns_answer_add_full(
                    &mut combined,
                    &item.rr,
                    item.ifindex,
                    item.flags,
                    item.rrsig.as_ref(),
                    item.until,
                )
                .map_err(|r| {
                    log_error_errno!(r, "Failed to merge mDNS cache answer from scope {ifname}")
                })?;
            }
        }

        return mdns_manage_services_answer(m, sb, &combined, owner_family).map_err(|r| {
            log_error_errno!(
                r,
                "Failed to manage mDNS services after cache lookup for all interfaces"
            )
        });
    }

    // Single scope for specifically requested interface
    let Some(scope) =
        manager_find_scope_from_protocol(m, sb.ifindex, DnsProtocol::Mdns, owner_family)
    else {
        return Ok(());
    };

    let answer = cached_answer(sb, &scope)
        .map_err(|r| log_error_errno!(r, "Failed to look up DNS cache for service browser key"))?;

    mdns_manage_services_answer(m, sb, &answer, owner_family)
        .map_err(|r| log_error_errno!(r, "Failed to manage mDNS services after cache lookup"))
}

pub fn mdns_notify_browsers_goodbye(m: &mut Manager, scope: &Rc<DnsScope>) -> Result {
    for sb in dns_service_browsers(m) {
        mdns_browser_revisit_cache(m, &sb, scope.family).map_err(|r| {
            log_error_errno!(
                r,
                "Failed to revisit cache for service browser with family {}",
                scope.family
            )
        })?;
    }

    Ok(())
}

pub fn mdns_notify_browsers_unsolicited_updates(
    m: &mut Manager,
    answer: &DnsAnswer,
    owner_family: i32,
) -> Result {
    for sb in dns_service_browsers(m) {
        if dns_answer_match_key(answer, &sb.key)
            .map_err(|r| {
                log_error_errno!(r, "Failed to match answer key with service browser's key")
            })?
            .is_none()
        {
            continue;
        }

        mdns_browser_revisit_cache(m, &sb, owner_family)
            .map_err(|r| log_error_errno!(r, "Failed to revisit cache for service browser"))?;
    }

    Ok(())
}

/// Frees the query in any case, as the other one above.
fn mdns_browse_service_query_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    browse_service_query_complete(m, q);
    dns_query_free(m, q);
}

fn browse_service_query_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    if q.state.get() != DnsTransactionState::Success {
        return;
    }

    let Some(sb) = q.service_browser_request.get() else {
        return;
    };
    let sb = dns_service_browser_ref(&sb);

    let family = q.answer_family.get();
    let mut r = mdns_browser_revisit_cache(m, &sb, family);

    // When the query is answered from cache, we only get answers for one family, i.e. either IPv4 or IPv6. We need to perform
    // another cache lookup for the other one.
    if r.is_ok() && q.answer_query_flags.get() == SD_RESOLVED_FROM_CACHE {
        let other = if family == AF_INET { AF_INET6 } else { AF_INET };
        r = mdns_browser_revisit_cache(m, &sb, other);
    }

    if let Err(r) = r {
        log_error_errno!(r, "Failed to revisit cache for service browser");
    }
    dns_service_browser_unref(m, sb);
}

fn mdns_next_query_schedule(m: &mut Manager, sb: &Rc<DnsServiceBrowser>) -> Result {
    let sb = dns_service_browser_ref(sb);
    let r = next_query_schedule(m, &sb);
    dns_service_browser_unref(m, sb);
    r
}

fn next_query_schedule(m: &mut Manager, sb: &Rc<DnsServiceBrowser>) -> Result {
    let Some(link) = sb.link() else {
        return Ok(());
    };

    // If the connection has a query, then that means the previous one has not been finished.
    let mut query = None;
    if link.userdata().data.query.is_none() {
        // Enable the answer from the cache for the very first query
        if sb.delay.get() == 0 {
            sb.flags.set(sb.flags.get() & !SD_RESOLVED_NO_CACHE);
        }

        // RFC 6762 Section 5.2 outlines timing requirements for continuous queries.
        sb.flags.set(sb.flags.get() | SD_RESOLVED_QUERY_CONTINUOUS);

        let q = dns_query_new(
            m,
            &sb.question_utf8,
            &sb.question_idna,
            None,
            sb.ifindex,
            sb.flags.get(),
        )
        .map_err(|r| log_error_errno!(r, "Failed to create new DNS query"))?;

        q.complete.set(Some(mdns_browse_service_query_complete));
        q.service_browser_request
            .set(Some(dns_service_browser_ref(sb)));
        q.varlink_request.replace(Some(link.clone()));
        link.userdata().data.query = Some(q.clone());

        if let Err(r) = dns_query_go(m, &q) {
            dns_query_free(m, &q);
            return Err(log_error_errno!(r, "Failed to send DNS query"));
        }
        query = Some(q);
    }

    // Calculate the next query delay
    sb.delay
        .set(mdns_calculate_next_query_delay(sb.delay.get()));

    sb.flags.set(sb.flags.get() | SD_RESOLVED_NO_CACHE);

    schedule_next_query(m, sb).map_err(|r| {
        if let Some(q) = query {
            dns_query_free(m, &q);
        }
        log_error_errno!(r, "Failed to reset event time for next query schedule")
    })
}

/// After `delay`, or right away if that is 0.
fn schedule_next_query(m: &mut Manager, sb: &Rc<DnsServiceBrowser>) -> Result {
    let s = sb.clone();
    event_reset_time_relative(
        m.event_loop(),
        &sb.schedule_event,
        CLOCK_BOOTTIME,
        sb.delay.get(),
        0,
        Rc::new(move |m, _, _| mdns_next_query_schedule(m, &s)),
        0,
        "mdns-next-query-schedule",
    )
    .map(drop)
}

pub fn dns_browse_services_restart(m: &mut Manager) {
    for sb in dns_service_browsers(m) {
        sb.delay.set(0);

        if let Err(r) = schedule_next_query(m, &sb) {
            log_error_errno!(
                r,
                "Failed to reset mDNS service subscriber event for service browser"
            );
        }
    }
}

pub fn dns_subscribe_browse_service(
    m: &mut Manager,
    link: &VarlinkLink,
    domain: Option<&str>,
    type_: Option<&str>,
    ifindex: i32,
    flags: u64,
) -> Result {
    // Refuse multiple requests.
    if m.dns_service_browsers.contains_key(&link.id()) {
        return Err(Errno::EBUSY);
    }

    if ifindex < 0 {
        return link.error_invalid_parameter_name("ifindex");
    }

    if ifindex == 0 {
        log_debug!("BrowseServices: browsing all mDNS interfaces");
    }

    let type_ = type_.filter(|t| !t.is_empty());
    if type_.is_some_and(|t| !dnssd_srv_type_is_valid(t)) {
        return link.error_invalid_parameter_name("type");
    }

    let domain = domain.filter(|d| !d.is_empty()).unwrap_or("local");
    if !dns_name_is_valid(domain) {
        return link.error_invalid_parameter_name("domain");
    }

    let question_utf8 = dns_question_new_service_pointer(type_, Some(domain), false)
        .map_err(|r| log_error_errno!(r, "Failed to create DNS question for UTF8 version"))?;

    let question_idna = dns_question_new_service_pointer(type_, Some(domain), true)
        .map_err(|r| log_error_errno!(r, "Failed to create DNS question for IDNA version"))?;

    // Only mDNS continuous querying is currently supported. See RFC 6762
    if flags & SD_RESOLVED_MDNS != SD_RESOLVED_MDNS {
        return Err(Errno::EINVAL);
    }

    let sb = Rc::new(DnsServiceBrowser {
        n_ref: Cell::new(1),
        link: RefCell::new(Some(link.clone())),
        key: dns_question_first_key(&question_utf8)
            .ok_or(Errno::EINVAL)?
            .clone(),
        question_idna,
        question_utf8,
        flags: Cell::new(flags),
        schedule_event: Cell::new(None),
        delay: Cell::new(0),
        ifindex,
        token: Cell::new(0),
        dns_services: List::default(),
    });

    let s = sb.clone();
    let source = m.event_loop().add_time_relative(
        CLOCK_BOOTTIME,
        sb.delay.get(),
        0,
        Rc::new(move |m, _, _| mdns_next_query_schedule(m, &s)),
    )?;
    sb.schedule_event.set(Some(source));

    m.dns_service_browsers.insert(link.id(), sb);

    Ok(())
}

/// False if it was detached already.
fn dns_service_browser_detach_impl(m: &mut Manager, sb: &Rc<DnsServiceBrowser>) -> bool {
    while let Some(service) = sb.dns_services.first() {
        dnssd_discovered_service_detach(m, &service);
    }

    event_source_disable_unref(m.event_loop(), &sb.schedule_event);

    let Some(link) = sb.link() else {
        return false;
    };

    let q = link.userdata().data.query.clone();
    if let Some(q) = q
        && q.state.get().is_live()
    {
        dns_query_complete(m, &q, DnsTransactionState::Aborted);
    }

    m.dns_service_browsers.shift_remove(&link.id());
    sb.link.take();
    true
}

pub fn dns_service_browser_detach(m: &mut Manager, sb: &Rc<DnsServiceBrowser>) {
    if dns_service_browser_detach_impl(m, sb) {
        dns_service_browser_unref(m, sb.clone());
    }
}

pub fn dns_service_browser_ref(sb: &Rc<DnsServiceBrowser>) -> Rc<DnsServiceBrowser> {
    sb.n_ref.set(sb.n_ref.get() + 1);
    sb.clone()
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the caller gives its reference back and must not go on with it"
)]
pub fn dns_service_browser_unref(m: &mut Manager, sb: Rc<DnsServiceBrowser>) {
    debug_assert!(sb.n_ref.get() > 0, "the browser has no reference left");
    sb.n_ref.set(sb.n_ref.get() - 1);
    if sb.n_ref.get() > 0 {
        return;
    }

    dns_service_browser_detach_impl(m, &sb);
}

#[cfg(test)]
#[path = "tests/dns_browse_services.rs"]
mod tests;
