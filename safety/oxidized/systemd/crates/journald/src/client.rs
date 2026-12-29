//! `src/journal/journald-client.c`: `LogFilterPatterns=`

use sd_basic::cgroup_util::{cg_get_xattr, cg_path_get_unit_path};
use sd_basic::errno::errno_is_xattr_absent;
use sd_basic::nulstr_util::strv_parse_nulstr;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_journal::log_debug_synthetic;
use sd_journal::pcre2_util::{
    Pattern, PatternCompileCase, pattern_compile_and_log, pattern_matches_and_log,
};

use crate::context::ClientContext;

/// The attribute belongs to the user if the cgroup was delegated, and a short pattern can become a long program.
const PATTERNS_SIZE_MAX: usize = 64 * 1024 * 1024;

fn client_parse_log_filter_nulstr(nulstr: &[u8]) -> Result<Vec<Pattern>> {
    let mut size = 0;
    strv_parse_nulstr(nulstr)
        .into_iter()
        .map(|p| {
            let p = std::str::from_utf8(p).ok().ok_or(Errno::EINVAL)?;
            let p = pattern_compile_and_log(p, PatternCompileCase::Auto)?;
            size += p.size();
            if size > PATTERNS_SIZE_MAX {
                return Err(log_debug_synthetic!(
                    Errno::E2BIG,
                    "The patterns in the user.journald_log_filter_patterns attribute take too much memory."
                ));
            }
            Ok(p)
        })
        .collect()
}

pub fn client_context_read_log_filter_patterns(c: &mut ClientContext, cgroup: &str) -> Result {
    let unit_cgroup = cg_path_get_unit_path(cgroup)
        .map_err(|e| log_debug_errno!(e, "Failed to get the unit's cgroup path for {cgroup}"))?;

    let xattr = match cg_get_xattr(&unit_cgroup, "user.journald_log_filter_patterns") {
        Ok(xattr) => xattr,
        Err(e) if errno_is_xattr_absent(e) => {
            c.log_filter_allowed_patterns.clear();
            c.log_filter_denied_patterns.clear();
            return Ok(());
        }
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to get user.journald_log_filter_patterns xattr for {unit_cgroup}"
            ));
        }
    };

    // The list of allowed patterns, 0xff, and the list of denied ones, each with a NUL between two patterns, but
    // none at the end. The 0xff is there even if a list is empty.
    let Some(i) = xattr.iter().position(|c| *c == 0xff) else {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "Missing delimiter in cgroup user.journald_log_filter_patterns attribute."
        ));
    };
    let allow_list = client_parse_log_filter_nulstr(&xattr[..i])?;
    let deny_list = client_parse_log_filter_nulstr(&xattr[i + 1..])?;

    c.log_filter_allowed_patterns = allow_list;
    c.log_filter_denied_patterns = deny_list;
    Ok(())
}

pub fn client_context_check_keep_log(c: Option<&ClientContext>, message: &[u8]) -> bool {
    let Some(c) = c else { return true };
    let matches = |p: &Pattern| matches!(pattern_matches_and_log(p, message), Ok(Some(_)));

    if c.log_filter_denied_patterns.iter().any(matches) {
        return false;
    }
    c.log_filter_allowed_patterns.is_empty() || c.log_filter_allowed_patterns.iter().any(matches)
}

#[cfg(test)]
#[path = "tests/client.rs"]
mod tests;
