//! `src/udev/udevadm-verify.c`

use sd_basic::conf_files::ConfFile;
use sd_basic::log::{LOG_ERR, LOG_NOTICE, LOG_WARNING};
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::ansi_color::{ansi_highlight, ansi_highlight_red, ansi_normal};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, RESOLVE_NAMES, VERSION_WITH_V, option_long, option_namespace,
};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::{log_error_synthetic, log_full_synthetic};
use systemd_udev::udev_def::ResolveNameTiming;
use systemd_udev::udev_rules::{
    UdevRules, udev_rule_file_get_issues, udev_rules_new, udev_rules_parse_file,
};

use crate::udevadm_util::{parse_resolve_name_timing, search_rules_files};
use crate::{common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-verify"),
    HELP,
    VERSION_WITH_V,
    RESOLVE_NAMES,
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("no-summary", "", "Do not show summary"),
    option_long("no-style", "", "Ignore style issues"),
    INTROSPECT_CLI,
];

struct Args {
    resolve_name_timing: ResolveNameTiming,
    root: Option<String>,
    summary: bool,
    style: bool,
    files: Vec<String>,
}

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args {
        resolve_name_timing: ResolveNameTiming::Early,
        root: None,
        summary: true,
        style: true,
        files: Vec::new(),
    };
    let mut opts = verb_option_parser(argv, "udevadm-verify");
    while let Some(c) = opts.option_parse()? {
        match c {
            "resolve-names" => match parse_resolve_name_timing(opts.arg())? {
                Some(timing) => args.resolve_name_timing = timing,
                None => return Ok(None),
            },
            "root" => args.root = parse_path_argument(opts.arg(), true)?,
            "no-summary" => args.summary = false,
            "no-style" => args.style = false,
            _ => return common_option(c, "verify"),
        }
    }
    args.files = opts.args();
    Ok(Some(args))
}

fn verify_rules_file(rules: &mut UdevRules, c: &ConfFile, style: bool) -> Result {
    let path = &c.original_path;
    let file = udev_rules_parse_file(rules, c, true)
        .map_err(|e| log_error_errno!(e, "Failed to parse rules file {path}"))?;

    let issues = udev_rule_file_get_issues(rules, file);
    if issues & (1 << LOG_ERR | 1 << LOG_WARNING) != 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "{path}: udev rules check failed."
        ));
    }
    if style && issues & 1 << LOG_NOTICE != 0 {
        return Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::EINVAL,
            "{path}: udev rules have style issues."
        ));
    }
    Ok(())
}

fn verify_rules(rules: &mut UdevRules, files: &[ConfFile], args: &Args) -> Result {
    let results: Vec<Result> = files
        .iter()
        .map(|c| verify_rules_file(rules, c, args.style))
        .collect();
    if args.summary {
        let fail_count = results.iter().filter(|r| r.is_err()).count();
        let (red, normal) = if fail_count > 0 {
            (ansi_highlight_red(), ansi_normal())
        } else {
            ("", "")
        };
        println!(
            "\n{}{} udev rules files have been checked.{}\n  Success: {}\n{red}  Fail:    {fail_count}{normal}",
            ansi_highlight(),
            results.len(),
            ansi_normal(),
            results.len() - fail_count
        );
    }
    results.into_iter().collect()
}

pub fn verb_verify_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    let files = search_rules_files(&args.files, args.root.as_deref())?;
    verify_rules(&mut udev_rules_new(args.resolve_name_timing), &files, &args)?;
    Ok(0)
}
