//! `gred.c`

use std::borrow::Cow;

use sd_basic::parse_util::{parse_tristate, safe_atou};
use sd_netlink::linux::MAX_DPs;
use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::{parse_setting, section_error};
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct GenericRandomEarlyDetection {
    virtual_queues: u32,
    default_virtual_queue: u32,
    grio: Option<bool>,
}

impl QDiscVTable for GenericRandomEarlyDetection {
    fn tca_kind(&self) -> Cow<'static, str> {
        "gred".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        // struct tc_gred_sopt. Unset is -1 in C, so that the kernel enables it.
        let mut opt = [self.virtual_queues, self.default_virtual_queue, 0]
            .map(u32::to_ne_bytes)
            .concat();
        opt[8] = self.grio.map_or(u8::MAX, u8::from);

        req.open_container_union(TCA_OPTIONS, "gred")?;
        req.append_data(TCA_GRED_DPS, &opt)?;
        req.close_container()
    }

    fn verify(&mut self, section: &ConfigSection) -> Result {
        if self.default_virtual_queue >= self.virtual_queues {
            return Err(section_error(
                section,
                "GenericRandomEarlyDetection",
                "DefaultVirtualQueue= must be less than VirtualQueues=.",
            ));
        }
        Ok(())
    }
}

pub fn config_parse_gred_u32(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |gred: &mut GenericRandomEarlyDetection| {
        let p = if c.lvalue == "VirtualQueues" {
            &mut gred.virtual_queues
        } else {
            &mut gred.default_virtual_queue
        };
        let valid = parse_setting(c, p, 0, safe_atou);
        if valid && *p as usize > MAX_DPs {
            // Not ignored, in spite of the message. The kernel refuses it.
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid '{}=', ignoring assignment: {}",
                c.lvalue,
                c.rvalue
            );
        }
        valid
    })
}

pub fn config_parse_gred_bool(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |gred: &mut GenericRandomEarlyDetection| {
        parse_setting(c, &mut gred.grio, None, parse_tristate)
    })
}
