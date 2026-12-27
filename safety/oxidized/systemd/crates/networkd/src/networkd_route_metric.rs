//! `networkd-route-metric.c`: the attributes in `RTA_METRICS`, `RTAX_*`.

use sd_basic::parse_util::{parse_boolean, parse_size, safe_atou};
use sd_basic::time::{USEC_PER_MSEC, parse_sec, timestamp_is_set};
use sd_netlink::netlink_types_rtnl::{RTA_METRICS, RTAX_CC_ALGO, RTAX_MTU};
use sd_netlink::netlink_util::rtattr_iter;

use crate::networkd_route::Route;
use crate::prelude::*;

const NLA_TYPE_MASK: u16 = 0x3fff;

#[derive(Clone, Debug, Default)]
pub struct RouteMetric {
    /// By number, use the functions to change it. The last one is never 0.
    pub metrics: Vec<u32>,
    /// Which ones a file has set.
    pub metrics_set: Vec<bool>,
    pub tcp_congestion_control_algo: Option<String>,
}

/// `route_metric_compare_func()`
impl PartialEq for RouteMetric {
    fn eq(&self, other: &Self) -> bool {
        self.metrics == other.metrics
            && self.tcp_congestion_control_algo == other.tcp_congestion_control_algo
    }
}

impl Eq for RouteMetric {}

impl std::hash::Hash for RouteMetric {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.metrics.hash(state);
        self.tcp_congestion_control_algo.hash(state);
    }
}

pub fn route_metric_can_update(
    a: &RouteMetric,
    b: &RouteMetric,
    expiration_by_kernel: bool,
) -> bool {
    // If the kernel has expiration timer for the route, then only MTU can be updated.
    if !expiration_by_kernel {
        return a == b;
    }
    a.metrics.len() == b.metrics.len()
        && route_metric_get(a, RTAX_MTU) == route_metric_get(b, RTAX_MTU)
        && a.tcp_congestion_control_algo == b.tcp_congestion_control_algo
}

fn set_at<T: Clone + Default>(v: &mut Vec<T>, i: usize, value: T) {
    if v.len() <= i {
        v.resize(i + 1, T::default());
    }
    v[i] = value;
}

/// What a file has set is only overridden with `force`.
pub fn route_metric_set_full(metric: &mut RouteMetric, attr: u16, value: u32, force: bool) {
    let attr = usize::from(attr);
    if force {
        set_at(&mut metric.metrics_set, attr, true);
    } else if metric.metrics_set.get(attr) == Some(&true) {
        return;
    }

    if value != 0 {
        set_at(&mut metric.metrics, attr, value);
    } else if let Some(v) = metric.metrics.get_mut(attr) {
        *v = 0;
        let n = metric
            .metrics
            .iter()
            .rposition(|v| *v != 0)
            .map_or(0, |i| i + 1);
        metric.metrics.truncate(n);
    }
}

pub fn route_metric_set(metric: &mut RouteMetric, attr: u16, value: u32) {
    route_metric_set_full(metric, attr, value, false);
}

fn route_metric_unset(metric: &mut RouteMetric, attr: u16) {
    if let Some(set) = metric.metrics_set.get_mut(usize::from(attr)) {
        *set = false;
    }
    route_metric_set(metric, attr, 0);
}

pub fn route_metric_get(metric: &RouteMetric, attr: u16) -> u32 {
    metric.metrics.get(usize::from(attr)).copied().unwrap_or(0)
}

pub fn route_metric_set_netlink_message(metric: &RouteMetric, message: &mut Message) -> Result {
    let algo = metric
        .tcp_congestion_control_algo
        .as_deref()
        .filter(|a| !a.is_empty());
    if metric.metrics.is_empty() && algo.is_none() {
        return Ok(());
    }
    message.open_container(RTA_METRICS)?;
    for (attr, value) in (0..=u16::MAX).zip(&metric.metrics) {
        if attr != RTAX_CC_ALGO && *value != 0 {
            message.append_u32(attr, *value)?;
        }
    }
    if let Some(algo) = algo {
        message.append_string(RTAX_CC_ALGO, algo)?;
    }
    message.close_container()
}

pub fn route_metric_read_netlink_message(metric: &mut RouteMetric, message: &Message) -> Result {
    let data = match message.read_data(RTA_METRICS) {
        Ok(data) => data,
        Err(Errno::ENODATA) => return Ok(()),
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "rtnl: Could not read RTA_METRICS attribute, ignoring"
            ));
        }
    };
    for (attr, value) in rtattr_iter(data) {
        let attr = attr & NLA_TYPE_MASK;
        if attr == RTAX_CC_ALGO {
            let name = value.split(|b| *b == 0).next().unwrap_or_default();
            metric.tcp_congestion_control_algo = Some(String::from_utf8_lossy(name).into_owned());
        } else if let Ok(value) = value.try_into() {
            route_metric_set(metric, attr, u32::from_ne_bytes(value));
        }
    }
    Ok(())
}

pub fn config_parse_route_metric_advmss(c: &ParseContext<'_>, val: &mut u32) -> Result<bool> {
    let u = match parse_size(c.rvalue, 1024) {
        Ok(u) => u,
        Err(e) => return c.parse_error(e),
    };
    match u32::try_from(u) {
        Ok(u) if u != 0 => *val = u,
        _ => return invalid(c),
    }
    Ok(true)
}

fn invalid(c: &ParseContext<'_>) -> Result<bool> {
    conf_log!(
        c,
        LOG_WARNING,
        "Invalid {}=, ignoring assignment: {}",
        c.lvalue,
        c.rvalue
    );
    Ok(false)
}

fn parse_in_range(
    c: &ParseContext<'_>,
    val: &mut u32,
    range: std::ops::RangeInclusive<u32>,
) -> Result<bool> {
    match safe_atou(c.rvalue) {
        Ok(k) if range.contains(&k) => *val = k,
        Ok(_) => return invalid(c),
        Err(e) => return c.parse_error(e),
    }
    Ok(true)
}

pub fn config_parse_route_metric_hop_limit(c: &ParseContext<'_>, val: &mut u32) -> Result<bool> {
    parse_in_range(c, val, 1..=255)
}

pub fn config_parse_tcp_window(c: &ParseContext<'_>, val: &mut u32) -> Result<bool> {
    parse_in_range(c, val, 1..=1023)
}

pub fn config_parse_route_metric_tcp_rto(c: &ParseContext<'_>, val: &mut u32) -> Result<bool> {
    let usec = match parse_sec(c.rvalue) {
        Ok(usec) => usec,
        Err(e) => return c.parse_error(e),
    };
    match u32::try_from(usec.div_ceil(USEC_PER_MSEC)) {
        Ok(msec) if timestamp_is_set(usec) => *val = msec,
        _ => return invalid(c),
    }
    Ok(true)
}

pub fn config_parse_route_metric_boolean(c: &ParseContext<'_>, val: &mut u32) -> Result<bool> {
    match parse_boolean(c.rvalue) {
        Ok(b) => *val = b.into(),
        Err(e) => return c.parse_error(e),
    }
    Ok(true)
}

pub fn config_parse_route_metric(
    c: &ParseContext<'_>,
    route: &mut Route,
    attr: u16,
    parse: fn(&ParseContext<'_>, &mut u32) -> Result<bool>,
) -> Result<bool> {
    let metric = route.metric.get_mut();
    if c.rvalue.is_empty() {
        route_metric_unset(metric, attr);
        return Ok(true);
    }
    let mut value = 0;
    if !parse(c, &mut value)? {
        return Ok(false);
    }
    route_metric_set_full(metric, attr, value, true);
    Ok(true)
}
