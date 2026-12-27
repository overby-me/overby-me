//! `src/analyze/analyze-cat-config.c`

use sd_basic::path_util::{path_is_absolute, path_startswith_set};
use sd_basic::{Errno, Result};
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;
use sd_shared::pretty_print::{CONF_PATH_PREFIXES, CatFlags, conf_files_cat, print_separator};

use crate::analyze::Args;

pub fn verb_cat_config(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    pager_open(args.pager_flags);

    for (i, arg) in argv.iter().enumerate().skip(1) {
        if i > 1 {
            print_separator();
        }
        let t = if path_is_absolute(arg) {
            path_startswith_set(arg, &CONF_PATH_PREFIXES).ok_or_else(|| {
                log_error_synthetic!(
                    Errno::EINVAL,
                    "Path {arg} does not start with any known prefix."
                )
            })?
        } else {
            arg
        };
        conf_files_cat(
            args.root.as_deref(),
            t,
            args.cat_flags | CatFlags::FORMAT_HAS_SECTIONS,
        )?;
    }
    Ok(0)
}
