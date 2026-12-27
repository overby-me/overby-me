//! `teql.c`

use std::borrow::Cow;

use sd_basic::parse_util::safe_atou;

use super::parse_setting;
use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use crate::networkd_link::link_is_ready_to_configure_by_name;
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct TrivialLinkEqualizer {
    id: u32,
}

impl QDiscVTable for TrivialLinkEqualizer {
    /// Each of them is a kind of its own, and an interface of the same name.
    fn tca_kind(&self) -> Cow<'static, str> {
        format!("teql{}", self.id).into()
    }

    fn is_ready(&self, m: &Manager) -> bool {
        link_is_ready_to_configure_by_name(m, &self.tca_kind(), true)
    }
}

pub fn config_parse_teql_id(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |teql: &mut TrivialLinkEqualizer| {
        let valid = parse_setting(c, &mut teql.id, 0, safe_atou);
        if valid && i32::try_from(teql.id).is_err() {
            // Not ignored, in spite of the message.
            conf_log!(
                c,
                LOG_WARNING,
                "'{}=' is too large, ignoring assignment: {}",
                c.lvalue,
                c.rvalue
            );
        }
        valid
    })
}
