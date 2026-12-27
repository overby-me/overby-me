//! `htb.c`

use std::borrow::Cow;

use sd_basic::parse_util::{parse_size, safe_atou, safe_atou_full};
use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::tc_util::{
    TcRatespec, tc_fill_ratespec_and_table, tc_init, tc_transmit_time, u32s_to_bytes,
};
use super::tclass::{TClassVTable, config_parse_tclass_parameters};
use super::{Refused, parse_rate, parse_setting, parse_size_u32, section_error};
use crate::prelude::*;

const HTB_DEFAULT_RATE_TO_QUANTUM: u32 = 10;
/// The length of an ethernet packet.
const HTB_DEFAULT_MTU: u32 = 1600;

#[derive(Clone)]
pub struct HierarchyTokenBucket {
    default_class: u32,
    rate_to_quantum: u32,
}

impl Default for HierarchyTokenBucket {
    fn default() -> Self {
        Self {
            default_class: 0,
            rate_to_quantum: HTB_DEFAULT_RATE_TO_QUANTUM,
        }
    }
}

impl QDiscVTable for HierarchyTokenBucket {
    fn tca_kind(&self) -> Cow<'static, str> {
        "htb".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        // struct tc_htb_glob, beginning with the version.
        let opt = u32s_to_bytes(&[3, self.rate_to_quantum, self.default_class, 0, 0]);
        req.open_container_union(TCA_OPTIONS, "htb")?;
        req.append_data(TCA_HTB_INIT, &opt)?;
        req.close_container()
    }
}

pub fn config_parse_htb_default_class(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |htb: &mut HierarchyTokenBucket| {
        parse_setting(c, &mut htb.default_class, 0, |s| safe_atou_full(s, 16))
    })
}

pub fn config_parse_htb_u32(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |htb: &mut HierarchyTokenBucket| {
        parse_setting(
            c,
            &mut htb.rate_to_quantum,
            HTB_DEFAULT_RATE_TO_QUANTUM,
            safe_atou,
        )
    })
}

/// Rates in bytes per second, sizes in bytes.
#[derive(Clone)]
pub struct HierarchyTokenBucketClass {
    priority: u32,
    quantum: u32,
    mtu: u32,
    overhead: u16,
    rate: u64,
    buffer: u32,
    ceil_rate: u64,
    ceil_buffer: u32,
}

impl Default for HierarchyTokenBucketClass {
    fn default() -> Self {
        Self {
            priority: 0,
            quantum: 0,
            mtu: HTB_DEFAULT_MTU,
            overhead: 0,
            rate: 0,
            buffer: 0,
            ceil_rate: 0,
            ceil_buffer: 0,
        }
    }
}

impl TClassVTable for HierarchyTokenBucketClass {
    fn tca_kind(&self) -> &'static str {
        "htb"
    }

    fn fill_message(&self, link: &Link, req: &mut Message) -> Result {
        let mut rate = TcRatespec {
            overhead: self.overhead,
            ..TcRatespec::new(self.rate)
        };
        let mut ceil = TcRatespec {
            overhead: self.overhead,
            ..TcRatespec::new(self.ceil_rate)
        };

        let buffer = tc_transmit_time(self.rate, self.buffer)
            .map_err(|e| log_link_debug_errno!(link, e, "Failed to calculate buffer size"))?;
        let cbuffer = tc_transmit_time(self.ceil_rate, self.ceil_buffer)
            .map_err(|e| log_link_debug_errno!(link, e, "Failed to calculate ceil buffer size"))?;
        let rtab = tc_fill_ratespec_and_table(&mut rate, self.mtu)
            .map_err(|e| log_link_debug_errno!(link, e, "Failed to calculate rate table"))?;
        let ctab = tc_fill_ratespec_and_table(&mut ceil, self.mtu)
            .map_err(|e| log_link_debug_errno!(link, e, "Failed to calculate ceil rate table"))?;

        // struct tc_htb_opt, the 0 is the level.
        let opt = [
            rate.to_bytes(),
            ceil.to_bytes(),
            u32s_to_bytes(&[buffer, cbuffer, self.quantum, 0, self.priority]),
        ];
        req.open_container_union(TCA_OPTIONS, "htb")?;
        req.append_data(TCA_HTB_PARMS, &opt.concat())?;
        if self.rate > u32::MAX.into() {
            req.append_u64(TCA_HTB_RATE64, self.rate)?;
        }
        if self.ceil_rate > u32::MAX.into() {
            req.append_u64(TCA_HTB_CEIL64, self.ceil_rate)?;
        }
        req.append_data(TCA_HTB_RTAB, &u32s_to_bytes(&rtab))?;
        req.append_data(TCA_HTB_CTAB, &u32s_to_bytes(&ctab))?;
        req.close_container()
    }

    fn verify(&mut self, section: &ConfigSection) -> Result {
        if self.rate == 0 {
            return Err(section_error(
                section,
                "HierarchyTokenBucketClass",
                "Rate= is mandatory.",
            ));
        }
        if self.ceil_rate == 0 {
            self.ceil_rate = self.rate;
        }

        let (_, hz) =
            tc_init().map_err(|e| log_error_errno!(e, "Failed to read /proc/net/psched"))?;
        let default_buffer = |rate: u64| (rate / u64::from(hz.max(1)) + u64::from(self.mtu)) as u32;
        if self.buffer == 0 {
            self.buffer = default_buffer(self.rate);
        }
        if self.ceil_buffer == 0 {
            self.ceil_buffer = default_buffer(self.ceil_rate);
        }
        Ok(())
    }
}

pub fn config_parse_htb_class_u32(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_tclass_parameters(c, network, |htb: &mut HierarchyTokenBucketClass| {
        parse_setting(c, &mut htb.priority, 0, safe_atou)
    })
}

pub fn config_parse_htb_class_size(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_tclass_parameters(c, network, |htb: &mut HierarchyTokenBucketClass| {
        let (p, default) = match c.lvalue {
            "OverheadBytes" => {
                return parse_setting(c, &mut htb.overhead, 0, |s| {
                    u16::try_from(parse_size(s, 1024)?)
                        .ok()
                        .ok_or(Refused::Invalid)
                });
            }
            "QuantumBytes" => (&mut htb.quantum, 0),
            "MTUBytes" => (&mut htb.mtu, HTB_DEFAULT_MTU),
            "BufferBytes" => (&mut htb.buffer, 0),
            _ => (&mut htb.ceil_buffer, 0),
        };
        parse_setting(c, p, default, parse_size_u32)
    })
}

pub fn config_parse_htb_class_rate(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_tclass_parameters(c, network, |htb: &mut HierarchyTokenBucketClass| {
        let p = if c.lvalue == "Rate" {
            &mut htb.rate
        } else {
            &mut htb.ceil_rate
        };
        parse_setting(c, p, 0, parse_rate)
    })
}
