use sd_basic::strv::strv_fnmatch_full;
use sd_basic::{Result, log_error_errno, log_warning};
use sd_varlink::Varlink;
use sd_varlink::json::{self, Value};
use sd_varlink::varlink_util::varlink_call_and_log;

use crate::Context;
use crate::networkctl_link_info::check_matched_patterns;
use crate::networkctl_util::{dump_json, varlink_connect_networkd};

fn describe(vl: &mut Varlink) -> Result<Value> {
    varlink_call_and_log(vl, "io.systemd.Network.Describe", Value::NULL)
}

fn dump_manager_description(c: &Context, vl: &mut Varlink) -> Result {
    dump_json(&describe(vl)?, c).map_err(|e| log_error_errno!(e, "Failed to dump json object"))
}

fn dump_link_description(c: &Context, vl: &mut Varlink, patterns: &[String]) -> Result {
    let v = describe(vl)?;
    let mut matched_patterns = vec![false; patterns.len()];
    let mut found = false;

    for i in v
        .get("Interfaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let matches = |s: &str| strv_fnmatch_full(patterns, s, 0);
        let index = i.get("Index").and_then(json::integer).unwrap_or(0);
        let name = i.get("Name").and_then(Value::as_str);
        let altnames = i
            .get("AlternativeNames")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        let pos = matches(&index.to_string())
            .or_else(|| name.and_then(matches))
            .or_else(|| altnames.filter_map(Value::as_str).find_map(matches));
        let Some(pos) = pos else { continue };

        matched_patterns[pos] = true;
        let _ = dump_json(i, c);
        found = true;
    }

    check_matched_patterns(patterns, &matched_patterns)?;
    if !found {
        log_warning!("No interfaces matched.");
    }
    Ok(())
}

/// Returns whether JSON was asked for, and that was all there is to do.
pub fn dump_description(c: &Context, args: &[String]) -> Result<bool> {
    if !c.json_format_flags.enabled() {
        return Ok(false);
    }
    let mut vl = varlink_connect_networkd()?;
    if c.all || args.len() <= 1 {
        dump_manager_description(c, &mut vl)?;
    } else {
        dump_link_description(c, &mut vl, &args[1..])?;
    }
    Ok(true)
}
