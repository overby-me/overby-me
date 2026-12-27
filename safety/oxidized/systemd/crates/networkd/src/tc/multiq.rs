//! `multiq.c`

use std::borrow::Cow;

use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::QDiscVTable;
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct BandMultiQueueing;

impl QDiscVTable for BandMultiQueueing {
    fn tca_kind(&self) -> Cow<'static, str> {
        "multiq".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        // The kernel wants a struct tc_multiq_qopt, although it does not do anything with it.
        req.append_data(TCA_OPTIONS, &[0; 4])
    }
}
