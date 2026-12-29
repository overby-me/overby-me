//! `src/core/bpf-foreign.c`: BPFProgram=, programs that somebody else has pinned in the BPF file
//! system.

use sd_basic::cgroup_util::cg_get_path;
use sd_basic::filesystems::BPF_FS_MAGIC;
use sd_basic::stat_util::path_is_fs_type;
use sd_basic::{Errno, Result};

use crate::bpf_program::{
    BPF_F_ALLOW_MULTI, bpf_program_cgroup_attach, bpf_program_get_id_by_fd,
    bpf_program_new_from_bpffs_path,
};
use crate::manager::Manager;
use crate::unit::UnitIdx;

/// The same program can be pinned repeatedly, but is to be attached only once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BpfForeignKey {
    pub prog_id: u32,
    pub attach_type: u32,
}

fn attach_programs(m: &mut Manager, u: UnitIdx, path: &str) -> Result {
    let Some(crt) = &mut m[u].cgroup_runtime else {
        return Ok(());
    };
    let mut failures = Vec::new();
    for (key, prog) in &mut crt.bpf_foreign_by_key {
        failures.extend(
            bpf_program_cgroup_attach(prog, key.attach_type, path, BPF_F_ALLOW_MULTI).err(),
        );
    }
    for e in &failures {
        log_unit_error_errno!(
            m,
            u,
            *e,
            "bpf-foreign: Attaching foreign BPF program to cgroup {path} failed"
        );
    }
    failures.first().map_or(Ok(()), |e| Err(*e))
}

/// Opens the program and keeps it in the runtime data of the unit.
fn bpf_foreign_prepare(m: &mut Manager, u: UnitIdx, attach_type: u32, bpffs_path: &str) -> Result {
    match path_is_fs_type(bpffs_path, BPF_FS_MAGIC) {
        Err(Errno::ENOENT) => {
            log_unit_warning_errno_field!(
                m,
                u,
                Errno::ENOENT,
                "bpf-foreign: foreign program {bpffs_path} does not exist, skipping."
            );
            return Ok(());
        }
        Err(e) => {
            return Err(log_unit_error_errno!(
                m,
                u,
                e,
                "bpf-foreign: Failed to determine filesystem type of {bpffs_path}"
            ));
        }
        Ok(false) => {
            log_unit_error!(m, u, "bpf-foreign: Path in BPF filesystem is expected.");
            return Err(Errno::EINVAL);
        }
        Ok(true) => {}
    }

    let prog = bpf_program_new_from_bpffs_path(bpffs_path).map_err(|e| {
        log_unit_error_errno!(m, u, e, "bpf-foreign: Failed to create foreign BPF program")
    })?;
    let prog_id = prog.fd().and_then(bpf_program_get_id_by_fd).map_err(|e| {
        log_unit_error_errno!(m, u, e, "bpf-foreign: Failed to get BPF program id from fd")
    })?;

    let Some(crt) = &mut m[u].cgroup_runtime else {
        log_unit_error!(m, u, "Failed to get control group runtime object.");
        return Err(Errno::EINVAL);
    };
    let key = BpfForeignKey {
        prog_id,
        attach_type,
    };
    if crt.bpf_foreign_by_key.contains_key(&key) {
        log_unit_warning_errno!(
            m,
            u,
            Errno::EEXIST,
            "bpf-foreign: Foreign BPF program already exists, ignoring"
        );
        return Ok(());
    }
    crt.bpf_foreign_by_key.insert(key, prog);
    Ok(())
}

/// Goes on after a failure and returns the first one.
pub fn bpf_foreign_install(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(c) = &m[u].cgroup_context else {
        return Ok(());
    };
    let programs = c.bpf_foreign_programs.clone();
    let Some(crt) = &m[u].cgroup_runtime else {
        return Ok(());
    };
    let cgroup_path = cg_get_path(crt.cgroup_path.as_deref().ok_or(Errno::EOWNERDEAD)?, None);

    let mut ret = Ok(());
    for p in programs {
        ret = ret.and(bpf_foreign_prepare(m, u, p.attach_type, &p.bpffs_path));
    }
    ret.and(attach_programs(m, u, &cgroup_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bpf_program::{
        BPF_CGROUP_INET_EGRESS, BPF_CGROUP_INET_INGRESS, BPF_CGROUP_INET_SOCK_CREATE,
    };
    use crate::bpf_test_util::{PinnedProgram, TestCgroup, send_to_loopback};
    use crate::cgroup::{CGroupContext, cgroup_context_add_bpf_foreign_program};
    use crate::manager::test_manager;
    use crate::unit::{unit_new_for_name, unit_setup_cgroup_runtime};

    /// The cases of `test-bpf-foreign-programs.c`, and whether the programs do anything.
    #[test]
    #[ignore = "needs root and a kernel of its own"]
    fn pinned_programs_are_attached() {
        let mut m = test_manager();
        let u = unit_new_for_name(&mut m, "foreign.service").unwrap();
        let cgroup = TestCgroup::enter("foreign");
        // Returns how many programs there are then.
        let mut install = |programs: &[(u32, &str)]| -> (Result, usize) {
            m[u].cgroup_runtime = None;
            *m[u].cgroup_mut() = CGroupContext::default();
            for (attach_type, path) in programs {
                cgroup_context_add_bpf_foreign_program(m[u].cgroup_mut(), *attach_type, path)
                    .unwrap();
            }
            unit_setup_cgroup_runtime(&mut m, u).cgroup_path = Some(cgroup.path().to_owned());
            let r = bpf_foreign_install(&mut m, u);
            (
                r,
                unit_setup_cgroup_runtime(&mut m, u)
                    .bpf_foreign_by_key
                    .len(),
            )
        };
        let send = || send_to_loopback("127.0.0.1", 10);
        const INGRESS: u32 = BPF_CGROUP_INET_INGRESS;
        const EGRESS: u32 = BPF_CGROUP_INET_EGRESS;

        let pass = PinnedProgram::new("path:split:test", true);
        let drop_all = PinnedProgram::new("drop", false);
        let (pass, drop_all) = (pass.0.as_str(), drop_all.0.as_str());

        assert_eq!(install(&[(EGRESS, pass)]), (Ok(()), 1));
        assert_eq!(send(), Ok(true));
        assert_eq!(install(&[(EGRESS, drop_all)]), (Ok(()), 1));
        assert_eq!(send(), Err(Errno::EPERM));
        assert_eq!(install(&[(INGRESS, drop_all)]), (Ok(()), 1));
        assert_eq!(send(), Ok(false));

        // The same one repeatedly, several for one hook, one for several hooks.
        assert_eq!(install(&[(INGRESS, pass), (INGRESS, pass)]), (Ok(()), 1));
        assert_eq!(install(&[(EGRESS, pass), (EGRESS, drop_all)]), (Ok(()), 2));
        assert_eq!(send(), Err(Errno::EPERM));
        assert_eq!(install(&[(INGRESS, pass), (EGRESS, pass)]), (Ok(()), 2));
        assert_eq!(send(), Ok(true));

        // What does not exist is skipped, after anything else that is wrong the rest is attached.
        assert_eq!(install(&[(EGRESS, "/sys/fs/bpf/missing")]), (Ok(()), 0));
        assert_eq!(
            install(&[(EGRESS, "/proc/version"), (EGRESS, drop_all)]),
            (Err(Errno::EINVAL), 1)
        );
        assert_eq!(send(), Err(Errno::EPERM));
        assert_eq!(
            install(&[(BPF_CGROUP_INET_SOCK_CREATE, pass)]).0,
            Err(Errno::EINVAL)
        );

        assert_eq!(install(&[]), (Ok(()), 0));
        assert_eq!(send(), Ok(true));
    }
}
