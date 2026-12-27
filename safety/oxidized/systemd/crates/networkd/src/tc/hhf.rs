//! `hhf.c`

use std::borrow::Cow;

use sd_basic::parse_util::safe_atou;
use sd_netlink::netlink_types_rtnl::*;

use super::parse_setting;
use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct HeavyHitterFilter {
    packet_limit: u32,
}

impl QDiscVTable for HeavyHitterFilter {
    fn tca_kind(&self) -> Cow<'static, str> {
        "hhf".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        req.open_container_union(TCA_OPTIONS, "hhf")?;
        if self.packet_limit > 0 {
            req.append_u32(TCA_HHF_BACKLOG_LIMIT, self.packet_limit)?;
        }
        req.close_container()
    }
}

pub fn config_parse_hhf_packet_limit(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |hhf: &mut HeavyHitterFilter| {
        parse_setting(c, &mut hhf.packet_limit, 0, safe_atou)
    })
}
