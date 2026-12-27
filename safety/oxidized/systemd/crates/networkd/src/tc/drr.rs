//! `drr.c`

use std::borrow::Cow;

use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::QDiscVTable;
use super::tclass::{TClassVTable, config_parse_tclass_parameters};
use super::{parse_setting, parse_size_u32};
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct DeficitRoundRobinScheduler;

impl QDiscVTable for DeficitRoundRobinScheduler {
    fn tca_kind(&self) -> Cow<'static, str> {
        "drr".into()
    }
}

#[derive(Clone, Default)]
pub struct DeficitRoundRobinSchedulerClass {
    quantum: u32,
}

impl TClassVTable for DeficitRoundRobinSchedulerClass {
    fn tca_kind(&self) -> &'static str {
        "drr"
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        req.open_container_union(TCA_OPTIONS, "drr")?;
        if self.quantum > 0 {
            req.append_u32(TCA_DRR_QUANTUM, self.quantum)?;
        }
        req.close_container()
    }
}

pub fn config_parse_drr_size(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_tclass_parameters(c, network, |drr: &mut DeficitRoundRobinSchedulerClass| {
        parse_setting(c, &mut drr.quantum, 0, parse_size_u32)
    })
}
