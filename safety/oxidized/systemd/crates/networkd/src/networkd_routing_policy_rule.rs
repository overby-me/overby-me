//! [RoutingPolicyRule] sections: rules that decide which routing table is used.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::{
    config_parse_bool, config_parse_enum_with_default, config_parse_ifname,
    config_parse_in_addr_prefix, config_parse_ip_protocol, config_parse_uint8,
    config_parse_uint32_flag,
};
use sd_basic::in_addr_util::{InAddrPrefix, in_addr_is_null, in_addr_prefix_to_string};
use sd_basic::log::log_enabled;
use sd_basic::parse_util::{parse_ip_port_range, safe_atoi, safe_atou};
use sd_basic::string_util::{empty_to_na, strna};
use sd_basic::user_util::{UID_INVALID, UserCredsFlags, get_user_creds_uid, parse_uid_range};
use sd_netlink::linux::*;
use sd_netlink::netlink_types_rtnl::*;

use crate::networkd_link::{
    link_check_ready, link_enter_failed, link_is_ready_to_configure_by_name, link_set_state,
};
use crate::networkd_network::section_object;
use crate::networkd_queue::remove_request_add;
use crate::networkd_route_util::{
    manager_get_route_table_from_string, manager_get_route_table_to_string,
};
use crate::networkd_util::{
    AddressFamily, link_should_mark_config, network_config_state_to_string,
    routing_policy_rule_address_family_from_string,
};
use crate::prelude::*;

/// The kernel itself has a rule with 32766.
const PRIORITY_MAX: u32 = 32765;

const FR_ACT_NAMES: [(u8, &str); 6] = [
    (FR_ACT_TO_TBL, "table"),
    (FR_ACT_GOTO, "goto"),
    (FR_ACT_NOP, "nop"),
    (FR_ACT_BLACKHOLE, "blackhole"),
    (FR_ACT_UNREACHABLE, "unreachable"),
    (FR_ACT_PROHIBIT, "prohibit"),
];

/// A range of UIDs or ports, both ends included. `struct fib_rule_uid_range` and `struct fib_rule_port_range`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Range<T> {
    pub start: T,
    pub end: T,
}

/// Rules are equal, as members of sets, if they are the same to the kernel.
#[derive(Clone)]
pub struct RoutingPolicyRule {
    /// Only of those that belong to a .network file.
    pub section: Option<ConfigSection>,
    /// Something in the section could not be parsed.
    pub invalid: bool,
    pub source: Cell<NetworkConfigSource>,
    pub state: Cell<NetworkConfigState>,

    /// What Family= says.
    pub address_family: AddressFamily,
    /// From that, From= and To=. `AF_UNSPEC` if it is for both.
    pub family: i32,
    pub tos: u8,
    /// `FR_ACT_*`
    pub action: u8,
    /// `FIB_RULE_*`
    pub flags: Cell<u32>,

    pub to: Option<InAddrPrefix>,
    pub from: Option<InAddrPrefix>,
    pub iif: Option<String>,
    pub priority_goto: Cell<u32>,
    pub priority_set: bool,
    pub priority: u32,
    pub fwmark: u32,
    /// Only of IPv4.
    pub realms: u32,
    pub tunnel_id: u64,
    /// Negative if not set, like the next one.
    pub suppress_ifgroup: i32,
    pub suppress_prefixlen: i32,
    pub table: u32,
    pub fwmask: u32,
    pub oif: Option<String>,
    pub l3mdev: bool,
    /// Both ends are UID_INVALID if not set.
    pub uid_range: Range<u32>,
    pub protocol: u8,
    pub ipproto: u8,
    pub sport: Range<u16>,
    pub dport: Range<u16>,
}

crate::networkd_util::impl_config_object!(RoutingPolicyRule);

/// `routing_policy_rule_new()`
impl Default for RoutingPolicyRule {
    fn default() -> Self {
        Self {
            section: None,
            invalid: false,
            source: Cell::new(NetworkConfigSource::Foreign),
            state: Cell::default(),
            address_family: AddressFamily::NO,
            family: AF_UNSPEC,
            tos: 0,
            action: FR_ACT_TO_TBL,
            flags: Cell::new(0),
            to: None,
            from: None,
            iif: None,
            priority_goto: Cell::new(0),
            priority_set: false,
            priority: 0,
            fwmark: 0,
            realms: 0,
            tunnel_id: 0,
            suppress_ifgroup: -1,
            suppress_prefixlen: -1,
            table: RT_TABLE_MAIN,
            fwmask: 0,
            oif: None,
            l3mdev: false,
            uid_range: Range {
                start: UID_INVALID,
                end: UID_INVALID,
            },
            protocol: RTPROT_UNSPEC,
            ipproto: 0,
            sport: Range::default(),
            dport: Range::default(),
        }
    }
}

fn prefixlen(p: Option<InAddrPrefix>) -> u8 {
    p.map_or(0, |p| p.prefixlen)
}

/// A null address is the same as none.
fn address(p: Option<InAddrPrefix>) -> Option<IpAddr> {
    p.map(|p| p.address).filter(|a| !in_addr_is_null(*a))
}

/// `routing_policy_rule_compare_func()`
impl PartialEq for RoutingPolicyRule {
    fn eq(&self, other: &Self) -> bool {
        self.family == other.family
            && self.priority == other.priority
            && rule_equal_except_key(self, other)
    }
}

impl Eq for RoutingPolicyRule {}

/// See rule_exists() in net/core/fib_rules.c of the kernel, fib4_rule_compare() and fib6_rule_compare().
impl Hash for RoutingPolicyRule {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.family, self.action, self.table, self.priority).hash(state);
        (&self.iif, &self.oif, self.fwmark, self.fwmask).hash(state);
        (
            self.suppress_ifgroup,
            self.suppress_prefixlen,
            self.tunnel_id,
            self.l3mdev,
        )
            .hash(state);
        (
            self.uid_range,
            self.ipproto,
            self.protocol,
            self.sport,
            self.dport,
        )
            .hash(state);
        (
            prefixlen(self.from),
            prefixlen(self.to),
            self.tos,
            self.realms,
        )
            .hash(state);
        if self.family != AF_UNSPEC {
            (address(self.from), address(self.to)).hash(state);
        }
    }
}

/// `routing_policy_rule_compare_func_full()` without family and priority.
fn rule_equal_except_key(a: &RoutingPolicyRule, b: &RoutingPolicyRule) -> bool {
    a.action == b.action
        && a.table == b.table
        && a.iif == b.iif
        && a.oif == b.oif
        && a.fwmark == b.fwmark
        && a.suppress_ifgroup == b.suppress_ifgroup
        && a.suppress_prefixlen == b.suppress_prefixlen
        && a.fwmask == b.fwmask
        && a.tunnel_id == b.tunnel_id
        && a.l3mdev == b.l3mdev
        && a.uid_range == b.uid_range
        && a.ipproto == b.ipproto
        && a.protocol == b.protocol
        && a.sport == b.sport
        && a.dport == b.dport
        && prefixlen(a.from) == prefixlen(b.from)
        && prefixlen(a.to) == prefixlen(b.to)
        && a.tos == b.tos
        && a.realms == b.realms
        && (a.family != b.family
            || a.family == AF_UNSPEC
            || (address(a.from) == address(b.from) && address(a.to) == address(b.to)))
}

pub fn fr_act_type_to_string(action: i32) -> Option<&'static str> {
    FR_ACT_NAMES
        .iter()
        .find(|(a, _)| i32::from(*a) == action)
        .map(|(_, name)| *name)
}

fn fr_act_type_from_string(s: &str) -> Option<u8> {
    FR_ACT_NAMES
        .iter()
        .find(|(_, name)| *name == s)
        .map(|(a, _)| *a)
}

impl RoutingPolicyRule {
    fn new_static(section: ConfigSection) -> Self {
        Self {
            section: Some(section),
            source: Cell::new(NetworkConfigSource::Static),
            protocol: RTPROT_STATIC,
            ..Self::default()
        }
    }

    /// The families that a rule of a .network file is for.
    fn families(&self) -> &[i32] {
        match self.family {
            AF_UNSPEC => &[AF_INET, AF_INET6],
            _ => std::slice::from_ref(&self.family),
        }
    }
}

/// Whether they are the same for this family and this priority, which the rules of .network files may leave open.
fn routing_policy_rule_equal(
    a: &RoutingPolicyRule,
    b: &RoutingPolicyRule,
    family: i32,
    priority: u32,
) -> bool {
    let fits = |r: &RoutingPolicyRule| {
        (r.family == AF_UNSPEC || r.family == family) && (!r.priority_set || r.priority == priority)
    };
    fits(a) && fits(b) && rule_equal_except_key(a, b)
}

fn routing_policy_rule_can_update(
    existing: &RoutingPolicyRule,
    requesting: &RoutingPolicyRule,
) -> bool {
    if !routing_policy_rule_equal(existing, requesting, existing.family, existing.priority) {
        return false;
    }
    // Neither these flags nor the target can be changed.
    if (existing.flags.get() ^ requesting.flags.get()) & (FIB_RULE_PERMANENT | FIB_RULE_INVERT) != 0
    {
        return false;
    }
    existing.action != FR_ACT_GOTO || existing.priority_goto == requesting.priority_goto
}

fn routing_policy_rule_get(
    m: &Manager,
    in_: &RoutingPolicyRule,
    family: i32,
) -> Option<Rc<RoutingPolicyRule>> {
    if in_.priority_set && in_.family != AF_UNSPEC {
        return m.rules.get(in_).cloned();
    }
    m.rules
        .iter()
        .find(|rule| routing_policy_rule_equal(in_, rule, family, rule.priority))
        .cloned()
}

/// The request for this rule, and the rule that is in there.
fn routing_policy_rule_get_request(
    m: &Manager,
    in_: &RoutingPolicyRule,
    family: i32,
) -> Option<(Rc<Request>, Rc<RoutingPolicyRule>)> {
    let with_rule = |req: &Rc<Request>| match &req.object {
        RequestObject::RoutingPolicyRule(rule) => Some((Rc::clone(req), Rc::clone(rule))),
        _ => None,
    };
    if in_.priority_set && in_.family != AF_UNSPEC {
        let key = RequestObject::RoutingPolicyRule(Rc::new(in_.clone()));
        return with_rule(
            &m.request_queue
                .find(None, RequestType::RoutingPolicyRule, key)?,
        );
    }
    m.request_queue
        .iter()
        .filter_map(with_rule)
        .find(|(_, rule)| routing_policy_rule_equal(in_, rule, family, rule.priority))
}

/// Whether the manager remembers this very object, `rule->manager` in C.
fn rule_is_attached(m: &Manager, rule: &RoutingPolicyRule) -> bool {
    m.rules.get(rule).is_some_and(|r| std::ptr::eq(&**r, rule))
}

/// Chooses the highest one that nobody has if there is none.
fn routing_policy_rule_acquire_priority(m: &Manager, rule: &mut RoutingPolicyRule) {
    if rule.priority_set {
        return;
    }
    let mut priorities = HashSet::new();
    let mut add = |r: &RoutingPolicyRule| {
        if (1..=PRIORITY_MAX).contains(&r.priority) {
            priorities.insert(r.priority);
        }
    };

    m.rules
        .iter()
        .filter(|r| r.family == rule.family)
        .for_each(|r| add(r));
    for req in m.request_queue.iter() {
        if let RequestObject::RoutingPolicyRule(r) = &req.object
            && r.family == rule.family
        {
            add(r);
        }
    }
    let configured = m
        .networks
        .values()
        .flat_map(|n| n.rules_by_section.values());
    configured
        .filter(|r| r.priority_set && r.families().contains(&rule.family))
        .for_each(|r| add(r));

    // It must be smaller than that of the target.
    let max = if rule.action == FR_ACT_GOTO {
        rule.priority_goto.get().saturating_sub(1)
    } else {
        PRIORITY_MAX
    };
    rule.priority = (1..=max)
        .rev()
        .find(|p| !priorities.contains(p))
        .unwrap_or(0);
    rule.priority_set = true;
}

fn log_routing_policy_rule_debug(
    rule: &RoutingPolicyRule,
    str: &str,
    link: Option<&Rc<Link>>,
    m: &Manager,
) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    let state = network_config_state_to_string(rule.state.get());
    let null = if rule.family == AF_INET {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    let prefix = |p| in_addr_prefix_to_string(address(p).unwrap_or(null), prefixlen(p).into());
    log_link_debug!(
        link,
        "{str} {} routing policy rule ({}): priority: {}, {} -> {}, iif: {}, oif: {}, table: {}",
        rule.source.get(),
        empty_to_na(Some(&state)),
        rule.priority,
        prefix(rule.from),
        prefix(rule.to),
        strna(rule.iif.as_deref()),
        strna(rule.oif.as_deref()),
        manager_get_route_table_to_string(m, rule.table, true)
    );
}

fn routing_policy_rule_forget(m: &mut Manager, rule: &RoutingPolicyRule, msg: &str) {
    if let Some((_, requested)) = routing_policy_rule_get_request(m, rule, rule.family) {
        requested.enter_removed();
    }
    let Some(rule) = routing_policy_rule_get(m, rule, rule.family) else {
        return;
    };
    rule.enter_removed();
    log_routing_policy_rule_debug(&rule, msg, None, m);
    m.rules.swap_remove(&rule);
}

fn routing_policy_rule_set_netlink_message(
    rule: &RoutingPolicyRule,
    message: &mut Message,
) -> Result {
    if let Some(from) = rule.from.filter(|p| p.prefixlen > 0) {
        message.append_in_addr(FRA_SRC, from.address)?;
        message.routing_policy_rule_set_src_prefixlen(from.prefixlen)?;
    }
    if let Some(to) = rule.to.filter(|p| p.prefixlen > 0) {
        message.append_in_addr(FRA_DST, to.address)?;
        message.routing_policy_rule_set_dst_prefixlen(to.prefixlen)?;
    }
    message.append_u32(FRA_PRIORITY, rule.priority)?;
    if rule.tos > 0 {
        message.routing_policy_rule_set_tos(rule.tos)?;
    }
    match u8::try_from(rule.table) {
        Ok(table) => message.routing_policy_rule_set_table(table)?,
        Err(_) => {
            message.routing_policy_rule_set_table(RT_TABLE_UNSPEC as u8)?;
            message.append_u32(FRA_TABLE, rule.table)?;
        }
    }
    if rule.fwmark > 0 || rule.fwmask > 0 {
        message.append_u32(FRA_FWMARK, rule.fwmark)?;
        message.append_u32(FRA_FWMASK, rule.fwmask)?;
    }
    if let Some(iif) = &rule.iif {
        message.append_string(FRA_IIFNAME, iif)?;
    }
    if let Some(oif) = &rule.oif {
        message.append_string(FRA_OIFNAME, oif)?;
    }
    message.append_u8(FRA_IP_PROTO, rule.ipproto)?;
    message.append_u8(FRA_PROTOCOL, rule.protocol)?;
    for (attr, range) in [(FRA_SPORT_RANGE, rule.sport), (FRA_DPORT_RANGE, rule.dport)] {
        if range != Range::default() {
            message.append_data(
                attr,
                [range.start, range.end]
                    .map(u16::to_ne_bytes)
                    .as_flattened(),
            )?;
        }
    }
    let Range { start, end } = rule.uid_range;
    if start != UID_INVALID && end != UID_INVALID {
        message.append_data(
            FRA_UID_RANGE,
            [start, end].map(u32::to_ne_bytes).as_flattened(),
        )?;
    }
    message.routing_policy_rule_set_flags(rule.flags.get())?;
    if rule.l3mdev {
        message.append_u8(FRA_L3MDEV, 1)?;
    }
    if let Ok(suppress_prefixlen) = u32::try_from(rule.suppress_prefixlen) {
        message.append_u32(FRA_SUPPRESS_PREFIXLEN, suppress_prefixlen)?;
    }
    if let Ok(suppress_ifgroup) = u32::try_from(rule.suppress_ifgroup) {
        message.append_u32(FRA_SUPPRESS_IFGROUP, suppress_ifgroup)?;
    }
    message.routing_policy_rule_set_action(rule.action)?;
    if rule.action == FR_ACT_GOTO {
        message.append_u32(FRA_GOTO, rule.priority_goto.get())?;
    }
    if rule.realms > 0 {
        message.append_u32(FRA_FLOW, rule.realms)?;
    }
    if rule.tunnel_id > 0 {
        message.append_u64(FRA_TUN_ID, rule.tunnel_id.to_be())?;
    }
    Ok(())
}

fn routing_policy_rule_remove_handler(
    m: &mut Manager,
    message: &Message,
    rule: &RoutingPolicyRule,
) {
    if let Err(e) = message.errno() {
        let gone = e == Errno::ENOENT || !rule_is_attached(m, rule);
        let level = if gone { LOG_DEBUG } else { LOG_WARNING };
        log_link_message_full_errno!(
            None::<&Link>,
            message,
            level,
            e,
            "Could not drop routing policy rule, ignoring"
        );

        // If it cannot be removed, assume that it is already.
        routing_policy_rule_forget(m, rule, "Forgetting");
    }
}

fn routing_policy_rule_remove(m: &mut Manager, rule: &Rc<RoutingPolicyRule>) -> Result {
    let rule = routing_policy_rule_get(m, rule, rule.family).unwrap_or_else(|| Rc::clone(rule));

    // The kernel would refuse it.
    if rule.flags.get() & FIB_RULE_PERMANENT != 0 {
        return Ok(());
    }

    log_routing_policy_rule_debug(&rule, "Removing", None, m);

    let rtnl = m.rtnl()?;
    let mut message = Message::new_routing_policy_rule(&rtnl, RTM_DELRULE, rule.family)
        .map_err(|e| log_warning_errno!(e, "Could not allocate netlink message"))?;
    routing_policy_rule_set_netlink_message(&rule, &mut message)
        .map_err(|e| log_warning_errno!(e, "Could not create netlink message"))?;

    let r = Rc::clone(&rule);
    remove_request_add(m, None, &rtnl, message, move |m, message| {
        routing_policy_rule_remove_handler(m, message, &r);
        Ok(())
    });
    rule.enter_removing();
    Ok(())
}

fn routing_policy_rule_configure(
    m: &Manager,
    rule: &RoutingPolicyRule,
    link: &Rc<Link>,
    req: &Rc<Request>,
) -> Result {
    log_routing_policy_rule_debug(rule, "Configuring", Some(link), m);

    let rtnl = m.rtnl()?;
    let mut message = Message::new_routing_policy_rule(&rtnl, RTM_NEWRULE, rule.family)?;
    routing_policy_rule_set_netlink_message(rule, &mut message)?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn manager_unmark_routing_policy_rule(m: &Manager, rule: &RoutingPolicyRule, family: i32) {
    if let Some(existing) = routing_policy_rule_get(m, rule, family)
        && routing_policy_rule_can_update(&existing, rule)
    {
        existing.unmark();
    }
}

pub fn link_drop_routing_policy_rules(
    m: &mut Manager,
    link: &Rc<Link>,
    only_static: bool,
) -> Result {
    for rule in &m.rules {
        if rule.protocol != RTPROT_KERNEL
            && rule.exists()
            && link_should_mark_config(link, only_static, rule.source.get(), rule.protocol)
        {
            rule.mark();
        }
    }

    // Keep what other interfaces ask for, too.
    for other in m.links_by_index.values() {
        if only_static && Rc::ptr_eq(other, link) {
            continue;
        }
        if !matches!(
            other.state.get(),
            LinkState::Configuring | LinkState::Configured
        ) {
            continue;
        }
        let Some(network) = other.network() else {
            continue;
        };
        for rule in network.rules_by_section.values() {
            for family in rule.families() {
                manager_unmark_routing_policy_rule(m, rule, *family);
            }
        }
    }

    let mut r = Ok(());
    for rule in m.rules() {
        if rule.is_marked() {
            r = r.and(routing_policy_rule_remove(m, &rule));
        }
    }
    r
}

pub fn link_drop_unmanaged_routing_policy_rules(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_drop_routing_policy_rules(m, link, false)
}

pub fn link_drop_static_routing_policy_rules(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_drop_routing_policy_rules(m, link, true)
}

fn routing_policy_rule_is_ready_to_configure(
    m: &Manager,
    rule: &RoutingPolicyRule,
    link: &Link,
) -> bool {
    // Rules do not depend on the interface, which is why its other states do not matter.
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return false;
    }
    // Rules can be made for interfaces that do not exist, but have no effect, and ip(8) shows them as detached.
    let ready = |name: &Option<String>| {
        name.as_deref()
            .is_none_or(|name| link_is_ready_to_configure_by_name(m, name, true))
    };
    ready(&rule.iif) && ready(&rule.oif)
}

fn routing_policy_rule_process_request(
    m: &Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    rule: &RoutingPolicyRule,
) -> Result<bool> {
    if !routing_policy_rule_is_ready_to_configure(m, rule, link) {
        return Ok(false);
    }
    routing_policy_rule_configure(m, rule, link, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure routing policy rule"))?;

    rule.enter_configuring();
    if let Some(existing) = routing_policy_rule_get(m, rule, rule.family) {
        existing.enter_configuring();
    }
    Ok(true)
}

fn static_routing_policy_rule_configure_handler(
    m: &mut Manager,
    message: &Message,
    link: &Rc<Link>,
    rule: &RoutingPolicyRule,
) -> Result {
    match message.errno() {
        Ok(()) => {}
        Err(Errno::EEXIST) => {
            if let Some(existing) = routing_policy_rule_get(m, rule, rule.family) {
                existing.source.set(rule.source.get());
                existing.enter_configured();
            }
        }
        Err(e) => {
            log_link_message_warning_errno!(link, message, e, "Could not add routing policy rule");
            link_enter_failed(m, link);
            return Ok(());
        }
    }
    if link.static_routing_policy_rule_messages.get() == 0 {
        log_link_debug!(link, "Routing policy rule configured.");
        link.static_routing_policy_rules_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

fn link_request_routing_policy_rule(
    m: &mut Manager,
    link: &Rc<Link>,
    rule: &RoutingPolicyRule,
    family: i32,
) -> Result {
    if routing_policy_rule_get_request(m, rule, family).is_some() {
        return Ok(());
    }

    let mut tmp = RoutingPolicyRule {
        section: None,
        family,
        ..rule.clone()
    };
    let existing = routing_policy_rule_get(m, &tmp, family);
    match &existing {
        None => routing_policy_rule_acquire_priority(m, &mut tmp),
        Some(existing) => {
            if !tmp.priority_set {
                tmp.priority_set = true;
                tmp.priority = existing.priority;
            }
            // For the message below.
            tmp.state.set(existing.state.get());
        }
    }
    log_routing_policy_rule_debug(&tmp, "Requesting", Some(link), m);

    let tmp = Rc::new(tmp);
    let (r, h) = (Rc::clone(&tmp), Rc::clone(&tmp));
    let (queued, _) = link_queue_request_full(
        m,
        link,
        RequestType::RoutingPolicyRule,
        RequestObject::RoutingPolicyRule(Rc::clone(&tmp)),
        move |m, req, link| routing_policy_rule_process_request(m, req, link, &r),
        Some(&link.static_routing_policy_rule_messages),
        Some(Rc::new(move |m, message, req| match req.link() {
            Some(link) => static_routing_policy_rule_configure_handler(m, message, link, &h),
            None => Err(Errno::EINVAL),
        })),
    )?;
    if queued {
        tmp.enter_requesting();
        if let Some(existing) = existing {
            existing.enter_requesting();
        }
    }
    Ok(())
}

pub fn link_request_static_routing_policy_rules(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    link.static_routing_policy_rules_configured.set(false);

    for rule in network.rules_by_section.values() {
        for family in rule.families() {
            link_request_routing_policy_rule(m, link, rule, *family).map_err(|e| {
                log_link_warning_errno!(link, e, "Could not request routing policy rule")
            })?;
        }
    }

    if link.static_routing_policy_rule_messages.get() == 0 {
        link.static_routing_policy_rules_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Requesting routing policy rules.");
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

/// The value, or `default` if the message does not have it. `None` if it is no use.
fn read_or<T>(what: &str, value: Result<T>, default: T) -> Option<T> {
    match value {
        Ok(value) => Some(value),
        Err(Errno::ENODATA) => Some(default),
        Err(e) => {
            log_warning_errno!(e, "rtnl: could not get {what}, ignoring");
            None
        }
    }
}

fn read_prefix(
    what: &str,
    which: &str,
    address: Result<IpAddr>,
    prefixlen: Result<u8>,
) -> Option<Option<InAddrPrefix>> {
    let Some(address) = read_or(what, address.map(Some), None)? else {
        return Some(None);
    };
    match prefixlen {
        Ok(prefixlen) => Some(Some(InAddrPrefix::new(address, prefixlen))),
        Err(e) => {
            log_warning_errno!(
                e,
                "rtnl: received rule message without valid {which} prefix length, ignoring"
            );
            None
        }
    }
}

fn read_port_range(what: &str, bytes: Result<[u8; 4]>) -> Option<Range<u16>> {
    let range = bytes.map(|[a, b, c, d]| Range {
        start: u16::from_ne_bytes([a, b]),
        end: u16::from_ne_bytes([c, d]),
    });
    read_or(what, range, Range::default())
}

/// All that rules are compared by. `None` if the message is no use.
fn rule_from_message(message: &Message) -> Option<RoutingPolicyRule> {
    let family = match message.rtnl_get_family() {
        Ok(family @ (AF_INET | AF_INET6)) => family,
        Ok(family) => {
            log_debug!("rtnl: received rule message with invalid family {family}, ignoring.");
            return None;
        }
        Err(e) => {
            log_warning_errno!(e, "rtnl: could not get rule family, ignoring");
            return None;
        }
    };
    let mut rule = RoutingPolicyRule {
        family,
        ..RoutingPolicyRule::default()
    };

    rule.from = read_prefix(
        "FRA_SRC attribute",
        "source",
        message.read_in_addr(FRA_SRC, family),
        message.routing_policy_rule_get_src_prefixlen(),
    )?;
    rule.to = read_prefix(
        "FRA_DST attribute",
        "destination",
        message.read_in_addr(FRA_DST, family),
        message.routing_policy_rule_get_dst_prefixlen(),
    )?;
    rule.fwmark = read_or("FRA_FWMARK attribute", message.read_u32(FRA_FWMARK), 0)?;
    rule.fwmask = read_or("FRA_FWMASK attribute", message.read_u32(FRA_FWMASK), 0)?;
    // If it is 0, the kernel does not send it.
    rule.priority = read_or("FRA_PRIORITY attribute", message.read_u32(FRA_PRIORITY), 0)?;
    rule.priority_set = true;
    rule.table = read_or(
        "FRA_TABLE attribute",
        message.read_u32(FRA_TABLE),
        rule.table,
    )?;
    rule.tos = read_or("FIB rule TOS", message.routing_policy_rule_get_tos(), 0)?;
    rule.action = read_or(
        "FIB rule action",
        message.routing_policy_rule_get_action(),
        rule.action,
    )?;
    rule.iif = read_or(
        "FRA_IIFNAME attribute",
        message.read_string(FRA_IIFNAME).map(Some),
        None,
    )?;
    rule.oif = read_or(
        "FRA_OIFNAME attribute",
        message.read_string(FRA_OIFNAME).map(Some),
        None,
    )?;
    rule.ipproto = read_or("FRA_IP_PROTO attribute", message.read_u8(FRA_IP_PROTO), 0)?;
    rule.l3mdev = read_or("FRA_L3MDEV attribute", message.read_u8(FRA_L3MDEV), 0)? != 0;
    rule.sport = read_port_range("FRA_SPORT_RANGE attribute", message.read(FRA_SPORT_RANGE))?;
    rule.dport = read_port_range("FRA_DPORT_RANGE attribute", message.read(FRA_DPORT_RANGE))?;
    let uid_range = message.read::<8>(FRA_UID_RANGE).map(|b| {
        let [start, end] = [0, 4].map(|at| u32::from_ne_bytes(std::array::from_fn(|i| b[at + i])));
        Range { start, end }
    });
    rule.uid_range = read_or("FRA_UID_RANGE attribute", uid_range, rule.uid_range)?;
    let suppress_prefixlen = message.read_u32(FRA_SUPPRESS_PREFIXLEN).map(|v| v as i32);
    rule.suppress_prefixlen = read_or("FRA_SUPPRESS_PREFIXLEN attribute", suppress_prefixlen, -1)?;
    let suppress_ifgroup = message.read_u32(FRA_SUPPRESS_IFGROUP).map(|v| v as i32);
    rule.suppress_ifgroup = read_or("FRA_SUPPRESS_IFGROUP attribute", suppress_ifgroup, -1)?;
    rule.tunnel_id = read_or(
        "FRA_TUN_ID attribute",
        message.read_u64(FRA_TUN_ID).map(u64::from_be),
        0,
    )?;
    rule.realms = read_or("FRA_FLOW attribute", message.read_u32(FRA_FLOW), 0)?;
    // The kernel always sends it, and without it the rule could not be recognized.
    rule.protocol = message
        .read_u8(FRA_PROTOCOL)
        .inspect_err(|e| {
            log_warning_errno!(*e, "rtnl: could not get FRA_PROTOCOL attribute, ignoring");
        })
        .ok()?;
    Some(rule)
}

pub fn manager_rtnl_process_rule(m: &mut Manager, message: &mut Message) -> Result<bool> {
    if message.is_error() {
        if let Err(e) = message.errno() {
            log_message_warning_errno!(
                message,
                e,
                "rtnl: failed to receive rule message, ignoring"
            );
        }
        return Ok(false);
    }

    let message_type = message.message_type();
    if !matches!(message_type, RTM_NEWRULE | RTM_DELRULE) {
        log_warning!(
            "rtnl: received unexpected message type {message_type} when processing rule, ignoring."
        );
        return Ok(false);
    }

    let Some(tmp) = rule_from_message(message) else {
        return Ok(false);
    };
    let known = routing_policy_rule_get(m, &tmp, tmp.family);

    if message_type == RTM_DELRULE {
        match known {
            Some(rule) => routing_policy_rule_forget(m, &rule, "Forgetting removed"),
            None => log_routing_policy_rule_debug(&tmp, "Kernel removed unknown", None, m),
        }
        return Ok(false);
    }

    let request = routing_policy_rule_get_request(m, &tmp, tmp.family);
    let is_new = known.is_none();
    let rule = match known {
        Some(rule) => rule,
        None => {
            if request.is_none() && !m.manage_foreign_rules {
                tmp.enter_configured();
                log_routing_policy_rule_debug(&tmp, "Ignoring received", None, m);
                return Ok(false);
            }
            let rule = Rc::new(tmp);
            m.rules.insert(Rc::clone(&rule));
            rule
        }
    };

    // What the kernel does not tell.
    if let Some((req, r)) = &request
        && req.waiting_reply()
    {
        rule.source.set(r.source.get());
    }

    match message.routing_policy_rule_get_flags() {
        Ok(flags) => rule.flags.set(flags),
        Err(e) => {
            log_debug_errno!(
                e,
                "rtnl: received rule message without valid flag, ignoring"
            );
        }
    }
    match message.read_u32(FRA_GOTO) {
        Ok(priority_goto) => rule.priority_goto.set(priority_goto),
        Err(Errno::ENODATA) => {}
        Err(e) => {
            log_debug_errno!(e, "rtnl: could not get FRA_GOTO attribute, ignoring");
        }
    }

    rule.enter_configured();
    if let Some((_, r)) = &request {
        r.enter_configured();
    }
    log_routing_policy_rule_debug(
        &rule,
        if is_new {
            "Remembering"
        } else {
            "Received remembered"
        },
        None,
        m,
    );
    Ok(true)
}

/// `mark/mask`. Without a mask, all bits count if there are any.
fn parse_fwmark_fwmask(s: &str) -> Result<(u32, u32)> {
    match s.split_once('/') {
        Some((fwmark, fwmask)) => Ok((safe_atou(fwmark)?, safe_atou(fwmask)?)),
        None => safe_atou(s).map(|fwmark| (fwmark, if fwmark > 0 { u32::MAX } else { 0 })),
    }
}

fn config_parse_routing_policy_rule_priority(
    c: &ParseContext<'_>,
    rule: &mut RoutingPolicyRule,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        rule.priority = 0;
        rule.priority_set = false;
        return Ok(true);
    }
    let priority = match safe_atou(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse RPDB rule priority, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    rule.priority = priority;
    rule.priority_set = true;
    Ok(true)
}

fn config_parse_routing_policy_rule_goto(
    c: &ParseContext<'_>,
    rule: &mut RoutingPolicyRule,
) -> Result<bool> {
    match safe_atou(c.rvalue) {
        Ok(0) => {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid goto target priority, ignoring assignment."
            );
            Ok(false)
        }
        Ok(priority) => {
            rule.action = FR_ACT_GOTO;
            rule.priority_goto.set(priority);
            Ok(true)
        }
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}={}, ignoring assignment",
                c.lvalue,
                c.rvalue
            );
            Ok(false)
        }
    }
}

fn config_parse_routing_policy_rule_table(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    let table = manager_get_route_table_from_string(&network.route_table_numbers_by_name, c.rvalue);
    section(c, network, |c, rule| match table {
        Ok(table) => {
            rule.table = table;
            Ok(true)
        }
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Could not parse RPDB rule route table \"{}\", ignoring assignment",
                c.rvalue
            );
            Ok(false)
        }
    })
}

fn config_parse_routing_policy_rule_fwmark(
    c: &ParseContext<'_>,
    rule: &mut RoutingPolicyRule,
) -> Result<bool> {
    let (fwmark, fwmask) = match parse_fwmark_fwmask(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse RPDB rule firewall mark or mask, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    (rule.fwmark, rule.fwmask) = (fwmark, fwmask);
    Ok(true)
}

fn config_parse_routing_policy_rule_port_range(
    c: &ParseContext<'_>,
    p: &mut Range<u16>,
) -> Result<bool> {
    let (start, end) = match parse_ip_port_range(c.rvalue, false) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse routing policy rule port range '{}'",
                c.rvalue
            );
            return Ok(false);
        }
    };
    *p = Range { start, end };
    Ok(true)
}

fn config_parse_routing_policy_rule_uid_range(
    c: &ParseContext<'_>,
    rule: &mut RoutingPolicyRule,
) -> Result<bool> {
    let range = match get_user_creds_uid(c.rvalue, UserCredsFlags::empty()) {
        Ok((_, uid)) => Ok((uid, uid)),
        Err(_) => parse_uid_range(c.rvalue),
    };
    match range {
        Ok((start, end)) => {
            rule.uid_range = Range { start, end };
            Ok(true)
        }
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Invalid uid or uid range '{}', ignoring",
                c.rvalue
            );
            Ok(false)
        }
    }
}

/// `ltype` is the largest value.
fn config_parse_routing_policy_rule_suppress(c: &ParseContext<'_>, p: &mut i32) -> Result<bool> {
    if c.rvalue.is_empty() {
        *p = -1;
        return Ok(true);
    }
    match safe_atoi(c.rvalue) {
        Ok(val) if (0..=c.ltype).contains(&val) => {
            *p = val;
            Ok(true)
        }
        Ok(_) => {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid value specified to {}=, ignoring assignment: {}",
                c.lvalue,
                c.rvalue
            );
            Ok(false)
        }
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}={}, ignoring assignment",
                c.lvalue,
                c.rvalue
            );
            Ok(false)
        }
    }
}

fn config_parse_routing_policy_rule_action(
    c: &ParseContext<'_>,
    rule: &mut RoutingPolicyRule,
) -> Result<bool> {
    let Some(action) = fr_act_type_from_string(c.rvalue) else {
        conf_log_errno!(
            c,
            LOG_WARNING,
            Errno::EINVAL,
            "Could not parse FIB rule action \"{}\", ignoring assignment",
            c.rvalue
        );
        return Ok(false);
    };
    rule.action = action;
    Ok(true)
}

fn config_parse_routing_policy_rule_family(
    c: &ParseContext<'_>,
    rule: &mut RoutingPolicyRule,
) -> Result<bool> {
    let from_string = routing_policy_rule_address_family_from_string;
    config_parse_enum_with_default(c, &mut rule.address_family, from_string, AddressFamily::NO)
}

/// If something in the section cannot be parsed, all of it is ignored later.
fn section(
    c: &ParseContext<'_>,
    network: &mut Network,
    parse: impl FnOnce(&ParseContext<'_>, &mut RoutingPolicyRule) -> Result<bool>,
) -> Result<bool> {
    let rule = section_object(
        &mut network.rules_by_section,
        c,
        RoutingPolicyRule::new_static,
    )?;
    let r = parse(c, rule);
    rule.invalid |= r != Ok(true);
    r
}

sd_basic::config_items! {
    pub fn network_items(n: &mut Network) {
        "RoutingPolicyRule.TypeOfService": |c, n| section(c, n, |c, r| config_parse_uint8(c, &mut r.tos));
        "RoutingPolicyRule.Priority": |c, n| section(c, n, config_parse_routing_policy_rule_priority);
        "RoutingPolicyRule.GoTo": |c, n| section(c, n, config_parse_routing_policy_rule_goto);
        "RoutingPolicyRule.Table": config_parse_routing_policy_rule_table;
        "RoutingPolicyRule.FirewallMark": |c, n| section(c, n, config_parse_routing_policy_rule_fwmark);
        "RoutingPolicyRule.From": |c, n| section(c, n, |c, r| config_parse_in_addr_prefix(c, &mut r.from));
        "RoutingPolicyRule.To": |c, n| section(c, n, |c, r| config_parse_in_addr_prefix(c, &mut r.to));
        "RoutingPolicyRule.IncomingInterface": |c, n| section(c, n, |c, r| config_parse_ifname(c, &mut r.iif));
        "RoutingPolicyRule.OutgoingInterface": |c, n| section(c, n, |c, r| config_parse_ifname(c, &mut r.oif));
        "RoutingPolicyRule.IPProtocol": |c, n| section(c, n, |c, r| config_parse_ip_protocol(c, &mut r.ipproto));
        "RoutingPolicyRule.SourcePort":
            |c, n| section(c, n, |c, r| config_parse_routing_policy_rule_port_range(c, &mut r.sport));
        "RoutingPolicyRule.DestinationPort":
            |c, n| section(c, n, |c, r| config_parse_routing_policy_rule_port_range(c, &mut r.dport));
        "RoutingPolicyRule.InvertRule":
            |c, n| section(c, n, |c, r| config_parse_uint32_flag(c, r.flags.get_mut())), FIB_RULE_INVERT as i32;
        "RoutingPolicyRule.L3MasterDevice": |c, n| section(c, n, |c, r| config_parse_bool(c, &mut r.l3mdev));
        "RoutingPolicyRule.Family": |c, n| section(c, n, config_parse_routing_policy_rule_family);
        "RoutingPolicyRule.User": |c, n| section(c, n, config_parse_routing_policy_rule_uid_range);
        "RoutingPolicyRule.SuppressInterfaceGroup":
            |c, n| section(c, n, |c, r| config_parse_routing_policy_rule_suppress(c, &mut r.suppress_ifgroup)), i32::MAX;
        "RoutingPolicyRule.SuppressPrefixLength":
            |c, n| section(c, n, |c, r| config_parse_routing_policy_rule_suppress(c, &mut r.suppress_prefixlen)), 128;
        "RoutingPolicyRule.Type": |c, n| section(c, n, config_parse_routing_policy_rule_action);
    }
}

/// Completes the settings, and says whether they can be used.
fn routing_policy_rule_section_verify(rule: &mut RoutingPolicyRule) -> Result {
    let Some(section) = rule.section.clone().filter(|_| !rule.invalid) else {
        return Err(Errno::EINVAL);
    };
    let ignore = |why: &str| {
        conf_log!(
            &section,
            LOG_WARNING,
            "{why} Ignoring [RoutingPolicyRule] section."
        );
        Err(Errno::EINVAL)
    };

    rule.family = match (rule.from.map(|p| p.family()), rule.to.map(|p| p.family())) {
        (Some(from), Some(to)) if from != to => {
            return ignore("From= and To= settings for routing policy rule contradict each other.");
        }
        (from, to) => from.or(to).unwrap_or(AF_UNSPEC),
    };
    if (rule.family == AF_INET && rule.address_family.contains(AddressFamily::IPV6))
        || (rule.family == AF_INET6 && rule.address_family.contains(AddressFamily::IPV4))
    {
        return ignore("Address family specified by Family= conflicts with To= and/or From=.");
    }
    if rule.family == AF_UNSPEC {
        if matches!(rule.address_family, AddressFamily::IPV4 | AddressFamily::NO) {
            rule.family = AF_INET;
        } else if rule.address_family == AddressFamily::IPV6 {
            rule.family = AF_INET6;
        }
    }

    if rule.l3mdev {
        rule.table = RT_TABLE_UNSPEC;
    }

    if rule.action == FR_ACT_GOTO {
        let (target, priority) = (rule.priority_goto.get(), rule.priority);
        if target == 0 {
            return ignore("Type=goto is specified but the target priority GoTo= is unspecified.");
        }
        if rule.priority_set && priority >= target {
            return ignore(&format!(
                "Goto target priority {target} must be larger than the priority of this rule {priority}."
            ));
        }
    }
    Ok(())
}

pub fn network_drop_invalid_routing_policy_rules(network: &mut Network) {
    network.rules_by_section.retain(|_, rule| {
        Rc::get_mut(rule).is_some_and(|r| routing_policy_rule_section_verify(r).is_ok())
    });
}

#[cfg(test)]
#[path = "tests/networkd_routing_policy_rule.rs"]
mod tests;
