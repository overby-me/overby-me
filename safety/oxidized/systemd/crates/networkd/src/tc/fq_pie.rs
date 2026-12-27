//! `fq-pie.c`

use std::borrow::Cow;

use sd_basic::parse_util::safe_atou;
use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::{Refused, parse_setting};
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct FlowQueuePie {
    packet_limit: u32,
}

impl QDiscVTable for FlowQueuePie {
    fn tca_kind(&self) -> Cow<'static, str> {
        "fq_pie".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        req.open_container_union(TCA_OPTIONS, "fq_pie")?;
        if self.packet_limit > 0 {
            req.append_u32(TCA_FQ_PIE_LIMIT, self.packet_limit)?;
        }
        req.close_container()
    }
}

pub fn config_parse_fq_pie_packet_limit(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fq_pie: &mut FlowQueuePie| {
        parse_setting(c, &mut fq_pie.packet_limit, 0, |s| match safe_atou(s)? {
            0 => Err(Refused::Invalid),
            limit => Ok(limit),
        })
    })
}
