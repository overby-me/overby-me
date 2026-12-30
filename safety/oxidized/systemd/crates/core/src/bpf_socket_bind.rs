//! `src/core/bpf-socket-bind.c` and `src/bpf/socket-bind.bpf.c`: SocketBindAllow= and
//! SocketBindDeny=.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::cgroup_util::cg_get_path;
use sd_basic::fdset::FdSet;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::{Errno, Result, log_debug_errno, log_full, log_full_errno};

use crate::bpf_asm::{Assembler, Label};
use crate::bpf_link::{bpf_can_link_program, bpf_program_attach_cgroup, bpf_serialize_link};
use crate::bpf_program::*;
use crate::cgroup::CGroupSocketBindItem;
use crate::manager::Manager;
use crate::unit::{UnitIdx, unit_setup_cgroup_runtime};

const SOCKET_BIND_MAX_RULES: usize = 128;
/// As address family: the rule does not match anything.
const SOCKET_BIND_RULE_AF_MATCH_NOTHING: u32 = u32::MAX;

// Offsets in `struct bpf_sock_addr`
const CTX_USER_FAMILY: i16 = 0;
const CTX_USER_PORT: i16 = 24;
const CTX_FAMILY: i16 = 28;
const CTX_PROTOCOL: i16 = 36;

/// `struct socket_bind_rule`. 0 stands for all, except in `port_min`, which is in host order.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SocketBindRule {
    address_family: u32,
    protocol: u32,
    nr_ports: u16,
    port_min: u16,
}

/// Goes through the rules in the map, and jumps to `matched` for the first one that covers the
/// socket. r6 is the context, r7 the port.
fn match_rules(a: &mut Assembler, map: BorrowedFd<'_>, matched: Label) {
    const KEY: i16 = -4;
    let [again, check_protocol, check_port, next, none] = [(); 5].map(|()| a.label());

    a.emit(&[BpfInsn::mov64_imm(BPF_REG_9, 0)]);
    a.bind(again);
    a.emit(&[BpfInsn::stx_mem(BPF_W, BPF_REG_10, BPF_REG_9, KEY)]);
    a.map_lookup(map, KEY);
    // That was the last one.
    a.jump_if(BPF_JEQ, BPF_REG_0, 0, none);

    a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_1, BPF_REG_0, 0)]);
    a.jump32_if(
        BPF_JEQ,
        BPF_REG_1,
        SOCKET_BIND_RULE_AF_MATCH_NOTHING as i32,
        next,
    );
    a.jump_if(BPF_JEQ, BPF_REG_1, libc::AF_UNSPEC, check_protocol);
    a.emit(&[
        BpfInsn::ldx_mem(BPF_W, BPF_REG_2, BPF_REG_6, CTX_USER_FAMILY),
        BpfInsn::alu32_imm(BPF_AND, BPF_REG_2, 0xff),
    ]);
    a.jump_if_reg(BPF_JNE, BPF_REG_1, BPF_REG_2, next);

    a.bind(check_protocol);
    a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_1, BPF_REG_0, 4)]);
    a.jump_if(BPF_JEQ, BPF_REG_1, 0, check_port);
    a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_2, BPF_REG_6, CTX_PROTOCOL)]);
    a.jump_if_reg(BPF_JNE, BPF_REG_1, BPF_REG_2, next);

    a.bind(check_port);
    a.emit(&[BpfInsn::ldx_mem(BPF_H, BPF_REG_1, BPF_REG_0, 8)]);
    a.jump_if(BPF_JEQ, BPF_REG_1, 0, matched);
    a.emit(&[BpfInsn::ldx_mem(BPF_H, BPF_REG_2, BPF_REG_0, 10)]);
    a.jump_if_reg(BPF_JLT, BPF_REG_7, BPF_REG_2, next);
    a.emit(&[BpfInsn::alu64_reg(BPF_ADD, BPF_REG_1, BPF_REG_2)]);
    a.jump_if_reg(BPF_JLT, BPF_REG_7, BPF_REG_1, matched);

    a.bind(next);
    a.emit(&[BpfInsn::alu64_imm(BPF_ADD, BPF_REG_9, 1)]);
    a.jump_if(BPF_JLT, BPF_REG_9, SOCKET_BIND_MAX_RULES as i32, again);
    a.bind(none);
}

/// `sd_bind4()` and `sd_bind6()`: what is allowed explicitly goes first, then what is denied, and
/// everything else is allowed. So are sockets of other families.
fn bind_program(family: i32, allow: BorrowedFd<'_>, deny: BorrowedFd<'_>) -> Vec<BpfInsn> {
    let mut a = Assembler::new();
    let (allowed, denied) = (a.label(), a.label());

    a.emit(&[BpfInsn::mov64_reg(BPF_REG_6, BPF_REG_1)]);
    for field in [CTX_USER_FAMILY, CTX_FAMILY] {
        a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_1, BPF_REG_6, field)]);
        a.jump_if(BPF_JNE, BPF_REG_1, family, allowed);
    }
    a.emit(&[
        BpfInsn::ldx_mem(BPF_W, BPF_REG_7, BPF_REG_6, CTX_USER_PORT),
        // The lower 16 bits, converted from network order.
        BpfInsn::raw(BPF_ALU | BPF_END | BPF_TO_BE, BPF_REG_7, 0, 0, 16),
    ]);
    match_rules(&mut a, allow, allowed);
    match_rules(&mut a, deny, denied);
    a.bind(allowed);
    a.return_imm(1);
    a.bind(denied);
    a.return_imm(0);
    a.finish()
}

struct SocketBindPrograms {
    bind4: OwnedFd,
    bind6: OwnedFd,
}

fn new_rules_map(name: &str, items: &[CGroupSocketBindItem]) -> Result<OwnedFd> {
    let map = bpf_map_new(
        name,
        BPF_MAP_TYPE_ARRAY,
        size_of::<u32>(),
        size_of::<SocketBindRule>(),
        items.len().max(1),
        0,
    )?;
    if items.is_empty() {
        // There has to be an element, and one with all zeros would match everything.
        let nothing = SocketBindRule {
            address_family: SOCKET_BIND_RULE_AF_MATCH_NOTHING,
            ..Default::default()
        };
        bpf_map_update_element(map.as_fd(), &0u32, &nothing)?;
    }
    for (i, item) in (0u32..).zip(items) {
        let rule = SocketBindRule {
            address_family: item.address_family as u32,
            protocol: item.ip_protocol as u32,
            nr_ports: item.nr_ports,
            port_min: item.port_min,
        };
        bpf_map_update_element(map.as_fd(), &i, &rule)?;
    }
    Ok(map)
}

/// `is_probe` if this is not about a unit: it is no error then if something is not supported.
fn prepare_socket_bind_bpf(
    is_probe: bool,
    allow: &[CGroupSocketBindItem],
    deny: &[CGroupSocketBindItem],
) -> Result<SocketBindPrograms> {
    if allow.len().max(deny.len()) > SOCKET_BIND_MAX_RULES {
        log_full!(
            if is_probe { LOG_WARNING } else { LOG_ERR },
            "bpf-socket-bind: Maximum number of socket bind rules={SOCKET_BIND_MAX_RULES} is exceeded"
        );
        return Err(Errno::EINVAL);
    }
    let level = if is_probe { LOG_DEBUG } else { LOG_ERR };
    let load = || -> Result<SocketBindPrograms> {
        let allow = new_rules_map("sd_bind_allow", allow)?;
        let deny = new_rules_map("sd_bind_deny", deny)?;
        let program = |name, family, expected_attach_type| {
            let spec = ProgramSpec {
                prog_type: BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
                name,
                expected_attach_type,
                ..Default::default()
            };
            bpf_prog_load(&spec, &bind_program(family, allow.as_fd(), deny.as_fd()))
        };
        Ok(SocketBindPrograms {
            bind4: program("sd_bind4", libc::AF_INET, BPF_CGROUP_INET4_BIND)?,
            bind6: program("sd_bind6", libc::AF_INET6, BPF_CGROUP_INET6_BIND)?,
        })
    };
    load().map_err(|e| log_full_errno!(level, e, "bpf-socket-bind: Failed to load BPF object"))
}

pub fn bpf_socket_bind_supported() -> Result<bool> {
    match prepare_socket_bind_bpf(true, &[], &[]) {
        Ok(programs) => Ok(bpf_can_link_program(
            programs.bind4.as_fd(),
            BPF_CGROUP_INET4_BIND,
        )),
        Err(e) => {
            log_debug_errno!(e, "bpf-socket-bind: socket bind filtering is not supported");
            Ok(false)
        }
    }
}

pub fn bpf_socket_bind_add_initial_link_fd(m: &mut Manager, u: UnitIdx, fd: OwnedFd) {
    unit_setup_cgroup_runtime(m, u)
        .initial_socket_bind_link_fds
        .push(fd);
}

fn socket_bind_install_impl(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(c) = &m[u].cgroup_context else {
        return Ok(());
    };
    if c.socket_bind_allow.is_empty() && c.socket_bind_deny.is_empty() {
        return Ok(());
    }
    let path = m[u]
        .cgroup_runtime
        .as_ref()
        .and_then(|crt| crt.cgroup_path.as_deref())
        .ok_or(Errno::EOWNERDEAD)?;
    let cgroup_path = cg_get_path(path, None);

    let programs = prepare_socket_bind_bpf(false, &c.socket_bind_allow, &c.socket_bind_deny)
        .map_err(|e| {
            log_unit_error_errno!(m, u, e, "bpf-socket-bind: Failed to load BPF object")
        })?;
    let cgroup_fd = open(
        cgroup_path.as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        log_unit_error_errno!(
            m,
            u,
            e,
            "bpf-socket-bind: Failed to open cgroup {cgroup_path} for reading"
        )
    })?;
    let link = |prog: &OwnedFd, name, attach_type| {
        bpf_program_attach_cgroup(prog.as_fd(), cgroup_fd.as_fd(), attach_type).map_err(|e| {
            log_unit_error_errno!(
                m,
                u,
                e,
                "bpf-socket-bind: Failed to link '{name}' cgroup-bpf program"
            )
        })
    };
    let ipv4 = link(&programs.bind4, "sd_bind4", BPF_CGROUP_INET4_BIND)?;
    let ipv6 = link(&programs.bind6, "sd_bind6", BPF_CGROUP_INET6_BIND)?;

    let crt = unit_setup_cgroup_runtime(m, u);
    crt.ipv4_socket_bind_link = Some(ipv4);
    crt.ipv6_socket_bind_link = Some(ipv6);
    Ok(())
}

pub fn bpf_socket_bind_install(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].cgroup_runtime.is_none() {
        return Ok(());
    }
    let r = socket_bind_install_impl(m, u);
    unit_setup_cgroup_runtime(m, u)
        .initial_socket_bind_link_fds
        .clear();
    r
}

pub fn bpf_socket_bind_serialize(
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
        "ipv4-socket-bind-bpf-link",
        crt.ipv4_socket_bind_link.as_ref(),
    )?;
    bpf_serialize_link(
        f,
        fds,
        "ipv6-socket-bind-bpf-link",
        crt.ipv6_socket_bind_link.as_ref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bpf_test_util::TestCgroup;
    use std::net::{TcpListener, UdpSocket};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Proto {
        Tcp,
        Udp,
    }

    fn is_allowed(v6: bool, proto: Proto, port: u16) -> bool {
        let address = (if v6 { "::1" } else { "127.0.0.1" }, port);
        let r = match proto {
            Proto::Tcp => TcpListener::bind(address).map(drop),
            Proto::Udp => UdpSocket::bind(address).map(drop),
        };
        match r {
            Ok(()) => true,
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => false,
            Err(e) => panic!("{address:?}: {e}"),
        }
    }

    fn item(
        address_family: i32,
        ip_protocol: i32,
        nr_ports: u16,
        port_min: u16,
    ) -> CGroupSocketBindItem {
        CGroupSocketBindItem {
            address_family,
            ip_protocol,
            nr_ports,
            port_min,
        }
    }

    #[test]
    #[ignore = "needs root and a kernel of its own"]
    fn rules_match_family_protocol_and_port() {
        const ANY: CGroupSocketBindItem = CGroupSocketBindItem {
            address_family: libc::AF_UNSPEC,
            ip_protocol: 0,
            nr_ports: 0,
            port_min: 0,
        };
        assert_eq!(bpf_socket_bind_supported(), Ok(true));
        let cgroup = TestCgroup::enter("socket-bind");
        let check = |allow: &[CGroupSocketBindItem],
                     deny: &[CGroupSocketBindItem],
                     expected: &[(bool, Proto, u16, bool)]| {
            let programs = prepare_socket_bind_bpf(false, allow, deny).unwrap();
            let fd = cgroup.open();
            let _links = [
                (&programs.bind4, BPF_CGROUP_INET4_BIND),
                (&programs.bind6, BPF_CGROUP_INET6_BIND),
            ]
            .map(|(p, t)| bpf_program_attach_cgroup(p.as_fd(), fd.as_fd(), t).unwrap());
            for (v6, proto, port, allowed) in expected {
                assert_eq!(
                    is_allowed(*v6, *proto, *port),
                    *allowed,
                    "v6={v6} {proto:?} {port} allow={allow:?} deny={deny:?}"
                );
            }
        };
        use Proto::{Tcp, Udp};

        check(
            &[],
            &[],
            &[(false, Tcp, 6666, true), (true, Udp, 6666, true)],
        );
        check(
            &[],
            &[ANY],
            &[(false, Tcp, 6666, false), (true, Udp, 6666, false)],
        );
        // The range has an end on both sides.
        check(
            &[item(libc::AF_UNSPEC, 0, 10, 6660)],
            &[ANY],
            &[
                (false, Tcp, 6659, false),
                (false, Tcp, 6660, true),
                (true, Udp, 6669, true),
                (true, Udp, 6670, false),
            ],
        );
        check(
            &[item(libc::AF_INET6, libc::IPPROTO_TCP, 1, 7777)],
            &[ANY],
            &[
                (true, Tcp, 7777, true),
                (true, Udp, 7777, false),
                (false, Tcp, 7777, false),
                (true, Tcp, 7778, false),
            ],
        );
        check(
            &[],
            &[item(libc::AF_INET, 0, 0, 0)],
            &[(false, Udp, 6666, false), (true, Udp, 6666, true)],
        );
        // Up to the last rule that fits, and up to the last port.
        let mut many =
            vec![item(libc::AF_INET, libc::IPPROTO_UDP, 1, 1); SOCKET_BIND_MAX_RULES - 1];
        many.push(item(libc::AF_INET, 0, 536, 65_000));
        check(
            &many,
            &[ANY],
            &[(false, Tcp, 65_535, true), (false, Tcp, 64_999, false)],
        );
        many.push(ANY);
        assert_eq!(
            prepare_socket_bind_bpf(true, &many, &[]).err(),
            Some(Errno::EINVAL)
        );
        assert!(is_allowed(false, Tcp, 6666));
    }
}

#[cfg(test)]
#[path = "tests/bpf_socket_bind_oracle.rs"]
mod oracle;
