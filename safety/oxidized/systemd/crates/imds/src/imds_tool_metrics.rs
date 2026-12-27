//! `src/imds/imds-tool-metrics.c`: what the service says about the machine as metrics.

use sd_basic::{Result, log_debug_errno, log_error_errno};
use sd_shared::metrics::{
    MetricFamily, MetricFamilyType, metric_build_send, metrics_method_describe, metrics_method_list,
};
use sd_varlink::interfaces::varlink_io_systemd_metrics::VL_INTERFACE_IO_SYSTEMD_METRICS;
use sd_varlink::json::Value;
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{Link, MethodFlags, Server, ServerFlags, Varlink};
use systemd_imds::imds_util::ImdsWellKnown;

use crate::{Freshness, acquire_imds_key_as_string, acquire_imds_vendor, connect_imdsd};

/// The connection to systemd-imdsd during a request, None if there is no such service.
type State = Option<Varlink>;
type Family = MetricFamily<State, ()>;

// Whatever goes wrong only means that there is no such metric.

fn metric_vendor_build_json(mf: &Family, link: &Link<()>, imds: &mut State) -> Result {
    if let Some(imds) = imds
        && let Ok(Some(vendor)) = acquire_imds_vendor(imds)
    {
        metric_build_send(mf, link, None, vendor, None)?;
    }
    Ok(())
}

fn metric_well_known_build_json(
    mf: &Family,
    link: &Link<()>,
    imds: &mut State,
    wk: ImdsWellKnown,
) -> Result {
    if let Some(imds) = imds
        && let Ok(Some(value)) = acquire_imds_key_as_string(imds, &Freshness::default(), wk)
        && !value.is_empty()
    {
        metric_build_send(mf, link, None, value, None)?;
    }
    Ok(())
}

static IMDS_METRIC_FAMILY_TABLE: &[Family] = &[
    MetricFamily {
        name: "io.systemd.InstanceMetadata.Hostname",
        description: "Instance hostname reported by IMDS",
        type_: MetricFamilyType::String,
        generate: Some(|mf, link, imds| {
            metric_well_known_build_json(mf, link, imds, ImdsWellKnown::Hostname)
        }),
    },
    MetricFamily {
        name: "io.systemd.InstanceMetadata.IPv4Public",
        description: "Public IPv4 address reported by IMDS",
        type_: MetricFamilyType::String,
        generate: Some(|mf, link, imds| {
            metric_well_known_build_json(mf, link, imds, ImdsWellKnown::Ipv4Public)
        }),
    },
    MetricFamily {
        name: "io.systemd.InstanceMetadata.IPv6Public",
        description: "Public IPv6 address reported by IMDS",
        type_: MetricFamilyType::String,
        generate: Some(|mf, link, imds| {
            metric_well_known_build_json(mf, link, imds, ImdsWellKnown::Ipv6Public)
        }),
    },
    MetricFamily {
        name: "io.systemd.InstanceMetadata.Region",
        description: "Cloud region reported by IMDS",
        type_: MetricFamilyType::String,
        generate: Some(|mf, link, imds| {
            metric_well_known_build_json(mf, link, imds, ImdsWellKnown::Region)
        }),
    },
    MetricFamily {
        name: "io.systemd.InstanceMetadata.Vendor",
        description: "Detected cloud vendor",
        type_: MetricFamilyType::String,
        generate: Some(metric_vendor_build_json),
    },
    MetricFamily {
        name: "io.systemd.InstanceMetadata.Zone",
        description: "Cloud availability zone reported by IMDS",
        type_: MetricFamilyType::String,
        generate: Some(|mf, link, imds| {
            metric_well_known_build_json(mf, link, imds, ImdsWellKnown::Zone)
        }),
    },
];

fn vl_method_metrics_describe(
    _: &mut State,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_describe(IMDS_METRIC_FAMILY_TABLE, link, parameters)
}

fn vl_method_metrics_list(
    imds: &mut State,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    // One connection for all of them, and without it an empty list rather than an error.
    *imds = connect_imdsd()
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to connect to systemd-imdsd, serving empty metrics list"
            )
        })
        .ok();
    let r = metrics_method_list(IMDS_METRIC_FAMILY_TABLE, link, parameters, imds);
    *imds = None;
    r
}

/// Serves the metrics to whoever started us.
pub fn imds_metrics_run() -> Result {
    let server: Server<State> = varlink_server_new(ServerFlags::empty());
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_METRICS)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[
            ("io.systemd.Metrics.List", vl_method_metrics_list),
            ("io.systemd.Metrics.Describe", vl_method_metrics_describe),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    server
        .loop_auto(&mut None)
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}
