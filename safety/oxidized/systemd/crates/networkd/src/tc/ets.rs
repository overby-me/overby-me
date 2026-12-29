//! `ets.c`

use std::borrow::Cow;

use sd_basic::conf_log_errno_field;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::parse_util::{parse_size, safe_atou8};
use sd_netlink::linux::{TC_PRIO_MAX, TCQ_ETS_MAX_BANDS};
use sd_netlink::netlink_types_rtnl::*;

use super::qdisc::{QDiscVTable, config_parse_qdisc_parameters};
use super::section_error;
use crate::prelude::*;

#[derive(Clone, Default)]
pub struct EnhancedTransmissionSelection {
    /// Up to `TCQ_ETS_MAX_BANDS`, like the next two.
    n_bands: u8,
    n_strict: u8,
    quanta: Vec<u32>,
    /// Up to `TC_PRIO_MAX + 1`.
    prio: Vec<u8>,
}

impl QDiscVTable for EnhancedTransmissionSelection {
    fn tca_kind(&self) -> Cow<'static, str> {
        "ets".into()
    }

    fn fill_message(&self, _link: &Link, req: &mut Message) -> Result {
        req.open_container_union(TCA_OPTIONS, "ets")?;
        req.append_u8(TCA_ETS_NBANDS, self.n_bands)?;
        if self.n_strict > 0 {
            req.append_u8(TCA_ETS_NSTRICT, self.n_strict)?;
        }
        if !self.quanta.is_empty() {
            req.open_container(TCA_ETS_QUANTA)?;
            for quantum in &self.quanta {
                req.append_u32(TCA_ETS_QUANTA_BAND, *quantum)?;
            }
            req.close_container()?;
        }
        if !self.prio.is_empty() {
            req.open_container(TCA_ETS_PRIOMAP)?;
            for band in &self.prio {
                req.append_u8(TCA_ETS_PRIOMAP_BAND, *band)?;
            }
            req.close_container()?;
        }
        req.close_container()
    }

    fn verify(&mut self, section: &ConfigSection) -> Result {
        let error = |message| {
            Err(section_error(
                section,
                "EnhancedTransmissionSelection",
                message,
            ))
        };
        let n_used = usize::from(self.n_strict) + self.quanta.len();

        if self.n_bands == 0 {
            self.n_bands = n_used as u8;
        }
        if self.n_bands == 0 {
            return error("At least one of Band=, Strict=, or Quanta= must be specified.");
        }
        if usize::from(self.n_bands) < n_used {
            return error("Not enough total bands to cover all the strict bands and quanta.");
        }
        if self.prio.iter().any(|band| *band >= self.n_bands) {
            return error("PriorityMap= element is out of bands.");
        }
        Ok(())
    }
}

pub fn config_parse_ets_u8(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |ets: &mut EnhancedTransmissionSelection| {
        let ParseContext { lvalue, rvalue, .. } = c;
        let parsed = if rvalue.is_empty() {
            Ok(0)
        } else {
            safe_atou8(rvalue)
        };
        let v = match parsed {
            Ok(v) if usize::from(v) <= TCQ_ETS_MAX_BANDS => v,
            Ok(_) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Invalid '{lvalue}='. The value must be <= {TCQ_ETS_MAX_BANDS}, ignoring assignment: {rvalue}"
                );
                return false;
            }
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse '{lvalue}=', ignoring assignment: {rvalue}"
                );
                return false;
            }
        };
        let p = if *lvalue == "Bands" {
            &mut ets.n_bands
        } else {
            &mut ets.n_strict
        };
        *p = v;
        true
    })
}

/// The error of a call, if it was one that failed, and how the message begins.
type Refusal = (Option<Errno>, &'static str);

fn unparsable(e: Errno) -> Refusal {
    (Some(e), "Failed to parse")
}

/// Adds every word that `parse` accepts to the list, up to `max` of them. The empty string empties it.
fn parse_list<T>(
    c: &ParseContext<'_>,
    list: &mut Vec<T>,
    max: usize,
    what: &str,
    parse: impl Fn(&str) -> std::result::Result<T, Refusal>,
) {
    if c.rvalue.is_empty() {
        list.clear();
        return;
    }
    let lvalue = c.lvalue;
    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => word,
            Ok(None) => return,
            Err(e) => {
                conf_log_errno!(c, LOG_WARNING, e, "Failed to extract next value, ignoring");
                return;
            }
        };
        match parse(&word) {
            Err((e, what)) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "{what} '{lvalue}=', ignoring assignment: {word}"
                );
            }
            Ok(_) if list.len() >= max => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Too many {what} in '{lvalue}=', ignoring assignment: {word}"
                );
            }
            Ok(value) => list.push(value),
        }
    }
}

pub fn config_parse_ets_quanta(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |ets: &mut EnhancedTransmissionSelection| {
        parse_list(c, &mut ets.quanta, TCQ_ETS_MAX_BANDS, "quanta", |word| {
            let v = parse_size(word, 1024).map_err(unparsable)?;
            u32::try_from(v)
                .ok()
                .filter(|v| *v > 0)
                .ok_or((None, "Invalid"))
        });
        true
    })
}

pub fn config_parse_ets_prio(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    config_parse_qdisc_parameters(c, network, |ets: &mut EnhancedTransmissionSelection| {
        parse_list(c, &mut ets.prio, TC_PRIO_MAX + 1, "priomap", |word| {
            safe_atou8(word).map_err(unparsable)
        });
        true
    })
}
