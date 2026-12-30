//! `src/core/bpf-restrict-ifaces.c` and `src/bpf/restrict-ifaces.bpf.c`: RestrictNetworkInterfaces=.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;

use indexmap::IndexSet;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::cgroup_util::cg_get_path;
use sd_basic::fdset::FdSet;
use sd_basic::socket_netlink::rtnl_resolve_interface;
use sd_basic::{Errno, Result, log_debug_errno};

use crate::bpf_asm::Assembler;
use crate::bpf_link::{bpf_can_link_program, bpf_program_attach_cgroup, bpf_serialize_link};
use crate::bpf_program::*;
use crate::manager::Manager;
use crate::unit::{UnitIdx, unit_setup_cgroup_runtime};

/// In `struct __sk_buff`
const SKB_IFINDEX: i16 = 40;

/// Passes packets of interfaces that are in the map, or of those that are not. The same for both
/// directions.
fn restrict_network_interfaces_program(map: BorrowedFd<'_>, is_allow_list: bool) -> Vec<BpfInsn> {
    const KEY: i16 = -4;
    let mut a = Assembler::new();
    let pass = a.label();
    a.emit(&[
        BpfInsn::ldx_mem(BPF_W, BPF_REG_1, BPF_REG_1, SKB_IFINDEX),
        BpfInsn::stx_mem(BPF_W, BPF_REG_10, BPF_REG_1, KEY),
    ]);
    a.map_lookup(map, KEY);
    a.jump_if(
        if is_allow_list { BPF_JNE } else { BPF_JEQ },
        BPF_REG_0,
        0,
        pass,
    );
    a.return_imm(0);
    a.bind(pass);
    a.return_imm(1);
    a.finish()
}

struct RestrictIfacesPrograms {
    map: OwnedFd,
    egress: OwnedFd,
    ingress: OwnedFd,
}

fn load_programs(is_allow_list: bool, n_interfaces: usize) -> Result<RestrictIfacesPrograms> {
    let map = bpf_map_new(
        "sd_restrictif",
        BPF_MAP_TYPE_HASH,
        size_of::<u32>(),
        size_of::<u8>(),
        n_interfaces.max(1),
        0,
    )?;
    let instructions = restrict_network_interfaces_program(map.as_fd(), is_allow_list);
    let load = |name, expected_attach_type| {
        let spec = ProgramSpec {
            prog_type: BPF_PROG_TYPE_CGROUP_SKB,
            name,
            expected_attach_type,
            ..Default::default()
        };
        bpf_prog_load(&spec, &instructions)
    };
    let egress = load("sd_restrictif_e", BPF_CGROUP_INET_EGRESS)?;
    let ingress = load("sd_restrictif_i", BPF_CGROUP_INET_INGRESS)?;
    Ok(RestrictIfacesPrograms {
        map,
        egress,
        ingress,
    })
}

fn prepare_restrict_ifaces_bpf(
    m: &Manager,
    u: UnitIdx,
    is_allow_list: bool,
    interfaces: &IndexSet<String>,
) -> Result<RestrictIfacesPrograms> {
    let programs = load_programs(is_allow_list, interfaces.len()).map_err(|e| {
        log_unit_error_errno!(m, u, e, "restrict-interfaces: Failed to load BPF object")
    })?;
    for interface in interfaces {
        let ifindex = match rtnl_resolve_interface(interface) {
            Ok(ifindex) => ifindex as u32,
            Err(e) => {
                log_unit_warning_errno!(
                    m,
                    u,
                    e,
                    "restrict-interfaces: Couldn't find index of network interface '{interface}', ignoring"
                );
                continue;
            }
        };
        bpf_map_update_element(programs.map.as_fd(), &ifindex, &0u8).map_err(|e| {
            log_unit_error_errno!(
                m,
                u,
                e,
                "restrict-interfaces: Failed to update BPF map 'sd_restrictif' fd"
            )
        })?;
    }
    Ok(programs)
}

pub fn bpf_restrict_ifaces_supported() -> Result<bool> {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    Ok(*SUPPORTED.get_or_init(|| match load_programs(true, 0) {
        Ok(programs) => bpf_can_link_program(programs.ingress.as_fd(), BPF_CGROUP_INET_INGRESS),
        Err(e) => {
            log_debug_errno!(e, "restrict-interfaces: Failed to load BPF object");
            false
        }
    }))
}

fn restrict_ifaces_install_impl(m: &mut Manager, u: UnitIdx) -> Result {
    let c = m[u].cgroup();
    if c.restrict_network_interfaces.is_empty() {
        return Ok(());
    }
    let path = m[u]
        .cgroup_runtime
        .as_ref()
        .and_then(|crt| crt.cgroup_path.as_deref())
        .ok_or(Errno::EOWNERDEAD)?;
    let cgroup_path = cg_get_path(path, None);

    let programs = prepare_restrict_ifaces_bpf(
        m,
        u,
        c.restrict_network_interfaces_is_allow_list,
        &c.restrict_network_interfaces,
    )?;
    let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let cgroup_fd = open(cgroup_path.as_str(), flags, Mode::empty())?;
    let link = |prog: &OwnedFd, direction, attach_type| {
        bpf_program_attach_cgroup(prog.as_fd(), cgroup_fd.as_fd(), attach_type).map_err(|e| {
            log_unit_error_errno!(
                m,
                u,
                e,
                "restrict-interfaces: Failed to create {direction} cgroup link"
            )
        })
    };
    let ingress = link(&programs.ingress, "ingress", BPF_CGROUP_INET_INGRESS)?;
    let egress = link(&programs.egress, "egress", BPF_CGROUP_INET_EGRESS)?;

    let crt = unit_setup_cgroup_runtime(m, u);
    crt.restrict_ifaces_ingress_bpf_link = Some(ingress);
    crt.restrict_ifaces_egress_bpf_link = Some(egress);
    Ok(())
}

pub fn bpf_restrict_ifaces_install(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].cgroup_runtime.is_none() {
        return Ok(());
    }
    let r = restrict_ifaces_install_impl(m, u);
    unit_setup_cgroup_runtime(m, u)
        .initial_restrict_ifaces_link_fds
        .clear();
    r
}

pub fn bpf_restrict_ifaces_serialize(
    m: &Manager,
    u: UnitIdx,
    f: &mut String,
    fds: &mut FdSet,
) -> Result {
    const KEY: &str = "restrict-ifaces-bpf-fd";
    let Some(crt) = &m[u].cgroup_runtime else {
        return Ok(());
    };
    bpf_serialize_link(f, fds, KEY, crt.restrict_ifaces_ingress_bpf_link.as_ref())?;
    bpf_serialize_link(f, fds, KEY, crt.restrict_ifaces_egress_bpf_link.as_ref())
}

pub fn bpf_restrict_ifaces_add_initial_link_fd(m: &mut Manager, u: UnitIdx, fd: OwnedFd) {
    unit_setup_cgroup_runtime(m, u)
        .initial_restrict_ifaces_link_fds
        .push(fd);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bpf_test_util::{TestCgroup, loopback_works};

    #[test]
    #[ignore = "needs root and a kernel of its own"]
    fn the_list_is_of_what_is_allowed_or_denied() {
        const LOOPBACK: u32 = 1;
        assert_eq!(bpf_restrict_ifaces_supported(), Ok(true));
        let cgroup = TestCgroup::enter("restrict-ifaces");
        assert!(loopback_works());
        for (is_allow_list, ifindex, works) in [
            (true, LOOPBACK, true),
            (true, 4711, false),
            (false, LOOPBACK, false),
            (false, 4711, true),
        ] {
            let programs = load_programs(is_allow_list, 1).unwrap();
            bpf_map_update_element(programs.map.as_fd(), &ifindex, &0u8).unwrap();
            for (prog, attach_type) in [
                (&programs.ingress, BPF_CGROUP_INET_INGRESS),
                (&programs.egress, BPF_CGROUP_INET_EGRESS),
            ] {
                let _link =
                    bpf_program_attach_cgroup(prog.as_fd(), cgroup.open().as_fd(), attach_type)
                        .unwrap();
                assert_eq!(
                    loopback_works(),
                    works,
                    "{is_allow_list} {ifindex} {attach_type}"
                );
            }
            assert!(loopback_works());
        }
    }
}

#[cfg(test)]
#[path = "tests/bpf_restrict_ifaces_oracle.rs"]
mod oracle;
