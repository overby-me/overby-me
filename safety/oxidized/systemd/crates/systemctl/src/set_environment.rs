//! `src/systemctl/systemctl-set-environment.c`

use std::os::unix::ffi::OsStrExt;

use sd_basic::env_util::{env_name_is_valid, strv_env_clean_with_callback};
use sd_basic::escape::{ShellEscapeFlags, cescape, shell_maybe_quote};
use sd_basic::string_util::string_has_cc;
use sd_basic::{Errno, Result, log_debug, log_error_errno_field, log_notice, log_warning};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method, bus_get_property_value};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{self, Map, Value};

use crate::systemctl::Context;
use crate::util::BusFocus;

fn split_assignment(s: &str) -> Result<(&str, &str)> {
    s.split_once('=')
        .ok_or_else(|| log_error_synthetic!(Errno::EUCLEAN, "Invalid environment block"))
}

pub fn verb_show_environment(_args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.pager_open();

    let environment: Vec<String> = bus_get_property_value(&bus, &BUS_SYSTEMD_MGR, "Environment")
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get environment: {e}"))?;

    if c.output.is_json() {
        let mut v = Map::new();
        for text in &environment {
            let (name, value) = split_assignment(text)?;
            v.insert(name.into(), value.into());
        }
        let v = (!v.is_empty()).then_some(Value::from(v));
        json::dump_stdout(v.as_ref(), c.output.to_json_format_flags())?;
    } else {
        for text in &environment {
            let (name, value) = split_assignment(text)?;
            println!(
                "{name}={}",
                shell_maybe_quote(value, ShellEscapeFlags::POSIX)
            );
        }
    }
    Ok(0)
}

pub fn verb_set_environment(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let method = if args[0] == "set-environment" {
        "SetEnvironment"
    } else {
        "UnsetEnvironment"
    };
    bus_call_method(&bus, &BUS_SYSTEMD_MGR, method, &(&args[1..],))
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to set environment: {e}"))?;
    Ok(0)
}

/// Our environment, without what is not UTF-8 and hence cannot be sent.
fn environ() -> Vec<String> {
    let mut l = vec![];
    for (name, value) in std::env::vars_os() {
        match (name.to_str(), value.to_str()) {
            (Some(name), Some(value)) => l.push(format!("{name}={value}")),
            _ => invalid_callback([name.as_bytes(), b"=", value.as_bytes()].concat()),
        }
    }
    l
}

fn invalid_callback(p: impl AsRef<[u8]>) {
    log_debug!(
        "Ignoring invalid environment assignment \"{}\".",
        cescape(p)
    );
}

fn warn_control_characters(assignment: &str) {
    let (name, value) = assignment.split_once('=').unwrap_or((assignment, ""));
    if string_has_cc(value, "") {
        log_notice!("Environment variable ${name} contains control characters, importing anyway.");
    }
}

pub fn verb_import_environment(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let mut environment = environ();
    let l = if args.len() < 2 {
        log_warning!("Calling import-environment without a list of variable names is deprecated.");
        strv_env_clean_with_callback(&mut environment, |p| invalid_callback(p));
        environment.iter().for_each(|e| warn_control_characters(e));
        environment
    } else {
        let mut l = vec![];
        for a in &args[1..] {
            if !env_name_is_valid(a) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Not a valid environment variable name: {a}"
                ));
            }
            match environment
                .iter()
                .find(|b| b.split_once('=').is_some_and(|(name, _)| name == a))
            {
                Some(b) => {
                    warn_control_characters(b);
                    l.push(b.clone());
                }
                None => log_notice!("Environment variable ${a} not set, ignoring."),
            }
        }
        l
    };

    bus_call_method(&bus, &BUS_SYSTEMD_MGR, "SetEnvironment", &(l,))
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to import environment: {e}"))?;
    Ok(0)
}
