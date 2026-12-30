//! `src/core/bpf-bind-iface.c` and `src/bpf/bind-iface.bpf.c`: BindNetworkInterface=.

use std::os::fd::{AsFd, OwnedFd};
use std::sync::OnceLock;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::cgroup_util::cg_get_path;
use sd_basic::fdset::FdSet;
use sd_basic::socket_netlink::rtnl_resolve_interface;
use sd_basic::{Errno, Result, log_debug_errno};

use crate::bpf_link::{bpf_can_link_program, bpf_program_attach_cgroup, bpf_serialize_link};
use crate::bpf_program::*;
use crate::manager::Manager;
use crate::unit::{UnitIdx, unit_setup_cgroup_runtime};

/// In `struct bpf_sock`
const SOCK_BOUND_DEV_IF: i16 = 0;

/// Binds every new socket to the interface.
fn load_program(ifindex: i32) -> Result<OwnedFd> {
    let spec = ProgramSpec {
        prog_type: BPF_PROG_TYPE_CGROUP_SOCK,
        name: "sd_bind_interface",
        expected_attach_type: BPF_CGROUP_INET_SOCK_CREATE,
        ..Default::default()
    };
    let instructions = [
        BpfInsn::mov32_imm(BPF_REG_2, ifindex),
        BpfInsn::stx_mem(BPF_W, BPF_REG_1, BPF_REG_2, SOCK_BOUND_DEV_IF),
        BpfInsn::mov64_imm(BPF_REG_0, 1),
        BpfInsn::exit(),
    ];
    bpf_prog_load(&spec, &instructions)
}

pub fn bpf_bind_network_interface_supported() -> Result<bool> {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    Ok(*SUPPORTED.get_or_init(|| match load_program(0) {
        Ok(prog) => bpf_can_link_program(prog.as_fd(), BPF_CGROUP_INET_SOCK_CREATE),
        Err(e) => {
            log_debug_errno!(e, "bind-interface: Failed to load BPF object");
            false
        }
    }))
}

fn bind_network_interface_install_impl(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(interface) = m[u]
        .cgroup()
        .bind_network_interface
        .as_deref()
        .filter(|i| !i.is_empty())
    else {
        return Ok(());
    };
    let path = m[u]
        .cgroup_runtime
        .as_ref()
        .and_then(|crt| crt.cgroup_path.as_deref())
        .ok_or(Errno::EOWNERDEAD)?;
    let cgroup_path = cg_get_path(path, None);

    let ifindex = match rtnl_resolve_interface(interface) {
        Ok(ifindex) => ifindex,
        Err(e) => {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "bind-interface: Couldn't find index of network interface '{interface}', ignoring"
            );
            return Ok(());
        }
    };
    log_unit_debug!(
        m,
        u,
        "bind-interface: Found index {ifindex} for network interface '{interface}'"
    );

    let prog = load_program(ifindex)
        .map_err(|e| log_unit_error_errno!(m, u, e, "bind-interface: Failed to load BPF object"))?;
    let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let cgroup_fd = open(cgroup_path.as_str(), flags, Mode::empty()).map_err(|e| {
        log_unit_error_errno!(
            m,
            u,
            e,
            "bind-interface: Failed to open cgroup directory '{cgroup_path}'"
        )
    })?;
    let link =
        bpf_program_attach_cgroup(prog.as_fd(), cgroup_fd.as_fd(), BPF_CGROUP_INET_SOCK_CREATE)
            .map_err(|e| {
                log_unit_error_errno!(m, u, e, "bind-interface: Failed to create cgroup link")
            })?;

    log_unit_debug!(
        m,
        u,
        "bind-interface: Successfully installed VRF binding for interface '{interface}' (ifindex={ifindex})"
    );
    unit_setup_cgroup_runtime(m, u).bpf_bind_network_interface_link = Some(link);
    Ok(())
}

pub fn bpf_bind_network_interface_install(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].cgroup_runtime.is_none() {
        return Ok(());
    }
    let r = bind_network_interface_install_impl(m, u);
    unit_setup_cgroup_runtime(m, u).initial_bind_network_interface_link_fd = None;
    r
}

pub fn bpf_bind_network_interface_serialize(
    m: &Manager,
    u: UnitIdx,
    f: &mut String,
    fds: &mut FdSet,
) -> Result {
    let Some(crt) = &m[u].cgroup_runtime else {
        return Ok(());
    };
    bpf_serialize_link(
        f,
        fds,
        "bind-iface-bpf-fd",
        crt.bpf_bind_network_interface_link.as_ref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bpf_test_util::TestCgroup;
    use std::os::fd::AsRawFd;

    fn bound_ifindex() -> i32 {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut ifindex, mut len) = (-1i32, size_of::<i32>() as libc::socklen_t);
        // SAFETY: the value is passed with its size.
        let r = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTOIFINDEX,
                (&raw mut ifindex).cast(),
                &raw mut len,
            )
        };
        assert_eq!(r, 0);
        ifindex
    }

    #[test]
    #[ignore = "needs root and a kernel of its own"]
    fn new_sockets_are_bound() {
        assert_eq!(bpf_bind_network_interface_supported(), Ok(true));
        let cgroup = TestCgroup::enter("bind-iface");
        assert_eq!(bound_ifindex(), 0);
        let prog = load_program(1).unwrap();
        let link = bpf_program_attach_cgroup(
            prog.as_fd(),
            cgroup.open().as_fd(),
            BPF_CGROUP_INET_SOCK_CREATE,
        )
        .unwrap();
        assert_eq!(bound_ifindex(), 1);
        drop(link);
        assert_eq!(bound_ifindex(), 0);
    }
}

#[cfg(test)]
#[path = "tests/bpf_bind_iface_oracle.rs"]
mod oracle;
