//! `src/core/dbus-job.c`: the objects of jobs, and the signals about them.

use sd_basic::log_debug;
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::{Bus, BusResult, Message, ObjectContext, ObjectPath};

use crate::dbus::{
    BusTrackOwner, bus_foreach_bus, bus_track_add_name_many, bus_track_add_sender, bus_track_new,
};
use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::dbus_util::{
    BusObject, BusVtable, bus_property_get_activation_details, bus_verify_manage_units_async,
};
use crate::job::{
    JobIdx, JobResult, job_add_to_gc_queue, job_dbus_path, job_finish_and_invalidate,
    job_get_after, job_get_before,
};
use crate::manager::{Manager, manager_get_job_from_dbus_path};
use crate::selinux_access::mac_selinux_unit_access_check;
use crate::unit::unit_dbus_path;

pub fn bus_job_method_cancel(m: &mut Manager, j: JobIdx, message: &Message) -> BusResult {
    mac_selinux_unit_access_check!(m, m[j].unit, message, "stop")?;

    // The client that asked for the job may cancel it. Those on private connections have no name.
    let is_owner = message.bus() == m.bus.api_bus
        && message
            .sender()
            .is_some_and(|s| m[j].bus_track.as_ref().is_some_and(|t| t.contains(s)));
    if !is_owner && !bus_verify_manage_units_async(m, message)? {
        return Ok(());
    }

    job_finish_and_invalidate(m, j, JobResult::Canceled, true, false);
    Ok(message.reply_method_return(&())?)
}

pub fn bus_job_method_get_waiting_jobs(m: &mut Manager, j: JobIdx, message: &Message) -> BusResult {
    let list = if message.member().is_some_and(|s| s.contains("After")) {
        job_get_after(m, j)
    } else {
        job_get_before(m, j)
    };
    let jobs: Vec<_> = list
        .into_iter()
        .map(|j| {
            let (job, unit) = (&m[j], &m[m[j].unit]);
            (
                job.id,
                unit.id.as_str(),
                job.job_type().as_str(),
                job.state.as_str(),
                ObjectPath::new(job_dbus_path(job)),
                ObjectPath::new(unit_dbus_path(m, job.unit)),
            )
        })
        .collect();
    Ok(message.reply_method_return(&(jobs,))?)
}

macro_rules! job_property {
    ($name:expr, $signature:expr, |$m:ident, $j:ident, $reply:ident| $body:expr, $flags:expr) => {
        BusVtable::property(
            $name,
            $signature,
            |$m, o, $reply| {
                let $j = o.job();
                $body
            },
            $flags,
        )
    };
}

pub static BUS_JOB_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        BusVtable::method(
            "Cancel",
            &[],
            &[],
            |m, o, message| bus_job_method_cancel(m, o.job(), message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetAfter",
            &[],
            &[("a(usssoo)", "jobs")],
            |m, o, message| bus_job_method_get_waiting_jobs(m, o.job(), message),
            UNPRIVILEGED,
        ),
        BusVtable::method(
            "GetBefore",
            &[],
            &[("a(usssoo)", "jobs")],
            |m, o, message| bus_job_method_get_waiting_jobs(m, o.job(), message),
            UNPRIVILEGED,
        ),
        job_property!("Id", "u", |m, j, reply| Ok(reply.append(&m[j].id)?), CONST),
        job_property!(
            "Unit",
            "(so)",
            |m, j, reply| {
                let u = m[j].unit;
                Ok(reply.append(&(&m[u].id, ObjectPath::new(unit_dbus_path(m, u))))?)
            },
            CONST
        ),
        job_property!(
            "JobType",
            "s",
            |m, j, reply| Ok(reply.append(m[j].job_type().as_str())?),
            CONST
        ),
        job_property!(
            "State",
            "s",
            |m, j, reply| Ok(reply.append(m[j].state.as_str())?),
            EMITS_CHANGE
        ),
        job_property!(
            "ActivationDetails",
            "a(ss)",
            |m, j, reply| bus_property_get_activation_details(
                reply,
                m[j].activation_details.as_ref()
            ),
            CONST
        ),
    ],
);

pub(crate) fn bus_job_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    Ok(manager_get_job_from_dbus_path(m, c.path)
        .ok()
        .map(BusObject::Job))
}

pub(crate) fn bus_job_enumerate(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    Ok(m.jobs.values().map(|j| job_dbus_path(&m[*j])).collect())
}

fn send_new_signal(m: &mut Manager, j: JobIdx, bus: &Bus) -> BusResult {
    let mut signal = bus.new_signal(
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "JobNew",
    )?;
    signal.append_args(&(
        m[j].id,
        ObjectPath::new(job_dbus_path(&m[j])),
        &m[m[j].unit].id,
    ))?;
    bus.send(signal)?;
    Ok(())
}

fn send_changed_signal(m: &mut Manager, j: JobIdx, bus: &Bus) -> BusResult {
    let path = job_dbus_path(&m[j]);
    let objects = m.bus.objects.clone();
    objects.emit_properties_changed(
        m,
        bus,
        &path,
        "org.freedesktop.systemd1.Job",
        Some(&["State"]),
    )
}

pub fn bus_job_send_change_signal(m: &mut Manager, j: JobIdx) {
    // Changes of the unit come first.
    let u = m[j].unit;
    bus_unit_send_pending_change_signal(m, u, true);

    if m.dbus_job_queue.remove(j) {
        // Only the signal may have kept the job.
        job_add_to_gc_queue(m, j);
    }

    let send = if m[j].sent_dbus_new_signal {
        send_changed_signal
    } else {
        send_new_signal
    };
    if let Err(e) = bus_foreach_bus(m, Some(BusTrackOwner::Job(j)), &mut |m, bus| {
        send(m, j, bus)
    }) {
        log_debug!("Failed to send job change signal for {}: {e}", m[j].id);
    }
    m[j].sent_dbus_new_signal = true;
}

/// With `including_new` even if the job was not announced yet.
pub fn bus_job_send_pending_change_signal(m: &mut Manager, j: JobIdx, including_new: bool) {
    if m.dbus_job_queue.contains(j)
        && (m[j].sent_dbus_new_signal || including_new)
        && !m.is_reloading()
    {
        bus_job_send_change_signal(m, j);
    }
}

fn send_removed_signal(m: &mut Manager, j: JobIdx, bus: &Bus) -> BusResult {
    let mut signal = bus.new_signal(
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "JobRemoved",
    )?;
    signal.append_args(&(
        m[j].id,
        ObjectPath::new(job_dbus_path(&m[j])),
        &m[m[j].unit].id,
        m[j].result.map(JobResult::as_str),
    ))?;
    bus.send(signal)?;
    Ok(())
}

pub fn bus_job_send_removed_signal(m: &mut Manager, j: JobIdx) {
    if !m[j].sent_dbus_new_signal {
        bus_job_send_change_signal(m, j);
    }

    // Clients that wait for the job look at the unit next.
    let u = m[j].unit;
    bus_unit_send_pending_change_signal(m, u, true);

    if let Err(e) = bus_foreach_bus(m, Some(BusTrackOwner::Job(j)), &mut |m, bus| {
        send_removed_signal(m, j, bus)
    }) {
        log_debug!("Failed to send job remove signal for {}: {e}", m[j].id);
    }
}

/// The last client that waited for the job is gone.
pub(crate) fn bus_job_track_handler(m: &mut Manager, j: JobIdx) {
    m[j].bus_track = None;
    job_add_to_gc_queue(m, j);
}

fn bus_job_allocate_bus_track(m: &mut Manager, j: JobIdx) -> sd_basic::Result {
    if m[j].bus_track.is_some() {
        return Ok(());
    }
    let bus = m.bus.api_bus.clone().ok_or(sd_basic::Errno::EINVAL)?;
    bus_track_new(m, &bus, BusTrackOwner::Job(j), false)
}

pub fn bus_job_coldplug_bus_track(m: &mut Manager, j: JobIdx) -> sd_basic::Result {
    let deserialized_clients = std::mem::take(&mut m[j].deserialized_clients);
    if deserialized_clients.is_empty() || m.bus.api_bus.is_none() {
        return Ok(());
    }
    bus_job_allocate_bus_track(m, j)?;
    bus_track_add_name_many(m, BusTrackOwner::Job(j), &deserialized_clients)
}

pub fn bus_job_track_sender(m: &mut Manager, j: JobIdx, message: &Message) -> sd_basic::Result {
    if message.bus() != m.bus.api_bus {
        m[j].ref_by_private_bus = true;
        return Ok(());
    }
    bus_job_allocate_bus_track(m, j)?;
    bus_track_add_sender(m, BusTrackOwner::Job(j), message).map(drop)
}
