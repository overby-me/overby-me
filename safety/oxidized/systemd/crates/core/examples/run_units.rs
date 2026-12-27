//! Runs services with our manager, but upstream's executor, and compares how they end with what the
//! PID 1 of the system, supposed to be upstream's, makes of them. What test-execute.c does, with the
//! original for an oracle instead of a list of expectations.
//!
//! `run_units DIR [PATTERN]`, as root in a virtual machine, in a service with Delegate=yes and After= the
//! units, as PID 1 forgets how they ended if nothing refers to them. DIR has to be in the search path of
//! PID 1, too. What looks up a dynamic user by NSS fails here, since only PID 1 serves these.

use std::process::Command;

use sd_basic::log::LOG_ERR;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC, now};
use sd_basic::unit_def::ServiceState;
use systemd_core::dynamic_user::dynamic_user_vacuum;
use systemd_core::execute::ExecOutput;
use systemd_core::manager::{
    Manager, ManagerTestRunFlags, manager_free, manager_load_startable_unit_or_warn, manager_new,
    manager_startup,
};
use systemd_core::unit::{UnitIdx, unit_start};

/// Result, code and status of the main process.
type Outcome = (String, i32, i32);

fn systemctl(args: &[&str]) -> String {
    let out = Command::new("timeout")
        .arg("60")
        .arg("systemctl")
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn upstream(unit: &str) -> Result<Outcome, String> {
    systemctl(&["start", unit]);
    let mut properties = String::new();
    for _ in 0..600 {
        let keys = "-pResult,ExecMainCode,ExecMainStatus,ActiveState,LoadState";
        properties = systemctl(&["show", keys, unit]);
        if properties.contains("ActiveState=inactive") || properties.contains("ActiveState=failed")
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    systemctl(&["stop", unit]);
    systemctl(&["reset-failed", unit]);
    let get = |key: &str| {
        properties
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or_default()
            .to_string()
    };
    let number = |key| get(key).parse().unwrap_or(-1);
    if get("LoadState=") != "loaded" {
        return Err(format!("load: {}", get("LoadState=")));
    }
    Ok((
        get("Result="),
        number("ExecMainCode="),
        number("ExecMainStatus="),
    ))
}

fn start_parent_slices(m: &mut Manager, u: UnitIdx) {
    if let Some(slice) = m[u].slice_idx() {
        start_parent_slices(m, slice);
        let _ = unit_start(m, slice, None);
    }
}

fn ours(m: &mut Manager, unit: &str) -> Result<Outcome, String> {
    let u = manager_load_startable_unit_or_warn(m, Some(unit), None, LOG_ERR)
        .map_err(|e| format!("load: {e}"))?;
    start_parent_slices(m, u);
    unit_start(m, u, None).map_err(|e| format!("start: {e}"))?;
    let deadline = now(libc::CLOCK_MONOTONIC) + 60 * USEC_PER_SEC;
    while !matches!(
        m[u].service().state,
        ServiceState::Dead | ServiceState::Failed
    ) {
        if now(libc::CLOCK_MONOTONIC) > deadline {
            return Err(format!("hangs in state {}", m[u].service().state));
        }
        sd_event::run(m, 100 * USEC_PER_MSEC).map_err(|e| format!("event loop: {e}"))?;
    }
    let s = m[u].service();
    Ok((
        s.result.to_string(),
        s.main_exec_status.code,
        s.main_exec_status.status,
    ))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (dir, pattern) = (
        args[1].as_str(),
        args.get(2).map_or("exec-", String::as_str),
    );
    let mut units: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(pattern) && n.ends_with(".service") && !n.contains('@'))
        .collect();
    units.sort();
    let expected: Vec<Result<Outcome, String>> = units.iter().map(|u| upstream(u)).collect();

    // SAFETY: there are no other threads yet.
    unsafe {
        for name in [
            "USER",
            "LOGNAME",
            "SHELL",
            "HOME",
            "TMPDIR",
            "INVOCATION_ID",
            "NOTIFY_SOCKET",
        ] {
            std::env::remove_var(name);
        }
        std::env::set_var("SYSTEMD_UNIT_PATH", dir);
    }
    let mut m = manager_new(RuntimeScope::System, ManagerTestRunFlags::BASIC).unwrap();
    m.defaults.std_output = ExecOutput::Inherit;
    manager_startup(&mut m, None, None, Default::default(), None).unwrap();

    let (mut same, mut other) = (0, 0);
    for (unit, expected) in units.iter().zip(expected) {
        let r = ours(&mut m, unit);
        if r == expected || (r.is_err() && expected.is_err()) {
            same += 1;
        } else {
            other += 1;
            println!("UNITS: {unit}: expected {expected:?}, got {r:?}");
        }
    }
    println!("UNITS: {same} end like with upstream's PID 1, {other} do not");
    dynamic_user_vacuum(&mut m, true);
    manager_free(m);
    std::process::exit(i32::from(other > 0));
}
