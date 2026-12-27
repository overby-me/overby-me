//! `sfb.c`

use std::borrow::Cow;

use sd_basic::parse_util::safe_atou;
use sd_netlink::linux::SFB_MAX_PROB;
use sd_netlink::netlink_types_rtnl::*;

use super::parse_setting;
use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::tc_util::u32s_to_bytes;
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct StochasticFairBlue {
    packet_limit: u32,
}

impl QDiscVTable for StochasticFairBlue {
    fn tca_kind(&self) -> Cow<'static, str> {
        "sfb".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        // struct tc_sfb_qopt
        let opt = u32s_to_bytes(&[
            600 * 1000,                     // rehash_interval
            60 * 1000,                      // warmup_time
            25,                             // max
            20,                             // bin_size
            (SFB_MAX_PROB + 1000) / 2000,   // increment
            (SFB_MAX_PROB + 10000) / 20000, // decrement
            self.packet_limit,
            10, // penalty_rate
            20, // penalty_burst
        ]);
        req.open_container_union(TCA_OPTIONS, "sfb")?;
        req.append_data(TCA_SFB_PARMS, &opt)?;
        req.close_container()
    }
}

pub fn config_parse_sfb_u32(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |sfb: &mut StochasticFairBlue| {
        parse_setting(c, &mut sfb.packet_limit, 0, safe_atou)
    })
}
