//! `tclass.c`: the classes of disciplines that have them.

use std::hash::{Hash, Hasher};
use std::mem::discriminant;

use sd_basic::conf_log_errno_field;
use sd_basic::log::log_enabled;
use sd_basic::string_util::strna;
use sd_netlink::linux::{TC_H_ROOT, TC_H_UNSPEC};
use sd_netlink::netlink_types_rtnl::*;

use super::drr::DeficitRoundRobinSchedulerClass;
use super::htb::HierarchyTokenBucketClass;
use super::qdisc::{link_find_qdisc, link_qdisc_drop_marked, qdisc_mark_recursive};
use super::qfq::QuickFairQueueingClass;
use super::tc_util::{handle_to_string, parse_handle, tc_h_maj};
use super::{Parameters, parse_setting, traffic_control_handler};
use crate::networkd_link::link_get_by_index;
use crate::networkd_manager::manager_enumerate_internal;
use crate::networkd_network::section_object;
use crate::networkd_util::network_config_state_to_string;
use crate::prelude::*;

/// What the kinds of classes differ in.
pub trait TClassVTable {
    /// What the kernel calls the discipline.
    fn tca_kind(&self) -> &'static str;

    fn fill_message(&self, link: &Link, req: &mut Message) -> Result;

    /// Completes and checks the parameters.
    fn verify(&mut self, _section: &ConfigSection) -> Result {
        Ok(())
    }
}

define_kinds! {
    TClassKind: TClassVTable {
        Drr(DeficitRoundRobinSchedulerClass),
        Htb(HierarchyTokenBucketClass),
        Qfq(QuickFairQueueingClass),
    }
}

#[derive(Clone)]
pub struct TClass {
    pub section: Option<ConfigSection>,
    /// Something in the section could not be parsed.
    pub invalid: bool,
    pub source: Cell<NetworkConfigSource>,
    pub state: Cell<NetworkConfigState>,
    pub classid: u32,
    pub parent: u32,
    /// `None` for what the kernel told us about.
    pub kind: Option<TClassKind>,
    /// What the kernel says, if there is no `kind`.
    pub tca_kind: Option<String>,
}

crate::networkd_util::impl_config_object!(TClass);

impl TClass {
    fn new(kind: Option<TClassKind>, source: NetworkConfigSource) -> Self {
        Self {
            section: None,
            invalid: false,
            source: Cell::new(source),
            state: Cell::default(),
            classid: TC_H_UNSPEC,
            parent: TC_H_ROOT,
            kind,
            tca_kind: None,
        }
    }

    /// `tclass_get_tca_kind()`
    fn get_tca_kind(&self) -> Option<&str> {
        match &self.kind {
            Some(kind) => Some(kind.vtable().tca_kind()),
            None => self.tca_kind.as_deref(),
        }
    }
}

impl PartialEq for TClass {
    fn eq(&self, other: &Self) -> bool {
        self.classid == other.classid
            && self.parent == other.parent
            && self.get_tca_kind() == other.get_tca_kind()
    }
}

impl Eq for TClass {}

impl Hash for TClass {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.classid.hash(state);
        self.parent.hash(state);
        self.get_tca_kind().hash(state);
    }
}

/// The class of the section that `c` is in. EINVAL if it is of another kind.
fn tclass_new_static<'a, P: Parameters<TClassKind>>(
    c: &ParseContext<'_>,
    network: &'a mut Network,
) -> Result<&'a mut TClass> {
    let kind = P::kind();
    let kind_id = kind.as_ref().map(discriminant);
    let tclass = section_object(&mut network.tclasses_by_section, c, |section| TClass {
        section: Some(section),
        ..TClass::new(kind, NetworkConfigSource::Static)
    })?;
    if tclass.kind.as_ref().map(discriminant) != kind_id {
        return Err(Errno::EINVAL);
    }
    Ok(tclass)
}

/// Has `parse` change the class of this section, which will be dropped if that returns false.
fn config_parse_tclass<P: Parameters<TClassKind>>(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&mut TClass) -> bool,
) -> Result<bool> {
    let tclass = match tclass_new_static::<P>(c, network) {
        Ok(tclass) => tclass,
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to create traffic control class, ignoring assignment"
            );
            return Ok(false);
        }
    };
    let valid = parse(tclass);
    tclass.invalid |= !valid;
    Ok(valid)
}

/// The same for the parameters of this kind.
pub(super) fn config_parse_tclass_parameters<P: Parameters<TClassKind>>(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&mut P) -> bool,
) -> Result<bool> {
    config_parse_tclass::<P>(c, network, |tclass| {
        tclass.kind.as_mut().and_then(P::of).is_some_and(parse)
    })
}

fn tclass_get(link: &Link, tclass: &TClass) -> Option<Rc<TClass>> {
    link.tclasses_set.borrow().get(tclass).cloned()
}

/// Also returns the class that the request is about.
fn tclass_get_request(
    m: &Manager,
    link: &Rc<Link>,
    tclass: &Rc<TClass>,
) -> Option<(Rc<Request>, Rc<TClass>)> {
    let object = RequestObject::TClass(Rc::clone(tclass));
    let req = m
        .request_queue
        .find(Some(link), RequestType::TcClass, object)?;
    let RequestObject::TClass(tclass) = &req.object else {
        return None;
    };
    let tclass = Rc::clone(tclass);
    Some((req, tclass))
}

/// One that the kernel has.
pub fn link_find_tclass(link: &Link, classid: u32) -> Option<Rc<TClass>> {
    link.tclasses_set
        .borrow()
        .iter()
        .find(|t| t.classid == classid && t.exists())
        .cloned()
}

fn log_tclass_debug(tclass: &TClass, link: &Link, what: &str) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    let state = network_config_state_to_string(tclass.state.get());
    log_link_debug!(
        link,
        "{what} {} TClass ({}): classid={}, parent={}, kind={}",
        tclass.source.get(),
        strna(Some(state.as_str()).filter(|s| !s.is_empty())),
        handle_to_string(tclass.classid),
        handle_to_string(tclass.parent),
        strna(tclass.get_tca_kind())
    );
}

pub fn tclass_mark_recursive(link: &Link, tclass: &TClass) {
    if tclass.is_marked() {
        return;
    }
    tclass.mark();

    // The disciplines below it, too.
    for qdisc in link.qdiscs().iter().filter(|q| q.parent == tclass.classid) {
        qdisc_mark_recursive(link, qdisc);
    }
}

pub fn link_tclass_drop_marked(m: &Manager, link: &Rc<Link>) {
    for tclass in link.tclasses().iter().filter(|t| t.is_marked()) {
        tclass.unmark();
        tclass.enter_removed();
        if let Some((_, requested)) = tclass_get_request(m, link, tclass) {
            requested.enter_removed();
        }

        if tclass.state.get().is_empty() {
            log_tclass_debug(tclass, link, "Forgetting");
            link.tclasses_set.borrow_mut().shift_remove(tclass);
        } else {
            log_tclass_debug(tclass, link, "Removed");
        }
    }
}

fn tclass_drop(m: &Manager, link: &Rc<Link>, tclass: &TClass) {
    tclass_mark_recursive(link, tclass);
    link_qdisc_drop_marked(m, link);
    link_tclass_drop_marked(m, link);
}

fn tclass_handler(m: &mut Manager, message: &mut Message, req: &Rc<Request>) -> Result {
    traffic_control_handler(m, message, req, "Could not set TClass")
}

fn tclass_configure(m: &Manager, tclass: &TClass, link: &Link, req: &Rc<Request>) -> Result {
    log_tclass_debug(tclass, link, "Configuring");

    let kind = tclass.kind.as_ref().ok_or(Errno::EINVAL)?.vtable();
    let rtnl = m.rtnl()?;
    let mut message = Message::new_traffic_control(
        &rtnl,
        RTM_NEWTCLASS,
        link.ifindex,
        tclass.classid,
        tclass.parent,
    )?;
    message.append_string(TCA_KIND, kind.tca_kind())?;
    kind.fill_message(link, &mut message)?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn tclass_is_ready_to_configure(tclass: &TClass, link: &Link) -> bool {
    matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) && link_find_qdisc(link, tc_h_maj(tclass.classid), tclass.get_tca_kind()).is_some()
}

fn tclass_process_request(
    m: &Manager,
    req: &Rc<Request>,
    link: &Link,
    tclass: &TClass,
) -> Result<bool> {
    if !tclass_is_ready_to_configure(tclass, link) {
        return Ok(false);
    }
    tclass_configure(m, tclass, link, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure TClass"))?;

    tclass.enter_configuring();
    if let Some(existing) = tclass_get(link, tclass) {
        existing.enter_configuring();
    }
    Ok(true)
}

/// Returns whether it was not requested before.
pub fn link_request_tclass(m: &mut Manager, link: &Rc<Link>, tclass: &Rc<TClass>) -> Result<bool> {
    if tclass_get_request(m, link, tclass).is_some() {
        return Ok(false);
    }

    let copy = Rc::new(TClass {
        section: None,
        ..TClass::clone(tclass)
    });
    let existing = tclass_get(link, tclass);
    if let Some(existing) = &existing {
        // For the message below.
        copy.state.set(existing.state.get());
    }
    log_tclass_debug(&copy, link, "Requesting");

    let t = Rc::clone(&copy);
    let (is_new, _) = link_queue_request_full(
        m,
        link,
        RequestType::TcClass,
        RequestObject::TClass(Rc::clone(&copy)),
        move |m, req, link| tclass_process_request(m, req, link, &t),
        Some(&link.tc_messages),
        Some(Rc::new(tclass_handler)),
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

pub fn manager_rtnl_process_tclass(m: &mut Manager, message: &mut Message) -> Result<bool> {
    if message.is_error() {
        if let Err(e) = message.errno() {
            log_message_warning_errno!(
                message,
                e,
                "rtnl: failed to receive TClass message, ignoring"
            );
        }
        return Ok(false);
    }

    let message_type = message.message_type();
    if !matches!(message_type, RTM_NEWTCLASS | RTM_DELTCLASS) {
        log_warning!(
            "rtnl: received unexpected message type {message_type} when processing TClass, ignoring."
        );
        return Ok(false);
    }

    let ifindex = match message.traffic_control_get_ifindex() {
        Ok(ifindex) if ifindex > 0 => ifindex,
        Ok(ifindex) => {
            log_warning!("rtnl: received TClass message with invalid ifindex {ifindex}, ignoring.");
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
                "rtnl: received TClass for link '{ifindex}' we don't know about, ignoring."
            );
        }
        return Ok(false);
    };

    let mut received = TClass::new(None, NetworkConfigSource::Foreign);
    match message.traffic_control_get_handle() {
        Ok(handle) => received.classid = handle,
        Err(e) => {
            log_link_warning_errno!(
                link,
                e,
                "rtnl: received TClass message without handle, ignoring"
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
                "rtnl: received TClass message without parent, ignoring"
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
                "rtnl: received TClass message without kind, ignoring"
            );
            return Ok(false);
        }
    }

    let received = Rc::new(received);
    let known = tclass_get(&link, &received);
    let req = tclass_get_request(m, &link, &received);

    if message_type == RTM_DELTCLASS {
        match known {
            Some(tclass) => tclass_drop(m, &link, &tclass),
            None => log_tclass_debug(&received, &link, "Kernel removed unknown"),
        }
        return Ok(false);
    }

    let is_new = known.is_none();
    let tclass = known.unwrap_or_else(|| {
        link.tclasses_set.borrow_mut().insert(Rc::clone(&received));
        received
    });

    if let Some((req, requested)) = &req {
        // That is not in the notification.
        if req.waiting_reply() {
            tclass.source.set(requested.source.get());
        }
        requested.enter_configured();
    }
    tclass.enter_configured();
    log_tclass_debug(
        &tclass,
        &link,
        if is_new {
            "Remembering"
        } else {
            "Received remembered"
        },
    );
    Ok(true)
}

pub fn link_enumerate_tclass(m: &mut Manager, link: &Rc<Link>, parent: u32) -> Result {
    let rtnl = m.rtnl()?;
    let mut req =
        Message::new_traffic_control(&rtnl, RTM_GETTCLASS, link.ifindex, TC_H_UNSPEC, parent)?;
    manager_enumerate_internal(m, &rtnl, &mut req, manager_rtnl_process_tclass)
}

fn tclass_section_verify(tclass: &mut TClass) -> Result {
    match (&tclass.section, &mut tclass.kind) {
        (Some(section), Some(kind)) if !tclass.invalid => kind.vtable_mut().verify(section),
        _ => Err(Errno::EINVAL),
    }
}

pub fn network_drop_invalid_tclass(network: &mut Network) {
    network
        .tclasses_by_section
        .retain(|_, tclass| Rc::get_mut(tclass).is_some_and(|t| tclass_section_verify(t).is_ok()));
}

pub fn config_parse_tclass_parent<P: Parameters<TClassKind>>(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_tclass::<P>(c, network, |tclass| {
        match c.rvalue {
            "root" => tclass.parent = TC_H_ROOT,
            rvalue => match parse_handle(rvalue) {
                Ok(parent) => tclass.parent = parent,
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

pub fn config_parse_tclass_classid<P: Parameters<TClassKind>>(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_tclass::<P>(c, network, |tclass| {
        parse_setting(c, &mut tclass.classid, TC_H_UNSPEC, parse_handle)
    })
}
