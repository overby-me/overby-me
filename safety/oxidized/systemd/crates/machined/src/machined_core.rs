//! Finding machines, collecting those that are gone, and asking them for what only they know.

use std::os::fd::{AsFd, BorrowedFd};
use std::rc::Rc;

use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
use sd_basic::cgroup_util::{
    cg_path_get_unit, cg_path_get_user_unit_full, cg_pid_get_unit, cg_pidref_get_path_shifted,
    cg_pidref_get_unit_full,
};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::env_file::load_env_data_pairs;
use sd_basic::log::LOG_DEBUG;
use sd_basic::namespace_util::{
    NamespaceSelection, NamespaceType, pidref_in_same_namespace, pidref_namespace_open,
};
use sd_basic::os_util::{ImageClass, load_os_release_pairs, open_os_release};
use sd_basic::pidref::PidRef;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, namespace_fork, pidref_get_ppid_as_pidref,
    pidref_wait_for_terminate_and_check,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_warning_errno};
use sd_event::{Enabled, PRIORITY_IDLE};
use sd_machine_shared::discover_image::{Image, image_find, image_rename};
use sd_machine_shared::local_addresses::{LocalAddress, local_addresses};
use sd_shared::log_full_synthetic;

use crate::machine::{
    Machine, MachineClass, MachineId, MachineState, machine_finalize, machine_free,
    machine_get_state, machine_link, machine_may_gc, machine_new, machine_owns_gid,
    machine_owns_uid, machine_stop,
};
use crate::machined::Manager;

fn user_manager_get_unit_by_pidref(pidref: &PidRef) -> Result<(String, Option<String>)> {
    let cgroup = cg_pidref_get_path_shifted(pidref, None)?;

    // cg_path_get_user_unit_full() strips any user manager, so make sure that it is ours and not that of somebody else
    // with a unit of the same name.
    if cg_path_get_unit(&cgroup)? != cg_pid_get_unit(0)? {
        return Err(Errno::ENXIO);
    }
    cg_path_get_user_unit_full(&cgroup)
}

/// The unit, and what is below it, in the service manager we are running for.
pub fn manager_get_unit_by_pidref(
    m: &Manager,
    pidref: &PidRef,
) -> Result<(String, Option<String>)> {
    match m.runtime_scope {
        RuntimeScope::User => user_manager_get_unit_by_pidref(pidref),
        _ => cg_pidref_get_unit_full(pidref),
    }
}

pub fn manager_get_machine_by_pidref(m: &Manager, pidref: &PidRef) -> Option<MachineId> {
    let mut current = pidref.clone();
    loop {
        if let Some(id) = m.machine_by_leader(&current) {
            return Some(id);
        }
        if let Ok((unit, _)) = manager_get_unit_by_pidref(m, &current)
            && let Some(id) = m.machine_by_unit(&unit)
        {
            return Some(id);
        }
        // Maybe it is in the unit of a user. Then PID 1 of the container is somewhere up the tree.
        current = pidref_get_ppid_as_pidref(&current).ok()?;
    }
}

pub fn manager_add_machine(m: &mut Manager, name: &str) -> Result<MachineId> {
    match m.machine_by_name(name) {
        Some(id) => Ok(id),
        None => machine_link(m, machine_new(None, name)),
    }
}

fn find_machine(
    m: &Manager,
    id: u32,
    owns: fn(&Machine, u32) -> Result<Option<u32>>,
) -> Result<Option<(MachineId, u32)>> {
    for (machine_id, machine) in m.machines() {
        if let Some(converted) = owns(machine, id)? {
            return Ok(Some((machine_id, converted)));
        }
    }
    Ok(None)
}

/// The machine that has this UID of the host, and what it is in there.
pub fn manager_find_machine_for_uid(
    m: &Manager,
    uid: libc::uid_t,
) -> Result<Option<(MachineId, libc::uid_t)>> {
    find_machine(m, uid, machine_owns_uid)
}

pub fn manager_find_machine_for_gid(
    m: &Manager,
    gid: libc::gid_t,
) -> Result<Option<(MachineId, libc::gid_t)>> {
    find_machine(m, gid, machine_owns_gid)
}

pub fn manager_gc(m: &mut Manager, drop_not_started: bool) {
    while let Some(id) = m.machine_gc_queue.pop() {
        m[id].in_gc_queue = false;

        if machine_may_gc(m, id, drop_not_started)
            && machine_get_state(&m[id]) != MachineState::Closing
        {
            log_debug!("Stopping machine '{}' due to GC.", m[id].name);
            let _ = machine_stop(m, id);
        }

        // Stopping it probably gave it a job to wait for. If not, it is time to let it go.
        if machine_may_gc(m, id, drop_not_started) {
            log_debug!("Finalizing machine '{}' due to GC.", m[id].name);
            machine_finalize(m, id);
            machine_free(m, id);
        }
    }
}

pub fn manager_enqueue_gc(m: &mut Manager) {
    let event = &mut m.daemon.event;
    if let Some(source) = m.deferred_gc_event_source {
        if let Err(e) = event.set_enabled(source, Enabled::OneShot) {
            log_warning_errno!(e, "Failed to enable GC event source, ignoring");
        }
        return;
    }
    let on_deferred_gc = Rc::new(|m: &mut Manager, _, _| {
        manager_gc(m, true);
        Ok(())
    });
    match event.add_defer(on_deferred_gc) {
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed to allocate GC event source, ignoring"
        )),
        Ok(source) => {
            if let Err(e) = event.set_priority(source, PRIORITY_IDLE) {
                log_warning_errno!(e, "Failed to tweak priority of event source, ignoring");
            }
            event.set_description(source, "deferred-gc");
            m.deferred_gc_event_source = Some(source);
        }
    }
}

const NAMESPACE_FORK_FLAGS: ForkFlags = ForkFlags::RESET_SIGNALS.union(ForkFlags::DEATHSIG_SIGKILL);

const EXIT_NOT_FOUND: i32 = 2;

fn exit_child(status: i32) -> ! {
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(status) }
}

fn socketpair_seqpacket() -> Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::empty(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to call socketpair()"))
}

/// One message, empty at the end. What does not fit into the buffer is lost.
fn read_packet<'a>(fd: BorrowedFd, buf: &'a mut [u8]) -> Result<&'a [u8]> {
    let n = nix::unistd::read(fd, buf)
        .map_err(|e| log_debug_errno!(e, "Failed to read from socket()"))?;
    Ok(&buf[..n])
}

fn write_addresses(fd: BorrowedFd) -> i32 {
    let addresses = match local_addresses(None, 0, libc::AF_UNSPEC) {
        Ok(addresses) => addresses,
        Err(e) => {
            log_debug_errno!(e, "Failed to get local addresses");
            return libc::EXIT_FAILURE;
        }
    };
    for a in addresses {
        if let Err(e) = nix::unistd::write(fd, &a.to_wire()) {
            log_debug_errno!(e, "Failed to write to socket");
            return libc::EXIT_FAILURE;
        }
    }
    libc::EXIT_SUCCESS
}

/// `ENONET` if a container uses the network of the host.
pub fn machine_get_addresses(machine: &Machine) -> Result<Vec<LocalAddress>> {
    match machine.class {
        Some(MachineClass::Host) => {
            return local_addresses(None, 0, libc::AF_UNSPEC)
                .map_err(|e| log_debug_errno!(e, "Failed to get local addresses"));
        }
        Some(MachineClass::Container) => (),
        _ => return Err(Errno::EOPNOTSUPP),
    }

    if pidref_in_same_namespace(None, Some(&machine.leader), NamespaceType::Net)
        .map_err(|e| log_debug_errno!(e, "Failed to check if container has private network"))?
    {
        return Err(Errno::ENONET);
    }
    let ns = pidref_namespace_open(&machine.leader, NamespaceSelection::NETNS)
        .map_err(|e| log_debug_errno!(e, "Failed to open namespace"))?;
    let (receive, send) = socketpair_seqpacket()?;

    let child = match namespace_fork(
        "(sd-addrns)",
        "(sd-addr)",
        NAMESPACE_FORK_FLAGS,
        ns.borrow(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to fork()"))?
    {
        ForkResult::Parent(child) => child,
        ForkResult::Child(_) => {
            drop(receive);
            exit_child(write_addresses(send.as_fd()))
        }
    };
    drop(send);

    let mut list = Vec::new();
    let mut buf = [0; 64];
    loop {
        let packet = read_packet(receive.as_fd(), &mut buf)?;
        if packet.is_empty() {
            break;
        }
        list.push(LocalAddress::from_wire(packet).map_err(|e| {
            log_full_synthetic!(LOG_DEBUG, e, "Received unexpectedly short message")
        })?);
    }

    let status =
        pidref_wait_for_terminate_and_check(Some("(sd-addrns)"), &child, WaitFlags::empty())
            .map_err(|e| log_debug_errno!(e, "Failed to wait for child"))?;
    if status != libc::EXIT_SUCCESS {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::ESHUTDOWN,
            "Child died abnormally"
        ));
    }
    Ok(list)
}

fn write_os_release(to: BorrowedFd) -> i32 {
    let fd = match open_os_release(None) {
        Ok((_, fd)) => fd,
        Err(Errno::ENOENT) => return EXIT_NOT_FOUND,
        Err(e) => {
            log_debug_errno!(e, "Failed to read OS release");
            return libc::EXIT_FAILURE;
        }
    };
    match copy_bytes(fd.as_fd(), to, u64::MAX, CopyFlags::empty()) {
        Ok(_) => libc::EXIT_SUCCESS,
        Err(e) => {
            log_debug_errno!(e, "Failed to write to fd");
            libc::EXIT_FAILURE
        }
    }
}

/// Keys and values in turn. `ENOENT` if the machine has no such file.
pub fn machine_get_os_release(machine: &Machine) -> Result<Vec<String>> {
    match machine.class {
        Some(MachineClass::Host) => {
            return load_os_release_pairs(None)
                .map_err(|e| log_debug_errno!(e, "Failed to load OS release information"));
        }
        Some(MachineClass::Container) => (),
        _ => return Err(Errno::EOPNOTSUPP),
    }

    let which = NamespaceSelection::PIDNS | NamespaceSelection::MNTNS | NamespaceSelection::ROOT;
    let ns = pidref_namespace_open(&machine.leader, which)
        .map_err(|e| log_debug_errno!(e, "Failed to open namespace"))?;
    let (receive, send) = socketpair_seqpacket()?;

    let child = match namespace_fork(
        "(sd-osrelns)",
        "(sd-osrel)",
        NAMESPACE_FORK_FLAGS,
        ns.borrow(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to fork()"))?
    {
        ForkResult::Parent(child) => child,
        ForkResult::Child(_) => {
            drop(receive);
            exit_child(write_os_release(send.as_fd()))
        }
    };
    drop(send);

    // Larger than anything copy_bytes() sends at once.
    let mut buf = vec![0; 1024 * 1024];
    let mut data = Vec::new();
    loop {
        let packet = read_packet(receive.as_fd(), &mut buf)?;
        if packet.is_empty() {
            break;
        }
        data.extend_from_slice(packet);
    }
    let l = load_env_data_pairs(&data, "/etc/os-release")
        .map_err(|e| log_debug_errno!(e, "Failed to load OS release information"))?;

    match pidref_wait_for_terminate_and_check(Some("(sd-osrelns)"), &child, WaitFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to wait for child"))?
    {
        libc::EXIT_SUCCESS => Ok(l),
        EXIT_NOT_FOUND => Err(Errno::ENOENT),
        _ => Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::ESHUTDOWN,
            "Child died abnormally"
        )),
    }
}

/// Puts the image into `Manager::image_cache`, where it stays until there is nothing else to do.
pub fn manager_acquire_image<'a>(m: &'a mut Manager, name: &str) -> Result<&'a mut Image> {
    if m.image_cache.contains_key(name) {
        return Ok(&mut m.image_cache[name]);
    }

    let event = &mut m.daemon.event;
    let source = match m.image_cache_defer_event {
        Some(source) => source,
        None => {
            let flush = Rc::new(|m: &mut Manager, _, _| {
                m.image_cache.clear();
                Ok(())
            });
            let source = event
                .add_defer(flush)
                .map_err(|e| log_debug_errno!(e, "Failed to add deferred event"))?;
            m.image_cache_defer_event = Some(source);
            event
                .set_priority(source, PRIORITY_IDLE)
                .map_err(|e| log_debug_errno!(e, "Failed to set source priority for event"))?;
            source
        }
    };
    event
        .set_enabled(source, Enabled::OneShot)
        .map_err(|e| log_debug_errno!(e, "Failed to enable source"))?;

    let image = image_find(Some(m.runtime_scope), ImageClass::Machine, name, None)
        .map_err(|e| log_debug_errno!(e, "Failed to find image"))?;
    Ok(m.image_cache
        .entry(name.to_owned())
        .insert_entry(image)
        .into_mut())
}

/// The cache is by name, so the image leaves it for a moment. It is not put back if that fails.
pub fn rename_image_and_update_cache(m: &mut Manager, name: &str, new_name: &str) -> Result {
    let mut image = m.image_cache.shift_remove(name).ok_or(Errno::ENOENT)?;
    image_rename(&mut image, new_name, m.runtime_scope)?;
    m.image_cache.insert(image.name.clone(), image);
    Ok(())
}

/// Names and values that alternate, as pairs.
pub fn strv_pairs(l: &[String]) -> Vec<(&str, &str)> {
    l.as_chunks::<2>()
        .0
        .iter()
        .map(|[k, v]| (k.as_str(), v.as_str()))
        .collect()
}
