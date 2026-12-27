//! `netem.c`

use std::borrow::Cow;

use sd_basic::parse_util::safe_atou;
use sd_basic::time::parse_sec;
use sd_netlink::netlink_types_rtnl::*;

use super::parse_setting;
use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::tc_util::{parse_tc_percent, tc_time_to_tick, u32s_to_bytes};
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct NetworkEmulator {
    delay: Usec,
    jitter: Usec,
    limit: u32,
    /// As the part of `u32::MAX`, like the next.
    loss: u32,
    duplicate: u32,
}

impl QDiscVTable for NetworkEmulator {
    fn tca_kind(&self) -> Cow<'static, str> {
        "netem".into()
    }

    fn fill_message(&self, link: &Link, req: &mut Message) -> Result {
        let ticks = |t| {
            if t == USEC_INFINITY {
                Ok(0)
            } else {
                tc_time_to_tick(t)
            }
        };
        let latency = ticks(self.delay).map_err(|e| {
            log_link_error_errno!(link, e, "Failed to calculate latency in TCA_OPTION")
        })?;
        let jitter = ticks(self.jitter).map_err(|e| {
            log_link_error_errno!(link, e, "Failed to calculate jitter in TCA_OPTION")
        })?;
        let limit = if self.limit > 0 { self.limit } else { 1000 };

        // struct tc_netem_qopt, the 0 is the gap.
        let opt = u32s_to_bytes(&[latency, limit, self.loss, 0, self.duplicate, jitter]);
        req.append_data(TCA_OPTIONS, &opt)
    }
}

pub fn config_parse_netem_delay(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |ne: &mut NetworkEmulator| {
        let p = match c.lvalue {
            "DelaySec" | "NetworkEmulatorDelaySec" => &mut ne.delay,
            _ => &mut ne.jitter,
        };
        parse_setting(c, p, USEC_INFINITY, parse_sec)
    })
}

pub fn config_parse_netem_rate(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |ne: &mut NetworkEmulator| {
        let p = match c.lvalue {
            "LossRate" | "NetworkEmulatorLossRate" => &mut ne.loss,
            _ => &mut ne.duplicate,
        };
        parse_setting(c, p, 0, parse_tc_percent)
    })
}

pub fn config_parse_netem_packet_limit(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |ne: &mut NetworkEmulator| {
        parse_setting(c, &mut ne.limit, 0, safe_atou)
    })
}
