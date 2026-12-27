//! Requests: what has to be configured waits here until everything it depends on is there.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{Hash, Hasher};

use sd_basic::string_table;
use sd_net_shared::netif_sriov::SrIov;
use sd_netlink::NetlinkSlot;

use crate::netdev::NetDev;
use crate::networkd_address::Address;
use crate::networkd_address_label::AddressLabel;
use crate::networkd_bridge_fdb::BridgeFdb;
use crate::networkd_bridge_mdb::BridgeMdb;
use crate::networkd_link::link_enter_failed;
use crate::networkd_neighbor::Neighbor;
use crate::networkd_nexthop::NextHop;
use crate::networkd_route::Route;
use crate::networkd_routing_policy_rule::RoutingPolicyRule;
use crate::prelude::*;
use crate::tc::qdisc::QDisc;
use crate::tc::tclass::TClass;

const REPLY_CALLBACK_COUNT_THRESHOLD: usize = 128;

string_table! {
    pub enum RequestType {
        ActivateLink = "activate link",
        Address = "address",
        AddressLabel = "address label",
        BridgeFdb = "bridge FDB",
        BridgeMdb = "bridge MDB",
        DhcpRelay = "DHCP relay agent",
        DhcpServer = "DHCP server",
        Dhcp4Client = "DHCPv4 client",
        Dhcp6Client = "DHCPv6 client",
        NDisc = "NDisc",
        Neighbor = "neighbor",
        NeighborProxy = "neighbor proxy",
        NetDevIndependent = "independent netdev",
        NetDevStacked = "stacked netdev",
        NextHop = "nexthop",
        Radv = "RADV",
        Route = "route",
        RoutingPolicyRule = "routing policy rule",
        SetLinkAddressGenerationMode = "IPv6LL address generation mode",
        SetLinkBond = "bond configurations",
        SetLinkBridge = "bridge configurations",
        SetLinkBridgeVlan = "bridge VLAN configurations (step 1)",
        DelLinkBridgeVlan = "bridge VLAN configurations (step 2)",
        SetLinkCan = "CAN interface configurations",
        SetLinkFlags = "link flags",
        SetLinkGroup = "interface group",
        SetLinkIpoib = "IPoIB configurations",
        SetLinkMac = "MAC address",
        SetLinkMaster = "master interface",
        SetLinkMtu = "MTU",
        SrIovVfMac = "SR-IOV VF MAC address",
        SrIovVfSpoofchk = "SR-IOV VF spoof check",
        SrIovVfRssQueryEn = "SR-IOV VF RSS query",
        SrIovVfTrust = "SR-IOV VF trust",
        SrIovVfLinkState = "SR-IOV VF link state",
        SrIovVfVlanList = "SR-IOV VF vlan list",
        TcClass = "TClass",
        TcQDisc = "QDisc",
        UpDown = "bring link up or down",
    }
}

/// How many requests of a kind are not finished. Clones count together.
#[derive(Clone, Default)]
pub struct Counter(Rc<Cell<u32>>);

impl Counter {
    pub fn get(&self) -> u32 {
        self.0.get()
    }

    pub fn increment(&self) {
        self.0.set(self.0.get() + 1);
    }

    pub fn decrement(&self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

/// What a request is about, C's `userdata`. Two requests of the same type (and usually for the same link) with equal objects are
/// the same request. The types compare like C's compare function that is passed with them. `None` is also for a userdata that C
/// passes without a compare function: the closure keeps it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum RequestObject {
    None,
    Address(Rc<Address>),
    AddressLabel(ByAddress<AddressLabel>),
    BridgeFdb(ByAddress<BridgeFdb>),
    BridgeMdb(ByAddress<BridgeMdb>),
    Neighbor(Rc<Neighbor>),
    NeighborProxy(IpAddr),
    NetDev(ByAddress<NetDev>),
    NextHop(Rc<NextHop>),
    QDisc(Rc<QDisc>),
    Route(Rc<Route>),
    RoutingPolicyRule(Rc<RoutingPolicyRule>),
    SrIov(ByVf),
    TClass(Rc<TClass>),
}

/// The same object, not an equal one. C's `trivial_hash_ops`.
pub struct ByAddress<T>(pub Rc<T>);

impl<T> Clone for ByAddress<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T> PartialEq for ByAddress<T> {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> Eq for ByAddress<T> {}

impl<T> Hash for ByAddress<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Rc::as_ptr(&self.0).hash(state);
    }
}

/// The settings of a virtual function, of which only the number is compared.
#[derive(Clone)]
pub struct ByVf(pub Rc<SrIov>);

impl PartialEq for ByVf {
    fn eq(&self, other: &Self) -> bool {
        self.0.vf == other.0.vf
    }
}

impl Eq for ByVf {}

impl Hash for ByVf {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.vf.hash(state);
    }
}

/// Checks whether everything the request depends on is there, and if so carries it out. Returns whether it did.
pub type ProcessFunc = Rc<dyn Fn(&mut Manager, &Rc<Request>) -> Result<bool>>;

/// Called with the kernel's reply, which may be an error, after the counter was decremented.
pub type RequestNetlinkHandler = Rc<dyn Fn(&mut Manager, &mut Message, &Rc<Request>) -> Result>;

pub struct Request {
    link: Option<Rc<Link>>,
    pub request_type: RequestType,
    pub object: RequestObject,
    process: ProcessFunc,
    counter: RefCell<Option<Counter>>,
    netlink_handler: Option<RequestNetlinkHandler>,
    netlink_slot: RefCell<Option<(EventNetlink<Manager>, NetlinkSlot)>>,
    waiting_reply: Cell<bool>,
    /// C's `userdata` where that is a number which is set after the request was queued.
    pub value: Cell<u32>,
}

impl Request {
    pub fn link(&self) -> Option<&Rc<Link>> {
        self.link.as_ref()
    }

    /// The kernel was asked, and has not replied yet.
    pub fn waiting_reply(&self) -> bool {
        self.waiting_reply.get()
    }

    /// Routes and the like may be requested by several links, and are the same nevertheless.
    fn ifindex(&self) -> Option<i32> {
        if matches!(
            self.request_type,
            RequestType::NextHop | RequestType::Route | RequestType::RoutingPolicyRule
        ) {
            return None;
        }
        self.link.as_ref().map(|l| l.ifindex)
    }

    /// The counter does not count this request anymore. Happens by itself when it is replied to, or dropped.
    pub fn count_down(&self) {
        if let Some(c) = self.counter.borrow_mut().take() {
            c.decrement();
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.count_down();
    }
}

impl PartialEq for Request {
    fn eq(&self, other: &Self) -> bool {
        self.request_type == other.request_type
            && self.ifindex() == other.ifindex()
            && self.object == other.object
    }
}

impl Eq for Request {}

impl Hash for Request {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.request_type.hash(state);
        self.ifindex().hash(state);
        self.object.hash(state);
    }
}

/// The requests in the order they were made, each only once.
#[derive(Default)]
pub struct RequestQueue {
    numbers: HashMap<Rc<Request>, u64>,
    ordered: BTreeMap<u64, Rc<Request>>,
    next: u64,
}

impl RequestQueue {
    fn get(&self, req: &Request) -> Option<Rc<Request>> {
        self.numbers.get_key_value(req).map(|(r, _)| Rc::clone(r))
    }

    /// The request of this type, for this link if the type is about one, with an equal object.
    pub fn find(
        &self,
        link: Option<&Rc<Link>>,
        request_type: RequestType,
        object: RequestObject,
    ) -> Option<Rc<Request>> {
        self.get(&Request {
            link: link.cloned(),
            request_type,
            object,
            process: Rc::new(|_, _| Ok(false)),
            counter: RefCell::new(None),
            netlink_handler: None,
            netlink_slot: RefCell::new(None),
            waiting_reply: Cell::new(false),
            value: Cell::new(0),
        })
    }

    fn insert(&mut self, req: Rc<Request>) {
        self.numbers.insert(Rc::clone(&req), self.next);
        self.ordered.insert(self.next, req);
        self.next += 1;
    }

    /// Returns whether it was there.
    fn remove(&mut self, req: &Rc<Request>) -> bool {
        match self.numbers.get_key_value(req) {
            Some((r, n)) if Rc::ptr_eq(r, req) => {
                let n = *n;
                self.numbers.remove(req);
                self.ordered.remove(&n);
                true
            }
            _ => false,
        }
    }

    /// In order. A copy, so that requests can be made and detached meanwhile.
    pub fn list(&self) -> Vec<Rc<Request>> {
        self.ordered.values().cloned().collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Rc<Request>> {
        self.ordered.values()
    }
}

/// Takes the request out of the queue, and does not care for the reply anymore if it was sent already. Does nothing if that has
/// happened before.
pub fn request_detach(m: &mut Manager, req: &Rc<Request>) {
    if !m.request_queue.remove(req) {
        return;
    }
    if let Some((nl, slot)) = req.netlink_slot.borrow_mut().take() {
        nl.disconnect(slot);
    }
}

/// `request_new()`: returns whether it was queued, or the request that was there already.
fn request_new(
    m: &mut Manager,
    link: Option<&Rc<Link>>,
    request_type: RequestType,
    object: RequestObject,
    process: ProcessFunc,
    counter: Option<&Counter>,
    netlink_handler: Option<RequestNetlinkHandler>,
) -> Result<(bool, Rc<Request>)> {
    if m.state.get() == ManagerState::Stopped {
        return Err(Errno::EBUSY);
    }
    let req = Request {
        link: link.cloned(),
        request_type,
        object,
        process,
        counter: RefCell::new(None),
        netlink_handler,
        netlink_slot: RefCell::new(None),
        waiting_reply: Cell::new(false),
        value: Cell::new(0),
    };
    if let Some(existing) = m.request_queue.get(&req) {
        return Ok((false, existing));
    }
    if let Some(c) = counter {
        c.increment();
        *req.counter.borrow_mut() = Some(c.clone());
    }
    let req = Rc::new(req);
    m.request_queue.insert(Rc::clone(&req));
    m.request_queued = true;
    Ok((true, req))
}

/// `netdev_queue_request()`: returns whether it is new.
pub fn netdev_queue_request(
    m: &mut Manager,
    netdev: &Rc<NetDev>,
    process: fn(&mut Manager, &Rc<Request>, &Rc<NetDev>) -> Result<bool>,
) -> Result<bool> {
    let n = Rc::clone(netdev);
    let object = RequestObject::NetDev(ByAddress(Rc::clone(netdev)));
    let process: ProcessFunc = Rc::new(move |m, req| process(m, req, &n));
    Ok(request_new(
        m,
        None,
        RequestType::NetDevIndependent,
        object,
        process,
        None,
        None,
    )?
    .0)
}

/// Queues a request for a link. `process` gets the request, whose [`Request::object`] is what is passed here. `netlink_handler` is
/// called with the reply to the message that `process` sent with [`request_call_netlink_async`]; not if the link failed or is gone.
/// Returns whether it was queued, or the request that was there already.
pub fn link_queue_request_full(
    m: &mut Manager,
    link: &Rc<Link>,
    request_type: RequestType,
    object: RequestObject,
    process: impl Fn(&mut Manager, &Rc<Request>, &Rc<Link>) -> Result<bool> + 'static,
    counter: Option<&Counter>,
    netlink_handler: Option<RequestNetlinkHandler>,
) -> Result<(bool, Rc<Request>)> {
    let process: ProcessFunc = Rc::new(move |m, req| match req.link.clone() {
        Some(link) => process(m, req, &link),
        None => Err(Errno::EINVAL),
    });
    request_new(
        m,
        Some(link),
        request_type,
        object,
        process,
        counter,
        netlink_handler,
    )
}

/// `link_queue_request()`: for what a link has only one of.
pub fn link_queue_request(
    m: &mut Manager,
    link: &Rc<Link>,
    request_type: RequestType,
    process: impl Fn(&mut Manager, &Rc<Request>, &Rc<Link>) -> Result<bool> + 'static,
) -> Result<bool> {
    Ok(link_queue_request_full(
        m,
        link,
        request_type,
        RequestObject::None,
        process,
        None,
        None,
    )?
    .0)
}

pub fn manager_queue_request_full(
    m: &mut Manager,
    request_type: RequestType,
    object: RequestObject,
    process: impl Fn(&mut Manager, &Rc<Request>) -> Result<bool> + 'static,
    counter: Option<&Counter>,
    netlink_handler: Option<RequestNetlinkHandler>,
) -> Result<(bool, Rc<Request>)> {
    request_new(
        m,
        None,
        request_type,
        object,
        Rc::new(process),
        counter,
        netlink_handler,
    )
}

/// Queues the request again, with another object.
pub fn link_requeue_request(
    m: &mut Manager,
    link: &Rc<Link>,
    req: &Rc<Request>,
    object: RequestObject,
) -> Result<(bool, Rc<Request>)> {
    let (process, handler) = (Rc::clone(&req.process), req.netlink_handler.clone());
    let counter = req.counter.borrow().clone();
    request_new(
        m,
        Some(link),
        req.request_type,
        object,
        process,
        counter.as_ref(),
        handler,
    )
}

fn reply_queue_is_long(nl: Option<&EventNetlink<Manager>>) -> bool {
    nl.is_some_and(|nl| nl.reply_callback_count() >= REPLY_CALLBACK_COUNT_THRESHOLD)
}

pub fn manager_process_requests(m: &mut Manager) -> Result {
    if !m.remove_request_queue.is_empty() {
        return Ok(());
    }
    m.request_queued = false;

    for req in m.request_queue.list() {
        if req.waiting_reply.get() {
            continue;
        }
        if [&m.rtnl, &m.genl, &m.nfnl]
            .into_iter()
            .any(|nl| reply_queue_is_long(nl.as_ref()))
        {
            break;
        }

        let process = Rc::clone(&req.process);
        match process(m, &req) {
            Err(_) => {
                request_detach(m, &req);
                if let Some(link) = &req.link {
                    link_enter_failed(m, link);
                    // That may have detached more requests.
                    break;
                }
            }
            // If a message was sent, the request stays until there is a reply.
            Ok(true) if !req.waiting_reply.get() => request_detach(m, &req),
            Ok(_) => {}
        }
        if m.request_queued {
            break;
        }
    }
    Ok(())
}

fn request_netlink_handler(m: &mut Manager, message: &mut Message, req: &Rc<Request>) -> Result {
    *req.netlink_slot.borrow_mut() = None;
    req.count_down();
    if req
        .link
        .as_ref()
        .is_some_and(|l| matches!(l.state.get(), LinkState::Failed | LinkState::Linger))
    {
        return Ok(());
    }
    match &req.netlink_handler {
        Some(handler) => handler(m, message, req),
        None => Ok(()),
    }
}

/// Sends the message. The request is done when there is a reply.
pub fn request_call_netlink_async(
    nl: &EventNetlink<Manager>,
    message: &mut Message,
    req: &Rc<Request>,
) -> Result {
    let r = Rc::clone(req);
    let slot = nl.call_async(
        message,
        Rc::new(move |m: &mut Manager, message| {
            let result = request_netlink_handler(m, message, &r);
            request_detach(m, &r);
            result
        }),
        0,
        "request_call_netlink_async",
    )?;
    *req.netlink_slot.borrow_mut() = Some((nl.clone(), slot));
    req.waiting_reply.set(true);
    Ok(())
}

/// A message that removes something. These are sent before any request is processed.
pub struct RemoveRequest {
    link: Option<Rc<Link>>,
    netlink: EventNetlink<Manager>,
    message: Message,
    netlink_handler: Rc<RemoveHandler>,
}

#[cfg(test)]
impl RemoveRequest {
    pub fn message(&mut self) -> &mut Message {
        self.message.rewind(&self.netlink).unwrap();
        &mut self.message
    }
}

type RemoveHandler = dyn Fn(&mut Manager, &mut Message) -> Result;

pub type RemoveRequestQueue = VecDeque<RemoveRequest>;

/// `link_remove_request_add()`, or `manager_remove_request_add()` without a link. The handler, which gets the reply, keeps what is
/// removed. Returns false, without calling it ever, if the manager is stopped.
pub fn remove_request_add(
    m: &mut Manager,
    link: Option<&Rc<Link>>,
    netlink: &EventNetlink<Manager>,
    message: Message,
    netlink_handler: impl Fn(&mut Manager, &mut Message) -> Result + 'static,
) -> bool {
    if m.state.get() == ManagerState::Stopped {
        return false;
    }
    m.remove_request_queue.push_back(RemoveRequest {
        link: link.cloned(),
        netlink: netlink.clone(),
        message,
        netlink_handler: Rc::new(netlink_handler),
    });
    true
}

pub fn manager_process_remove_requests(m: &mut Manager) -> Result {
    while let Some(req) = m.remove_request_queue.front() {
        if reply_queue_is_long(Some(&req.netlink)) {
            return Ok(());
        }
        let Some(mut req) = m.remove_request_queue.pop_front() else {
            break;
        };
        let r = req.netlink.call_async(
            &mut req.message,
            req.netlink_handler,
            0,
            "manager_process_remove_requests",
        );
        if let Err(e) = r {
            log_link_warning_errno!(req.link, e, "Failed to call netlink message");
            if let Some(link) = &req.link {
                link_enter_failed(m, link);
            }
        }
    }
    Ok(())
}
