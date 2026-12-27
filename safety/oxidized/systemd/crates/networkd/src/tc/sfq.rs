//! `sfq.c`

use std::borrow::Cow;

use sd_basic::time::parse_sec;
use sd_netlink::netlink_types_rtnl::*;

use super::parse_setting;
use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct StochasticFairnessQueueing {
    perturb_period: Usec,
}

impl QDiscVTable for StochasticFairnessQueueing {
    fn tca_kind(&self) -> Cow<'static, str> {
        "sfq".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        // struct tc_sfq_qopt_v1, with nothing but v0.perturb_period.
        let mut opt = [0; 72];
        opt[4..8].copy_from_slice(&((self.perturb_period / USEC_PER_SEC) as i32).to_ne_bytes());
        req.append_data(TCA_OPTIONS, &opt)
    }
}

pub fn config_parse_sfq_perturb_period(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |sfq: &mut StochasticFairnessQueueing| {
        parse_setting(c, &mut sfq.perturb_period, 0, parse_sec)
    })
}
