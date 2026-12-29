// SPDX-License-Identifier: LGPL-2.1-or-later

//! iocost: `src/udev/iocost/iocost.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::cgroup_util::cg_set_attribute;
use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigTableItem, config_item_table_lookup, config_parse, config_parse_string,
};
use sd_basic::devnum_util::format_devnum;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO};
use sd_basic::strv::strv_split;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info};
use sd_device::{
    Device, log_device_debug, log_device_debug_errno_field, log_device_error,
    log_device_error_errno, log_device_error_errno_field, log_device_full_errno,
    log_device_full_errno_field, log_device_info,
};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;

/// The solution to prefer.
type TargetSolution = String;

const ITEMS: &[Item<TargetSolution>] = &[
    command(CommandDescription {
        names: &["iocost"],
        abstract_: "Set up iocost model and qos solutions for block devices.",
        man_pages: &["iocost.conf(5)"],
        ..CommandDescription::EMPTY
    }),
    verb(
        verb_help,
        "help",
        &[],
        VERB_ANY,
        VERB_ANY,
        VerbFlags::empty(),
        "",
    ),
    verb(
        verb_query,
        "query",
        &["PATH"],
        2,
        2,
        VerbFlags::empty(),
        "Query the known solution for the device",
    ),
    verb(
        verb_apply,
        "apply",
        &["PATH [SOLUTION]"],
        2,
        3,
        VerbFlags::empty(),
        "Apply solution for the device if found, do nothing otherwise",
    ),
];

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<TargetSolution> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn parse_config() -> Result<TargetSolution> {
    let mut target_solution = None;
    let table = [ConfigTableItem {
        section: Some("IOCost"),
        lvalue: "TargetSolution",
        parse: config_parse_string,
        ltype: 0,
    }];
    config_parse(
        None,
        "/etc/udev/iocost.conf",
        None,
        Some(&["IOCost"]),
        &config_item_table_lookup(&table),
        ConfigParseFlags::WARN,
        &mut target_solution,
    )?;
    let target_solution = target_solution.unwrap_or_else(|| "naive".to_string());
    log_debug!("Target solution: {target_solution}");
    Ok(target_solution)
}

/// Returns the solutions, and which of them to take. `ENOENT` if there are none.
fn get_known_solutions(
    device: &Device,
    target_solution: &str,
    log_level: i32,
) -> Result<(Vec<String>, String)> {
    let value = device.property_value("IOCOST_SOLUTIONS").map_err(|e| {
        if e == Errno::ENOENT {
            log_device_full_errno_field!(
                device,
                log_level,
                Errno::ENOENT,
                "No iocost solution found for device."
            );
            e
        } else {
            log_device_error_errno!(device, e, "Failed to query solutions from device")
        }
    })?;

    let solutions = strv_split(&value, None);
    let Some(first) = solutions.first() else {
        log_device_error!(device, "IOCOST_SOLUTIONS exists in hwdb but is empty.");
        return Err(Errno::EINVAL);
    };

    let selected = if solutions.iter().any(|s| s == target_solution) {
        log_device_debug!(
            device,
            "Selected solution based on target solution: {target_solution}"
        );
        target_solution.to_string()
    } else {
        log_device_debug!(device, "Selected first available solution: {first}");
        first.clone()
    };
    Ok((solutions, selected))
}

/// Returns model and QoS, `ENOENT` if they are not known.
fn query_named_solution(device: &Device, name: &str) -> Result<(String, String)> {
    let upper_name = name.to_ascii_uppercase().replace('-', "_");
    let query = |key: String, what: &str| {
        device.property_value(&key).map_err(|e| {
            if e == Errno::ENOENT {
                log_device_debug_errno_field!(
                    device,
                    Errno::ENOENT,
                    "No value found for key {key}, skipping iocost logic."
                );
                e
            } else {
                log_device_error_errno!(
                    device,
                    e,
                    "Failed to obtain {what} for iocost solution from device"
                )
            }
        })
    };
    let qos = query(format!("IOCOST_QOS_{upper_name}"), "QoS")?;
    let model = query(format!("IOCOST_MODEL_{upper_name}"), "model")?;
    Ok((model, qos))
}

/// What the kernel does not support is left out.
fn set_attribute(device: &Device, attribute: &str, value: &str) -> Result {
    cg_set_attribute("", attribute, value).inspect_err(|e| {
        let level = if *e == Errno::ENOENT {
            LOG_DEBUG
        } else {
            LOG_ERR
        };
        log_device_full_errno!(device, level, *e, "Failed to set {attribute}");
    })
}

fn apply_solution_for_path(path: &str, name: Option<&str>, target_solution: &str) -> Result {
    let device =
        Device::new_from_path(path).map_err(|e| log_error_errno!(e, "Error looking up device"))?;
    let devnum = device
        .devnum()
        .map_err(|e| log_device_error_errno!(&device, e, "Error getting devnum"))?;
    let devnum = format_devnum(devnum);

    let apply = || {
        let name = match name {
            Some(name) => name.to_string(),
            None => get_known_solutions(&device, target_solution, LOG_DEBUG)?.1,
        };
        let (model, qos) = query_named_solution(&device, &name)?;

        let qos = format!("{devnum} enable=1 ctrl=user {qos}");
        let model = format!("{devnum} model=linear ctrl=user {model}");
        log_debug!(
            "Applying iocost parameters to {path} using solution '{name}'\n\tio.cost.qos: {qos}\n\tio.cost.model: {model}\n"
        );
        set_attribute(&device, "io.cost.qos", &qos)?;
        set_attribute(&device, "io.cost.model", &model)
    };
    match apply() {
        Err(Errno::ENOENT) => Ok(()),
        r => r,
    }
}

fn query_solutions_for_path(path: &str, target_solution: &str) -> Result {
    let device =
        Device::new_from_path(path).map_err(|e| log_error_errno!(e, "Error looking up device"))?;

    let model_name = match device.model_string() {
        Ok(name) => name,
        Err(Errno::ENOENT) => {
            log_device_info!(&device, "Device model not found");
            return Ok(());
        }
        Err(e) => {
            log_device_error_errno_field!(&device, e, "Model name for device {path} is unknown");
            return Err(e);
        }
    };

    let (solutions, selected_solution) =
        match get_known_solutions(&device, target_solution, LOG_INFO) {
            Err(Errno::ENOENT) => return Ok(()),
            r => r?,
        };

    log_info!(
        "Known solutions for {path} model name: \"{model_name}\"\n\
         Preferred solution: {target_solution}\n\
         Solution that would be applied: {selected_solution}"
    );
    for s in solutions {
        if let Ok((model, qos)) = query_named_solution(&device, &s) {
            log_info!("{s}: io.cost.qos: {qos}\n{s}: io.cost.model: {model}");
        }
    }
    Ok(())
}

fn verb_help(_argv: &[String], _data: usize, _target_solution: &mut TargetSolution) -> Result<i32> {
    CLI.command_print_help(None)
}

fn verb_query(argv: &[String], _data: usize, target_solution: &mut TargetSolution) -> Result<i32> {
    query_solutions_for_path(&argv[1], target_solution)?;
    Ok(0)
}

fn verb_apply(argv: &[String], _data: usize, target_solution: &mut TargetSolution) -> Result<i32> {
    apply_solution_for_path(&argv[1], argv.get(2).map(String::as_str), target_solution)?;
    Ok(0)
}

#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut opts = CLI.option_parser(argv);
    if let Some(c) = opts.option_parse()? {
        return match c {
            "help" => CLI.command_print_help(None),
            "version" => {
                sd_shared::build::version();
                Ok(0)
            }
            "introspect-cli" => CLI.introspect_cli(FormatFlags::OFF),
            _ => unreachable!(),
        };
    }

    let mut target_solution = parse_config()?;
    CLI.dispatch_verb(&opts.args(), &mut target_solution)
}

fn main() -> ExitCode {
    main_function(run)
}
