//! The part of `src/core/bpf-restrict-fs.c` that runs for each process: telling the LSM program,
//! which the manager has loaded, about the file systems of this cgroup.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

use indexmap::IndexSet;
use sd_basic::filesystems::fs_type_from_string;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_warning};

const BPF_MAP_CREATE: libc::c_long = 0;
const BPF_MAP_UPDATE_ELEM: libc::c_long = 2;
const BPF_MAP_DELETE_ELEM: libc::c_long = 3;
const BPF_MAP_TYPE_HASH: u32 = 1;

/// Enough for all types there are.
const MAX_ENTRIES: u32 = 128;

/// `union bpf_attr` for `BPF_MAP_CREATE`, as far as we need it.
#[repr(C)]
#[derive(Default)]
struct MapCreate {
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
}

/// `union bpf_attr` for `BPF_MAP_*_ELEM`.
#[repr(C)]
struct MapElem {
    map_fd: u32,
    key: u64,
    value: u64,
    flags: u64,
}

/// # Safety
/// `attr` is the structure for this command, and what it refers to outlives the call.
unsafe fn bpf<T>(cmd: libc::c_long, attr: &T) -> Result<libc::c_long> {
    // SAFETY: the structure comes with its size, and the caller vouches for the rest.
    Errno::result(unsafe { libc::syscall(libc::SYS_bpf, cmd, attr, size_of::<T>()) })
}

fn map_create() -> Result<OwnedFd> {
    let attr = MapCreate {
        map_type: BPF_MAP_TYPE_HASH,
        key_size: 4,
        value_size: 4,
        max_entries: MAX_ENTRIES,
    };
    // SAFETY: the structure for this command, without addresses.
    let fd = unsafe { bpf(BPF_MAP_CREATE, &attr)? };
    // SAFETY: a new descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// `key` has the size that the map has for it.
fn map_elem<K>(cmd: libc::c_long, map: BorrowedFd, key: &K, value: Option<&u32>) -> Result {
    let attr = MapElem {
        map_fd: map.as_raw_fd() as u32,
        key: (&raw const *key) as u64,
        value: value.map_or(0, |v| (&raw const *v) as u64),
        flags: 0,
    };
    // SAFETY: the structure for these commands. The kernel only reads what it refers to, and all of that is borrowed.
    unsafe { bpf(cmd, &attr).map(drop) }
}

pub fn bpf_restrict_fs_update(
    filesystems: &IndexSet<String>,
    cgroup_id: u64,
    outer_map_fd: BorrowedFd,
    allow_list: bool,
) -> Result {
    let inner = map_create()
        .map_err(|e| log_error_errno!(e, "bpf-restrict-fs: Failed to create inner BPF map"))?;
    map_elem(
        BPF_MAP_UPDATE_ELEM,
        outer_map_fd,
        &cgroup_id,
        Some(&(inner.as_raw_fd() as u32)),
    )
    .map_err(|e| log_error_errno!(e, "bpf-restrict-fs: Error populating BPF map"))?;
    // The key 0 says what the others mean.
    map_elem(
        BPF_MAP_UPDATE_ELEM,
        inner.as_fd(),
        &0u32,
        Some(&u32::from(allow_list)),
    )
    .map_err(|e| log_error_errno!(e, "bpf-restrict-fs: Error initializing map"))?;

    for fs in filesystems {
        let Ok(magic) = fs_type_from_string(fs) else {
            log_warning!("bpf-restrict-fs: Invalid filesystem name '{fs}', ignoring.");
            continue;
        };
        log_debug!("bpf-restrict-fs: Restricting filesystem access to '{fs}'");
        for m in magic {
            if let Err(e) = map_elem(BPF_MAP_UPDATE_ELEM, inner.as_fd(), &(*m as u32), Some(&1)) {
                log_error_errno!(e, "bpf-restrict-fs: Failed to update BPF map");
                if let Err(e) = map_elem(BPF_MAP_DELETE_ELEM, outer_map_fd, &cgroup_id, None) {
                    log_debug_errno!(
                        e,
                        "bpf-restrict-fs: Failed to delete cgroup entry from BPF map"
                    );
                }
                return Err(e);
            }
        }
    }
    Ok(())
}
