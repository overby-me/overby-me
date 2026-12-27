//! `src/core/varlink-metrics.c`: io.systemd.Metrics of the manager.

use sd_basic::Result;
use sd_basic::build::GIT_VERSION;
use sd_basic::unit_def::{UnitActiveState, UnitLoadState, UnitType};
use sd_shared::metrics::{
    MetricFamily, MetricFamilyType, metric_build_send, metric_family_type_to_string,
    metrics_method_describe, metrics_method_list,
};
use sd_varlink::MethodFlags;
use sd_varlink::json::{Builder, Value};

use crate::manager::{Manager, ManagerTimestamp, manager_state};
use crate::unit::{Unit, UnitIdx, unit_active_state};
use crate::varlink::VarlinkLink;
use crate::varlink_event::LinkEventSources;

macro_rules! prefix {
    ($name:literal) => {
        concat!("io.systemd.Manager.", $name)
    };
}

type Family = MetricFamily<Manager, LinkEventSources>;

/// One metric without fields for each unit.
fn send_per_unit<V: Into<Value>>(
    mf: &Family,
    link: &VarlinkLink,
    m: &Manager,
    value: impl Fn(UnitIdx) -> V,
) -> Result {
    m.all_units()
        .into_iter()
        .try_for_each(|u| metric_build_send(mf, link, Some(&m[u].id), value(u), None))
}

/// The same for services only, the newest first.
fn send_per_service<V: Into<Value>>(
    mf: &Family,
    link: &VarlinkLink,
    m: &Manager,
    value: impl Fn(&Unit) -> V,
) -> Result {
    let services = m.units_by_type[UnitType::Service as usize].iter().rev();
    services
        .map(|u| &m[*u])
        .try_for_each(|u| metric_build_send(mf, link, Some(&u.id), value(u), None))
}

fn send_one(mf: &Family, link: &VarlinkLink, value: impl Into<Value>) -> Result {
    metric_build_send(mf, link, None, value, None)
}

/// One metric for each of `names`, with the number of units counted for it.
fn send_totals<'a>(
    mf: &Family,
    link: &VarlinkLink,
    field: &str,
    names: impl Iterator<Item = &'a str>,
    counters: &[u64],
) -> Result {
    names.zip(counters).try_for_each(|(name, counter)| {
        metric_build_send(
            mf,
            link,
            None,
            *counter,
            Some(Builder::new().string(field, name).build()),
        )
    })
}

fn active_timestamp_build_json(mf: &Family, link: &VarlinkLink, m: &mut Manager) -> Result {
    let event = |name: &str| Some(Builder::new().string("event", name).build());
    for u in m.all_units() {
        let u = &m[u];
        metric_build_send(
            mf,
            link,
            Some(&u.id),
            u.active_enter_timestamp.realtime,
            event("enter"),
        )?;
        metric_build_send(
            mf,
            link,
            Some(&u.id),
            u.active_exit_timestamp.realtime,
            event("exit"),
        )?;
    }
    Ok(())
}

fn units_by_load_state_total_build_json(
    mf: &Family,
    link: &VarlinkLink,
    m: &mut Manager,
) -> Result {
    let mut counters = [0; UnitLoadState::COUNT];
    for u in m.all_units() {
        counters[m[u].load_state as usize] += 1;
    }
    send_totals(
        mf,
        link,
        "load_state",
        UnitLoadState::ALL.iter().map(|s| s.as_str()),
        &counters,
    )
}

fn units_by_state_total_build_json(mf: &Family, link: &VarlinkLink, m: &mut Manager) -> Result {
    let mut counters = [0; UnitActiveState::COUNT];
    for u in m.all_units() {
        counters[unit_active_state(m, u) as usize] += 1;
    }
    send_totals(
        mf,
        link,
        "state",
        UnitActiveState::ALL.iter().map(|s| s.as_str()),
        &counters,
    )
}

fn units_by_type_total_build_json(mf: &Family, link: &VarlinkLink, m: &mut Manager) -> Result {
    let counters: Vec<u64> = m
        .units_by_type
        .iter()
        .map(|units| units.len() as u64)
        .collect();
    send_totals(
        mf,
        link,
        "type",
        UnitType::ALL.iter().map(|t| t.as_str()),
        &counters,
    )
}

/// Whether it has a sensible value on CLOCK_MONOTONIC, the name and the description, by
/// [`ManagerTimestamp`].
static MANAGER_TIMESTAMP_METRICS: [(bool, &str, &str); ManagerTimestamp::COUNT] = [
    (
        false,
        "FirmwareTimestamp",
        "microseconds at which the firmware began execution (CLOCK_MONOTONIC is a pre-kernel offset, not reported)",
    ),
    (
        false,
        "LoaderTimestamp",
        "microseconds at which the boot loader began execution (CLOCK_MONOTONIC is a pre-kernel offset, not reported)",
    ),
    (
        false,
        "KernelTimestamp",
        "microseconds at which the kernel started (CLOCK_MONOTONIC == 0)",
    ),
    (
        true,
        "InitRDTimestamp",
        "microseconds at which the initrd began execution",
    ),
    (
        true,
        "UserspaceTimestamp",
        "microseconds at which userspace was reached",
    ),
    (
        true,
        "FinishTimestamp",
        "microseconds at which userspace finished booting",
    ),
    (
        true,
        "SecurityStartTimestamp",
        "microseconds at which the manager started uploading security policies to the kernel",
    ),
    (
        true,
        "SecurityFinishTimestamp",
        "microseconds at which the manager finished uploading security policies to the kernel",
    ),
    (
        true,
        "GeneratorsStartTimestamp",
        "microseconds at which the manager started executing generators",
    ),
    (
        true,
        "GeneratorsFinishTimestamp",
        "microseconds at which the manager finished executing generators",
    ),
    (
        true,
        "UnitsLoadStartTimestamp",
        "microseconds at which the manager first started loading units",
    ),
    (
        true,
        "UnitsLoadFinishTimestamp",
        "microseconds at which the manager first finished loading units",
    ),
    (
        true,
        "UnitsLoadTimestamp",
        "microseconds at which the manager last started loading units",
    ),
    (
        true,
        "InitRDSecurityStartTimestamp",
        "microseconds at which the manager started uploading security policies to the kernel in the initrd",
    ),
    (
        true,
        "InitRDSecurityFinishTimestamp",
        "microseconds at which the manager finished uploading security policies to the kernel in the initrd",
    ),
    (
        true,
        "InitRDGeneratorsStartTimestamp",
        "microseconds at which the manager started executing generators in the initrd",
    ),
    (
        true,
        "InitRDGeneratorsFinishTimestamp",
        "microseconds at which the manager finished executing generators in the initrd",
    ),
    (
        true,
        "InitRDUnitsLoadStartTimestamp",
        "microseconds at which the manager first started loading units in the initrd",
    ),
    (
        true,
        "InitRDUnitsLoadFinishTimestamp",
        "microseconds at which the manager first finished loading units in the initrd",
    ),
    (
        true,
        "ShutdownStartTimestamp",
        "microseconds at which shutdown began, i.e. units started to be stopped",
    ),
    (
        true,
        "ShutdownFinishTimestamp",
        "microseconds at which all units finished stopping during shutdown",
    ),
    (
        true,
        "PreviousShutdownStartTimestamp",
        "microseconds at which shutdown began during the previous boot, i.e. units started to be stopped, if available (e.g.: kexec or soft-reboot)",
    ),
    (
        true,
        "PreviousShutdownFinishTimestamp",
        "microseconds at which all units finished stopping during the shutdown of the previous boot, if available (e.g.: kexec or soft-reboot)",
    ),
    (
        true,
        "PreviousShutdownLateStartTimestamp",
        "microseconds at which systemd-shutdown began execution during the previous boot, restored from the LUO payload after a kexec-based live update",
    ),
    (
        true,
        "PreviousShutdownLateFinishTimestamp",
        "microseconds at which systemd-shutdown was about to kexec into the current kernel during the previous boot, restored from the LUO payload after a kexec-based live update",
    ),
];

fn manager_timestamps_build_json(m: &Manager, link: &VarlinkLink) -> Result {
    for ((with_monotonic, name, _), t) in MANAGER_TIMESTAMP_METRICS.iter().zip(&m.timestamps) {
        for (clock, wanted, usec) in [
            ("Realtime", true, t.realtime),
            ("Monotonic", *with_monotonic, t.monotonic),
        ] {
            if wanted && !matches!(usec, 0 | u64::MAX) {
                let name = format!("{}{name}.{clock}", prefix!(""));
                link.reply(Builder::new().pair("name", name).unsigned("value", usec))?;
            }
        }
    }
    Ok(())
}

fn manager_timestamps_describe(link: &VarlinkLink) -> Result {
    for (with_monotonic, name, description) in &MANAGER_TIMESTAMP_METRICS {
        for (clock, id, wanted) in [
            ("Realtime", "CLOCK_REALTIME", true),
            ("Monotonic", "CLOCK_MONOTONIC", *with_monotonic),
        ] {
            if wanted {
                link.reply(
                    Builder::new()
                        .pair("name", format!("{}{name}.{clock}", prefix!("")))
                        .pair("description", format!("{id} {description}"))
                        .string(
                            "type",
                            metric_family_type_to_string(MetricFamilyType::Gauge),
                        ),
                )?;
            }
        }
    }
    Ok(())
}

/// Alphabetically.
static METRIC_FAMILY_TABLE: &[Family] = &[
    MetricFamily {
        name: prefix!("ActiveTimestamp"),
        description: "Per unit metric: timestamp of active state transitions in microseconds; 0 indicates the transition has not occurred",
        type_: MetricFamilyType::Gauge,
        generate: Some(active_timestamp_build_json),
    },
    MetricFamily {
        name: prefix!("InactiveExitTimestamp"),
        description: "Per unit metric: timestamp when the unit last exited the inactive state in microseconds; 0 indicates the transition has not occurred",
        type_: MetricFamilyType::Gauge,
        generate: Some(|mf, link, m| {
            send_per_unit(mf, link, m, |u| m[u].inactive_exit_timestamp.realtime)
        }),
    },
    MetricFamily {
        name: prefix!("JobsQueued"),
        description: "Number of jobs currently queued",
        type_: MetricFamilyType::Gauge,
        generate: Some(|mf, link, m| send_one(mf, link, m.jobs.len())),
    },
    MetricFamily {
        name: prefix!("NRestarts"),
        description: "Per unit metric: number of restarts",
        type_: MetricFamilyType::Counter,
        generate: Some(|mf, link, m| send_per_service(mf, link, m, |u| u.service().n_restarts)),
    },
    MetricFamily {
        name: prefix!("ReloadCount"),
        description: "Number of successful manager reloads since startup; resets across daemon-reexec",
        type_: MetricFamilyType::Counter,
        generate: Some(|mf, link, m| send_one(mf, link, m.reload_count)),
    },
    MetricFamily {
        name: prefix!("StateChangeTimestamp"),
        description: "Per unit metric: timestamp of the last state change in microseconds; 0 indicates no state change has occurred",
        type_: MetricFamilyType::Gauge,
        generate: Some(|mf, link, m| {
            send_per_unit(mf, link, m, |u| m[u].state_change_timestamp.realtime)
        }),
    },
    MetricFamily {
        name: prefix!("StatusErrno"),
        description: "Per service metric: errno status of the service",
        type_: MetricFamilyType::Gauge,
        generate: Some(|mf, link, m| {
            send_per_service(mf, link, m, |u| i64::from(u.service().status_errno) as u64)
        }),
    },
    MetricFamily {
        name: prefix!("SystemState"),
        description: "Overall system state",
        type_: MetricFamilyType::String,
        generate: Some(|mf, link, m| send_one(mf, link, manager_state(m).as_str())),
    },
    MetricFamily {
        name: prefix!("UnitActiveState"),
        description: "Per unit metric: active state",
        type_: MetricFamilyType::String,
        generate: Some(|mf, link, m| {
            send_per_unit(mf, link, m, |u| unit_active_state(m, u).as_str())
        }),
    },
    MetricFamily {
        name: prefix!("UnitLoadState"),
        description: "Per unit metric: load state",
        type_: MetricFamilyType::String,
        generate: Some(|mf, link, m| send_per_unit(mf, link, m, |u| m[u].load_state.as_str())),
    },
    MetricFamily {
        name: prefix!("UnitsByLoadStateTotal"),
        description: "Total number of units by load state",
        type_: MetricFamilyType::Gauge,
        generate: Some(units_by_load_state_total_build_json),
    },
    MetricFamily {
        name: prefix!("UnitsByStateTotal"),
        description: "Total number of units of different state",
        type_: MetricFamilyType::Gauge,
        generate: Some(units_by_state_total_build_json),
    },
    MetricFamily {
        name: prefix!("UnitsByTypeTotal"),
        description: "Total number of units of different types",
        type_: MetricFamilyType::Gauge,
        generate: Some(units_by_type_total_build_json),
    },
    MetricFamily {
        name: prefix!("UnitsTotal"),
        description: "Total number of units",
        type_: MetricFamilyType::Gauge,
        generate: Some(|mf, link, m| send_one(mf, link, m.all_units().len())),
    },
    MetricFamily {
        name: prefix!("Version"),
        description: "Version of systemd",
        type_: MetricFamilyType::String,
        generate: Some(|mf, link, _| send_one(mf, link, GIT_VERSION)),
    },
];

pub fn vl_method_describe_metrics(
    _: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_describe(METRIC_FAMILY_TABLE, link, parameters)?;
    manager_timestamps_describe(link)
}

pub fn vl_method_list_metrics(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_list(METRIC_FAMILY_TABLE, link, parameters, m)?;
    manager_timestamps_build_json(m, link)
}
