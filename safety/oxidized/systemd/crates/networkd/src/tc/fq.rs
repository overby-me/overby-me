//! `fq.c`

use std::borrow::Cow;

use sd_basic::parse_util::{parse_size, parse_tristate, safe_atou};
use sd_basic::time::parse_sec;
use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::{Refused, parse_rate, parse_setting};
use crate::prelude::*;

#[derive(Clone)]
pub struct FairQueueing {
    packet_limit: u32,
    flow_limit: u32,
    quantum: u32,
    initial_quantum: u32,
    /// In bytes per second.
    max_rate: u32,
    buckets: u32,
    orphan_mask: u32,
    pacing: Option<bool>,
    ce_threshold_usec: Usec,
}

impl Default for FairQueueing {
    fn default() -> Self {
        Self {
            packet_limit: 0,
            flow_limit: 0,
            quantum: 0,
            initial_quantum: 0,
            max_rate: 0,
            buckets: 0,
            orphan_mask: 0,
            pacing: None,
            ce_threshold_usec: USEC_INFINITY,
        }
    }
}

impl QDiscVTable for FairQueueing {
    fn tca_kind(&self) -> Cow<'static, str> {
        "fq".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        req.open_container_union(TCA_OPTIONS, "fq")?;
        if self.packet_limit > 0 {
            req.append_u32(TCA_FQ_PLIMIT, self.packet_limit)?;
        }
        if self.flow_limit > 0 {
            req.append_u32(TCA_FQ_FLOW_PLIMIT, self.flow_limit)?;
        }
        if self.quantum > 0 {
            req.append_u32(TCA_FQ_QUANTUM, self.quantum)?;
        }
        if self.initial_quantum > 0 {
            req.append_u32(TCA_FQ_INITIAL_QUANTUM, self.initial_quantum)?;
        }
        if let Some(pacing) = self.pacing {
            req.append_u32(TCA_FQ_RATE_ENABLE, pacing.into())?;
        }
        if self.max_rate > 0 {
            req.append_u32(TCA_FQ_FLOW_MAX_RATE, self.max_rate)?;
        }
        if let Some(log) = self.buckets.checked_ilog2() {
            req.append_u32(TCA_FQ_BUCKETS_LOG, log)?;
        }
        if self.orphan_mask > 0 {
            req.append_u32(TCA_FQ_ORPHAN_MASK, self.orphan_mask)?;
        }
        if self.ce_threshold_usec != USEC_INFINITY {
            req.append_u32(TCA_FQ_CE_THRESHOLD, self.ce_threshold_usec as u32)?;
        }
        req.close_container()
    }
}

pub fn config_parse_fq_u32(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fq: &mut FairQueueing| {
        let p = match c.lvalue {
            "PacketLimit" => &mut fq.packet_limit,
            "FlowLimit" => &mut fq.flow_limit,
            "Buckets" => &mut fq.buckets,
            _ => &mut fq.orphan_mask,
        };
        parse_setting(c, p, 0, safe_atou)
    })
}

fn too_large_unless_u32(v: u64) -> std::result::Result<u32, Refused> {
    u32::try_from(v).ok().ok_or(Refused::TooLarge)
}

pub fn config_parse_fq_size(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fq: &mut FairQueueing| {
        let p = match c.lvalue {
            "QuantumBytes" | "Quantum" => &mut fq.quantum,
            _ => &mut fq.initial_quantum,
        };
        parse_setting(c, p, 0, |s| too_large_unless_u32(parse_size(s, 1024)?))
    })
}

pub fn config_parse_fq_bool(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fq: &mut FairQueueing| {
        // C overwrites the value with the return value of parse_tristate(), which is always 0: whatever is given, and also
        // the empty string, turns pacing off.
        let mut pacing = None;
        let valid = parse_setting(c, &mut pacing, None, parse_tristate);
        if valid {
            fq.pacing = Some(false);
        }
        valid
    })
}

pub fn config_parse_fq_usec(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fq: &mut FairQueueing| {
        parse_setting(c, &mut fq.ce_threshold_usec, USEC_INFINITY, |s| {
            too_large_unless_u32(parse_sec(s)?).map(Usec::from)
        })
    })
}

pub fn config_parse_fq_max_rate(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fq: &mut FairQueueing| {
        parse_setting(c, &mut fq.max_rate, 0, |s| {
            too_large_unless_u32(parse_rate(s)?)
        })
    })
}
