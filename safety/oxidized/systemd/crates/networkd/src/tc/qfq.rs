//! `qfq.c`

use std::borrow::Cow;

use sd_basic::parse_util::{parse_size, safe_atou};
use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::QDiscVTable;
use super::tclass::{TClassVTable, config_parse_tclass_parameters};
use super::{Refused, parse_setting};
use crate::prelude::*;

const QFQ_MAX_WEIGHT: u32 = 1 << 10;
const QFQ_MIN_MAX_PACKET: u32 = 512;
const QFQ_MAX_MAX_PACKET: u32 = 1 << 16;

#[derive(Clone, Default)]
pub struct QuickFairQueueing;

impl QDiscVTable for QuickFairQueueing {
    fn tca_kind(&self) -> Cow<'static, str> {
        "qfq".into()
    }
}

#[derive(Clone, Default)]
pub struct QuickFairQueueingClass {
    weight: u32,
    max_packet: u32,
}

impl TClassVTable for QuickFairQueueingClass {
    fn tca_kind(&self) -> &'static str {
        "qfq"
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        req.open_container_union(TCA_OPTIONS, "qfq")?;
        if self.weight > 0 {
            req.append_u32(TCA_QFQ_WEIGHT, self.weight)?;
        }
        if self.max_packet > 0 {
            req.append_u32(TCA_QFQ_LMAX, self.max_packet)?;
        }
        req.close_container()
    }
}

pub fn config_parse_qfq_weight(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_tclass_parameters(c, network, |qfq: &mut QuickFairQueueingClass| {
        parse_setting(c, &mut qfq.weight, 0, |s| match safe_atou(s)? {
            v @ 1..=QFQ_MAX_WEIGHT => Ok(v),
            _ => Err(Refused::Invalid),
        })
    })
}

pub fn config_parse_qfq_max_packet(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_tclass_parameters(c, network, |qfq: &mut QuickFairQueueingClass| {
        parse_setting(c, &mut qfq.max_packet, 0, |s| {
            match u32::try_from(parse_size(s, 1024)?) {
                Ok(v @ QFQ_MIN_MAX_PACKET..=QFQ_MAX_MAX_PACKET) => Ok(v),
                _ => Err(Refused::Invalid),
            }
        })
    })
}
