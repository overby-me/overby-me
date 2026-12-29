//! `src/core/varlink-job.c`: io.systemd.Job.

use sd_basic::{Result, log_debug};
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::{ERROR_EXPECTED_MORE, ERROR_PERMISSION_DENIED, MethodFlags, dispatch_table};

use crate::bus_polkit::varlink_verify_polkit_async;
use crate::job::{JobIdx, JobResult, job_finish_and_invalidate};
use crate::manager::{Manager, manager_clear_jobs};
use crate::selinux_access::{
    mac_selinux_access_check_varlink, mac_selinux_unit_access_check_varlink,
};
use crate::unit::activation_details_append_pair;
use crate::varlink::VarlinkLink;
use crate::varlink_common::varlink_error_sent;
pub use crate::varlink_unit::{varlink_job_send_change_signal, varlink_job_send_removed_signal};

pub const VARLINK_ERROR_JOB_NO_SUCH_JOB: &str = "io.systemd.Job.NoSuchJob";

fn activation_details_build_json(m: &Manager, j: JobIdx) -> Value {
    let Some(details) = &m[j].activation_details else {
        return Value::NULL;
    };
    let pairs = activation_details_append_pair(details);
    if pairs.is_empty() {
        return Value::NULL;
    }
    pairs
        .iter()
        .fold(Builder::new(), |b, (key, value)| {
            b.string(key, value.as_str())
        })
        .build()
}

pub fn job_build_json(m: &Manager, j: JobIdx) -> Value {
    let job = &m[j];
    Builder::new()
        .integer("Id", job.id)
        .string_non_empty("Unit", m[job.unit].id.as_str())
        .enumeration("JobType", job.kind.map(|t| t.as_str()))
        .enumeration("State", job.state.as_str())
        .enumeration_non_empty("Result", job.result.map(|r| r.as_str()))
        .non_null("ActivationDetails", activation_details_build_json(m, j))
        .build()
}

fn varlink_error_no_such_job<T>(link: &VarlinkLink, name: Option<&str>) -> Result<T> {
    varlink_error_sent(link.error(
        VARLINK_ERROR_JOB_NO_SUCH_JOB,
        Builder::new().string_non_empty("parameter", name),
    ))
}

fn list_job_one_with_selinux_access_check(m: &Manager, link: &VarlinkLink, j: JobIdx) -> Result {
    if mac_selinux_unit_access_check_varlink!(m, m[j].unit, link, "status").is_err() {
        return link.error(ERROR_PERMISSION_DENIED, Value::NULL);
    }
    link.reply(job_build_json(m, j))
}

#[derive(Default)]
struct JobLookupParameters {
    id: u32,
    unit: Option<String>,
}

/// `None` if there is nothing to look for.
fn lookup_job_by_parameters(
    m: &Manager,
    link: &VarlinkLink,
    p: &JobLookupParameters,
) -> Result<Option<JobIdx>> {
    let mut job = None;
    if p.id > 0 {
        job = m.job(p.id);
        if job.is_none() {
            return varlink_error_no_such_job(link, Some("id"));
        }
    }
    if let Some(name) = &p.unit {
        let Some(j) = m.unit(name).and_then(|u| m[u].job) else {
            return varlink_error_no_such_job(link, Some("unit"));
        };
        if job.is_some_and(|other| other != j) {
            log_debug!(
                "Job lookup by parameters id={} unit='{name}' resulted in different jobs.",
                p.id
            );
            return varlink_error_no_such_job(link, None);
        }
        job = Some(j);
    }
    Ok(job)
}

pub fn vl_method_list_jobs(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<JobLookupParameters>] = dispatch_table! { JobLookupParameters;
        "id", _, json::dispatch_job_id, id, 0;
        "unit", VariantType::String, json::dispatch_unit_name, unit, 0;
    };
    let mut p = JobLookupParameters::default();
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;

    if let Some(j) = lookup_job_by_parameters(m, link, &p)? {
        return list_job_one_with_selinux_access_check(m, link, j);
    }

    if !flags.contains(MethodFlags::MORE) {
        return link.error(ERROR_EXPECTED_MORE, Value::NULL);
    }
    link.set_sentinel(Some(VARLINK_ERROR_JOB_NO_SUCH_JOB))?;
    for &j in m.jobs.values() {
        if mac_selinux_unit_access_check_varlink!(m, m[j].unit, link, "status").is_ok() {
            link.reply(job_build_json(m, j))?;
        }
    }
    Ok(())
}

pub fn vl_method_cancel_job(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    static DISPATCH_TABLE: &[DispatchField<JobLookupParameters>] = dispatch_table! { JobLookupParameters;
        "id", _, json::dispatch_job_id, id, json::MANDATORY;
    };
    let mut p = JobLookupParameters::default();
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;

    let Some(j) = m.job(p.id) else {
        return varlink_error_no_such_job(link, Some("id"));
    };
    let u = m[j].unit;
    if mac_selinux_unit_access_check_varlink!(m, u, link, "stop").is_err() {
        return link.error(ERROR_PERMISSION_DENIED, Value::NULL);
    }
    let id = m[u].id.clone();
    let details = [
        ("unit", id.as_str()),
        ("verb", "cancel"),
        (
            "polkit.message",
            "Authentication is required to cancel job for unit '$(unit)'.",
        ),
        ("polkit.gettext_domain", "systemd"),
    ];
    if !varlink_verify_polkit_async(m, link, "org.freedesktop.systemd1.manage-units", &details)? {
        return Ok(());
    }

    job_finish_and_invalidate(m, j, JobResult::Canceled, true, false);
    link.reply(Value::NULL)
}

pub fn vl_method_clear_all_jobs(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    if mac_selinux_access_check_varlink!(m, link, "reload").is_err() {
        return link.error(ERROR_PERMISSION_DENIED, Value::NULL);
    }
    let details = [
        ("verb", "clear-jobs"),
        (
            "polkit.message",
            "Authentication is required to clear all pending jobs.",
        ),
        ("polkit.gettext_domain", "systemd"),
    ];
    if !varlink_verify_polkit_async(m, link, "org.freedesktop.systemd1.manage-units", &details)? {
        return Ok(());
    }

    manager_clear_jobs(m);
    link.reply(Value::NULL)
}
