//! `src/analyze/analyze-unit-paths.c`

use sd_basic::Result;
use sd_basic::path_lookup::{LookupPathsFlags, lookup_paths_init_or_warn};

use crate::analyze::Args;

pub fn verb_unit_paths(_argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let paths = lookup_paths_init_or_warn(args.runtime_scope, LookupPathsFlags::empty(), None)?;
    for p in &paths.search_path {
        println!("{p}");
    }
    Ok(0)
}
