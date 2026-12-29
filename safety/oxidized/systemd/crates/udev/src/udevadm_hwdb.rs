// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/udevadm-hwdb.c`

use sd_basic::config::UDEVLIBEXECDIR;
use sd_basic::const_concat;
use sd_basic::{Errno, Result, log_notice};
use sd_hwdb::hwdb_util::{hwdb_bypass, hwdb_query, hwdb_update};
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, VERSION_WITH_V, option, option_long, option_namespace,
};

use crate::{common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-hwdb"),
    HELP,
    VERSION_WITH_V,
    option("u", "update", "", "Update the hardware database"),
    option(
        "s",
        "strict",
        "",
        "When updating, return non-zero exit value on any parsing error",
    ),
    option_long(
        "usr",
        "",
        const_concat!("Generate in ", UDEVLIBEXECDIR, " instead of /etc/udev"),
    ),
    option("t", "test", "MODALIAS", "Query database and print result"),
    option(
        "r",
        "root",
        "PATH",
        "Alternative root path in the filesystem",
    ),
    INTROSPECT_CLI,
];

#[derive(Default)]
struct Args {
    test: Option<String>,
    root: Option<String>,
    hwdb_bin_dir: Option<&'static str>,
    update: bool,
    strict: bool,
}

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut opts = verb_option_parser(argv, "udevadm-hwdb");
    while let Some(c) = opts.option_parse()? {
        match c {
            "update" => args.update = true,
            "strict" => args.strict = true,
            "usr" => args.hwdb_bin_dir = Some(UDEVLIBEXECDIR),
            "test" => args.test = Some(opts.arg().to_owned()),
            "root" => args.root = Some(opts.arg().to_owned()),
            _ => return common_option(c, "hwdb"),
        }
    }
    Ok(Some(args))
}

pub fn verb_hwdb_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if !args.update && args.test.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Either --update or --test must be used."
        ));
    }

    log_notice!("udevadm hwdb is deprecated. Use systemd-hwdb instead.");

    if args.update && !hwdb_bypass() {
        hwdb_update(args.root.as_deref(), args.hwdb_bin_dir, args.strict, true)?;
    }
    if let Some(modalias) = &args.test {
        hwdb_query(modalias, args.root.as_deref())?;
    }
    Ok(0)
}
