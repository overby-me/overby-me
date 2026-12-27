//! `src/shared/metrics.c`: the methods of `io.systemd.Metrics`, given a table of metric families.

use sd_basic::{Result, log_debug_errno};
use sd_varlink::Link;
use sd_varlink::json::{Builder, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricFamilyType {
    Counter,
    Gauge,
    String,
    Object,
}

pub fn metric_family_type_to_string(t: MetricFamilyType) -> &'static str {
    match t {
        MetricFamilyType::Counter => "counter",
        MetricFamilyType::Gauge => "gauge",
        MetricFamilyType::String => "string",
        MetricFamilyType::Object => "object",
    }
}

type Generate<'a, M, U> = fn(&MetricFamilyOf<'a, M, U>, &Link<U>, &mut M) -> Result;

/// One whose name may be made at run time.
pub struct MetricFamilyOf<'a, M: 'static, U: 'static> {
    pub name: &'a str,
    pub description: &'a str,
    pub type_: MetricFamilyType,
    /// Sends the metrics of this family, and of those that follow without a function of their own.
    pub generate: Option<Generate<'a, M, U>>,
}

pub type MetricFamily<M, U> = MetricFamilyOf<'static, M, U>;

const NO_SUCH_METRIC: &str = "io.systemd.Metrics.NoSuchMetric";

pub fn metrics_method_describe<M, U>(
    mfs: &[MetricFamilyOf<'_, M, U>],
    link: &Link<U>,
    parameters: &Value,
) -> Result {
    link.dispatch_empty(parameters)?;
    link.set_sentinel(Some(NO_SUCH_METRIC))?;
    for mf in mfs {
        let v = Builder::new()
            .string("name", mf.name)
            .string("description", mf.description)
            .string("type", metric_family_type_to_string(mf.type_));
        link.reply(v)
            .map_err(|e| log_debug_errno!(e, "Failed to describe metric family '{}'", mf.name))?;
    }
    Ok(())
}

pub fn metrics_method_list<M, U>(
    mfs: &[MetricFamilyOf<'_, M, U>],
    link: &Link<U>,
    parameters: &Value,
    m: &mut M,
) -> Result {
    link.dispatch_empty(parameters)?;
    link.set_sentinel(Some(NO_SUCH_METRIC))?;
    for mf in mfs {
        if let Some(generate) = mf.generate {
            generate(mf, link, m).map_err(|e| {
                log_debug_errno!(e, "Failed to list metrics for metric family '{}'", mf.name)
            })?;
        }
    }
    Ok(())
}

/// `metric_build_send_string()` and its siblings for other types: `value` can be anything.
pub fn metric_build_send<M, U>(
    mf: &MetricFamilyOf<'_, M, U>,
    link: &Link<U>,
    object: Option<&str>,
    value: impl Into<Value>,
    fields: Option<Value>,
) -> Result {
    link.reply(
        Builder::new()
            .string("name", mf.name)
            .string_non_empty("object", object)
            .pair("value", value)
            .non_null("fields", fields),
    )
}
