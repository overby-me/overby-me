//! `src/shared/numa-util.c`

use crate::cpu_set_util::{CpuSet, cpu_set_add, cpu_set_add_set, cpu_set_count, parse_cpu_set};
use crate::errno::errno_of;
use crate::fileio::read_full_virtual_file_string;
use crate::parse_util::safe_atou;
use crate::{Errno, Result};

crate::string_table! {
    /// Numbered like the constants of the kernel.
    pub enum Mpol {
        Default = "default",
        Preferred = "preferred",
        Bind = "bind",
        Interleave = "interleave",
        Local = "local",
        PreferredMany = "preferred-many",
        WeightedInterleave = "weighted-interleave",
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NumaPolicy {
    /// What was configured. The policy in effect is [`numa_policy_get_type`].
    pub policy_type: Option<Mpol>,
    pub nodes: CpuSet,
}

/// Nodes without a policy are preferred ones.
pub fn numa_policy_get_type(p: &NumaPolicy) -> Option<Mpol> {
    p.policy_type
        .or_else(|| p.nodes.is_set().then_some(Mpol::Preferred))
}

pub fn numa_policy_reset(p: &mut NumaPolicy) {
    *p = NumaPolicy::default();
}

pub fn numa_policy_is_valid(policy: &NumaPolicy) -> bool {
    let nodes = &policy.nodes;
    match numa_policy_get_type(policy) {
        None => false,
        Some(Mpol::Default | Mpol::Local) => true,
        Some(Mpol::Preferred) => !nodes.is_set() || cpu_set_count(nodes) == 1,
        Some(_) => nodes.is_set(),
    }
}

/// Sets the policy of the calling thread. `ENOSYS` if the kernel does not support NUMA at all,
/// `EOPNOTSUPP` if it is too old for this policy.
pub fn apply_numa_policy(policy: &NumaPolicy) -> Result {
    let null = std::ptr::null_mut::<libc::c_void>();
    // SAFETY: only asks whether the system call exists.
    if Errno::result(unsafe { libc::syscall(libc::SYS_get_mempolicy, null, null, 0, null, 0) })
        == Err(Errno::ENOSYS)
    {
        return Err(Errno::ENOSYS);
    }
    let Some(t) = numa_policy_get_type(policy).filter(|_| numa_policy_is_valid(policy)) else {
        return Err(Errno::EINVAL);
    };
    let words = policy.nodes.words();
    let (nodes, maxnode) = match t {
        Mpol::Default | Mpol::Local => (std::ptr::null(), 0),
        Mpol::Preferred if !policy.nodes.is_set() => (std::ptr::null(), 0),
        _ => (words.as_ptr(), words.len() * 64 + 1),
    };
    // SAFETY: the mask is as large as given, the kernel subtracts one.
    match Errno::result(unsafe {
        libc::syscall(libc::SYS_set_mempolicy, t as libc::c_long, nodes, maxnode)
    }) {
        Ok(_) => Ok(()),
        Err(Errno::EINVAL) if matches!(t, Mpol::PreferredMany | Mpol::WeightedInterleave) => {
            Err(Errno::EOPNOTSUPP)
        }
        Err(e) => Err(e),
    }
}

/// The processors of a node.
pub fn numa_node_get_cpus(node: usize) -> Result<CpuSet> {
    parse_cpu_set(&read_full_virtual_file_string(&format!(
        "/sys/devices/system/node/node{node}/cpulist"
    ))?)
}

/// The processors of all nodes of the policy.
pub fn numa_to_cpu_set(policy: &NumaPolicy) -> Result<CpuSet> {
    let mut s = CpuSet::default();
    for node in policy.nodes.iter() {
        cpu_set_add_set(&mut s, &numa_node_get_cpus(node)?)?;
    }
    Ok(s)
}

fn enumerate_nodes() -> Result<Vec<u32>> {
    let mut nodes = Vec::new();
    for de in std::fs::read_dir("/sys/devices/system/node")
        .map_err(|e| errno_of(&e))?
        .map_while(|de| de.ok())
    {
        let name = de.file_name();
        let Some(n) = name.to_str().and_then(|n| n.strip_prefix("node")) else {
            continue;
        };
        if !de.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        match safe_atou(n) {
            Ok(node) => nodes.push(node),
            Err(e) => {
                crate::log_debug_errno!(e, "Failed to parse node number {n} to unsigned, ignoring");
            }
        }
    }
    Ok(nodes)
}

/// 0 for a processor that belongs to no node.
pub fn numa_get_node_from_cpu(cpu: usize) -> Result<u32> {
    for node in enumerate_nodes()? {
        match numa_node_get_cpus(node as usize) {
            Ok(cpus) if cpus.contains(cpu) => return Ok(node),
            Ok(_) => {}
            Err(e) => {
                crate::log_debug_errno!(
                    e,
                    "Failed to determine CPUs of NUMA node {node}, ignoring"
                );
            }
        }
    }
    crate::log_debug!("CPU {cpu} not found in any NUMA node, assuming node 0.");
    Ok(0)
}

/// Adds all nodes up to the highest one there is.
pub fn numa_mask_add_all(mask: &mut CpuSet) -> Result {
    let max = match enumerate_nodes() {
        Ok(nodes) => nodes.into_iter().max().unwrap_or(0),
        Err(e) => {
            crate::log_debug_errno!(
                e,
                "Failed to determine maximum NUMA node index, assuming 1023"
            );
            1023
        }
    };
    (0..=max as usize).try_for_each(|i| cpu_set_add(mask, i))
}

#[cfg(test)]
#[path = "tests/numa_util.rs"]
mod tests;
