//! `codel.c`

use std::borrow::Cow;

use sd_basic::parse_util::{parse_tristate, safe_atou};
use sd_basic::time::parse_sec;
use sd_netlink::netlink_types_rtnl::*;

use super::parse_setting;
use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use crate::prelude::*;

#[derive(Clone)]
pub struct ControlledDelay {
    packet_limit: u32,
    interval_usec: Usec,
    target_usec: Usec,
    ce_threshold_usec: Usec,
    ecn: Option<bool>,
}

impl Default for ControlledDelay {
    fn default() -> Self {
        Self {
            packet_limit: 0,
            interval_usec: 0,
            target_usec: 0,
            ce_threshold_usec: USEC_INFINITY,
            ecn: None,
        }
    }
}

impl QDiscVTable for ControlledDelay {
    fn tca_kind(&self) -> Cow<'static, str> {
        "codel".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        req.open_container_union(TCA_OPTIONS, "codel")?;
        if self.packet_limit > 0 {
            req.append_u32(TCA_CODEL_LIMIT, self.packet_limit)?;
        }
        if self.interval_usec > 0 {
            req.append_u32(TCA_CODEL_INTERVAL, self.interval_usec as u32)?;
        }
        if self.target_usec > 0 {
            req.append_u32(TCA_CODEL_TARGET, self.target_usec as u32)?;
        }
        if let Some(ecn) = self.ecn {
            req.append_u32(TCA_CODEL_ECN, ecn.into())?;
        }
        if self.ce_threshold_usec != USEC_INFINITY {
            req.append_u32(TCA_CODEL_CE_THRESHOLD, self.ce_threshold_usec as u32)?;
        }
        req.close_container()
    }
}

pub fn config_parse_codel_u32(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cd: &mut ControlledDelay| {
        parse_setting(c, &mut cd.packet_limit, 0, safe_atou)
    })
}

pub fn config_parse_codel_usec(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cd: &mut ControlledDelay| match c.lvalue {
        "TargetSec" => parse_setting(c, &mut cd.target_usec, 0, parse_sec),
        "IntervalSec" => parse_setting(c, &mut cd.interval_usec, 0, parse_sec),
        _ => parse_setting(c, &mut cd.ce_threshold_usec, USEC_INFINITY, parse_sec),
    })
}

pub fn config_parse_codel_bool(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cd: &mut ControlledDelay| {
        parse_setting(c, &mut cd.ecn, None, parse_tristate)
    })
}
