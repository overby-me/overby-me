//! `fq-codel.c`

use std::borrow::Cow;

use sd_basic::parse_util::{parse_size, parse_tristate, safe_atou};
use sd_basic::time::parse_sec;
use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::{Refused, parse_setting};
use crate::prelude::*;

#[derive(Clone)]
pub struct FairQueueingControlledDelay {
    packet_limit: u32,
    flows: u32,
    quantum: u32,
    memory_limit: Option<u32>,
    target_usec: Usec,
    interval_usec: Usec,
    ce_threshold_usec: Usec,
    ecn: Option<bool>,
}

impl Default for FairQueueingControlledDelay {
    fn default() -> Self {
        Self {
            packet_limit: 0,
            flows: 0,
            quantum: 0,
            memory_limit: None,
            target_usec: 0,
            interval_usec: 0,
            ce_threshold_usec: USEC_INFINITY,
            ecn: None,
        }
    }
}

impl QDiscVTable for FairQueueingControlledDelay {
    fn tca_kind(&self) -> Cow<'static, str> {
        "fq_codel".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        req.open_container_union(TCA_OPTIONS, "fq_codel")?;
        if self.packet_limit > 0 {
            req.append_u32(TCA_FQ_CODEL_LIMIT, self.packet_limit)?;
        }
        if self.flows > 0 {
            req.append_u32(TCA_FQ_CODEL_FLOWS, self.flows)?;
        }
        if self.quantum > 0 {
            req.append_u32(TCA_FQ_CODEL_QUANTUM, self.quantum)?;
        }
        if self.interval_usec > 0 {
            req.append_u32(TCA_FQ_CODEL_INTERVAL, self.interval_usec as u32)?;
        }
        if self.target_usec > 0 {
            req.append_u32(TCA_FQ_CODEL_TARGET, self.target_usec as u32)?;
        }
        if let Some(ecn) = self.ecn {
            req.append_u32(TCA_FQ_CODEL_ECN, ecn.into())?;
        }
        if self.ce_threshold_usec != USEC_INFINITY {
            req.append_u32(TCA_FQ_CODEL_CE_THRESHOLD, self.ce_threshold_usec as u32)?;
        }
        if let Some(memory_limit) = self.memory_limit {
            req.append_u32(TCA_FQ_CODEL_MEMORY_LIMIT, memory_limit)?;
        }
        req.close_container()
    }
}

pub fn config_parse_fq_codel_u32(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fqcd: &mut FairQueueingControlledDelay| {
        let p = if c.lvalue == "PacketLimit" {
            &mut fqcd.packet_limit
        } else {
            &mut fqcd.flows
        };
        parse_setting(c, p, 0, safe_atou)
    })
}

pub fn config_parse_fq_codel_usec(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fqcd: &mut FairQueueingControlledDelay| match c
        .lvalue
    {
        "TargetSec" => parse_setting(c, &mut fqcd.target_usec, 0, parse_sec),
        "IntervalSec" => parse_setting(c, &mut fqcd.interval_usec, 0, parse_sec),
        _ => parse_setting(c, &mut fqcd.ce_threshold_usec, USEC_INFINITY, parse_sec),
    })
}

pub fn config_parse_fq_codel_bool(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fqcd: &mut FairQueueingControlledDelay| {
        parse_setting(c, &mut fqcd.ecn, None, parse_tristate)
    })
}

pub fn config_parse_fq_codel_size(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    let parse = |s: &str| match u32::try_from(parse_size(s, 1024)?) {
        Ok(u32::MAX) | Err(_) => Err(Refused::TooLarge),
        Ok(size) => Ok(size),
    };
    config_parse_qdisc_parameters(c, network, |fqcd: &mut FairQueueingControlledDelay| match c
        .lvalue
    {
        "MemoryLimitBytes" | "MemoryLimit" => {
            parse_setting(c, &mut fqcd.memory_limit, None, |s| parse(s).map(Some))
        }
        _ => parse_setting(c, &mut fqcd.quantum, 0, parse),
    })
}
