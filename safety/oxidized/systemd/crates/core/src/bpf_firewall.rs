//! `src/core/bpf-firewall.c`: IPAccounting=, IPAddressAllow=, IPAddressDeny= and
//! IPIngressFilterPath=, as programs that see every packet of a cgroup.

use std::net::IpAddr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

use indexmap::IndexSet;
use sd_basic::cgroup_util::cg_get_path;
use sd_basic::errno::errno_is_privilege;
use sd_basic::in_addr_prefix_util::{in_addr_prefixes_is_any, in_addr_prefixes_reduce};
use sd_basic::in_addr_util::InAddrPrefix;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::unit_def::UnitType;
use sd_basic::virt::in_container;
use sd_basic::{Errno, Result};

use crate::bpf_program::*;
use crate::cgroup::{CGroupContext, CGroupIpAccountingMetric, CGroupRuntime};
use crate::manager::Manager;
use crate::unit::UnitIdx;

const MAP_KEY_PACKETS: u32 = 0;
const MAP_KEY_BYTES: u32 = 1;

const ACCESS_ALLOWED: i32 = 1;
const ACCESS_DENIED: i32 = 2;

// Offsets in `struct __sk_buff`
const SKB_LEN: i16 = 0;
const SKB_PROTOCOL: i16 = 16;

const U32_SIZE: usize = 4;
/// The prefix length in front of the address.
const LPM_TRIE_KEY_DATA: usize = 4;

/// Sets `verdict` in r8 if the address of the other side is in the map. The kernel finds the longest
/// matching prefix of a key that claims to be a whole address.
fn add_lookup_instructions(
    p: &mut BpfProgram,
    map_fd: BorrowedFd<'_>,
    protocol: i32,
    is_ingress: bool,
    verdict: i32,
) -> Result {
    // Where source and destination are in the header.
    let (addr_size, addr_offset) = match (protocol, is_ingress) {
        (libc::ETH_P_IP, true) => (4, 12),
        (libc::ETH_P_IP, false) => (4, 16),
        (libc::ETH_P_IPV6, true) => (16, 8),
        (libc::ETH_P_IPV6, false) => (16, 24),
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    let [map_low, map_high] = BpfInsn::ld_map_fd(BPF_REG_1, map_fd.as_raw_fd());
    let mut insn = [
        // Skips everything if this is another protocol.
        BpfInsn::jmp_imm(BPF_JNE, BPF_REG_7, i32::from((protocol as u16).to_be()), 0),
        // skb_load_bytes(skb, addr_offset, fp - addr_size, addr_size)
        BpfInsn::mov64_reg(BPF_REG_1, BPF_REG_6),
        BpfInsn::mov32_imm(BPF_REG_2, addr_offset),
        BpfInsn::mov64_reg(BPF_REG_3, BPF_REG_10),
        BpfInsn::alu64_imm(BPF_ADD, BPF_REG_3, -addr_size),
        BpfInsn::mov32_imm(BPF_REG_4, addr_size),
        BpfInsn::call(BPF_FUNC_SKB_LOAD_BYTES),
        // map_lookup_elem(map, fp - addr_size - 4)
        map_low,
        map_high,
        BpfInsn::mov64_reg(BPF_REG_2, BPF_REG_10),
        BpfInsn::alu64_imm(BPF_ADD, BPF_REG_2, -addr_size - LPM_TRIE_KEY_DATA as i32),
        BpfInsn::st_mem(BPF_W, BPF_REG_2, 0, addr_size * 8),
        BpfInsn::call(BPF_FUNC_MAP_LOOKUP_ELEM),
        BpfInsn::jmp_imm(BPF_JEQ, BPF_REG_0, 0, 1),
        BpfInsn::alu32_imm(BPF_OR, BPF_REG_8, verdict),
    ];
    insn[0].off = insn.len() as i16 - 1;
    bpf_program_add_instructions(p, &insn)
}

/// Adds `value` to the counter at `key`, or the length of the packet if there is none.
fn count_instructions(map_fd: BorrowedFd<'_>, key: u32, value: Option<i32>) -> [BpfInsn; 10] {
    let [map_low, map_high] = BpfInsn::ld_map_fd(BPF_REG_1, map_fd.as_raw_fd());
    [
        BpfInsn::mov64_imm(BPF_REG_0, key as i32),
        BpfInsn::stx_mem(BPF_W, BPF_REG_10, BPF_REG_0, -4),
        BpfInsn::mov64_reg(BPF_REG_2, BPF_REG_10),
        BpfInsn::alu64_imm(BPF_ADD, BPF_REG_2, -4),
        map_low,
        map_high,
        BpfInsn::call(BPF_FUNC_MAP_LOOKUP_ELEM),
        BpfInsn::jmp_imm(BPF_JEQ, BPF_REG_0, 0, 2),
        match value {
            Some(value) => BpfInsn::mov64_imm(BPF_REG_1, value),
            None => BpfInsn::ldx_mem(BPF_W, BPF_REG_1, BPF_REG_6, SKB_LEN),
        },
        BpfInsn::stx_xadd(BPF_DW, BPF_REG_0, BPF_REG_1, 0),
    ]
}

/// A packet passes if its address is allowed, else it is dropped if the address is denied, else it
/// passes. Only packets that pass are counted. `None` if there is nothing to do.
fn bpf_firewall_compile_bpf(
    crt: &CGroupRuntime,
    prog_name: &str,
    is_ingress: bool,
    ip_allow_any: bool,
    ip_deny_any: bool,
) -> Result<Option<BpfProgram>> {
    let accounting_map_fd = if is_ingress {
        &crt.ip_accounting_ingress_map_fd
    } else {
        &crt.ip_accounting_egress_map_fd
    };
    let lists = [
        (&crt.ipv4_deny_map_fd, libc::ETH_P_IP, ACCESS_DENIED),
        (&crt.ipv6_deny_map_fd, libc::ETH_P_IPV6, ACCESS_DENIED),
        (&crt.ipv4_allow_map_fd, libc::ETH_P_IP, ACCESS_ALLOWED),
        (&crt.ipv6_allow_map_fd, libc::ETH_P_IPV6, ACCESS_ALLOWED),
    ];
    let access_enabled = lists.iter().any(|(fd, ..)| fd.is_some()) || ip_allow_any || ip_deny_any;
    if accounting_map_fd.is_none() && !access_enabled {
        return Ok(None);
    }

    let mut p = bpf_program_new(BPF_PROG_TYPE_CGROUP_SKB, Some(prog_name))?;
    // Calls of kernel functions leave r6 to r9 alone: r6 is the packet, r7 the protocol, and r8
    // what the lists say about the address.
    bpf_program_add_instructions(
        &mut p,
        &[
            BpfInsn::mov64_reg(BPF_REG_6, BPF_REG_1),
            BpfInsn::ldx_mem(BPF_W, BPF_REG_7, BPF_REG_6, SKB_PROTOCOL),
            BpfInsn::mov32_imm(BPF_REG_8, 0),
        ],
    )?;

    for (fd, protocol, verdict) in lists {
        if let Some(fd) = fd {
            add_lookup_instructions(&mut p, fd.as_fd(), protocol, is_ingress, verdict)?;
        }
    }
    for (any, verdict) in [(ip_allow_any, ACCESS_ALLOWED), (ip_deny_any, ACCESS_DENIED)] {
        if any {
            bpf_program_add_instructions(
                &mut p,
                &[BpfInsn::alu32_imm(BPF_OR, BPF_REG_8, verdict)],
            )?;
        }
    }

    // r0 is 0 if the address is denied and not allowed, else 1.
    bpf_program_add_instructions(
        &mut p,
        &[
            BpfInsn::mov64_imm(BPF_REG_0, 1),
            BpfInsn::jmp_imm(BPF_JNE, BPF_REG_8, ACCESS_DENIED, 1),
            BpfInsn::mov64_imm(BPF_REG_0, 0),
        ],
    )?;

    if let Some(fd) = accounting_map_fd {
        let mut insn = vec![BpfInsn::jmp_imm(BPF_JEQ, BPF_REG_0, 0, 0)];
        insn.extend(count_instructions(fd.as_fd(), MAP_KEY_PACKETS, Some(1)));
        insn.extend(count_instructions(fd.as_fd(), MAP_KEY_BYTES, None));
        insn.push(BpfInsn::mov64_imm(BPF_REG_0, 1));
        insn[0].off = insn.len() as i16 - 1;
        bpf_program_add_instructions(&mut p, &insn)?;
    }

    bpf_program_add_instructions(&mut p, &[BpfInsn::exit()])?;
    Ok(Some(p))
}

/// The key of the map: the prefix length in the byte order of the machine, then the address.
fn lpm_trie_key(a: &InAddrPrefix) -> Vec<u8> {
    let mut key = u32::from(a.prefixlen).to_ne_bytes().to_vec();
    match a.address {
        IpAddr::V4(a) => key.extend(a.octets()),
        IpAddr::V6(a) => key.extend(a.octets()),
    }
    key
}

/// What one kind of list of the unit and all its slices comes down to.
#[derive(Default)]
struct AccessMaps {
    ipv4: Option<OwnedFd>,
    ipv6: Option<OwnedFd>,
    /// All addresses are listed. There are no maps then, as making one takes privileges.
    has_any: bool,
}

fn access_list(c: &mut CGroupContext, verdict: i32) -> (&mut IndexSet<InAddrPrefix>, &mut bool) {
    if verdict == ACCESS_ALLOWED {
        (&mut c.ip_address_allow, &mut c.ip_address_allow_reduced)
    } else {
        (&mut c.ip_address_deny, &mut c.ip_address_deny_reduced)
    }
}

fn bpf_firewall_prepare_access_maps(
    m: &mut Manager,
    u: UnitIdx,
    verdict: i32,
) -> Result<AccessMaps> {
    let mut entries = Vec::new();
    let mut next = Some(u);
    while let Some(p) = next {
        next = m[p].slice_idx();
        let Some(c) = m[p].cgroup_context.as_deref_mut() else {
            continue;
        };
        let (prefixes, reduced) = access_list(c, verdict);
        if !*reduced {
            in_addr_prefixes_reduce(prefixes);
            *reduced = true;
        }
        if in_addr_prefixes_is_any(prefixes) {
            return Ok(AccessMaps {
                has_any: true,
                ..Default::default()
            });
        }
        entries.extend(
            prefixes
                .iter()
                .map(|a| (a.address.is_ipv4(), lpm_trie_key(a))),
        );
    }

    let id = &m[u].id;
    let new_map = |is_ipv4: bool| -> Result<Option<OwnedFd>> {
        let entries: Vec<_> = entries
            .iter()
            .filter(|(v4, _)| *v4 == is_ipv4)
            .map(|(_, key)| key)
            .collect();
        let Some(first) = entries.first() else {
            return Ok(None);
        };
        let fd = bpf_map_new(
            &format!("{}_{id}", if is_ipv4 { 4 } else { 6 }),
            BPF_MAP_TYPE_LPM_TRIE,
            first.len(),
            size_of::<u64>(),
            entries.len(),
            BPF_F_NO_PREALLOC,
        )?;
        for key in entries {
            bpf_map_update_element(fd.as_fd(), key.as_slice(), &(verdict as u64))?;
        }
        Ok(Some(fd))
    };
    Ok(AccessMaps {
        ipv4: new_map(true)?,
        ipv6: new_map(false)?,
        has_any: false,
    })
}

fn bpf_firewall_prepare_accounting_maps(
    crt: &mut CGroupRuntime,
    id: &str,
    enabled: bool,
) -> Result {
    if !enabled {
        crt.ip_accounting_ingress_map_fd = None;
        crt.ip_accounting_egress_map_fd = None;
        crt.ip_accounting_extra = [0; CGroupIpAccountingMetric::COUNT];
        return Ok(());
    }
    for (fd, prefix) in [
        (&mut crt.ip_accounting_ingress_map_fd, 'I'),
        (&mut crt.ip_accounting_egress_map_fd, 'E'),
    ] {
        if fd.is_none() {
            let name = format!("{prefix}_{id}");
            *fd = Some(bpf_map_new(
                &name,
                BPF_MAP_TYPE_ARRAY,
                U32_SIZE,
                size_of::<u64>(),
                2,
                0,
            )?);
        }
    }
    Ok(())
}

/// Builds the programs anew from the configuration. The accounting maps are kept, so that nothing
/// that was counted is lost.
pub fn bpf_firewall_compile(m: &mut Manager, u: UnitIdx) -> Result {
    let ip_accounting = m[u]
        .cgroup_context
        .as_ref()
        .ok_or(Errno::EINVAL)?
        .ip_accounting;
    if m[u].cgroup_runtime.is_none() {
        return Err(Errno::ESTALE);
    }
    if bpf_program_supported().is_err() {
        log_unit_debug!(
            m,
            u,
            "bpf-firewall: BPF firewalling not supported, proceeding without."
        );
        return Err(Errno::EOPNOTSUPP);
    }

    if let Some(crt) = &mut m[u].cgroup_runtime {
        crt.ip_bpf_ingress = None;
        crt.ip_bpf_egress = None;
        crt.ipv4_allow_map_fd = None;
        crt.ipv4_deny_map_fd = None;
        crt.ipv6_allow_map_fd = None;
        crt.ipv6_deny_map_fd = None;
    }

    // There are no processes in the cgroup of a slice, so it only counts. Its lists are part of the
    // programs of the units in it, which therefore can overrule them.
    let (mut allow, mut deny) = (AccessMaps::default(), AccessMaps::default());
    if m[u].unit_type() != UnitType::Slice {
        allow = bpf_firewall_prepare_access_maps(m, u, ACCESS_ALLOWED).map_err(|e| {
            log_unit_error_errno!(
                m,
                u,
                e,
                "bpf-firewall: Preparation of BPF allow maps failed"
            )
        })?;
        deny = bpf_firewall_prepare_access_maps(m, u, ACCESS_DENIED).map_err(|e| {
            log_unit_error_errno!(m, u, e, "bpf-firewall: Preparation of BPF deny maps failed")
        })?;
    }

    let id = m[u].id.clone();
    let Some(crt) = &mut m[u].cgroup_runtime else {
        return Err(Errno::ESTALE);
    };
    crt.ipv4_allow_map_fd = allow.ipv4;
    crt.ipv6_allow_map_fd = allow.ipv6;
    crt.ipv4_deny_map_fd = deny.ipv4;
    crt.ipv6_deny_map_fd = deny.ipv6;
    if let Err(e) = bpf_firewall_prepare_accounting_maps(crt, &id, ip_accounting) {
        return Err(log_unit_error_errno!(
            m,
            u,
            e,
            "bpf-firewall: Preparation of BPF accounting maps failed"
        ));
    }

    match bpf_firewall_compile_bpf(crt, "sd_fw_ingress", true, allow.has_any, deny.has_any) {
        Ok(p) => crt.ip_bpf_ingress = p,
        Err(e) => {
            return Err(log_unit_error_errno!(
                m,
                u,
                e,
                "bpf-firewall: Compilation of ingress BPF program failed"
            ));
        }
    }
    match bpf_firewall_compile_bpf(crt, "sd_fw_egress", false, allow.has_any, deny.has_any) {
        Ok(p) => crt.ip_bpf_egress = p,
        Err(e) => {
            return Err(log_unit_error_errno!(
                m,
                u,
                e,
                "bpf-firewall: Compilation of egress BPF program failed"
            ));
        }
    }
    Ok(())
}

/// What was loaded before a failure stays, and will be installed.
fn load_bpf_progs_from_fs_to_set(
    m: &Manager,
    u: UnitIdx,
    filter_paths: &[String],
    set: &mut Vec<BpfProgram>,
) -> Result {
    set.clear();
    for path in filter_paths {
        let mut prog = bpf_program_new(BPF_PROG_TYPE_CGROUP_SKB, None).map_err(|e| {
            log_unit_error_errno!(
                m,
                u,
                e,
                "bpf-firewall: Allocation of SKB BPF program failed"
            )
        })?;
        bpf_program_load_from_bpf_fs(&mut prog, path).map_err(|e| {
            log_unit_error_errno!(
                m,
                u,
                e,
                "bpf-firewall: Loading of ingress BPF program {path} failed"
            )
        })?;
        set.push(prog);
    }
    Ok(())
}

pub fn bpf_firewall_load_custom(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(c) = &m[u].cgroup_context else {
        return Ok(());
    };
    if m[u].cgroup_runtime.is_none()
        || (c.ip_filters_ingress.is_empty() && c.ip_filters_egress.is_empty())
    {
        return Ok(());
    }
    if bpf_program_supported().is_err() {
        log_unit_debug!(
            m,
            u,
            "bpf-firewall: BPF firewalling not supported, cannot attach custom BPF programs."
        );
        return Err(Errno::EOPNOTSUPP);
    }

    let (mut ingress, mut egress) = (Vec::new(), Vec::new());
    let r = load_bpf_progs_from_fs_to_set(m, u, &c.ip_filters_ingress, &mut ingress)
        .and_then(|()| load_bpf_progs_from_fs_to_set(m, u, &c.ip_filters_egress, &mut egress));
    if let Some(crt) = &mut m[u].cgroup_runtime {
        crt.ip_bpf_custom_ingress = ingress;
        crt.ip_bpf_custom_egress = egress;
    }
    r
}

fn attach_custom_bpf_progs(
    path: &str,
    attach_type: u32,
    set: &mut Vec<BpfProgram>,
    set_installed: &mut Vec<BpfProgram>,
) -> Result {
    set_installed.clear();
    while !set.is_empty() {
        let mut prog = set.remove(0);
        let r = bpf_program_cgroup_attach(&mut prog, attach_type, path, BPF_F_ALLOW_MULTI);
        set_installed.push(prog);
        r?;
    }
    Ok(())
}

fn attach_and_remember(
    prog: &mut Option<BpfProgram>,
    installed: &mut Option<BpfProgram>,
    attach_type: u32,
    path: &str,
) -> Result {
    if let Some(p) = prog {
        bpf_program_cgroup_attach(p, attach_type, path, BPF_F_ALLOW_MULTI)?;
        *installed = prog.take();
    }
    Ok(())
}

pub fn bpf_firewall_install(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].cgroup_context.is_none() {
        return Err(Errno::EINVAL);
    }
    let path = m[u]
        .cgroup_runtime
        .as_ref()
        .and_then(|crt| crt.cgroup_path.as_deref())
        .ok_or(Errno::EOWNERDEAD)?;
    if bpf_program_supported().is_err() {
        log_unit_debug!(
            m,
            u,
            "bpf-firewall: BPF firewalling not supported, proceeding without."
        );
        return Err(Errno::EOPNOTSUPP);
    }
    let path = cg_get_path(path, None);
    let Some(crt) = &mut m[u].cgroup_runtime else {
        return Err(Errno::EOWNERDEAD);
    };

    // Dropping the old programs detaches them. That happens after the new ones are attached: rather
    // both for a moment than none. If something fails they are gone all the same.
    let uninstall = (
        crt.ip_bpf_egress_installed.take(),
        crt.ip_bpf_ingress_installed.take(),
    );

    let egress = attach_and_remember(
        &mut crt.ip_bpf_egress,
        &mut crt.ip_bpf_egress_installed,
        BPF_CGROUP_INET_EGRESS,
        &path,
    );
    let r = egress.map_err(|e| ("egress", e)).and_then(|()| {
        attach_and_remember(
            &mut crt.ip_bpf_ingress,
            &mut crt.ip_bpf_ingress_installed,
            BPF_CGROUP_INET_INGRESS,
            &path,
        )
        .map_err(|e| ("ingress", e))
    });
    if let Err((direction, e)) = r {
        return Err(log_unit_error_errno!(
            m,
            u,
            e,
            "bpf-firewall: Attaching {direction} BPF program to cgroup {path} failed"
        ));
    }
    drop(uninstall);

    let r = attach_custom_bpf_progs(
        &path,
        BPF_CGROUP_INET_EGRESS,
        &mut crt.ip_bpf_custom_egress,
        &mut crt.ip_bpf_custom_egress_installed,
    )
    .and_then(|()| {
        attach_custom_bpf_progs(
            &path,
            BPF_CGROUP_INET_INGRESS,
            &mut crt.ip_bpf_custom_ingress,
            &mut crt.ip_bpf_custom_ingress_installed,
        )
    });
    r.map_err(|e| {
        // Upstream says egress in both cases.
        log_unit_error_errno!(
            m,
            u,
            e,
            "bpf-firewall: Attaching custom egress BPF program to cgroup {path} failed"
        )
    })
}

pub fn bpf_firewall_read_accounting_bytes(map_fd: BorrowedFd<'_>) -> Result<u64> {
    bpf_map_lookup_element(map_fd, &MAP_KEY_BYTES)
}

pub fn bpf_firewall_read_accounting_packets(map_fd: BorrowedFd<'_>) -> Result<u64> {
    bpf_map_lookup_element(map_fd, &MAP_KEY_PACKETS)
}

pub fn bpf_firewall_reset_accounting(map_fd: BorrowedFd<'_>) -> Result {
    bpf_map_update_element(map_fd, &MAP_KEY_PACKETS, &0u64)?;
    bpf_map_update_element(map_fd, &MAP_KEY_BYTES, &0u64)
}

pub fn emit_bpf_firewall_warning(m: &Manager, u: UnitIdx) {
    static WARNED: AtomicBool = AtomicBool::new(false);

    if m.is_test_run() || WARNED.load(Ordering::Relaxed) {
        return;
    }
    let Err(e) = bpf_program_supported() else {
        return;
    };
    let quiet = errno_is_privilege(e) && in_container();
    // SAFETY: has no preconditions.
    let is_root = unsafe { libc::getuid() } == 0;
    log_unit_full_errno_field!(
        m,
        u,
        if quiet { LOG_DEBUG } else { LOG_WARNING },
        e,
        "unit configures an IP firewall, but {}.\n\
         (This warning is only shown for the first unit using IP firewalling.)",
        if is_root {
            "the local system does not support BPF/cgroup firewalling"
        } else {
            "not running as root"
        }
    );
    WARNED.store(true, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_start_with_the_prefix_length() {
        let key = |address: &str, prefixlen| {
            lpm_trie_key(&InAddrPrefix::new(address.parse().unwrap(), prefixlen))
        };
        assert_eq!(
            key("10.0.1.0", 24),
            [&24u32.to_ne_bytes()[..], &[10, 0, 1, 0]].concat()
        );
        assert_eq!(
            key("::1", 128),
            [&128u32.to_ne_bytes()[..], &[0; 15], &[1]].concat()
        );
    }

    /// Like the end of `test-bpf-firewall.c`, but without units.
    #[test]
    #[ignore = "needs root and a kernel of its own"]
    fn packets_are_filtered_and_counted() {
        use crate::bpf_test_util::{TestCgroup, send_to_loopback};

        bpf_program_supported().unwrap();
        let cgroup = TestCgroup::enter("firewall");
        let map = |prefixes: &[(&str, u8)], verdict: i32| {
            let keys: Vec<_> = prefixes
                .iter()
                .map(|(a, l)| lpm_trie_key(&InAddrPrefix::new(a.parse().unwrap(), *l)))
                .collect();
            let fd = bpf_map_new(
                "t",
                BPF_MAP_TYPE_LPM_TRIE,
                keys[0].len(),
                8,
                keys.len(),
                BPF_F_NO_PREALLOC,
            )
            .unwrap();
            for key in &keys {
                bpf_map_update_element(fd.as_fd(), key.as_slice(), &(verdict as u64)).unwrap();
            }
            Some(fd)
        };
        let mut crt = CGroupRuntime::default();
        bpf_firewall_prepare_accounting_maps(&mut crt, "x.service", true).unwrap();
        crt.ipv4_deny_map_fd = map(&[("127.0.0.0", 8)], ACCESS_DENIED);
        crt.ipv4_allow_map_fd = map(&[("127.0.0.2", 32)], ACCESS_ALLOWED);
        crt.ipv6_deny_map_fd = map(&[("::1", 128)], ACCESS_DENIED);

        let mut egress = bpf_firewall_compile_bpf(&crt, "sd_fw_egress", false, false, false)
            .unwrap()
            .unwrap();
        bpf_program_cgroup_attach(
            &mut egress,
            BPF_CGROUP_INET_EGRESS,
            &cgroup.directory(),
            BPF_F_ALLOW_MULTI,
        )
        .unwrap();
        let counters = |crt: &CGroupRuntime| {
            let fd = crt.ip_accounting_egress_map_fd.as_ref().unwrap().as_fd();
            (
                bpf_firewall_read_accounting_packets(fd).unwrap(),
                bpf_firewall_read_accounting_bytes(fd).unwrap(),
            )
        };
        assert_eq!(send_to_loopback("127.0.0.1", 100), Err(Errno::EPERM));
        assert_eq!(send_to_loopback("::1", 100), Err(Errno::EPERM));
        assert_eq!(counters(&crt), (0, 0));
        assert_eq!(send_to_loopback("127.0.0.2", 100), Ok(true));
        // With the headers of IP and UDP.
        assert_eq!(counters(&crt), (1, 128));

        // On the way in the source counts, and nobody hears of a packet that is dropped.
        drop(egress);
        let mut ingress = bpf_firewall_compile_bpf(&crt, "sd_fw_ingress", true, false, false)
            .unwrap()
            .unwrap();
        bpf_program_cgroup_attach(
            &mut ingress,
            BPF_CGROUP_INET_INGRESS,
            &cgroup.directory(),
            BPF_F_ALLOW_MULTI,
        )
        .unwrap();
        assert_eq!(send_to_loopback("127.0.0.1", 100), Ok(false));
        assert_eq!(send_to_loopback("127.0.0.2", 100), Ok(true));
        let fd = crt.ip_accounting_ingress_map_fd.as_ref().unwrap().as_fd();
        assert_eq!(bpf_firewall_read_accounting_packets(fd), Ok(1));
        bpf_firewall_reset_accounting(fd).unwrap();
        assert_eq!(bpf_firewall_read_accounting_packets(fd), Ok(0));
        drop(ingress);
        assert_eq!(send_to_loopback("127.0.0.1", 100), Ok(true));
    }

    /// IPIngressFilterPath= and IPEgressFilterPath=
    #[test]
    #[ignore = "needs root and a kernel of its own"]
    fn pinned_filters_are_attached_in_addition() {
        use crate::bpf_test_util::{PinnedProgram, TestCgroup, send_to_loopback};
        use crate::unit::{unit_new_for_name, unit_setup_cgroup_runtime};

        let mut m = crate::manager::test_manager();
        let u = unit_new_for_name(&mut m, "filter.service").unwrap();
        let cgroup = TestCgroup::enter("filter");
        let pass = PinnedProgram::new("filter-pass", true);
        let drop_all = PinnedProgram::new("filter-drop", false);
        *m[u].cgroup_mut() = CGroupContext {
            ip_accounting: true,
            ..Default::default()
        };
        unit_setup_cgroup_runtime(&mut m, u).cgroup_path = Some(cgroup.path().to_owned());
        let mut apply = |ingress: &[&PinnedProgram], egress: &[&PinnedProgram]| {
            let paths = |l: &[&PinnedProgram]| l.iter().map(|p| p.0.clone()).collect();
            let c = m[u].cgroup_mut();
            (c.ip_filters_ingress, c.ip_filters_egress) = (paths(ingress), paths(egress));
            bpf_firewall_compile(&mut m, u).unwrap();
            bpf_firewall_load_custom(&mut m, u).unwrap();
            bpf_firewall_install(&mut m, u).unwrap();
        };
        let send = || send_to_loopback("127.0.0.1", 10);

        apply(&[&pass], &[&pass, &drop_all]);
        assert_eq!(send(), Err(Errno::EPERM));
        apply(&[&drop_all], &[&pass]);
        assert_eq!(send(), Ok(false));
        apply(&[], &[]);
        assert_eq!(send(), Ok(true));
        // The programs were replaced twice, the counters were not. A packet counts even if another
        // program drops it.
        let fd = m[u]
            .cgroup_runtime
            .as_ref()
            .unwrap()
            .ip_accounting_egress_map_fd
            .as_ref()
            .unwrap()
            .as_fd();
        assert_eq!(bpf_firewall_read_accounting_packets(fd), Ok(3));
    }

    #[test]
    fn without_lists_and_accounting_there_is_no_program() {
        let crt = CGroupRuntime::default();
        assert!(
            bpf_firewall_compile_bpf(&crt, "x", true, false, false)
                .unwrap()
                .is_none()
        );
        let p = bpf_firewall_compile_bpf(&crt, "x", true, false, true)
            .unwrap()
            .unwrap();
        // Set up, "denied" and the verdict.
        assert_eq!(
            p.instructions[3],
            BpfInsn::alu32_imm(BPF_OR, BPF_REG_8, ACCESS_DENIED)
        );
        assert_eq!(p.instructions.len(), 3 + 1 + 3 + 1);
    }
}
