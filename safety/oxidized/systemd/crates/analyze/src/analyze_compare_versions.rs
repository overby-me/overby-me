//! `src/analyze/analyze-compare-versions.c`

use std::cmp::Ordering;

use sd_basic::compare_operator::{
    CompareOperatorParseFlags, parse_compare_operator, version_or_fnmatch_compare,
};
use sd_basic::string_util::{
    VersionFlags, comparison_operator, strverscmp_improved, version_is_valid,
};
use sd_basic::{Errno, Result, log_error_errno, log_warning};
use sd_shared::log_error_synthetic;

use crate::analyze::Args;

pub fn verb_compare_versions(argv: &[String], _data: usize, _args: &mut Args) -> Result<i32> {
    let (v1, operator, v2) = match argv {
        [_, v1, v2] => (v1.as_str(), None, v2.as_str()),
        [_, v1, operator, v2] => (v1.as_str(), Some(operator.as_str()), v2.as_str()),
        _ => return Err(Errno::EINVAL),
    };

    // Only a warning, since what the comparison makes of an invalid string is still of interest.
    for (i, v) in [(1, v1), (2, v2)] {
        if !version_is_valid(v, VersionFlags::all()) {
            log_warning!(
                "Version string {i} contains disallowed characters, they will be treated as separators: {v}"
            );
        }
    }

    let Some(mut op) = operator else {
        let r = strverscmp_improved(v1, v2);
        let shown = |v: &str| if v.is_empty() { "''" } else { v }.to_string();
        println!("{} {} {}", shown(v1), comparison_operator(r), shown(v2));
        // The exit status of rpmdev-vercmp.
        return Ok(match r {
            Ordering::Less => 12,
            Ordering::Equal => 0,
            Ordering::Greater => 11,
        });
    };

    let operator = parse_compare_operator(&mut op, CompareOperatorParseFlags::ALLOW_TEXTUAL)
        .filter(|_| op.is_empty())
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Unknown operator \"{op}\"."))?;
    let r = version_or_fnmatch_compare(operator, v1, v2)
        .map_err(|e| log_error_errno!(e, "Failed to compare versions"))?;
    Ok(if r {
        libc::EXIT_SUCCESS
    } else {
        libc::EXIT_FAILURE
    })
}
