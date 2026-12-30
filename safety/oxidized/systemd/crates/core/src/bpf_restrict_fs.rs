//! `src/core/bpf-restrict-fs.c` and `src/bpf/restrict-fs.bpf.c`: RestrictFileSystems=. One program for
//! the whole system looks up the list of the cgroup that a process is in.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use indexmap::IndexSet;
use sd_basic::filesystems::fs_type_from_string;
use sd_basic::lsm_util::lsm_supported;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno, log_info,
    log_warning, log_warning_errno,
};

use crate::bpf_asm::Assembler;
use crate::bpf_link::bpf_program_attach_lsm;
use crate::bpf_program::*;
use crate::bpf_util::Btf;
use crate::manager::Manager;
use crate::unit::UnitIdx;

/// Should be enough for all types of file systems.
const INNER_MAP_SIZE: usize = 128;

const CGROUP_HASH_SIZE_MAX: usize = 2048;

/// Runs whenever a file is opened. The map contains one for each restricted cgroup, with the magic
/// numbers of file systems as keys.
fn restrict_filesystems_program(btf: &Btf, cgroup_hash: BorrowedFd<'_>) -> Result<Vec<BpfInsn>> {
    const TMP: i16 = -8;
    const RAW_MAGIC: i16 = -16;
    const CGROUP_ID: i16 = -24;
    const MAGIC: i16 = -28;
    const ZERO: i16 = -32;
    // From the file to the magic number of its file system.
    let chain = [
        btf.member("file", "f_inode")?,
        btf.member("inode", "i_sb")?,
        btf.member("super_block", "s_magic")?,
    ];

    let mut a = Assembler::new();
    let [out, allow, deny, deny_list] = [(); 4].map(|()| a.label());

    // What programs before this one say about it counts.
    a.emit(&[
        BpfInsn::ldx_mem(BPF_DW, BPF_REG_6, BPF_REG_1, 0),
        BpfInsn::ldx_mem(BPF_DW, BPF_REG_0, BPF_REG_1, 8),
    ]);
    a.jump32_if(BPF_JNE, BPF_REG_0, 0, out);

    a.core_read(BPF_REG_6, &chain, 8, TMP, RAW_MAGIC);
    a.emit(&[
        // The keys are 32 bits wide.
        BpfInsn::ldx_mem(BPF_DW, BPF_REG_1, BPF_REG_10, RAW_MAGIC),
        BpfInsn::stx_mem(BPF_W, BPF_REG_10, BPF_REG_1, MAGIC),
        BpfInsn::call(BPF_FUNC_GET_CURRENT_CGROUP_ID),
        BpfInsn::stx_mem(BPF_DW, BPF_REG_10, BPF_REG_0, CGROUP_ID),
    ]);
    a.map_lookup(cgroup_hash, CGROUP_ID);
    a.jump_if(BPF_JEQ, BPF_REG_0, 0, allow);
    a.emit(&[
        BpfInsn::mov64_reg(BPF_REG_7, BPF_REG_0),
        BpfInsn::st_mem(BPF_W, BPF_REG_10, ZERO, 0),
    ]);

    // Without the element that tells the kind of the list the map is not complete.
    a.stack_address(BPF_REG_2, ZERO);
    a.emit(&[
        BpfInsn::mov64_reg(BPF_REG_1, BPF_REG_7),
        BpfInsn::call(BPF_FUNC_MAP_LOOKUP_ELEM),
    ]);
    a.jump_if(BPF_JEQ, BPF_REG_0, 0, allow);
    a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_8, BPF_REG_0, 0)]);

    a.stack_address(BPF_REG_2, MAGIC);
    a.emit(&[
        BpfInsn::mov64_reg(BPF_REG_1, BPF_REG_7),
        BpfInsn::call(BPF_FUNC_MAP_LOOKUP_ELEM),
    ]);
    a.jump_if(BPF_JEQ, BPF_REG_8, 0, deny_list);
    a.jump_if(BPF_JEQ, BPF_REG_0, 0, deny);
    a.jump(allow);
    a.bind(deny_list);
    a.jump_if(BPF_JNE, BPF_REG_0, 0, deny);

    a.bind(allow);
    a.emit(&[BpfInsn::mov64_imm(BPF_REG_0, 0)]);
    a.bind(out);
    a.emit(&[BpfInsn::exit()]);
    a.bind(deny);
    a.return_imm(-libc::EPERM);
    Ok(a.finish())
}

fn new_inner_map() -> Result<OwnedFd> {
    bpf_map_new(
        "",
        BPF_MAP_TYPE_HASH,
        size_of::<u32>(),
        size_of::<u32>(),
        INNER_MAP_SIZE,
        0,
    )
}

/// Loads the program and attaches it, which concerns the whole system. Returns the outer map, and the
/// link that keeps the program in place.
fn load_and_attach() -> Result<(OwnedFd, OwnedFd)> {
    // The kernel wants an example of the maps that will be in the outer one.
    let inner = new_inner_map()
        .map_err(|e| log_error_errno!(e, "bpf-restrict-fs: Failed to create BPF map"))?;
    let load = || -> Result<(OwnedFd, OwnedFd)> {
        let btf = Btf::load_vmlinux()?;
        let map = bpf_map_new_of_maps(
            "cgroup_hash",
            size_of::<u64>(),
            inner.as_fd(),
            CGROUP_HASH_SIZE_MAX,
        )?;
        let spec = ProgramSpec {
            prog_type: BPF_PROG_TYPE_LSM,
            name: "restrict_filesystems",
            expected_attach_type: BPF_LSM_MAC,
            attach_btf_id: btf.function("bpf_lsm_file_open")?,
            ..Default::default()
        };
        let prog = bpf_prog_load(&spec, &restrict_filesystems_program(&btf, map.as_fd())?)?;
        Ok((map, prog))
    };
    let (map, prog) =
        load().map_err(|e| log_error_errno!(e, "bpf-restrict-fs: Failed to load BPF object"))?;
    let link = bpf_program_attach_lsm(prog.as_fd()).map_err(|e| {
        log_error_errno!(
            e,
            "bpf-restrict-fs: Failed to link 'restrict_filesystems' LSM BPF program"
        )
    })?;
    log_info!("bpf-restrict-fs: LSM BPF program attached");
    Ok((map, link))
}

pub fn bpf_restrict_fs_setup(m: &mut Manager) -> Result {
    if !m.is_system() {
        return Ok(());
    }
    match lsm_supported("bpf") {
        Ok(true) => {}
        Ok(false) => {
            log_info!(
                "bpf-restrict-fs: BPF LSM hook not enabled in the kernel, BPF LSM not supported."
            );
            return Err(Errno::EOPNOTSUPP);
        }
        Err(Errno::ENOPKG) => {
            log_debug_errno_field!(
                Errno::ENOPKG,
                "bpf-restrict-fs: securityfs not mounted, BPF LSM support not available."
            );
            return Err(Errno::ENOPKG);
        }
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "bpf-restrict-fs: Can't determine whether the BPF LSM module is used"
            ));
        }
    }

    let (map, link) = load_and_attach()?;
    m.bpf.restrict_fs_map_fd = Some(map);
    m.bpf.restrict_fs_link_fd = Some(link);
    Ok(())
}

/// Sets the list of a cgroup. Called by the executor too, with the descriptor of the outer map.
pub fn bpf_restrict_fs_update(
    filesystems: &IndexSet<String>,
    cgroup_id: u64,
    outer_map_fd: BorrowedFd<'_>,
    allow_list: bool,
) -> Result {
    let inner = new_inner_map()
        .map_err(|e| log_error_errno!(e, "bpf-restrict-fs: Failed to create inner BPF map"))?;
    bpf_map_update_element(outer_map_fd, &cgroup_id, &inner.as_raw_fd())
        .map_err(|e| log_error_errno!(e, "bpf-restrict-fs: Error populating BPF map"))?;

    // Key 0, which is no file system, says what kind of list this is.
    bpf_map_update_element(inner.as_fd(), &0u32, &u32::from(allow_list))
        .map_err(|e| log_error_errno!(e, "bpf-restrict-fs: Error initializing map"))?;

    for fs in filesystems {
        let Ok(magic) = fs_type_from_string(fs) else {
            log_warning!("bpf-restrict-fs: Invalid filesystem name '{fs}', ignoring.");
            continue;
        };
        log_debug!("bpf-restrict-fs: Restricting filesystem access to '{fs}'");
        for key in magic {
            if let Err(e) = bpf_map_update_element(inner.as_fd(), &(*key as u32), &1u32) {
                log_error_errno!(e, "bpf-restrict-fs: Failed to update BPF map");
                if let Err(k) = bpf_map_delete_element(outer_map_fd, &cgroup_id) {
                    log_debug_errno!(
                        k,
                        "bpf-restrict-fs: Failed to delete cgroup entry from BPF map"
                    );
                }
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Forgets the list of the cgroup, whose ID may be used again.
pub fn bpf_restrict_fs_cleanup(m: &Manager, u: UnitIdx) -> Result {
    let Some(fd) = &m.bpf.restrict_fs_map_fd else {
        return Ok(());
    };
    let Some(cgroup_id) = m[u]
        .cgroup_runtime
        .as_ref()
        .map(|crt| crt.cgroup_id)
        .filter(|id| *id != 0)
    else {
        return Ok(());
    };
    match bpf_map_delete_element(fd.as_fd(), &cgroup_id) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(e) => Err(log_unit_debug_errno!(
            m,
            u,
            e,
            "bpf-restrict-fs: Failed to delete cgroup entry from LSM BPF map"
        )),
    }
}

/// `ENOMEDIUM` if the program is not set up.
pub fn bpf_restrict_fs_map_fd(m: &Manager) -> Result<BorrowedFd<'_>> {
    m.bpf
        .restrict_fs_map_fd
        .as_ref()
        .map(AsFd::as_fd)
        .ok_or(Errno::ENOMEDIUM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bpf_test_util::{TestCgroup, errno_of_open};

    #[test]
    #[ignore = "needs root, and a kernel of its own: concerns the whole system"]
    fn only_restricted_cgroups_are_concerned() {
        if lsm_supported("bpf") != Ok(true) {
            panic!("this kernel runs without the BPF LSM, nothing can be tested");
        }
        let (map, link) = load_and_attach().unwrap();
        let set = |names: &[&str]| {
            names
                .iter()
                .map(|n| (*n).to_owned())
                .collect::<IndexSet<_>>()
        };
        let cgroup = TestCgroup::enter("restrict-fs");
        let (proc, sys) = ("/proc/version", "/sys/kernel/uevent_seqnum");

        assert_eq!((errno_of_open(proc), errno_of_open(sys)), (None, None));

        bpf_restrict_fs_update(&set(&["proc"]), cgroup.id(), map.as_fd(), false).unwrap();
        assert_eq!(
            (errno_of_open(proc), errno_of_open(sys)),
            (Some(Errno::EPERM), None)
        );

        // The root file system stays accessible, or nothing would work.
        let root = sd_basic::filesystems::fs_type_to_string(
            nix::sys::statfs::statfs("/usr")
                .unwrap()
                .filesystem_type()
                .0,
        );
        bpf_restrict_fs_update(
            &set(&["sysfs", root.unwrap()]),
            cgroup.id(),
            map.as_fd(),
            true,
        )
        .unwrap();
        assert_eq!(
            (errno_of_open(proc), errno_of_open(sys)),
            (Some(Errno::EPERM), None)
        );

        bpf_map_delete_element(map.as_fd(), &cgroup.id()).unwrap();
        assert_eq!((errno_of_open(proc), errno_of_open(sys)), (None, None));

        bpf_restrict_fs_update(&set(&["proc"]), cgroup.id(), map.as_fd(), false).unwrap();
        drop(link);
        assert_eq!(errno_of_open(proc), None);
    }
}

#[cfg(test)]
#[path = "tests/bpf_restrict_fs_oracle.rs"]
mod oracle;
