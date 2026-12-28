//! Services with a socket in `/run/systemd/resolve.hook/` are asked before anybody else.

use std::cmp::Ordering;
use std::sync::OnceLock;

use nix::fcntl::{AT_FDCWD, OFlag};
use nix::sys::stat::fstat;
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::errno::errno_is_disconnect;
use sd_basic::fileio::xopendirat;
use sd_basic::path_util::{path_compare, path_extract_filename, path_join};
use sd_basic::stat_util::stat_inode_unmodified;
use sd_basic::string_util::strnull;
use sd_basic::time::{RateLimit, now};
use sd_daemon_shared::varlink_event::{AttachedClient, ClientReplyHandler};
use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add, dns_answer_isempty};
use sd_dns::dns_domain::{dns_name_count_labels, dns_name_parent};
use sd_dns::dns_packet::{DNS_RCODE_MAX, DNS_RCODE_SUCCESS};
use sd_dns::dns_question::{dns_question_contains_key, dns_question_first_name};
use sd_dns::dns_rr::{dns_resource_key_to_json, dns_resource_record_new_from_raw};
use sd_dns::resolved_def::SD_RESOLVED_QUERY_TIMEOUT_USEC;
use sd_event::PRIORITY_NORMAL;
use sd_varlink::json::{self, Builder, DispatchFlags, NULLABLE, Value, VariantType, json_log};
use sd_varlink::{ERROR_DISCONNECTED, ERROR_METHOD_NOT_FOUND, Reply, Varlink, dispatch_table};

use crate::prelude::*;

/// A connection that exists already is quicker to use, and there can be a flood of requests. But a few of them are enough.
const HOOK_IDLE_CONNECTIONS_MAX: usize = 4;

/// Not a subdirectory of `/run/systemd/resolve/`: that belongs to our user, and this to those with the privilege to add hooks.
const HOOK_DIRECTORY: &str = "/run/systemd/resolve.hook";

/// One of these services.
pub struct Hook {
    /// The manager, each candidate and an answer have one. Other clones of the `Rc` do not count.
    n_ref: Cell<u32>,

    pub socket_path: String,
    /// False once it is unlinked, when C has no manager.
    pub linked: Cell<bool>,

    pub filter_link: RefCell<Option<AttachedClient>>,
    pub idle_links: RefCell<Vec<HookLink>>,

    /// `None` lets everything through, an empty set nothing.
    pub filter_domains: RefCell<Option<IndexSet<DnsName>>>,
    pub filter_labels_min: Cell<Option<u32>>,
    /// Useful for hooks that want names of a single label only, as LLMNR has them.
    pub filter_labels_max: Cell<Option<u32>>,

    /// When we saw the socket for the last time, `CLOCK_MONOTONIC`.
    pub seen_usec: Cell<Usec>,

    /// A hook that never replies as it should is given up in the end.
    pub reconnect_ratelimit: RefCell<RateLimit>,
}

/// A connection for questions. The handler of a connection cannot be changed, so it looks here for whom the reply is.
#[derive(Clone)]
pub struct HookLink {
    client: AttachedClient,
    candidate: Rc<Ptr<HookQueryCandidate>>,
}

/// Gets the rcode, negative if no hook has an answer. Whoever wants it captures the query, which `hook_query_free()` lets go.
pub type HookCompleteCallback = Rc<dyn Fn(&mut Manager, &Rc<HookQuery>, i32, &DnsAnswer)>;

/// What all hooks are asked.
pub struct HookQuery {
    pub question_idna: DnsQuestion,
    pub question_utf8: DnsQuestion,

    /// The best so far.
    pub answer: RefCell<DnsAnswer>,
    pub answer_rcode: Cell<i32>,
    pub answer_hook: Ptr<Hook>,

    /// One for each hook.
    pub candidates: List<HookQueryCandidate>,

    pub complete: RefCell<Option<HookCompleteCallback>>,
}

pub struct HookQueryCandidate {
    pub query: Rc<HookQuery>,
    pub hook: Rc<Hook>,
    /// Gone once there is a reply.
    pub link: RefCell<Option<HookLink>>,
}

fn hook_ref(h: &Rc<Hook>) -> Rc<Hook> {
    h.n_ref.set(h.n_ref.get() + 1);
    h.clone()
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the caller gives its reference back and must not go on with it"
)]
fn hook_unref(m: &mut Manager, h: Rc<Hook>) {
    h.n_ref.set(h.n_ref.get() - 1);
    if h.n_ref.get() > 0 {
        return;
    }
    if let Some(link) = h.filter_link.take() {
        link.close(m);
    }
    for link in h.idle_links.take() {
        link.client.close(m);
    }
}

/// For all of `m.hooks` when the manager is freed.
pub fn hook_unlink(m: &mut Manager, h: &Rc<Hook>) {
    if !h.linked.replace(false) {
        return;
    }
    if let Some(h) = m.hooks.shift_remove(&h.socket_path) {
        hook_unref(m, h);
    }
}

/// The filter as it comes in, before all of it is known to be valid.
struct QueryFilterReply {
    filter_domains: Option<IndexSet<DnsName>>,
    filter_labels_min: u32,
    filter_labels_max: u32,
}

fn dispatch_filter_domains(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    filter_domains: &mut Option<IndexSet<DnsName>>,
) -> Result {
    let Some(array) = v.as_array() else {
        json_log(flags, format_args!("JSON field '{name}' is not an array."));
        return Err(Errno::EINVAL);
    };

    let set = filter_domains.get_or_insert_default();
    for i in array {
        let Some(s) = i.as_str() else {
            json_log(
                flags,
                format_args!("Element of JSON field '{name}' is not a string."),
            );
            return Err(Errno::EINVAL);
        };
        set.insert(DnsName::from(s));
    }

    Ok(())
}

fn hook_reset_filter(h: &Hook) {
    h.filter_domains.take();
    h.filter_labels_min.set(None);
    h.filter_labels_max.set(None);
}

fn on_filter_reply(m: &mut Manager, h: &Rc<Hook>, reply: &Reply) {
    if hook_process_filter_reply(m, h, reply) {
        return;
    }

    if let Some(link) = h.filter_link.take() {
        link.close(m);
    }
    hook_reset_filter(h);
}

/// False if the connection is of no use any more.
fn hook_process_filter_reply(m: &mut Manager, h: &Rc<Hook>, reply: &Reply) -> bool {
    if let Some(error_id) = &reply.error_id {
        if error_id == ERROR_DISCONNECTED {
            // That's fine, the service may be restarting. But one that fails all the time must not keep us busy.
            if h.reconnect_ratelimit.borrow_mut().below() {
                log_debug!(
                    "Connection terminated while querying filter of hook '{}', trying to reconnect.",
                    h.socket_path
                );

                if let Some(link) = h.filter_link.take() {
                    link.close(m);
                }
                // As C has it, the new connection is closed again right away, and from now on nothing is filtered.
                let _ = hook_acquire_filter(m, h);
            } else {
                log_warning!(
                    "Connection terminated while querying filter of hook '{}', and reconnection attempts failed too quickly, giving up.",
                    h.socket_path
                );
            }
        } else if error_id == ERROR_METHOD_NOT_FOUND {
            log_debug!(
                "Hook '{}' does not implement querying filter.",
                h.socket_path
            );
        } else {
            log_warning!("Received error while requesting query filter: {error_id}");
        }
        return false;
    }

    if !reply.continues() {
        log_debug!("Final message received while querying filter, terminating connection.");
        return false;
    }

    hook_reset_filter(h);

    const TABLE: &[json::DispatchField<QueryFilterReply>] = dispatch_table! { QueryFilterReply;
        "filterDomains",   VariantType::Array,   dispatch_filter_domains, filter_domains,    NULLABLE;
        "filterLabelsMin", VariantType::Integer, json::dispatch_uint32,   filter_labels_min, 0;
        "filterLabelsMax", VariantType::Integer, json::dispatch_uint32,   filter_labels_max, 0;
    };

    let mut filter = QueryFilterReply {
        filter_domains: None,
        filter_labels_min: u32::MAX,
        filter_labels_max: u32::MAX,
    };
    if json::dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS,
        &mut filter,
    )
    .is_err()
    {
        return false;
    }

    let limit = |n: u32| (n != u32::MAX).then_some(n);
    h.filter_domains.replace(filter.filter_domains);
    h.filter_labels_min.set(limit(filter.filter_labels_min));
    h.filter_labels_max.set(limit(filter.filter_labels_max));

    true
}

/// `None` if nobody listens there.
fn hook_varlink_connect(
    m: &mut Manager,
    h: &Hook,
    priority: i64,
    on_reply: ClientReplyHandler<Manager>,
) -> Result<Option<AttachedClient>> {
    let mut v = match Varlink::connect_address(&h.socket_path) {
        Ok(v) => v,
        Err(r) if errno_is_disconnect(r) || r == Errno::ENOENT => {
            log_debug_errno!(
                r,
                "Socket '{}' is not connectible, probably stale, ignoring",
                h.socket_path
            );
            return Ok(None);
        }
        Err(r) => {
            return Err(log_error_errno!(
                r,
                "Failed to connect to '{}'",
                h.socket_path
            ));
        }
    };

    let bn = path_extract_filename(&h.socket_path).map_err(|r| {
        log_error_errno!(
            r,
            "Failed to extract filename from path '{}'",
            h.socket_path
        )
    })?;

    v.set_description(format!("hook-{bn}"));

    AttachedClient::attach(m, v, priority, on_reply)
        .map(Some)
        .map_err(|r| log_error_errno!(r, "Failed to attach Varlink connection to event loop"))
}

fn hook_acquire_filter(m: &mut Manager, h: &Rc<Hook>) -> Result {
    if !h.linked.get() || h.filter_link.borrow().is_some() {
        return Ok(());
    }

    // Give the querying of the filter a bit of priority.
    let hook = h.clone();
    let on_reply = Rc::new(move |m: &mut Manager, _: &AttachedClient, reply: Reply| {
        on_filter_reply(m, &hook, &reply);
    });
    let Some(link) = hook_varlink_connect(m, h, PRIORITY_NORMAL - 10, on_reply)? else {
        return Ok(());
    };

    // Turn off timeout, after all we want to continuously monitor filter changes.
    link.varlink().set_relative_timeout(USEC_INFINITY);

    let r = link
        .varlink()
        .observe("io.systemd.Resolve.Hook.QueryFilter", Builder::new());
    if let Err(r) = r {
        link.close(m);
        return Err(log_error_errno!(
            r,
            "Failed to issue QueryFilter() varlink call"
        ));
    }

    h.filter_link.replace(Some(link));
    Ok(())
}

fn hook_test_filter(h: &Hook, question: &DnsQuestion) -> Result<bool> {
    let name = dns_question_first_name(question).ok_or(Errno::EINVAL)?;

    let (min, max) = (h.filter_labels_min.get(), h.filter_labels_max.get());
    if min.is_some() || max.is_some() {
        let n = dns_name_count_labels(name)? as u32;
        if max.is_some_and(|max| n > max) || min.is_some_and(|min| n < min) {
            return Ok(false);
        }
    }

    if let Some(filter_domains) = &*h.filter_domains.borrow() {
        let mut p = name;
        while !filter_domains.contains(&DnsName::from(p)) {
            if !dns_name_parent(&mut p)? {
                return Ok(false);
            }
        }
    }

    Ok(true)
}

/// Hooks take preference based on the name of their socket.
fn hook_compare(a: &Hook, b: &Hook) -> Ordering {
    path_compare(&a.socket_path, &b.socket_path)
}

/// Keeps the connection for the next question, unless there are enough of them.
fn hook_recycle_varlink(m: &mut Manager, h: &Hook, link: HookLink) {
    // Nobody waits for a reply any more.
    link.candidate.take();

    if h.idle_links.borrow().len() > HOOK_IDLE_CONNECTIONS_MAX {
        link.client.close(m);
        return;
    }

    h.idle_links.borrow_mut().push(link);
}

/// Forgets those that were not seen this time.
fn manager_gc_hooks(m: &mut Manager, seen_usec: Usec) {
    for h in m.hooks.values().cloned().collect::<Vec<_>>() {
        if h.seen_usec.get() != seen_usec {
            hook_unlink(m, &h);
        }
    }
}

fn manager_hook_add(m: &mut Manager, p: String, seen_usec: Usec) -> Result {
    if let Some(found) = m.hooks.get(&p) {
        found.seen_usec.set(seen_usec);
        return Ok(());
    }

    let h = Rc::new(Hook {
        n_ref: Cell::new(1),
        socket_path: p.clone(),
        linked: Cell::new(true),
        filter_link: RefCell::new(None),
        idle_links: RefCell::default(),
        filter_domains: RefCell::new(None),
        filter_labels_min: Cell::new(None),
        filter_labels_max: Cell::new(None),
        seen_usec: Cell::new(seen_usec),
        reconnect_ratelimit: RefCell::new(RateLimit::new(USEC_PER_SEC, 5)),
    });
    m.hooks.insert(p, h.clone());

    hook_acquire_filter(m, &h).inspect_err(|_| hook_unlink(m, &h))
}

fn manager_hook_discover(m: &mut Manager, dp: &str) -> Result {
    let seen_usec = now(libc::CLOCK_MONOTONIC);

    match manager_hook_enumerate(m, dp, seen_usec) {
        Ok(false) => Ok(()),
        r => {
            manager_gc_hooks(m, seen_usec);
            r.map(drop)
        }
    }
}

/// False if the directory is the same as the last time.
fn manager_hook_enumerate(m: &mut Manager, dp: &str, seen_usec: Usec) -> Result<bool> {
    let mut d = match xopendirat(AT_FDCWD, dp, OFlag::empty()) {
        Ok(d) => d,
        Err(Errno::ENOENT) => return Ok(true),
        Err(r) => {
            return Err(log_warning_errno!(r, "Failed to enumerate {dp}/ contents"));
        }
    };

    let st = fstat(&d).map_err(|r| log_warning_errno!(r, "Failed to fstat {dp}/"))?;

    if m.hook_stat
        .as_ref()
        .is_some_and(|old| stat_inode_unmodified(&st, old))
    {
        return Ok(false);
    }

    for de in d.iter() {
        let de = de.map_err(|r| log_error_errno!(r, "Failed to enumerate {dp}/"))?;
        let Ok(name) = de.file_name().to_str() else {
            continue;
        };
        if matches!(name, "." | "..")
            || !matches!(de.file_type(), Some(nix::dir::Type::Socket) | None)
        {
            continue;
        }

        let _ = manager_hook_add(m, path_join(&[dp, name]), seen_usec);
    }

    m.hook_stat = Some(st);
    Ok(true)
}

fn hook_query_candidate_free(m: &mut Manager, c: &Rc<HookQueryCandidate>) {
    if let Some(link) = c.link.take() {
        link.candidate.take();
        link.client.close(m);
    }

    if c.query.candidates.remove(c) {
        hook_unref(m, c.hook.clone());
    }
}

pub fn hook_query_free(m: &mut Manager, hq: &Rc<HookQuery>) {
    while let Some(c) = hq.candidates.first() {
        hook_query_candidate_free(m, &c);
    }

    hq.answer.take();
    if let Some(h) = hq.answer_hook.take() {
        hook_unref(m, h);
    }

    let complete = hq.complete.take();
    drop(complete);
}

fn hook_query_ready(m: &mut Manager, hq: &Rc<HookQuery>) {
    let is_ongoing = |c: &Rc<HookQueryCandidate>| c.link.borrow().is_some();
    if hq.candidates.find(is_ongoing).is_some() {
        return;
    }

    // Quite likely the callback frees the query.
    let complete = hq.complete.borrow().clone();
    let answer = hq.answer.borrow().clone();
    if let Some(complete) = complete {
        complete(m, hq, hq.answer_rcode.get(), &answer);
    }
}

fn dispatch_rcode(name: &str, v: &Value, flags: DispatchFlags, u: &mut i32) -> Result {
    let mut rcode = 0;
    json::dispatch_int32(name, v, flags, &mut rcode)?;

    if !(0..DNS_RCODE_MAX).contains(&rcode) {
        json_log(
            flags,
            format_args!("JSON field '{name}' contains an invalid DNS rcode."),
        );
        return Err(Errno::ERANGE);
    }

    *u = rcode;
    Ok(())
}

#[derive(Default)]
struct RawRecord {
    raw: Vec<u8>,
}

fn dispatch_answer(name: &str, v: &Value, flags: DispatchFlags, a: &mut DnsAnswer) -> Result {
    const TABLE: &[json::DispatchField<RawRecord>] = dispatch_table! { RawRecord;
        "raw", VariantType::String, json::dispatch_unbase64, raw, json::MANDATORY;
        "rr",  VariantType::Object;
    };

    if v.is_null() {
        *a = DnsAnswer::default();
        return Ok(());
    }

    let Some(array) = v.as_array() else {
        json_log(flags, format_args!("JSON field '{name}' is not an array."));
        return Err(Errno::EINVAL);
    };

    let mut l = DnsAnswer::default();
    for e in array {
        if !e.is_object() {
            json_log(flags, format_args!("JSON array element is not an object"));
            return Err(Errno::EINVAL);
        }

        let mut record = RawRecord::default();
        json::dispatch(
            e,
            TABLE,
            flags | DispatchFlags::ALLOW_EXTENSIONS,
            &mut record,
        )?;

        let Ok(rr) = dns_resource_record_new_from_raw(&record.raw) else {
            json_log(
                flags,
                format_args!("JSON field '{name}' contains an invalid resource record."),
            );
            return Err(Errno::EINVAL);
        };

        dns_answer_add(&mut l, &rr, 0, DnsAnswerFlags::empty(), None)?;
    }

    *a = l;
    Ok(())
}

struct QueryReplyParameters {
    rcode: i32,
    answer: DnsAnswer,
}

fn on_query_reply(m: &mut Manager, qc: &Rc<HookQueryCandidate>, reply: &Reply) {
    let q = qc.query.clone();

    match hook_query_reply_parameters(qc, reply) {
        Some(p) => {
            hook_query_consider_reply(m, qc, p);

            if let Some(link) = qc.link.take() {
                hook_recycle_varlink(m, &qc.hook, link);
            }
        }
        None => hook_query_candidate_free(m, qc),
    }

    // This may free the query and the candidate.
    hook_query_ready(m, &q);
}

/// `None` if the hook has nothing to say about the question, or nothing that makes sense.
fn hook_query_reply_parameters(
    qc: &HookQueryCandidate,
    reply: &Reply,
) -> Option<QueryReplyParameters> {
    if let Some(error_id) = &reply.error_id {
        log_notice!(
            "Query on hook '{}' failed with error '{error_id}', ignoring.",
            qc.hook.socket_path
        );
        return None;
    }

    const TABLE: &[json::DispatchField<QueryReplyParameters>] = dispatch_table! { QueryReplyParameters;
        "rcode",  _,                  dispatch_rcode,  rcode,  0;
        "answer", VariantType::Array, dispatch_answer, answer, 0;
    };

    let mut p = QueryReplyParameters {
        rcode: -1,
        answer: DnsAnswer::default(),
    };
    json::dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS,
        &mut p,
    )
    .ok()?;

    if p.rcode < 0 {
        // Go on without the hook, that means.
        log_debug!(
            "Query on hook '{}' returned empty reply, skipping.",
            qc.hook.socket_path
        );
        return None;
    }

    Some(p)
}

/// Keeps the reply if it is better than the best so far: records are better than an empty answer, and that is better than a failure.
/// Among equals the order of the hooks decides.
///
/// In C a failure also replaces the success of a hook that is ordered later, but only if it arrives after it, so that there the result
/// of a lookup depends on which hook is quicker.
fn hook_query_consider_reply(m: &mut Manager, qc: &HookQueryCandidate, p: QueryReplyParameters) {
    let q = &qc.query;
    let rank = |rcode: i32, answer: &DnsAnswer| match rcode {
        DNS_RCODE_SUCCESS if !dns_answer_isempty(answer) => 0,
        DNS_RCODE_SUCCESS => 1,
        _ => 2,
    };

    let win = q.answer_hook.get().is_none_or(|best| {
        rank(p.rcode, &p.answer)
            .cmp(&rank(q.answer_rcode.get(), &q.answer.borrow()))
            .then_with(|| hook_compare(&qc.hook, &best))
            .is_lt()
    });

    if win {
        q.answer.replace(p.answer);
        q.answer_rcode.set(p.rcode);
        if let Some(old) = q.answer_hook.set(Some(hook_ref(&qc.hook))) {
            hook_unref(m, old);
        }
    }
}

/// The keys of both questions, which are the same one in IDNA and in UTF-8, each once.
fn dns_questions_to_json(a: &DnsQuestion, b: &DnsQuestion) -> Value {
    let only_in_b = b
        .keys()
        .filter(|key| !a.is_same(b) && !dns_question_contains_key(a, key).unwrap_or(true));

    a.keys()
        .chain(only_in_b)
        .map(|key| Value::from(Builder::new().pair("key", dns_resource_key_to_json(key))))
        .collect()
}

fn hook_connect_or_reuse(m: &mut Manager, h: &Rc<Hook>) -> Result<Option<HookLink>> {
    loop {
        let idle = {
            let mut idle_links = h.idle_links.borrow_mut();
            (!idle_links.is_empty()).then(|| idle_links.remove(0))
        };
        let Some(link) = idle else {
            break;
        };
        if link.client.varlink().is_connected() {
            return Ok(Some(link));
        }
        link.client.close(m);
    }

    let candidate = Rc::new(Ptr::<HookQueryCandidate>::default());
    let c = candidate.clone();
    let on_reply = Rc::new(move |m: &mut Manager, _: &AttachedClient, reply: Reply| {
        if let Some(qc) = c.get() {
            on_query_reply(m, &qc, &reply);
        }
    });
    let client = hook_varlink_connect(m, h, PRIORITY_NORMAL, on_reply)?;
    Ok(client.map(|client| HookLink { client, candidate }))
}

fn hook_query_add_candidate(m: &mut Manager, hq: &Rc<HookQuery>, h: &Rc<Hook>) -> Result {
    let Some(link) = hook_connect_or_reuse(m, h)? else {
        return Ok(());
    };

    // Set a short timeout for hooks. Hooks should not be able to cause the DNS part of the lookup to fail.
    link.client
        .varlink()
        .set_relative_timeout(SD_RESOLVED_QUERY_TIMEOUT_USEC / 4);

    let r = link.client.varlink().invoke(
        "io.systemd.Resolve.Hook.ResolveRecord",
        Builder::new().pair(
            "question",
            dns_questions_to_json(&hq.question_idna, &hq.question_utf8),
        ),
    );
    if let Err(r) = r {
        link.client.close(m);
        return Err(log_error_errno!(
            r,
            "Failed to enqueue question onto Varlink connection"
        ));
    }

    let qc = Rc::new(HookQueryCandidate {
        query: hq.clone(),
        hook: hook_ref(h),
        link: RefCell::new(Some(link.clone())),
    });
    hq.candidates.prepend(&qc);
    link.candidate.set(Some(qc));

    Ok(())
}

pub(crate) static USE_HOOKS: OnceLock<bool> = OnceLock::new();

fn use_hooks() -> bool {
    *USE_HOOKS.get_or_init(|| match secure_getenv_bool("SYSTEMD_RESOLVED_HOOK") {
        Ok(b) => b,
        Err(r) => {
            if r != Errno::ENXIO {
                log_debug_errno!(r, "Failed to parse $SYSTEMD_RESOLVED_HOOK, ignoring");
            }
            true
        }
    })
}

/// `None` if there is no hook to wait for.
pub fn manager_hook_query(
    m: &mut Manager,
    question_idna: &DnsQuestion,
    question_utf8: &DnsQuestion,
    complete_cb: HookCompleteCallback,
) -> Result<Option<Rc<HookQuery>>> {
    if !use_hooks() {
        return Ok(None);
    }
    manager_hook_query_internal(m, HOOK_DIRECTORY, question_idna, question_utf8, complete_cb)
}

fn manager_hook_query_internal(
    m: &mut Manager,
    directory: &str,
    question_idna: &DnsQuestion,
    question_utf8: &DnsQuestion,
    complete_cb: HookCompleteCallback,
) -> Result<Option<Rc<HookQuery>>> {
    let _ = manager_hook_discover(m, directory);

    let mut hq: Option<Rc<HookQuery>> = None;
    let mut complete_cb = Some(complete_cb);

    for h in m.hooks.values().cloned().collect::<Vec<_>>() {
        match hook_test_filter(&h, question_idna) {
            Err(r) => {
                sd_basic::log_full_errno_field!(
                    LOG_WARNING,
                    r,
                    "Failed to test if hook '{}' matches IDNA  question ({}), assuming not.",
                    h.socket_path,
                    strnull(dns_question_first_name(question_idna))
                );
                continue;
            }
            Ok(true) => (),
            Ok(false) => match hook_test_filter(&h, question_utf8) {
                Err(r) => {
                    sd_basic::log_full_errno_field!(
                        LOG_WARNING,
                        r,
                        "Failed to test if hook '{}' matches UTF-8 question ({}), assuming not.",
                        h.socket_path,
                        strnull(dns_question_first_name(question_utf8))
                    );
                    continue;
                }
                Ok(true) => (),
                Ok(false) => {
                    log_debug!("Hook {} does not match question, skipping.", h.socket_path);
                    continue;
                }
            },
        }

        let hq = hq.get_or_insert_with(|| {
            Rc::new(HookQuery {
                question_idna: question_idna.clone(),
                question_utf8: question_utf8.clone(),
                answer: RefCell::default(),
                answer_rcode: Cell::new(-1),
                answer_hook: Ptr::default(),
                candidates: List::default(),
                complete: RefCell::new(complete_cb.take()),
            })
        });

        if let Err(r) = hook_query_add_candidate(m, hq, &h) {
            let hq = hq.clone();
            hook_query_free(m, &hq);
            return Err(r);
        }
    }

    Ok(hq.filter(|hq| !hq.candidates.is_empty()))
}

#[cfg(test)]
#[path = "tests/hook.rs"]
mod tests;
