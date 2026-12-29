//! `src/analyze/analyze-condition.c`

use sd_basic::condition::{
    Condition, ConditionLogger, ConditionToString, assert_type_from_string, assert_type_to_string,
    condition_takes_path, condition_test_list, condition_type_from_string,
    condition_type_to_string,
};
use sd_basic::conf_parser::ParseContext;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE, Record, log_dispatch, log_enabled};
use sd_basic::string_util::WHITESPACE;
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_full};
use sd_shared::log_error_synthetic;
use systemd_core::load_fragment::{
    Field, config_parse_unit_condition_path, config_parse_unit_condition_string,
};
use systemd_core::log_unit::unit_log_field;
use systemd_core::manager::{Manager, ManagerTestRunFlags, manager_load_startable_unit_or_warn};
use systemd_core::unit::{UnitIdx, unit_new_for_name};

use crate::analyze::Args;
use crate::analyze_verify_util::{
    verify_prepare_filename, verify_set_unit_path, with_test_manager,
};

fn parse_condition(m: &mut Manager, u: UnitIdx, line: &str) -> Result {
    let is_whitespace = |c| WHITESPACE.contains(c);
    let line = line.trim_start_matches(is_whitespace);
    let cannot_parse = || log_error_synthetic!(Errno::EINVAL, "Cannot parse \"{line}\".");

    let (type_string, val) = line.split_once('=').ok_or_else(cannot_parse)?;
    let type_string = type_string.trim_end_matches(is_whitespace);
    let (target, condition_type): (Field<Vec<Condition>>, _) =
        if type_string.starts_with("Condition") {
            (
                |u| &mut u.conditions,
                condition_type_from_string(type_string),
            )
        } else {
            (|u| &mut u.asserts, assert_type_from_string(type_string))
        };
    let condition_type = condition_type
        .ok_or_else(|| log_error_errno_field!(Errno::EINVAL, "Cannot parse \"{line}\"."))?;

    let callback = if condition_takes_path(condition_type) {
        config_parse_unit_condition_path
    } else {
        config_parse_unit_condition_string
    };
    let context = ParseContext {
        unit: None,
        filename: "(cmdline)",
        line: 0,
        section: None,
        section_line: 0,
        lvalue: type_string,
        ltype: condition_type as i32,
        rvalue: val.trim_start_matches(is_whitespace),
    };
    callback(&context, m, u, target).map(drop)
}

/// Whether all of them apply. Says so, and why, unless the user wants it quiet.
fn test_list(
    m: &mut Manager,
    u: UnitIdx,
    quiet: bool,
    list: fn(&mut systemd_core::unit::Unit) -> &mut Vec<Condition>,
    to_string: ConditionToString,
    what: &str,
) -> bool {
    let id = m[u].id.clone();
    let field = unit_log_field(m);
    let mut log_helper = |level: i32, error: Option<Errno>, message: &str| {
        // What is for debugging elsewhere is what the user asked for here.
        let level = level.min(LOG_INFO);
        if log_enabled(level) {
            log_dispatch(&Record {
                level,
                error: error.map_or(0, |e| e as i32),
                file: file!(),
                line: line!(),
                func: module_path!(),
                prefix: Some(&id),
                message,
                fields: &[(field, &id)],
                extra: &[],
            });
        }
    };
    let logger: Option<ConditionLogger<'_>> = if quiet { None } else { Some(&mut log_helper) };

    let env: Vec<String> = std::env::vars_os()
        .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
        .collect();
    let list = list(&mut m[u]);
    let r = condition_test_list(list, &env, to_string, logger).unwrap_or(false);
    if !list.is_empty() {
        log_full!(
            if quiet { LOG_DEBUG } else { LOG_NOTICE },
            "{what} {}.",
            if r { "succeeded" } else { "failed" }
        );
    }
    r
}

pub fn verb_condition(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    if let Some(unit) = &args.unit {
        verify_set_unit_path(std::slice::from_ref(unit))
            .map_err(|e| log_error_errno!(e, "Failed to set unit load path"))?;
    }

    let flags = ManagerTestRunFlags::MINIMAL | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
    with_test_manager(args.runtime_scope, flags, args.root.as_deref(), |m| {
        let u = match &args.unit {
            Some(unit) => {
                let prepared = verify_prepare_filename(unit, &args.instance)
                    .map_err(|e| log_error_errno!(e, "Failed to prepare filename {unit}"))?;
                manager_load_startable_unit_or_warn(m, None, Some(&prepared), LOG_ERR)?
            }
            None => {
                let u = unit_new_for_name(m, "test.service")
                    .map_err(|e| log_error_errno!(e, "Failed to create test.service"))?;
                for line in &argv[1..] {
                    parse_condition(m, u, line)?;
                }
                u
            }
        };

        let quiet = args.quiet;
        let asserts = test_list(
            m,
            u,
            quiet,
            |u| &mut u.asserts,
            assert_type_to_string,
            "Asserts",
        );
        let conditions = test_list(
            m,
            u,
            quiet,
            |u| &mut u.conditions,
            condition_type_to_string,
            "Conditions",
        );
        if asserts && conditions {
            Ok(0)
        } else {
            Err(Errno::EIO)
        }
    })
}
