//! `cake.c`

use std::borrow::Cow;

use sd_basic::parse_util::{parse_tristate, safe_atoi, safe_atou};
use sd_basic::string_table;
use sd_basic::time::parse_sec;
use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::{Refused, parse_rate, parse_setting};
use crate::prelude::*;

string_table! {
    /// With the kernel's numbers, `CAKE_ATM_*`. The same goes for the other enums.
    pub enum CakeCompensationMode {
        None = "none",
        Atm = "atm",
        Ptm = "ptm",
    }
}

string_table! {
    /// `CAKE_FLOW_*`
    pub enum CakeFlowIsolationMode {
        None = "none",
        SrcIp = "src-host",
        DstIp = "dst-host",
        Hosts = "hosts",
        Flows = "flows",
        DualSrc = "dual-src-host",
        DualDst = "dual-dst-host",
        Triple = "triple",
    }
}

string_table! {
    /// `CAKE_DIFFSERV_*`
    pub enum CakePriorityQueueingPreset {
        Diffserv3 = "diffserv3",
        Diffserv4 = "diffserv4",
        Diffserv8 = "diffserv8",
        BestEffort = "besteffort",
        Precedence = "precedence",
    }
}

string_table! {
    /// `CAKE_ACK_*`
    pub enum CakeAckFilter {
        No = "no",
        Yes = "yes",
        Aggressive = "aggressive",
    }
}

#[derive(Clone, Default)]
pub struct CommonApplicationsKeptEnhanced {
    // Shaper
    autorate: Option<bool>,
    /// In bytes per second.
    bandwidth: u64,

    // Overhead compensation
    overhead: Option<i32>,
    mpu: u32,
    compensation_mode: Option<CakeCompensationMode>,
    raw: Option<bool>,

    // Flow isolation
    flow_isolation_mode: Option<CakeFlowIsolationMode>,
    nat: Option<bool>,

    // Priority queue
    preset: Option<CakePriorityQueueingPreset>,
    fwmark: u32,

    wash: Option<bool>,
    split_gso: Option<bool>,
    /// In microseconds.
    rtt: u32,
    ack_filter: Option<CakeAckFilter>,
}

impl QDiscVTable for CommonApplicationsKeptEnhanced {
    fn tca_kind(&self) -> Cow<'static, str> {
        "cake".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        req.open_container_union(TCA_OPTIONS, "cake")?;
        if self.bandwidth > 0 {
            req.append_u64(TCA_CAKE_BASE_RATE64, self.bandwidth)?;
        }
        if let Some(autorate) = self.autorate {
            req.append_u32(TCA_CAKE_AUTORATE, autorate.into())?;
        }
        if let Some(overhead) = self.overhead {
            req.append_s32(TCA_CAKE_OVERHEAD, overhead)?;
        }
        if self.mpu > 0 {
            req.append_u32(TCA_CAKE_MPU, self.mpu)?;
        }
        if let Some(mode) = self.compensation_mode {
            req.append_u32(TCA_CAKE_ATM, mode as u32)?;
        }
        if self.raw == Some(true) {
            // A flag, its value does not matter.
            req.append_u32(TCA_CAKE_RAW, 0)?;
        }
        if let Some(mode) = self.flow_isolation_mode {
            req.append_u32(TCA_CAKE_FLOW_MODE, mode as u32)?;
        }
        if let Some(nat) = self.nat {
            req.append_u32(TCA_CAKE_NAT, nat.into())?;
        }
        if let Some(preset) = self.preset {
            req.append_u32(TCA_CAKE_DIFFSERV_MODE, preset as u32)?;
        }
        if self.fwmark > 0 {
            req.append_u32(TCA_CAKE_FWMARK, self.fwmark)?;
        }
        if let Some(wash) = self.wash {
            req.append_u32(TCA_CAKE_WASH, wash.into())?;
        }
        if let Some(split_gso) = self.split_gso {
            req.append_u32(TCA_CAKE_SPLIT_GSO, split_gso.into())?;
        }
        if self.rtt > 0 {
            req.append_u32(TCA_CAKE_RTT, self.rtt)?;
        }
        if let Some(filter) = self.ack_filter {
            req.append_u32(TCA_CAKE_ACK_FILTER, filter as u32)?;
        }
        req.close_container()
    }
}

fn invalid_unless<T>(allowed: bool, v: T) -> std::result::Result<T, Refused> {
    if allowed {
        Ok(v)
    } else {
        Err(Refused::Invalid)
    }
}

pub fn config_parse_cake_bandwidth(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cake: &mut CommonApplicationsKeptEnhanced| {
        parse_setting(c, &mut cake.bandwidth, 0, parse_rate)
    })
}

pub fn config_parse_cake_overhead(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cake: &mut CommonApplicationsKeptEnhanced| {
        parse_setting(c, &mut cake.overhead, None, |s| {
            let v = safe_atoi(s)?;
            invalid_unless((-64..=256).contains(&v), Some(v))
        })
    })
}

pub fn config_parse_cake_mpu(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cake: &mut CommonApplicationsKeptEnhanced| {
        parse_setting(c, &mut cake.mpu, 0, |s| {
            let v = safe_atou(s)?;
            invalid_unless((1..=256).contains(&v), v)
        })
    })
}

pub fn config_parse_cake_tristate(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cake: &mut CommonApplicationsKeptEnhanced| {
        let dest = match c.lvalue {
            "AutoRateIngress" => &mut cake.autorate,
            "UseRawPacketSize" => &mut cake.raw,
            "NAT" => &mut cake.nat,
            "Wash" => &mut cake.wash,
            _ => &mut cake.split_gso,
        };
        parse_setting(c, dest, None, parse_tristate)
    })
}

pub fn config_parse_cake_compensation_mode(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cake: &mut CommonApplicationsKeptEnhanced| {
        parse_setting(c, &mut cake.compensation_mode, None, |s| {
            CakeCompensationMode::from_string(s)
                .map(Some)
                .ok_or(Errno::EINVAL)
        })
    })
}

pub fn config_parse_cake_flow_isolation_mode(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cake: &mut CommonApplicationsKeptEnhanced| {
        parse_setting(c, &mut cake.flow_isolation_mode, None, |s| {
            CakeFlowIsolationMode::from_string(s)
                .map(Some)
                .ok_or(Errno::EINVAL)
        })
    })
}

pub fn config_parse_cake_priority_queueing_preset(
    c: &ParseContext<'_>,
    network: &mut Network,
) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cake: &mut CommonApplicationsKeptEnhanced| {
        parse_setting(c, &mut cake.preset, None, |s| {
            CakePriorityQueueingPreset::from_string(s)
                .map(Some)
                .ok_or(Errno::EINVAL)
        })
    })
}

pub fn config_parse_cake_fwmark(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cake: &mut CommonApplicationsKeptEnhanced| {
        parse_setting(c, &mut cake.fwmark, 0, |s| {
            let fwmark = safe_atou(s)?;
            invalid_unless(fwmark > 0, fwmark)
        })
    })
}

pub fn config_parse_cake_rtt(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cake: &mut CommonApplicationsKeptEnhanced| {
        parse_setting(c, &mut cake.rtt, 0, |s| {
            let t = u32::try_from(parse_sec(s)?).unwrap_or(0);
            invalid_unless(t > 0, t)
        })
    })
}

pub fn config_parse_cake_ack_filter(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |cake: &mut CommonApplicationsKeptEnhanced| {
        parse_setting(c, &mut cake.ack_filter, None, |s| {
            CakeAckFilter::from_string_with_boolean(s, CakeAckFilter::Yes)
                .map(Some)
                .ok_or(Errno::EINVAL)
        })
    })
}

#[cfg(test)]
mod tests {
    use sd_netlink::linux::*;

    use super::*;

    #[test]
    fn numbers_are_those_of_the_kernel() {
        assert_eq!(
            CakeCompensationMode::ALL
                .iter()
                .map(|m| *m as u32)
                .collect::<Vec<_>>(),
            [CAKE_ATM_NONE, CAKE_ATM_ATM, CAKE_ATM_PTM]
        );
        assert_eq!(
            CakeFlowIsolationMode::ALL
                .iter()
                .map(|m| *m as u32)
                .collect::<Vec<_>>(),
            [
                CAKE_FLOW_NONE,
                CAKE_FLOW_SRC_IP,
                CAKE_FLOW_DST_IP,
                CAKE_FLOW_HOSTS,
                CAKE_FLOW_FLOWS,
                CAKE_FLOW_DUAL_SRC,
                CAKE_FLOW_DUAL_DST,
                CAKE_FLOW_TRIPLE
            ]
        );
        assert_eq!(
            CakePriorityQueueingPreset::ALL
                .iter()
                .map(|m| *m as u32)
                .collect::<Vec<_>>(),
            [
                CAKE_DIFFSERV_DIFFSERV3,
                CAKE_DIFFSERV_DIFFSERV4,
                CAKE_DIFFSERV_DIFFSERV8,
                CAKE_DIFFSERV_BESTEFFORT,
                CAKE_DIFFSERV_PRECEDENCE
            ]
        );
        assert_eq!(
            CakeAckFilter::ALL
                .iter()
                .map(|m| *m as u32)
                .collect::<Vec<_>>(),
            [CAKE_ACK_NONE, CAKE_ACK_FILTER, CAKE_ACK_AGGRESSIVE]
        );
    }
}
