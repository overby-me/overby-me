//! The values the PCRs may have at the next boot, from all combinations of the variants of components.

use sd_basic::stdio::stdout;
use std::collections::HashSet;

use sd_basic::ansi_color::{ansi_grey, ansi_normal, ansi_underline};
use sd_basic::hexdecoct::hexmem;
use sd_basic::log::{LOG_ERR, LOG_NOTICE};
use sd_basic::{Errno, Result, log_debug, log_full, log_info, log_notice};
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;
use sd_tpm2::tpm2_util::*;
use sd_tpm2::tss::*;
use sd_varlink::json::{self, Builder};

use crate::Args;
use crate::event_log::{EventLog, EventLogComponentVariant, event_log_load_and_process, extend};

/// The PCRs to use if the user did not choose. PCR 12 is not among them, since our policy is measured there, which would
/// be a loop.
pub const DEFAULT_PCR_MASK: u32 = 1 << TPM2_PCR_PLATFORM_CODE
    | 1 << TPM2_PCR_PLATFORM_CONFIG
    | 1 << TPM2_PCR_EXTERNAL_CODE
    | 1 << TPM2_PCR_EXTERNAL_CONFIG
    | 1 << TPM2_PCR_BOOT_LOADER_CODE
    | 1 << TPM2_PCR_BOOT_LOADER_CONFIG
    | 1 << TPM2_PCR_SECURE_BOOT_POLICY
    | 1 << TPM2_PCR_KERNEL_BOOT
    | 1 << TPM2_PCR_SYSEXTS
    | 1 << TPM2_PCR_SHIM_POLICY
    | 1 << TPM2_PCR_SYSTEM_IDENTITY;

/// Drops the PCRs we cannot vouch for: the value is not the one of the log, there are measurements that belong to no
/// component, or there are none of a component. With --strict= that is an error (`ENOEXEC`).
pub fn event_log_reduce_to_safe_pcrs(args: &Args, el: &EventLog, pcrs: &mut u32) -> Result<()> {
    let (mut dropped, mut kept) = (Vec::new(), Vec::new());
    for pcr in pcrs_in_mask(*pcrs) {
        let name = tpm2_pcr_index_to_string(pcr);
        let text = format!("{pcr} ({})", name.unwrap_or("n/a"));
        let listed = format!("{pcr} ({})", name.unwrap_or("(null)"));
        let register = &el.registers[pcr as usize];
        let problem = if !register.checks_out() {
            "value does not match event log"
        } else if !register.fully_recognized {
            "event log contains unrecognized measurements"
        } else if el.missing_component_pcrs & 1 << pcr != 0 {
            "is touched by component we can't find in event log"
        } else {
            log_debug!(
                "PCR {text} matches event log and fully consists of recognized measurements. Including in set of PCRs."
            );
            kept.push(listed);
            continue;
        };
        log_notice!("PCR {text} {problem}. Removing from set of PCRs.");
        *pcrs &= !(1 << pcr);
        dropped.push(listed);
    }

    let failure = args.strict && !dropped.is_empty();
    if dropped.is_empty() {
        log_debug!("No PCRs dropped from protection mask.");
    } else {
        log_full!(
            if failure { LOG_ERR } else { LOG_NOTICE },
            "PCRs dropped from protection mask: {}",
            dropped.join(", ")
        );
    }
    if kept.is_empty() {
        log_notice!("No PCRs kept in protection mask.");
    } else {
        log_notice!("PCRs in protection mask: {}", kept.join(", "));
    }
    if failure { Err(Errno::ENOEXEC) } else { Ok(()) }
}

/// What `result` is after the measurements of `variant`. A bank that not all records have becomes unknown.
fn event_log_component_variant_calculate(
    result: &mut Tpm2PCRPredictionResult,
    variant: &EventLogComponentVariant,
    pcr: u32,
) -> Result<()> {
    for record in variant.records.iter().filter(|r| r.pcr() == Some(pcr)) {
        for (value, algorithm) in result.hash.iter_mut().zip(TPM2_HASH_ALGORITHMS) {
            if value.is_empty() {
                continue;
            }
            match record.find_bank(algorithm) {
                None => value.clear(),
                Some(b) if b.hash.len() != value.len() => {
                    return Err(log_error_synthetic!(
                        Errno::EBADMSG,
                        "Component file {} has a digest of wrong size, refusing.",
                        variant.path
                    ));
                }
                Some(b) => extend(algorithm, value, &b.hash)?,
            }
        }
    }
    Ok(())
}

struct Prediction<'a> {
    args: &'a Args,
    el: &'a EventLog,
    pcr: u32,
    /// Where we have been: from there on nothing new can be found, and there are many ways to get to the same value.
    visited: HashSet<(usize, Tpm2PCRPredictionResult)>,
}

impl Prediction<'_> {
    fn add_result(
        &self,
        context: &mut Tpm2PCRPrediction,
        result: &Tpm2PCRPredictionResult,
        path: &str,
    ) {
        let results = &mut context.results[self.pcr as usize];
        if results.insert(result.clone()) {
            log_debug!(
                "Added prediction result {} for PCR {} (path: {path})",
                results.len(),
                self.pcr
            );
        }
    }

    /// Tries all variants of the component and of those after it. The value is recorded at each component between the
    /// two locations: the policy has to be valid at all of these points of the boot.
    fn predict(
        &mut self,
        context: &mut Tpm2PCRPrediction,
        parent_result: &Tpm2PCRPredictionResult,
        component_index: usize,
        path: &str,
    ) -> Result<()> {
        if !self
            .visited
            .insert((component_index, parent_result.clone()))
        {
            return Ok(());
        }
        let el = self.el;
        let past =
            |location: &Option<String>, id: &str| location.as_deref().is_some_and(|l| id > l);
        let component = match el.components.get(component_index) {
            Some(c) if !past(&self.args.location_end, &c.id) => c,
            _ => {
                self.add_result(context, parent_result, path);
                return Ok(());
            }
        };
        if past(&self.args.location_start, &component.id) {
            self.add_result(context, parent_result, path);
        }
        for variant in &component.variants {
            let mut subpath = path.to_owned();
            if !subpath.is_empty() {
                subpath.push(':');
            }
            subpath.push_str(&component.id);
            if component.id != variant.id {
                subpath.push('@');
                subpath.push_str(&variant.id);
            }
            let mut result = parent_result.clone();
            event_log_component_variant_calculate(&mut result, variant, self.pcr)?;
            self.predict(context, &result, component_index + 1, &subpath)?;
        }
        Ok(())
    }
}

pub fn tpm2_pcr_prediction_run(
    args: &Args,
    el: &EventLog,
    context: &mut Tpm2PCRPrediction,
) -> Result<()> {
    for pcr in pcrs_in_mask(context.pcrs) {
        let mut result = Tpm2PCRPredictionResult::default();
        for (value, algorithm) in result.hash.iter_mut().zip(TPM2_HASH_ALGORITHMS) {
            *value = el.initial_pcr_state(pcr, tpm2_hash_alg_to_size(algorithm)?);
        }
        Prediction {
            args,
            el,
            pcr,
            visited: HashSet::new(),
        }
        .predict(context, &result, 0, "")?;
    }
    Ok(())
}

fn event_log_calculate_component_combinations(el: &EventLog) -> Result<isize> {
    el.components
        .iter()
        .try_fold(1isize, |count, c| {
            count.checked_mul(isize::try_from(c.variants.len()).ok()?)
        })
        .ok_or_else(|| log_error_synthetic!(Errno::E2BIG, "Too many component combinations."))
}

fn event_log_show_predictions(
    args: &Args,
    context: &Tpm2PCRPrediction,
    algorithm: TPM2_ALG_ID,
) -> Result<()> {
    pager_open(args.pager_flags);
    if args.json_format_flags.enabled() {
        let mut j = Builder::new();
        for alg in TPM2_HASH_ALGORITHMS {
            let name = tpm2_hash_alg_to_string(alg).unwrap_or_default();
            j = j.non_empty(name, tpm2_pcr_prediction_to_json(context, alg)?);
        }
        let _ = json::dump(Some(&j.build()), args.json_format_flags, &mut stdout());
        return Ok(());
    }

    let alg = tpm2_hash_alg_to_string(algorithm).unwrap_or_default();
    for pcr in pcrs_in_mask(context.pcrs) {
        let name = tpm2_pcr_index_to_string(pcr).unwrap_or("(null)");
        let results = &context.results[pcr as usize];
        if results.is_empty() {
            println!("No results for PCR {pcr} ({name}).");
            continue;
        }
        println!(
            "{}Results for PCR {pcr} ({name}):{}",
            ansi_underline(),
            ansi_normal()
        );
        for hash in results.iter().filter_map(|r| r.get_hash(algorithm)) {
            println!(
                "  {}{alg:<6}:{} {}",
                ansi_grey(),
                ansi_normal(),
                hexmem(hash)
            );
        }
    }
    Ok(())
}

pub fn verb_predict(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let mut context = Tpm2PCRPrediction {
        pcrs: if args.pcr_mask != 0 {
            args.pcr_mask
        } else {
            DEFAULT_PCR_MASK
        },
        ..Tpm2PCRPrediction::default()
    };
    let el = event_log_load_and_process(args)?;
    let count = event_log_calculate_component_combinations(&el)?;
    log_info!("{count} combinations of components.");
    event_log_reduce_to_safe_pcrs(args, &el, &mut context.pcrs)?;
    tpm2_pcr_prediction_run(args, &el, &mut context)?;
    event_log_show_predictions(
        args,
        &context,
        el.primary_algorithm.unwrap_or(TPM2_ALG_SHA256),
    )?;
    Ok(0)
}

#[cfg(test)]
#[path = "tests/predict.rs"]
mod tests;
