//! `pie.c`

use std::borrow::Cow;

use sd_basic::parse_util::safe_atou;
use sd_netlink::netlink_types_rtnl::*;

use super::parse_setting;
use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct ProportionalIntegralControllerEnhanced {
    packet_limit: u32,
}

impl QDiscVTable for ProportionalIntegralControllerEnhanced {
    fn tca_kind(&self) -> Cow<'static, str> {
        "pie".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        req.open_container_union(TCA_OPTIONS, "pie")?;
        if self.packet_limit > 0 {
            req.append_u32(TCA_PIE_LIMIT, self.packet_limit)?;
        }
        req.close_container()
    }
}

pub fn config_parse_pie_packet_limit(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(
        c,
        network,
        |pie: &mut ProportionalIntegralControllerEnhanced| {
            parse_setting(c, &mut pie.packet_limit, 0, safe_atou)
        },
    )
}
