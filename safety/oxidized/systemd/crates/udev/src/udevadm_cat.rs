//! `src/udev/udevadm-cat.c`

use sd_basic::{Errno, Result};
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, VERSION_WITH_V, option_long, option_namespace,
};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::pretty_print::{CatFlags, cat_files_full, conf_files_cat};

use crate::udevadm_util::search_rules_files;
use crate::{common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-cat"),
    HELP,
    VERSION_WITH_V,
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("tldr", "", "Skip comments and empty lines"),
    option_long("config", "", "Show udev.conf rather than udev rules files"),
    INTROSPECT_CLI,
];

struct Args {
    root: Option<String>,
    cat_flags: CatFlags,
    config: bool,
    files: Vec<String>,
}

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args {
        root: None,
        cat_flags: CatFlags::CONFIG_OFF,
        config: false,
        files: Vec::new(),
    };
    let mut opts = verb_option_parser(argv, "udevadm-cat");
    while let Some(c) = opts.option_parse()? {
        match c {
            "root" => args.root = parse_path_argument(opts.arg(), true)?,
            "tldr" => args.cat_flags = CatFlags::TLDR,
            "config" => args.config = true,
            _ => return common_option(c, "cat"),
        }
    }
    args.files = opts.args();
    if args.config && !args.files.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Combination of --config and FILEs is not supported."
        ));
    }
    Ok(Some(args))
}

pub fn verb_cat_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    let root = args.root.as_deref();
    if args.config {
        conf_files_cat(root, "udev/udev.conf", args.cat_flags)?;
    } else {
        // Rules files have no drop-ins, so several of them can pass as such.
        cat_files_full(
            None,
            &search_rules_files(&args.files, root)?,
            args.cat_flags,
        )?;
    }
    Ok(0)
}
