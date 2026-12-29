//! Descriptors kept for a service across restarts, FileDescriptorStoreMax=.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use sd_basic::async_util::asynchronous_close;
use sd_basic::daemon_util::{notify_push_fd, notify_remove_fd_warn};
use sd_basic::errno::errno_is_device_absent;
use sd_basic::fd_util::same_fd;
use sd_basic::fdset::FdSet;
use sd_basic::id128::id128_digest;
use sd_basic::json::{Map, Value, json};
use sd_basic::luo_util::{fd_is_luo_session, luo_create_session, luo_open_device};
use sd_basic::memfd_util::memfd_new_and_seal_string;
use sd_basic::unit_def::{ServiceState, UnitLoadState, UnitType};
use sd_basic::{Errno, Result, log_warning_errno};
use sd_event::{Fired, SourceId};

use super::*;
use crate::manager::Manager;
use crate::unit::UnitIdx;

/// Drops one entry. `propagate_upstream` also asks our own supervisor to forget about it. That is for
/// explicit removals only: when a service merely stops, its descriptors shall come back to us from there.
fn service_fd_store_unlink(m: &mut Manager, u: UnitIdx, i: usize, propagate_upstream: bool) {
    let upstream_index = m[u].service().fd_store[i].index;
    if propagate_upstream && upstream_index > 0 {
        let _ = notify_remove_fd_warn(&format!(
            "{SERVICE_FDSTORE_SUB_FDNAME_PREFIX}{upstream_index}"
        ));
        m[u].service_mut().fd_store[i].index = 0;
        let _ = service_propagate_fd_store_mapping_upstream(m);
    }

    let mut fs = m[u].service_mut().fd_store.remove(i);
    m.event.drop_source(&mut fs.event_source);
    asynchronous_close(fs.fd);
}

pub(super) fn service_release_fd_store(m: &mut Manager, u: UnitIdx) {
    if m[u].service().fd_store.is_empty() {
        return;
    }
    log_unit_debug!(m, u, "Releasing all stored fds.");
    while !m[u].service().fd_store.is_empty() {
        service_fd_store_unlink(m, u, 0, false);
    }
}

/// Drops what exceeds a limit that got lower, the newest descriptors first.
pub(super) fn service_truncate_fd_store(m: &mut Manager, u: UnitIdx) {
    loop {
        let s = m[u].service();
        if s.fd_store.len() <= s.n_fd_store_max as usize + s.luo_sessions.len() {
            break;
        }
        log_unit_debug!(
            m,
            u,
            "Dropping stored fd '{}' to honor FileDescriptorStoreMax={}.",
            s.fd_store[0].fdname,
            s.n_fd_store_max
        );
        service_fd_store_unlink(m, u, 0, false);
    }
}

/// The other end is gone, so the descriptor is of no use anymore.
fn on_fd_store_io(m: &mut Manager, u: UnitIdx, source: SourceId, revents: u32) {
    let Some(i) = m[u]
        .service()
        .fd_store
        .iter()
        .position(|fs| fs.event_source == Some(source))
    else {
        return;
    };
    let fs = &m[u].service().fd_store[i];
    log_unit_debug!(
        m,
        u,
        "Received {} on stored fd {} ({}), closing.",
        if revents & libc::EPOLLERR as u32 != 0 {
            "EPOLLERR"
        } else {
            "EPOLLHUP"
        },
        fs.fd.as_raw_fd(),
        fs.fdname
    );
    service_fd_store_unlink(m, u, i, true);

    let s = m[u].service();
    if s.state == ServiceState::DeadResourcesPinned && s.fd_store.is_empty() {
        service_set_state(m, u, ServiceState::Dead);
    }
}

/// Returns false for a descriptor that is there already.
fn service_check_fd_store(m: &Manager, u: UnitIdx, fd: BorrowedFd<'_>) -> Result<bool> {
    let st = nix::sys::stat::fstat(fd)?;
    log_unit_debug!(
        m,
        u,
        "Trying to stash fd for dev={}:{}/inode={}",
        libc::major(st.st_dev),
        libc::minor(st.st_dev),
        st.st_ino
    );

    let s = m[u].service();
    if s.fd_store.len() >= s.n_fd_store_max as usize {
        // Not EMFILE, that is for when we run out of descriptors ourselves.
        log_unit_debug!(m, u, "Hit fd store limit.");
        return Err(Errno::EXFULL);
    }
    for fs in &s.fd_store {
        if same_fd(fs.fd.as_fd(), fd)? {
            log_unit_debug!(
                m,
                u,
                "Suppressing duplicate fd {} in fd store.",
                fd.as_raw_fd()
            );
            return Ok(false);
        }
    }
    Ok(true)
}

/// Returns false if the store has the descriptor already. It is closed then, as on failure. The new
/// entry is the first one.
pub fn service_add_fd_store(
    m: &mut Manager,
    u: UnitIdx,
    fd: OwnedFd,
    name: Option<&str>,
    do_poll: bool,
    propagate_upstream: bool,
) -> Result<bool> {
    match service_check_fd_store(m, u, fd.as_fd()) {
        Ok(true) => {}
        r => {
            asynchronous_close(fd);
            return r;
        }
    }

    let mut event_source = None;
    if do_poll {
        let handler = Rc::new(move |m: &mut Manager, source: SourceId, fired: Fired| {
            if let Fired::Io { revents, .. } = fired {
                on_fd_store_io(m, u, source, revents);
            }
            Ok(())
        });
        match m.event.add_io(fd.as_raw_fd(), 0, handler) {
            Ok(source) => {
                m.event.set_description(source, "service-fd-store");
                event_source = Some(source);
            }
            // Not everything can be polled.
            Err(Errno::EPERM) => {}
            Err(e) => {
                asynchronous_close(fd);
                return Err(e);
            }
        }
    }

    let fdname = name.unwrap_or("stored").to_owned();
    log_unit_debug!(m, u, "Added fd {} ({fdname}) to fd store.", fd.as_raw_fd());

    // With persistence on, our own supervisor gets a copy, which will come back to us after a restart
    // or a kexec. It is named by a number, since not every name we have is valid there, and a JSON
    // document goes along that says which unit and name the number stands for.
    let propagate_upstream = propagate_upstream
        && matches!(
            m[u].service().fd_store_preserve_mode,
            ExecPreserveMode::Yes | ExecPreserveMode::OnSuccess
        );
    let mut index = 0;
    if propagate_upstream {
        m.fd_store_upstream_next_index += 1;
        let i = m.fd_store_upstream_next_index;
        match notify_push_fd(
            fd.as_fd(),
            &format!("{SERVICE_FDSTORE_SUB_FDNAME_PREFIX}{i}"),
        ) {
            Ok(_) => index = i,
            Err(e) => {
                log_unit_debug_errno!(
                    m,
                    u,
                    e,
                    "Failed to propagate fd '{fdname}' to upstream supervisor as index {i}, ignoring"
                );
            }
        }
    }

    m[u].service_mut().fd_store.insert(
        0,
        ServiceFdStore {
            fd,
            fdname,
            event_source,
            do_poll,
            index,
        },
    );

    if propagate_upstream {
        let _ = service_propagate_fd_store_mapping_upstream(m);
    }
    Ok(true)
}

pub(super) fn service_add_fd_store_set(
    m: &mut Manager,
    u: UnitIdx,
    fds: &mut FdSet,
    name: Option<&str>,
    do_poll: bool,
    propagate_upstream: bool,
) -> Result {
    while let Some(fd) = fds.steal_first() {
        match service_add_fd_store(m, u, fd, name, do_poll, propagate_upstream) {
            Ok(_) => {}
            Err(Errno::EXFULL) => {
                log_unit_warning_errno_field!(
                    m,
                    u,
                    Errno::EXFULL,
                    "Cannot store more fds than FileDescriptorStoreMax={}, closing remaining.",
                    m[u].service().n_fd_store_max
                );
                return Err(Errno::EXFULL);
            }
            Err(e) => return Err(log_unit_error_errno!(m, u, e, "Failed to add fd to store")),
        }
    }
    Ok(())
}

/// The name of a session in the kernel: always the same for the same unit and name, and short enough.
fn service_build_luo_session_name(unit_id: &str, name: &str) -> String {
    // Kernels without commit 97b67e64affb cannot show the link in /proc/self/fd/ if it is longer than
    // 64 bytes, and that is where the name is read back from.
    const NAME_MAX: usize = 64 - "anon_inode:[luo_session] ".len() - 1;
    // 96 bits, which leaves some room for a recognizable part of the unit name.
    const DIGEST_CHARS: usize = 24;

    let digest = id128_digest(format!("{unit_id}/{name}")).to_string();
    let prefix = &unit_id[..unit_id.len().min(NAME_MAX - DIGEST_CHARS - 1)];
    format!("{prefix}-{}", &digest[..DIGEST_CHARS])
}

/// Creates the sessions of LUOSession= and passes them to the service through the store.
pub(super) fn service_setup_luo_sessions(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].service().luo_sessions.is_empty() {
        return Ok(());
    }
    if !m.is_system() {
        log_unit_debug!(
            m,
            u,
            "LUOSession= is only supported in the system manager, ignoring."
        );
        return Ok(());
    }

    let device_fd = match luo_open_device() {
        Ok(fd) => fd,
        Err(e) if errno_is_device_absent(e) => {
            log_unit_full_errno_field!(
                m,
                u,
                sd_basic::log::LOG_DEBUG,
                e,
                "No /dev/liveupdate device found, not handing out LUO sessions."
            );
            return Ok(());
        }
        Err(e) => {
            return Err(log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to open /dev/liveupdate"
            ));
        }
    };

    for name in m[u].service().luo_sessions.clone() {
        let is_given_out = m[u]
            .service()
            .fd_store
            .iter()
            .any(|fs| fs.fdname == name && fd_is_luo_session(fs.fd.as_fd()) == Ok(true));
        if is_given_out {
            continue;
        }

        let session_name = service_build_luo_session_name(&m[u].id, &name);
        let session_fd = match luo_create_session(device_fd.as_fd(), &session_name) {
            Ok(fd) => fd,
            Err(e) => {
                log_unit_warning_errno!(
                    m,
                    u,
                    e,
                    "Failed to create LUO session '{session_name}', ignoring"
                );
                continue;
            }
        };
        service_add_fd_store(m, u, session_fd, Some(&name), false, false).map_err(|e| {
            log_unit_warning_errno!(m, u, e, "Failed to hand out LUO session '{name}'")
        })?;
        log_unit_debug!(
            m,
            u,
            "Handed out LUO session '{name}' (kernel name '{session_name}')."
        );
    }
    Ok(())
}

/// Tells our own supervisor which unit and name the numbers stand for that our descriptors have there:
///
/// `{"foo.service":[{"name":"bar","index":1}]}`
pub fn service_propagate_fd_store_mapping_upstream(m: &mut Manager) -> Result {
    let mut root = Map::new();
    for unit in m
        .units
        .values()
        .map(|u| &m[*u])
        .filter(|unit| unit.unit_type() == UnitType::Service)
    {
        let entries: Vec<Value> = unit
            .service()
            .fd_store
            .iter()
            .filter(|fs| fs.index > 0)
            .map(|fs| json!({ "name": fs.fdname, "index": fs.index }))
            .collect();
        if !entries.is_empty() {
            root.insert(unit.id.clone(), Value::from(entries));
        }
    }

    if root.is_empty() {
        // If we never sent one, this would be the one that was just handed back to us.
        if m.fd_store_upstream_next_index > 0 {
            let _ = notify_remove_fd_warn(SERVICE_FDSTORE_MAPPING_FDNAME);
        }
        return Ok(());
    }

    let fd = memfd_new_and_seal_string(
        Some(SERVICE_FDSTORE_MAPPING_FDNAME),
        &Value::from(root).to_string(),
    )
    .map_err(|e| log_warning_errno!(e, "Failed to create fdstore-mapping memfd"))?;
    notify_push_fd(fd.as_fd(), SERVICE_FDSTORE_MAPPING_FDNAME)
        .map(drop)
        .map_err(|e| {
            log_warning_errno!(
                e,
                "Failed to propagate fdstore-mapping to upstream supervisor"
            )
        })
}

/// Takes back a descriptor that somebody else kept for the service while there was no manager.
pub(super) fn service_attach_external_fd_to_fdstore(
    m: &mut Manager,
    u: UnitIdx,
    fd: OwnedFd,
    fdname: &str,
    index: u64,
) -> Result {
    // If there is no unit file yet, accept it anyway, and keep it until there is one or the unit is
    // stopped explicitly. Not to be propagated, as it just came from there.
    let is_added = service_add_fd_store_unbounded(m, u, fd, Some(fdname), true).map_err(|e| {
        log_unit_debug_errno!(m, u, e, "Failed to add LUO fd '{fdname}' to fd store")
    })?;
    if !is_added {
        return Ok(());
    }

    // Our supervisor knows it by this number. New ones must not collide with that.
    if index > 0 {
        m[u].service_mut().fd_store[0].index = index;
        m.fd_store_upstream_next_index = m.fd_store_upstream_next_index.max(index);
    }

    // The deserialized state is another one if the service runs, and the actual one is still to be set.
    let s = m[u].service();
    if s.state == ServiceState::Dead
        && s.deserialized_state == ServiceState::Dead
        && matches!(
            s.fd_store_preserve_mode,
            ExecPreserveMode::Yes | ExecPreserveMode::OnSuccess
        )
    {
        service_set_state(m, u, ServiceState::DeadResourcesPinned);
        m[u].service_mut().deserialized_state = ServiceState::DeadResourcesPinned;
    }

    log_unit_debug!(m, u, "Restored fd '{fdname}'.");
    Ok(())
}

/// Like [`service_add_fd_store`], but raises the limit as needed if the unit has no unit file (yet) that
/// could say what it is.
pub(super) fn service_add_fd_store_unbounded(
    m: &mut Manager,
    u: UnitIdx,
    fd: OwnedFd,
    name: Option<&str>,
    do_poll: bool,
) -> Result<bool> {
    let is_not_found = m[u].load_state == UnitLoadState::NotFound;
    if is_not_found {
        let s = m[u].service_mut();
        s.fd_store_preserve_mode = ExecPreserveMode::Yes;
        s.n_fd_store_max += 1;
    }
    let r = service_add_fd_store(m, u, fd, name, do_poll, false);
    if r != Ok(true) && is_not_found {
        m[u].service_mut().n_fd_store_max -= 1;
    }
    r
}

pub(super) fn service_remove_fd_store(m: &mut Manager, u: UnitIdx, name: &str) {
    while let Some(i) = m[u]
        .service()
        .fd_store
        .iter()
        .position(|fs| fs.fdname == name)
    {
        let fd = m[u].service().fd_store[i].fd.as_raw_fd();
        log_unit_debug!(
            m,
            u,
            "Got explicit request to remove fd {fd} ({name}), closing."
        );
        service_fd_store_unlink(m, u, i, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luo_session_name() {
        let name = service_build_luo_session_name("foo.service", "bar");
        assert_eq!(name.len(), "foo.service-".len() + 24);
        assert_eq!(name, service_build_luo_session_name("foo.service", "bar"));
        assert_ne!(name, service_build_luo_session_name("foo.service", "baz"));

        let name = service_build_luo_session_name("a-rather-long-name-for-a-unit.service", "bar");
        assert_eq!(name.len(), 38);
        assert!(name.starts_with("a-rather-long-"));
    }
}
