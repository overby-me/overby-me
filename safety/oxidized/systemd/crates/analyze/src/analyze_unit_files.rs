//! `src/analyze/analyze-unit-files.c`

use std::collections::BTreeMap;

use sd_basic::path_lookup::{LookupPathsFlags, lookup_paths_init_or_warn};
use sd_basic::strv::strv_fnmatch_or_empty;
use sd_basic::unit_file::unit_file_build_name_map;
use sd_basic::{Result, log_error_errno};

use crate::analyze::Args;

pub fn verb_unit_files(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let lp = lookup_paths_init_or_warn(args.runtime_scope, LookupPathsFlags::empty(), None)?;
    let (mut ids, mut names) = (None, None);
    unit_file_build_name_map(&lp, None, &mut ids, &mut names, None)
        .map_err(|e| log_error_errno!(e, "unit_file_build_name_map() failed"))?;

    let patterns = argv.get(1..).unwrap_or_default();
    let matches = |s: &str| strv_fnmatch_or_empty(patterns, s, libc::FNM_NOESCAPE);

    // C lists both in the order of its hash tables, which is another one every time.
    let ids: BTreeMap<_, _> = ids.unwrap_or_default().into_iter().collect();
    for (k, dst) in ids {
        if matches(&k) || matches(&dst) {
            println!("ids: {k} → {dst}");
        }
    }
    let names: BTreeMap<_, _> = names.unwrap_or_default().into_iter().collect();
    for (k, v) in names {
        if matches(&k) || v.iter().any(|s| matches(s)) {
            println!("aliases: {k} ← {}", v.join(", "));
        }
    }
    Ok(0)
}
