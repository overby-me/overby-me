//! `qdisc.c`: queueing disciplines.

use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::mem::discriminant;

use sd_basic::conf_log_errno_field;
use sd_basic::log::log_enabled;
use sd_basic::parse_util::safe_atou16_full;
use sd_basic::string_util::strna;
use sd_netlink::linux::{TC_H_CLSACT, TC_H_ROOT, TC_H_UNSPEC};
use sd_netlink::netlink_types_rtnl::*;

use super::cake::CommonApplicationsKeptEnhanced;
use super::codel::ControlledDelay;
use super::drr::DeficitRoundRobinScheduler;
use super::ets::EnhancedTransmissionSelection;
use super::fifo::{Bfifo, Pfifo, PfifoFast, PfifoHeadDrop};
use super::fq::FairQueueing;
use super::fq_codel::FairQueueingControlledDelay;
use super::fq_pie::FlowQueuePie;
use super::gred::GenericRandomEarlyDetection;
use super::hhf::HeavyHitterFilter;
use super::htb::HierarchyTokenBucket;
use super::mq::ClassfulMultiQueueing;
use super::multiq::BandMultiQueueing;
use super::netem::NetworkEmulator;
use super::pie::ProportionalIntegralControllerEnhanced;
use super::qfq::QuickFairQueueing;
use super::sfb::StochasticFairBlue;
use super::sfq::StochasticFairnessQueueing;
use super::tbf::TokenBucketFilter;
use super::tc_util::{handle_to_string, parse_handle, tc_h_maj, tc_h_min};
use super::tclass::{
    link_enumerate_tclass, link_find_tclass, link_tclass_drop_marked, tclass_mark_recursive,
};
use super::teql::TrivialLinkEqualizer;
use super::{Parameters, parse_setting, traffic_control_handler};
use crate::networkd_link::link_get_by_index;
use crate::networkd_network::section_object;
use crate::networkd_util::network_config_state_to_string;
use crate::prelude::*;

/// What the kinds of disciplines differ in.
pub trait QDiscVTable {
    /// What the kernel calls it.
    fn tca_kind(&self) -> Cow<'static, str>;

    fn fill_message(&self, _link: &Link, _req: &mut Message) -> Result {
        Ok(())
    }

    /// Completes and checks the parameters.
    fn verify(&mut self, _section: &ConfigSection) -> Result {
        Ok(())
    }

    fn is_ready(&self, _m: &Manager) -> bool {
        true
    }
}

define_kinds! {
    QDiscKind: QDiscVTable {
        Bfifo(Bfifo),
        Cake(CommonApplicationsKeptEnhanced),
        Codel(ControlledDelay),
        Drr(DeficitRoundRobinScheduler),
        Ets(EnhancedTransmissionSelection),
        Fq(FairQueueing),
        FqCodel(FairQueueingControlledDelay),
        FqPie(FlowQueuePie),
        Gred(GenericRandomEarlyDetection),
        Hhf(HeavyHitterFilter),
        Htb(HierarchyTokenBucket),
        Mq(ClassfulMultiQueueing),
        Multiq(BandMultiQueueing),
        Netem(NetworkEmulator),
        Pfifo(Pfifo),
        PfifoFast(PfifoFast),
        PfifoHeadDrop(PfifoHeadDrop),
        Pie(ProportionalIntegralControllerEnhanced),
        Qfq(QuickFairQueueing),
        Sfb(StochasticFairBlue),
        Sfq(StochasticFairnessQueueing),
        Tbf(TokenBucketFilter),
        Teql(TrivialLinkEqualizer),
    }
}

#[derive(Clone)]
pub struct QDisc {
    pub section: Option<ConfigSection>,
    /// Something in the section could not be parsed.
    pub invalid: bool,
    pub source: Cell<NetworkConfigSource>,
    pub state: Cell<NetworkConfigState>,
    pub handle: u32,
    pub parent: u32,
    /// Counts only if `kind` is not known: what the kernel says, or what is implied by Parent=.
    pub tca_kind: Option<String>,
    pub kind: Option<QDiscKind>,
}

crate::networkd_util::impl_config_object!(QDisc);

impl QDisc {
    fn new(kind: Option<QDiscKind>, source: NetworkConfigSource) -> Self {
        Self {
            section: None,
            invalid: false,
            source: Cell::new(source),
            state: Cell::default(),
            handle: TC_H_UNSPEC,
            parent: TC_H_ROOT,
            tca_kind: None,
            kind,
        }
    }

    /// `qdisc_get_tca_kind()`
    pub fn get_tca_kind(&self) -> Option<Cow<'_, str>> {
        match &self.kind {
            Some(kind) => Some(kind.vtable().tca_kind()),
            None => self.tca_kind.as_deref().map(Cow::Borrowed),
        }
    }
}

impl PartialEq for QDisc {
    fn eq(&self, other: &Self) -> bool {
        self.handle == other.handle
            && self.parent == other.parent
            && self.get_tca_kind() == other.get_tca_kind()
    }
}

impl Eq for QDisc {}

impl Hash for QDisc {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.handle.hash(state);
        self.parent.hash(state);
        self.get_tca_kind().hash(state);
    }
}

/// The discipline of the section that `c` is in. EINVAL if it is of another kind.
fn qdisc_new_static<'a, P: Parameters<QDiscKind>>(
    c: &ParseContext<'_>,
    network: &'a mut Network,
) -> Result<&'a mut QDisc> {
    let kind = P::kind();
    let qdisc = section_object(&mut network.qdiscs_by_section, c, |section| QDisc {
        section: Some(section),
        ..QDisc::new(None, NetworkConfigSource::Static)
    })?;
    match (&qdisc.kind, kind) {
        (_, None) => {}
        (None, kind) => {
            // Only the handle, the parent and tca_kind are taken over.
            qdisc.kind = kind;
            qdisc.invalid = false;
        }
        (Some(old), Some(new)) if discriminant(old) != discriminant(&new) => {
            return Err(Errno::EINVAL);
        }
        _ => {}
    }
    Ok(qdisc)
}

/// Has `parse` change the discipline of this section, which will be dropped if that returns false.
fn config_parse_qdisc<P: Parameters<QDiscKind>>(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&mut QDisc) -> bool,
) -> Result<bool> {
    let qdisc = match qdisc_new_static::<P>(c, network) {
        Ok(qdisc) => qdisc,
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "More than one kind of queueing discipline, ignoring assignment"
            );
            return Ok(false);
        }
    };
    let valid = parse(qdisc);
    qdisc.invalid |= !valid;
    Ok(valid)
}

/// The same for the parameters of this kind.
pub(super) fn config_parse_qdisc_parameters<P: Parameters<QDiscKind>>(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&mut P) -> bool,
) -> Result<bool> {
    config_parse_qdisc::<P>(c, network, |qdisc| {
        qdisc.kind.as_mut().and_then(P::of).is_some_and(parse)
    })
}

fn qdisc_get(link: &Link, qdisc: &QDisc) -> Option<Rc<QDisc>> {
    link.qdiscs_set.borrow().get(qdisc).cloned()
}

/// Also returns the discipline that the request is about.
fn qdisc_get_request(
    m: &Manager,
    link: &Rc<Link>,
    qdisc: &Rc<QDisc>,
) -> Option<(Rc<Request>, Rc<QDisc>)> {
    let object = RequestObject::QDisc(Rc::clone(qdisc));
    let req = m
        .request_queue
        .find(Some(link), RequestType::TcQDisc, object)?;
    let RequestObject::QDisc(qdisc) = &req.object else {
        return None;
    };
    let qdisc = Rc::clone(qdisc);
    Some((req, qdisc))
}

fn log_qdisc_debug(qdisc: &QDisc, link: &Link, what: &str) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    let state = network_config_state_to_string(qdisc.state.get());
    log_link_debug!(
        link,
        "{what} {} QDisc ({}): handle={}, parent={}, kind={}",
        qdisc.source.get(),
        strna(Some(state.as_str()).filter(|s| !s.is_empty())),
        handle_to_string(qdisc.handle),
        handle_to_string(qdisc.parent),
        strna(qdisc.get_tca_kind().as_deref())
    );
}

/// One that the kernel has, of any kind if there is none given.
pub fn link_find_qdisc(link: &Link, handle: u32, kind: Option<&str>) -> Option<Rc<QDisc>> {
    let qdiscs = link.qdiscs_set.borrow();
    let mut candidates = qdiscs.iter().filter(|q| q.handle == handle && q.exists());
    candidates
        .find(|q| kind.is_none_or(|k| q.get_tca_kind().as_deref() == Some(k)))
        .cloned()
}

pub fn qdisc_mark_recursive(link: &Link, qdisc: &QDisc) {
    if qdisc.is_marked() {
        return;
    }
    qdisc.mark();

    // The classes below it, too.
    for tclass in link
        .tclasses()
        .iter()
        .filter(|t| tc_h_maj(t.classid) == qdisc.handle)
    {
        tclass_mark_recursive(link, tclass);
    }
}

pub fn link_qdisc_drop_marked(m: &Manager, link: &Rc<Link>) {
    for qdisc in link.qdiscs().iter().filter(|q| q.is_marked()) {
        qdisc.unmark();
        qdisc.enter_removed();
        if let Some((_, requested)) = qdisc_get_request(m, link, qdisc) {
            requested.enter_removed();
        }

        if qdisc.state.get().is_empty() {
            log_qdisc_debug(qdisc, link, "Forgetting");
            link.qdiscs_set.borrow_mut().shift_remove(qdisc);
        } else {
            log_qdisc_debug(qdisc, link, "Removed");
        }
    }
}

fn qdisc_drop(m: &Manager, link: &Rc<Link>, qdisc: &QDisc) {
    qdisc_mark_recursive(link, qdisc);
    link_tclass_drop_marked(m, link);
    link_qdisc_drop_marked(m, link);
}

fn qdisc_handler(m: &mut Manager, message: &mut Message, req: &Rc<Request>) -> Result {
    traffic_control_handler(m, message, req, "Could not set QDisc")
}

fn qdisc_configure(m: &Manager, qdisc: &QDisc, link: &Link, req: &Rc<Request>) -> Result {
    log_qdisc_debug(qdisc, link, "Configuring");

    let rtnl = m.rtnl()?;
    let mut message = Message::new_traffic_control(
        &rtnl,
        RTM_NEWQDISC,
        link.ifindex,
        qdisc.handle,
        qdisc.parent,
    )?;
    message.append_string(TCA_KIND, &qdisc.get_tca_kind().ok_or(Errno::EINVAL)?)?;
    if let Some(kind) = &qdisc.kind {
        kind.vtable().fill_message(link, &mut message)?;
    }
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn qdisc_is_ready_to_configure(m: &Manager, qdisc: &QDisc, link: &Link) -> bool {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return false;
    }
    // TC_H_CLSACT is the same as TC_H_INGRESS.
    if !matches!(qdisc.parent, TC_H_ROOT | TC_H_CLSACT) {
        let parent_exists = if tc_h_min(qdisc.parent) == 0 {
            link_find_qdisc(link, qdisc.parent, None).is_some()
        } else {
            link_find_tclass(link, qdisc.parent).is_some()
        };
        if !parent_exists {
            return false;
        }
    }
    qdisc
        .kind
        .as_ref()
        .is_none_or(|kind| kind.vtable().is_ready(m))
}

fn qdisc_process_request(
    m: &Manager,
    req: &Rc<Request>,
    link: &Link,
    qdisc: &QDisc,
) -> Result<bool> {
    if !qdisc_is_ready_to_configure(m, qdisc, link) {
        return Ok(false);
    }
    qdisc_configure(m, qdisc, link, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure QDisc"))?;

    qdisc.enter_configuring();
    if let Some(existing) = qdisc_get(link, qdisc) {
        existing.enter_configuring();
    }
    Ok(true)
}

/// Returns whether it was not requested before.
pub fn link_request_qdisc(m: &mut Manager, link: &Rc<Link>, qdisc: &Rc<QDisc>) -> Result<bool> {
    if qdisc_get_request(m, link, qdisc).is_some() {
        return Ok(false);
    }

    let copy = Rc::new(QDisc {
        section: None,
        ..QDisc::clone(qdisc)
    });
    let existing = qdisc_get(link, qdisc);
    if let Some(existing) = &existing {
        // For the message below.
        copy.state.set(existing.state.get());
    }
    log_qdisc_debug(&copy, link, "Requesting");

    let q = Rc::clone(&copy);
    let (is_new, _) = link_queue_request_full(
        m,
        link,
        RequestType::TcQDisc,
        RequestObject::QDisc(Rc::clone(&copy)),
        move |m, req, link| qdisc_process_request(m, req, link, &q),
        Some(&link.tc_messages),
        Some(Rc::new(qdisc_handler)),
    )?;
    if !is_new {
        return Ok(false);
    }

    copy.enter_requesting();
    if let Some(existing) = existing {
        existing.enter_requesting();
    }
    Ok(true)
}

pub fn manager_rtnl_process_qdisc(m: &mut Manager, message: &mut Message) -> Result<bool> {
    if message.is_error() {
        if let Err(e) = message.errno() {
            log_message_warning_errno!(
                message,
                e,
                "rtnl: failed to receive QDisc message, ignoring"
            );
        }
        return Ok(false);
    }

    let message_type = message.message_type();
    if !matches!(message_type, RTM_NEWQDISC | RTM_DELQDISC) {
        log_warning!(
            "rtnl: received unexpected message type {message_type} when processing QDisc, ignoring."
        );
        return Ok(false);
    }

    let ifindex = match message.traffic_control_get_ifindex() {
        Ok(ifindex) if ifindex > 0 => ifindex,
        Ok(ifindex) => {
            log_warning!("rtnl: received QDisc message with invalid ifindex {ifindex}, ignoring.");
            return Ok(false);
        }
        Err(e) => {
            log_warning_errno!(e, "rtnl: could not get ifindex from message, ignoring");
            return Ok(false);
        }
    };
    let Ok(link) = link_get_by_index(m, ifindex) else {
        if !m.enumerating {
            log_warning!(
                "rtnl: received QDisc for link '{ifindex}' we don't know about, ignoring."
            );
        }
        return Ok(false);
    };

    let mut received = QDisc::new(None, NetworkConfigSource::Foreign);
    match message.traffic_control_get_handle() {
        Ok(handle) => received.handle = handle,
        Err(e) => {
            log_link_warning_errno!(
                link,
                e,
                "rtnl: received QDisc message without handle, ignoring"
            );
            return Ok(false);
        }
    }
    match message.traffic_control_get_parent() {
        Ok(parent) => received.parent = parent,
        Err(e) => {
            log_link_warning_errno!(
                link,
                e,
                "rtnl: received QDisc message without parent, ignoring"
            );
            return Ok(false);
        }
    }
    match message.read_string(TCA_KIND) {
        Ok(kind) => received.tca_kind = Some(kind),
        Err(e) => {
            log_link_warning_errno!(
                link,
                e,
                "rtnl: received QDisc message without kind, ignoring"
            );
            return Ok(false);
        }
    }

    let received = Rc::new(received);
    let known = qdisc_get(&link, &received);
    let req = qdisc_get_request(m, &link, &received);

    if message_type == RTM_DELQDISC {
        match known {
            Some(qdisc) => qdisc_drop(m, &link, &qdisc),
            None => log_qdisc_debug(&received, &link, "Kernel removed unknown"),
        }
        return Ok(false);
    }

    let is_new = known.is_none();
    let qdisc = known.unwrap_or_else(|| {
        link.qdiscs_set.borrow_mut().insert(Rc::clone(&received));
        received
    });

    if let Some((req, requested)) = &req {
        // That is not in the notification.
        if req.waiting_reply() {
            qdisc.source.set(requested.source.get());
        }
        requested.enter_configured();
    }
    qdisc.enter_configured();
    log_qdisc_debug(
        &qdisc,
        &link,
        if is_new {
            "Remembering"
        } else {
            "Received remembered"
        },
    );

    if !m.enumerating {
        // Some disciplines, for example tbf, come with a class that the kernel may not notify about.
        if let Err(e) = link_enumerate_tclass(m, &link, qdisc.handle) {
            log_link_warning_errno!(link, e, "Failed to enumerate TClass, ignoring");
        }
    }
    Ok(true)
}

fn qdisc_section_verify(qdisc: &mut QDisc, has_root: &mut bool, has_clsact: &mut bool) -> Result {
    let Some(section) = &qdisc.section else {
        return Err(Errno::EINVAL);
    };
    if qdisc.invalid {
        return Err(Errno::EINVAL);
    }
    if let Some(kind) = &mut qdisc.kind {
        kind.vtable_mut().verify(section)?;
    }

    // TC_H_CLSACT is the same as TC_H_INGRESS.
    let (seen, what) = match qdisc.parent {
        TC_H_ROOT => (has_root, "root"),
        TC_H_CLSACT => (has_clsact, "clsact or ingress"),
        _ => return Ok(()),
    };
    if *seen {
        log_warning!(
            "{}: More than one {what} qdisc section is defined. Ignoring the qdisc section from line {}.",
            section.filename,
            section.line
        );
        return Err(Errno::EINVAL);
    }
    *seen = true;
    Ok(())
}

pub fn network_drop_invalid_qdisc(network: &mut Network) {
    let (mut has_root, mut has_clsact) = (false, false);
    network.qdiscs_by_section.retain(|_, qdisc| {
        Rc::get_mut(qdisc)
            .is_some_and(|q| qdisc_section_verify(q, &mut has_root, &mut has_clsact).is_ok())
    });
}

pub fn config_parse_qdisc_parent<P: Parameters<QDiscKind>>(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_qdisc::<P>(c, network, |qdisc| {
        qdisc.tca_kind = None;
        match c.rvalue {
            "root" => qdisc.parent = TC_H_ROOT,
            "clsact" | "ingress" => {
                qdisc.parent = TC_H_CLSACT;
                qdisc.handle = tc_h_maj(TC_H_CLSACT);
                qdisc.tca_kind = Some(c.rvalue.into());
            }
            rvalue => match parse_handle(rvalue) {
                Ok(parent) => qdisc.parent = parent,
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Failed to parse 'Parent=', ignoring assignment: {rvalue}"
                    );
                    return false;
                }
            },
        }
        true
    })
}

pub fn config_parse_qdisc_handle<P: Parameters<QDiscKind>>(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_qdisc::<P>(c, network, |qdisc| {
        parse_setting(c, &mut qdisc.handle, TC_H_UNSPEC, |s| {
            safe_atou16_full(s, 16).map(|n| u32::from(n) << 16)
        })
    })
}
