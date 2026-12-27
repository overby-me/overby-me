//! systemd-report-cgroup: `src/report/report-cgroup.c` and `report-cgroup-server.c`

sd_basic::link_shared_library!();

mod varlink_service;

use std::ffi::OsString;
use std::fs::File;
use std::io::BufReader;
use std::process::ExitCode;

use sd_basic::cgroup_util::{
    cg_enumerate_subgroups, cg_get_attribute_as_uint64, cg_get_keyed_attribute, cg_get_path,
    cg_is_delegated, cg_path_get_unit, cg_read_subgroup,
};
use sd_basic::errno::errno_of;
use sd_basic::fileio::{LONG_LINE_MAX, read_line};
use sd_basic::parse_util::safe_atou64;
use sd_basic::time::NSEC_PER_USEC;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::metrics::{
    MetricFamily, MetricFamilyType, metric_build_send, metrics_method_describe, metrics_method_list,
};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::interfaces::varlink_io_systemd_metrics::VL_INTERFACE_IO_SYSTEMD_METRICS;
use sd_varlink::json::{Builder, Value};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{Link, MethodFlags, Server, ServerFlags};

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-report-cgroup"],
        abstract_: "Report cgroup metrics.",
        ..CommandDescription::EMPTY
    })],
    options: varlink_service::OPTIONS,
};

type Family = MetricFamily<(), ()>;

const fn family(name: &'static str, description: &'static str, type_: MetricFamilyType) -> Family {
    Family {
        name,
        description,
        type_,
        generate: None,
    }
}

/// The first one sends the metrics of all, so that the cgroups have to be looked at once only.
static FAMILIES: [Family; 5] = [
    Family {
        generate: Some(|_, link, ()| walk_cgroups(link, "")),
        ..family(
            "io.systemd.CGroup.CpuUsage",
            "Per unit metric: CPU usage in nanoseconds (type=total|user|system)",
            MetricFamilyType::Counter,
        )
    },
    family(
        "io.systemd.CGroup.IOReadBytes",
        "Per unit metric: IO bytes read",
        MetricFamilyType::Counter,
    ),
    family(
        "io.systemd.CGroup.IOReadOperations",
        "Per unit metric: IO read operations",
        MetricFamilyType::Counter,
    ),
    family(
        "io.systemd.CGroup.MemoryUsage",
        "Per unit metric: memory usage in bytes",
        MetricFamilyType::Gauge,
    ),
    family(
        "io.systemd.CGroup.TasksCurrent",
        "Per unit metric: current number of tasks",
        MetricFamilyType::Gauge,
    ),
];

/// `None` if the attribute cannot be read. Units come and go, and not all have every controller.
fn ignore_unreadable<T>(r: Result<T>, path: &str, attribute: &str) -> Option<T> {
    r.map_err(|e| {
        if e != Errno::ENOENT {
            log_debug_errno!(e, "Failed to read {path}/{attribute}, ignoring");
        }
    })
    .ok()
}

fn type_field(type_: &str) -> Option<Value> {
    Some(Builder::new().string("type", type_).build())
}

fn cpu_stat_parse(cgroup_path: &str) -> Result<[u64; 3]> {
    let strings = cg_get_keyed_attribute(
        cgroup_path,
        "cpu.stat",
        &["usage_usec", "user_usec", "system_usec"],
    )?;
    let mut ret = [0; 3];
    for (value, s) in ret.iter_mut().zip(&strings) {
        *value = safe_atou64(s)?.wrapping_mul(NSEC_PER_USEC);
    }
    Ok(ret)
}

fn cpu_usage_send(mf: &Family, link: &Link<()>, path: &str, unit: &str) -> Result {
    let Some(values) = ignore_unreadable(cpu_stat_parse(path), path, "cpu.stat") else {
        return Ok(());
    };
    for (type_, value) in ["total", "user", "system"].iter().zip(values) {
        metric_build_send(mf, link, Some(unit), value, type_field(type_))?;
    }
    Ok(())
}

/// Bytes and operations, over all devices.
fn io_stat_parse(cgroup_path: &str) -> Result<[u64; 2]> {
    let f = File::open(cg_get_path(cgroup_path, Some("io.stat"))).map_err(|e| errno_of(&e))?;
    let mut f = BufReader::new(f);
    let (mut rbytes, mut rios) = (0u64, 0u64);
    while let Some(line) = read_line(&mut f, LONG_LINE_MAX)? {
        // The device comes first.
        for word in line.split_whitespace().skip(1) {
            if let Some(val) = word
                .strip_prefix("rbytes=")
                .and_then(|v| safe_atou64(v).ok())
            {
                rbytes = rbytes.wrapping_add(val);
            } else if let Some(val) = word.strip_prefix("rios=").and_then(|v| safe_atou64(v).ok()) {
                rios = rios.wrapping_add(val);
            }
        }
    }
    Ok([rbytes, rios])
}

fn io_read_send(mf: [&Family; 2], link: &Link<()>, path: &str, unit: &str) -> Result {
    let Some(values) = ignore_unreadable(io_stat_parse(path), path, "io.stat") else {
        return Ok(());
    };
    for (mf, value) in mf.into_iter().zip(values) {
        metric_build_send(mf, link, Some(unit), value, None)?;
    }
    Ok(())
}

/// The lowest limit of the cgroup and all above it, `u64::MAX` if there is none.
fn memory_limit(path: &str) -> u64 {
    let mut limit = u64::MAX;
    let mut p = Some(path.trim_end_matches('/'));
    while let Some(path) = p {
        for attribute in ["memory.max", "memory.high"] {
            limit = limit.min(cg_get_attribute_as_uint64(path, attribute).unwrap_or(u64::MAX));
        }
        p = path
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .filter(|parent| !parent.is_empty());
    }
    limit
}

fn memory_usage_send(mf: &Family, link: &Link<()>, path: &str, unit: &str) -> Result {
    let read =
        |attribute| ignore_unreadable(cg_get_attribute_as_uint64(path, attribute), path, attribute);
    let current = read("memory.current");
    let available = current.and_then(|current| {
        let limit = memory_limit(path);
        (limit != u64::MAX && limit > current).then(|| limit - current)
    });
    let peak = read("memory.peak");
    for (type_, value) in [
        ("current", current),
        ("available", available),
        ("peak", peak),
    ] {
        if let Some(value) = value {
            metric_build_send(mf, link, Some(unit), value, type_field(type_))?;
        }
    }
    Ok(())
}

fn tasks_current_send(mf: &Family, link: &Link<()>, path: &str, unit: &str) -> Result {
    let attribute = "pids.current";
    match ignore_unreadable(cg_get_attribute_as_uint64(path, attribute), path, attribute) {
        Some(val) => metric_build_send(mf, link, Some(unit), val, None),
        None => Ok(()),
    }
}

/// Goes down to the units and not into them. What is delegated is not ours to report.
fn walk_cgroups(link: &Link<()>, path: &str) -> Result {
    if let Ok(unit) = cg_path_get_unit(path) {
        let [
            cpu_usage,
            io_read_bytes,
            io_read_operations,
            memory_usage,
            tasks_current,
        ] = &FAMILIES;
        cpu_usage_send(cpu_usage, link, path, &unit)?;
        io_read_send([io_read_bytes, io_read_operations], link, path, &unit)?;
        memory_usage_send(memory_usage, link, path, &unit)?;
        return tasks_current_send(tasks_current, link, path, &unit);
    }

    match cg_is_delegated(path) {
        Ok(false) => {}
        Ok(true) | Err(Errno::ENOENT) => return Ok(()),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to check delegation for '{path}'"
            ));
        }
    }
    let mut d = match cg_enumerate_subgroups(path) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_debug_errno!(e, "Failed to enumerate cgroup '{path}'"))?,
    };
    while let Some(name) = cg_read_subgroup(&mut d)
        .map_err(|e| log_debug_errno!(e, "Failed to read subgroup from '{path}'"))?
    {
        walk_cgroups(link, &format!("{}/{name}", path.trim_end_matches('/')))?;
    }
    Ok(())
}

fn vl_method_list_metrics(
    _: &mut (),
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_list(&FAMILIES, link, parameters, &mut ())
}

fn vl_method_describe_metrics(
    _: &mut (),
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_describe(&FAMILIES, link, parameters)
}

fn vl_server() -> Result<i32> {
    let vs: Server<()> = varlink_server_new(ServerFlags::empty());
    vs.add_interface(&VL_INTERFACE_IO_SYSTEMD_METRICS)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    vs.bind_method_many(&[
        ("io.systemd.Metrics.List", vl_method_list_metrics),
        ("io.systemd.Metrics.Describe", vl_method_describe_metrics),
    ])
    .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    vs.loop_auto(&mut ())
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if varlink_service::parse_argv(&CLI, argv)? {
        vl_server()
    } else {
        Ok(0)
    }
}

fn main() -> ExitCode {
    main_function(run)
}
