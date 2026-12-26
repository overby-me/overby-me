use super::*;

fn policy(policy_type: Option<Mpol>, nodes: &str) -> NumaPolicy {
    NumaPolicy {
        policy_type,
        nodes: parse_cpu_set(nodes).unwrap(),
    }
}

#[test]
fn validity() {
    for (p, valid) in [
        (policy(None, ""), false),
        (policy(None, "1"), true),
        (policy(None, "1 2"), false),
        (policy(Some(Mpol::Default), ""), true),
        (policy(Some(Mpol::Local), "0"), true),
        (policy(Some(Mpol::Preferred), ""), true),
        (policy(Some(Mpol::Preferred), "0-1"), false),
        (policy(Some(Mpol::Bind), ""), false),
        (policy(Some(Mpol::Bind), "0-1"), true),
        (policy(Some(Mpol::WeightedInterleave), "0"), true),
    ] {
        assert_eq!(numa_policy_is_valid(&p), valid, "{p:?}");
    }
    assert_eq!(
        numa_policy_get_type(&policy(None, "3")),
        Some(Mpol::Preferred)
    );
}

#[test]
fn names_match_the_kernel() {
    assert_eq!(Mpol::Default as i32, libc::MPOL_DEFAULT);
    assert_eq!(Mpol::Local as i32, libc::MPOL_LOCAL);
    assert_eq!(
        Mpol::from_string("preferred-many").map(|m| m as i32),
        Some(5)
    );
}

#[test]
fn nodes_of_this_machine() {
    let Ok(nodes) = enumerate_nodes() else { return };
    let Some(node) = nodes.first() else { return };
    let cpus = numa_node_get_cpus(*node as usize).unwrap();
    if let Some(cpu) = cpus.iter().next() {
        assert_eq!(numa_get_node_from_cpu(cpu), Ok(*node));
    }
    assert_eq!(numa_get_node_from_cpu(8191), Ok(0));
    let mut all = CpuSet::default();
    numa_mask_add_all(&mut all).unwrap();
    assert!(all.contains(*node as usize));
    assert_eq!(
        numa_to_cpu_set(&policy(Some(Mpol::Bind), &node.to_string())),
        Ok(cpus)
    );
}

#[test]
fn apply() {
    // Affects only the thread of this test.
    for t in [Mpol::Local, Mpol::Preferred, Mpol::Default] {
        match apply_numa_policy(&policy(Some(t), "")) {
            Ok(()) | Err(Errno::ENOSYS | Errno::EPERM) => {}
            Err(e) => panic!("{t}: {e}"),
        }
    }
    let r = apply_numa_policy(&policy(Some(Mpol::Bind), ""));
    assert!(matches!(r, Err(Errno::EINVAL | Errno::ENOSYS)));
}
