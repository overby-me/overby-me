//! `tbf.c`

use std::borrow::Cow;

use sd_basic::parse_util::parse_size;
use sd_basic::time::parse_sec;
use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::tc_util::{TcRatespec, tc_fill_ratespec_and_table, tc_transmit_time, u32s_to_bytes};
use super::{parse_rate, parse_setting, section_error};
use crate::prelude::*;

/// Rates in bytes per second, sizes in bytes.
#[derive(Clone, Default)]
pub struct TokenBucketFilter {
    rate: u64,
    peak_rate: u64,
    burst: u32,
    mtu: u32,
    latency: Usec,
    limit: u64,
    mpu: u64,
}

impl TokenBucketFilter {
    /// What may be queued during the latency.
    #[expect(
        clippy::cast_precision_loss,
        reason = "upstream calculates with double as well, and the kernel gets the same number"
    )]
    fn limit(&self) -> u32 {
        if self.limit > 0 {
            return self.limit as u32;
        }
        let queued = |rate: u64, extra: u32| {
            rate as f64 * self.latency as f64 / USEC_PER_SEC as f64 + f64::from(extra)
        };
        let mut limit = queued(self.rate, self.burst);
        if self.peak_rate > 0 {
            limit = limit.min(queued(self.peak_rate, self.mtu));
        }
        limit as u32
    }
}

impl QDiscVTable for TokenBucketFilter {
    fn tca_kind(&self) -> Cow<'static, str> {
        "tbf".into()
    }

    fn fill_message(&self, link: &Link, req: &mut Message) -> Result {
        let ratespec_error = |e| log_link_debug_errno!(link, e, "Failed to calculate ratespec");
        let mpu = self.mpu as u16;
        let mut rate = TcRatespec {
            mpu,
            ..TcRatespec::new(self.rate)
        };
        let mut peakrate = TcRatespec::new(self.peak_rate);

        let rtab = tc_fill_ratespec_and_table(&mut rate, self.mtu).map_err(ratespec_error)?;
        let buffer = tc_transmit_time(rate.rate.into(), self.burst)
            .map_err(|e| log_link_debug_errno!(link, e, "Failed to calculate buffer size"))?;
        let mut mtu = 0;
        let mut ptab = None;
        if peakrate.rate > 0 {
            peakrate.mpu = mpu;
            ptab =
                Some(tc_fill_ratespec_and_table(&mut peakrate, self.mtu).map_err(ratespec_error)?);
            mtu = tc_transmit_time(peakrate.rate.into(), self.mtu)
                .map_err(|e| log_link_debug_errno!(link, e, "Failed to calculate mtu size"))?;
        }

        // struct tc_tbf_qopt
        let opt = [
            rate.to_bytes(),
            peakrate.to_bytes(),
            u32s_to_bytes(&[self.limit(), buffer, mtu]),
        ];
        req.open_container_union(TCA_OPTIONS, "tbf")?;
        req.append_data(TCA_TBF_PARMS, &opt.concat())?;
        req.append_u32(TCA_TBF_BURST, self.burst)?;
        if self.rate > u32::MAX.into() {
            req.append_u64(TCA_TBF_RATE64, self.rate)?;
        }
        req.append_data(TCA_TBF_RTAB, &u32s_to_bytes(&rtab))?;
        if let Some(ptab) = ptab {
            if self.peak_rate > u32::MAX.into() {
                req.append_u64(TCA_TBF_PRATE64, self.peak_rate)?;
            }
            req.append_u32(TCA_TBF_PBURST, self.mtu)?;
            req.append_data(TCA_TBF_PTAB, &u32s_to_bytes(&ptab))?;
        }
        req.close_container()
    }

    fn verify(&mut self, section: &ConfigSection) -> Result {
        let message = if self.limit > 0 && self.latency > 0 {
            "Specifying both LimitBytes= and LatencySec= is not allowed."
        } else if self.limit == 0 && self.latency == 0 {
            "Either LimitBytes= or LatencySec= is required."
        } else if self.rate == 0 {
            "Rate= is mandatory."
        } else if self.burst == 0 {
            "BurstBytes= is mandatory."
        } else if self.peak_rate > 0 && self.mtu == 0 {
            "MTUBytes= is mandatory when PeakRate= is specified."
        } else {
            return Ok(());
        };
        Err(section_error(section, "TokenBucketFilter", message))
    }
}

pub fn config_parse_tbf_size(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |tbf: &mut TokenBucketFilter| {
        let mut k = 0;
        if !parse_setting(c, &mut k, 0, |s| parse_size(s, 1024)) {
            return false;
        }
        match c.lvalue {
            "BurstBytes" | "Burst" => tbf.burst = k as u32,
            "LimitBytes" | "LimitSize" => tbf.limit = k,
            "MPUBytes" => tbf.mpu = k,
            _ => tbf.mtu = k as u32,
        }
        true
    })
}

pub fn config_parse_tbf_rate(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |tbf: &mut TokenBucketFilter| {
        let p = if c.lvalue == "Rate" {
            &mut tbf.rate
        } else {
            &mut tbf.peak_rate
        };
        parse_setting(c, p, 0, parse_rate)
    })
}

pub fn config_parse_tbf_latency(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |tbf: &mut TokenBucketFilter| {
        parse_setting(c, &mut tbf.latency, 0, parse_sec)
    })
}
