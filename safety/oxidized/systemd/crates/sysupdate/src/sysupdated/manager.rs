//! The manager: finds the targets, and hears from the children.

use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::rc::Rc;

use indexmap::IndexMap;

use sd_basic::os_util::ImageClass;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::string_util::{find_line_startswith, truncate_nl};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_warning, log_warning_errno,
};
use sd_bus::bus_objects::SD_BUS_VTABLE_UNPRIVILEGED;
use sd_bus::{Bus, BusResult, Message, ObjectPath, Vtable};
use sd_daemon_shared::Daemon;
use sd_daemon_shared::bus_event::{bus_attach_event, bus_request_name_async};
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::daemon::set_signal_exit;
use sd_daemon_shared::event_source::{add_memory_pressure, add_sigrtmin18};
use sd_event::PRIORITY_NORMAL;
use sd_machine_shared::discover_image::{ImageType, image_discover, image_is_host};
use sd_shared::notify_recv::{notify_recv, notify_socket_prepare};

use crate::sysupdate_target::TargetClass;

use super::job::{JOB_OBJECT, JobNotification, job_find_by_child, job_on_notify};
use super::target::{
    TARGET_OBJECT, Target, target_bus_path, target_get_appstream, target_list_components,
    target_new,
};
use super::{BUS_NAME, BUS_OBJECTS, Manager, Object};

fn manager_on_notify(m: &mut Manager) -> Result {
    let (buf, sender) = match notify_recv(&m.notify_fd) {
        Ok(message) => message,
        Err(Errno::EAGAIN) => return Ok(()),
        Err(e) => return Err(e),
    };
    let Some(id) = job_find_by_child(m, &sender) else {
        log_warning!("Got notification datagram from unexpected peer, ignoring.");
        return Ok(());
    };
    let line = |field: &str| find_line_startswith(&buf, field).map(truncate_nl);
    job_on_notify(
        m,
        id,
        &JobNotification {
            version: line("X_SYSUPDATE_VERSION="),
            progress: line("X_SYSUPDATE_PROGRESS="),
            errno: line("ERRNO="),
            ready: line("READY=1").is_some(),
        },
    );
    Ok(())
}

pub fn manager_new() -> Result<(Manager, Bus)> {
    let daemon = Daemon::new()?;
    let (notify_fd, notify_socket_path) = notify_socket_prepare()?;
    let mut m = Manager {
        daemon,
        targets: IndexMap::new(),
        last_job_id: 0,
        jobs: BTreeMap::new(),
        notify_fd,
        notify_socket_path,
    };
    m.daemon.set_watchdog();
    set_signal_exit(&mut m)?;
    add_sigrtmin18(&mut m.daemon.event)?;
    if let Err(e) = add_memory_pressure(&mut m.daemon.event) {
        log_debug_errno!(
            e,
            "Failed to allocate memory pressure event source, ignoring"
        );
    }
    let bus = Bus::open_system()?;

    let source = m.daemon.event.add_io(
        m.notify_fd.as_raw_fd(),
        libc::EPOLLIN as u32,
        Rc::new(|m: &mut Manager, _, _| manager_on_notify(m)),
    )?;
    // Before we hear that the child has exited.
    m.daemon.event.set_priority(source, PRIORITY_NORMAL - 1)?;
    Ok((m, bus))
}

fn manager_enumerate_image_class(
    m: &mut Manager,
    class: TargetClass,
    images: ImageClass,
) -> Result {
    for image in image_discover(Some(RuntimeScope::System), images, None)?.into_values() {
        // The host is a target of its own kind, and mstack images are not supported yet.
        if image_is_host(&image) || image.image_type == ImageType::Mstack {
            continue;
        }
        let t = target_new(class, &image.name, &image.path, Some(image.image_type));
        let (_, have_default) = target_list_components(Some(&t))?;
        if !have_default {
            log_debug!(
                "Skipping {} because it has no default component",
                image.path
            );
            continue;
        }
        add_target(m, t);
    }
    Ok(())
}

fn add_target(m: &mut Manager, t: Target) {
    m.targets.insert(t.id.clone(), Rc::new(t));
}

fn manager_enumerate_components(m: &mut Manager) -> Result {
    let (components, have_default) = target_list_components(None)?;
    if have_default {
        add_target(
            m,
            target_new(TargetClass::Host, "host", "sysupdate.d", None),
        );
    }
    for component in components {
        let path = format!("sysupdate.{component}.d");
        add_target(
            m,
            target_new(TargetClass::Component, &component, &path, None),
        );
    }
    Ok(())
}

pub fn manager_ensure_targets(m: &mut Manager) {
    if !m.targets.is_empty() {
        return;
    }
    for class in TargetClass::ALL {
        if let Some(images) = class.image_class()
            && let Err(e) = manager_enumerate_image_class(m, *class, images)
        {
            log_warning_errno!(e, "Failed to enumerate {class}s, ignoring");
        }
    }
    if let Err(e) = manager_enumerate_components(m) {
        log_warning_errno!(e, "Failed to enumerate components, ignoring");
    }
}

fn method_list_targets(m: &mut Manager, _: &Object, msg: &Message) -> BusResult {
    manager_ensure_targets(m);
    let targets: Vec<_> = m
        .targets
        .values()
        .map(|t| {
            let path = ObjectPath(target_bus_path(t).into());
            (t.class.as_str(), t.name.as_str(), path)
        })
        .collect();
    Ok(msg.reply_method_return(&(targets,))?)
}

fn method_list_jobs(m: &mut Manager, _: &Object, msg: &Message) -> BusResult {
    let jobs: Vec<_> = m
        .jobs
        .values()
        .map(|j| {
            (
                j.id,
                j.job_type.as_str(),
                j.progress_percent,
                ObjectPath(j.object_path.as_str().into()),
            )
        })
        .collect();
    Ok(msg.reply_method_return(&(jobs,))?)
}

fn method_list_appstream(m: &mut Manager, _: &Object, msg: &Message) -> BusResult {
    manager_ensure_targets(m);
    let mut urls: Vec<String> = Vec::new();
    for t in m.targets.values() {
        for url in target_get_appstream(t)? {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    Ok(msg.reply_method_return(&(urls,))?)
}

static MANAGER_VTABLE: Vtable<Manager, Object> = Vtable::new(
    0,
    &[
        Vtable::method(
            "ListTargets",
            &[],
            &[("a(sso)", "targets")],
            method_list_targets,
            SD_BUS_VTABLE_UNPRIVILEGED,
        ),
        Vtable::method(
            "ListJobs",
            &[],
            &[("a(tsuo)", "jobs")],
            method_list_jobs,
            SD_BUS_VTABLE_UNPRIVILEGED,
        ),
        Vtable::method(
            "ListAppStream",
            &[],
            &[("as", "urls")],
            method_list_appstream,
            SD_BUS_VTABLE_UNPRIVILEGED,
        ),
        Vtable::signal(
            "JobRemoved",
            &[("t", "id"), ("o", "path"), ("i", "status")],
            0,
        ),
    ],
);

pub const MANAGER_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    vtables: &[&MANAGER_VTABLE],
    children: &[JOB_OBJECT, TARGET_OBJECT],
    ..BusObjectImplementation::new(
        "/org/freedesktop/sysupdate1",
        "org.freedesktop.sysupdate1.Manager",
    )
};

pub fn manager_add_bus_objects(m: &mut Manager, bus: &Bus) -> Result {
    bus_attach_event(m, bus, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
    let objects = m.daemon.bus_event.objects.clone();
    BUS_OBJECTS
        .iter()
        .try_for_each(|i| bus_add_implementation(&objects, i, &Object::Manager))?;
    bus_request_name_async(m, bus, BUS_NAME, 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))?;
    Ok(())
}
