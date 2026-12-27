//! `src/nsresourced/userns-restrict.c`: loads the programs of [`crate::userns_restrict_bpf`], and maintains their maps.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use sd_basic::lsm_util::lsm_supported;
use sd_basic::mkdir::mkdir_p;
use sd_basic::namespace_util::{NamespaceType, fd_is_namespace};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_info,
    log_warning_errno,
};
use sd_bpf::bpf_program::*;

use crate::userns_restrict_bpf::{Hook, Maps, attach, load};

const USERNS_MAX: u32 = 16 * 1024;

// No dots in any of these: the BPF file system reserves names with one, and lookups fail with EPERM.
const PROGRAM_LINK_PREFIX: &str = "/sys/fs/bpf/systemd/userns-restrict-v2/programs";
const MAP_LINK_PREFIX: &str = "/sys/fs/bpf/systemd/userns-restrict-v2/maps";

/// Until v261 programs were pinned here that a single unshare() is enough to get around. They would stay attached next to
/// ours.
const OBSOLETE_LINK_PREFIX: &str = "/sys/fs/bpf/systemd/userns-restrict";

pub struct UsernsRestrictBpf {
    maps: Maps,
    programs: Vec<(Hook, OwnedFd)>,
    links: Vec<OwnedFd>,
}

/// Takes the map that is pinned, if there is one like that already, as libbpf does.
fn map_new(name: &str, pin: bool, wanted: MapInfo) -> Result<OwnedFd> {
    let path = format!("{MAP_LINK_PREFIX}/{name}");
    if pin {
        match bpf_obj_get(&path) {
            Ok(fd) => {
                let found: MapInfo = bpf_obj_get_info_by_fd(fd.as_fd())?;
                if (MapInfo { id: 0, ..found }) != wanted {
                    log_debug!("Couldn't reuse pinned map at '{path}': parameter mismatch");
                    return Err(Errno::EINVAL);
                }
                return Ok(fd);
            }
            Err(Errno::ENOENT) => (),
            Err(e) => return Err(e),
        }
    }
    let fd = bpf_map_new(
        name,
        wanted.map_type,
        wanted.key_size as usize,
        wanted.value_size as usize,
        wanted.max_entries as usize,
        wanted.map_flags,
    )?;
    if pin {
        bpf_obj_pin(fd.as_fd(), &path)
            .map_err(|e| log_error_errno!(e, "Failed to pin BPF maps"))?;
    }
    Ok(fd)
}

/// Loads the programs, but does not attach them, so that the caller can fill the maps before the policy is in effect.
pub fn userns_restrict_install(pin: bool) -> Result<UsernsRestrictBpf> {
    match lsm_supported("bpf") {
        Ok(true) => (),
        Ok(false) => {
            log_error!("bpf-lsm not supported, can't lock down user namespace.");
            return Err(Errno::EOPNOTSUPP);
        }
        Err(Errno::ENOPKG) => {
            log_error!("bpf-lsm support not available, as securityfs is not mounted.");
            return Err(Errno::EOPNOTSUPP);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if bpf-lsm support is available"
            ));
        }
    }

    if pin {
        for d in [MAP_LINK_PREFIX, PROGRAM_LINK_PREFIX] {
            if let Err(e) = mkdir_p(d, 0o755) {
                log_warning_errno!(e, "Failed to create '{d}', ignoring");
            }
        }
    }

    let hash = MapInfo {
        map_type: BPF_MAP_TYPE_HASH,
        key_size: 4,
        value_size: 4,
        max_entries: USERNS_MAX,
        ..Default::default()
    };
    let ringbuf = MapInfo {
        map_type: BPF_MAP_TYPE_RINGBUF,
        max_entries: USERNS_MAX * 4,
        ..Default::default()
    };
    let load_all = || -> Result<UsernsRestrictBpf> {
        let maps = Maps {
            userns_managed: map_new("userns_managed", pin, hash)?,
            userns_setgroups_deny: map_new("userns_setgroups_deny", pin, hash)?,
            userns_ringbuf: map_new("userns_ringbuf", pin, ringbuf)?,
        };
        let programs = load(&maps)?;
        Ok(UsernsRestrictBpf {
            maps,
            programs,
            links: Vec::new(),
        })
    };
    load_all().map_err(|e| log_error_errno!(e, "Failed to load BPF object"))
}

/// Links that were pinned by [`UsernsRestrictBpf::attach`], and are given up unless all of them could be.
#[derive(Default)]
struct Pinned(Vec<String>);

impl Drop for Pinned {
    fn drop(&mut self) {
        for p in &self.0 {
            if let Err(e) = nix::unistd::unlink(p.as_str())
                && e != Errno::ENOENT
            {
                log_debug_errno!(e, "Failed to unpin '{p}', ignoring");
            }
        }
    }
}

impl UsernsRestrictBpf {
    pub fn userns_ringbuf(&self) -> BorrowedFd<'_> {
        self.maps.userns_ringbuf.as_fd()
    }

    /// Puts the policy in effect.
    pub fn attach(&mut self, pin: bool) -> Result {
        let mut pinned = Pinned::default();
        for (hook, program) in &self.programs {
            let path = format!("{PROGRAM_LINK_PREFIX}/{}", hook.name());
            if pin {
                match bpf_obj_get(&path) {
                    Ok(link) => {
                        log_debug!(
                            "userns-restrict BPF-LSM program userns_restrict_{} already attached.",
                            hook.name()
                        );
                        self.links.push(link);
                        continue;
                    }
                    Err(Errno::ENOENT) => (),
                    Err(e) => {
                        return Err(log_error_errno!(e, "Unable to open pinned program link"));
                    }
                }
            }
            let link = attach(*hook, program.as_fd())
                .map_err(|e| log_error_errno!(e, "Failed to attach LSM BPF program"))?;
            log_info!(
                "userns-restrict BPF-LSM program userns_restrict_{} now attached.",
                hook.name()
            );
            if pin {
                bpf_obj_pin(link.as_fd(), &path)
                    .map_err(|e| log_error_errno!(e, "Failed to pin LSM attachment"))?;
                pinned.0.push(path);
            }
            self.links.push(link);
        }
        pinned.0.clear();

        // Only now that ours enforce the policy: to remove the old links detaches the programs, and until then there would
        // be no policy for the user namespaces from before an upgrade.
        if pin {
            let _ = rm_rf(OBSOLETE_LINK_PREFIX, RemoveFlags::PHYSICAL);
        }
        Ok(())
    }

    pub fn register_by_inode(&self, userns_inode: u64) -> Result {
        // The keys have 32 bits, and so have the inode numbers of namespaces.
        let Ok(ino) = u32::try_from(userns_inode) else {
            return Err(Errno::EINVAL);
        };
        bpf_map_update_element(self.maps.userns_managed.as_fd(), &ino, &1u32)
            .map_err(|e| log_debug_errno!(e, "Failed to add userns inode to managed map"))?;
        log_debug!("Restricting persistent writes for userns inode {userns_inode}");
        Ok(())
    }

    pub fn register_by_fd(&self, userns_fd: BorrowedFd<'_>) -> Result {
        self.register_by_inode(userns_inode(userns_fd)?)
    }

    pub fn reset_by_inode(&self, userns_inode: u64) -> Result {
        // Larger ones cannot be in our maps.
        let Ok(u) = u32::try_from(userns_inode) else {
            return Ok(());
        };
        for (map, name) in [
            (&self.maps.userns_managed, "managed"),
            (&self.maps.userns_setgroups_deny, "setgroups deny"),
        ] {
            match bpf_map_delete_element(map.as_fd(), &u) {
                // Ordinary, e.g. when the maps are new.
                Ok(()) | Err(Errno::ENOENT) => (),
                Err(e) => {
                    return Err(log_debug_errno!(
                        e,
                        "Failed to remove entry for inode {userns_inode} from {name} map"
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn setgroups_deny_by_inode(&self, userns_inode: u64) -> Result {
        let Ok(ino) = u32::try_from(userns_inode) else {
            return Err(Errno::EINVAL);
        };
        bpf_map_update_element(self.maps.userns_setgroups_deny.as_fd(), &ino, &1u32)
            .map_err(|e| log_debug_errno!(e, "Failed to add userns inode to setgroups deny map"))?;
        log_debug!("Denying setgroups() on userns inode {userns_inode}");
        Ok(())
    }

    pub fn setgroups_deny_by_fd(&self, userns_fd: BorrowedFd<'_>) -> Result {
        self.setgroups_deny_by_inode(userns_inode(userns_fd)?)
    }
}

fn userns_inode(userns_fd: BorrowedFd<'_>) -> Result<u64> {
    let is_userns = fd_is_namespace(userns_fd, Some(NamespaceType::User)).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to determine if file descriptor is user namespace"
        )
    })?;
    if !is_userns {
        log_debug!("User namespace fd is not actually a user namespace fd.");
        return Err(Errno::EBADF);
    }
    let st = nix::sys::stat::fstat(userns_fd).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to fstat() user namespace {}",
            userns_fd.as_raw_fd()
        )
    })?;
    Ok(st.st_ino)
}
