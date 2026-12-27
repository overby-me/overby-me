//! `fifo.c`

use std::borrow::Cow;

use sd_basic::parse_util::safe_atou;
use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::{parse_setting, parse_size_u32};
use crate::prelude::*;

/// `struct tc_fifo_qopt`
fn fifo_fill_message(limit: u32, req: &mut Message) -> Result {
    req.append_data(TCA_OPTIONS, &limit.to_ne_bytes())
}

macro_rules! define_fifos {
    ($($(#[$meta:meta])* $name:ident: $tca_kind:literal;)+) => {
        $($(#[$meta])*
        #[derive(Clone, Default)]
        pub struct $name {
            limit: u32,
        }

        impl QDiscVTable for $name {
            fn tca_kind(&self) -> Cow<'static, str> {
                $tca_kind.into()
            }

            fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
                fifo_fill_message(self.limit, req)
            }
        })+
    };
}

define_fifos! {
    /// Counts bytes.
    Bfifo: "bfifo";
    /// Counts packets.
    Pfifo: "pfifo";
    PfifoHeadDrop: "pfifo_head_drop";
}

#[derive(Clone, Default)]
pub struct PfifoFast;

impl QDiscVTable for PfifoFast {
    fn tca_kind(&self) -> Cow<'static, str> {
        "pfifo_fast".into()
    }
}

pub fn config_parse_pfifo_size(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fifo: &mut Pfifo| {
        parse_setting(c, &mut fifo.limit, 0, safe_atou)
    })
}

pub fn config_parse_pfifo_head_drop_size(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fifo: &mut PfifoHeadDrop| {
        parse_setting(c, &mut fifo.limit, 0, safe_atou)
    })
}

pub fn config_parse_bfifo_size(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |fifo: &mut Bfifo| {
        parse_setting(c, &mut fifo.limit, 0, parse_size_u32)
    })
}
