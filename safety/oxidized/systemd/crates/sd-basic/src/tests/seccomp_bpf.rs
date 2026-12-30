use super::*;
use crate::syscall_list::{
    SCMP_ARCH_AARCH64, SCMP_ARCH_ARM, SCMP_ARCH_NATIVE, SCMP_ARCH_X86, seccomp_syscall_resolve_name,
};

/// `struct seccomp_data`
struct Data {
    nr: u32,
    arch: u32,
    args: [u64; 6],
}

impl Data {
    fn word(&self, offset: u32) -> u32 {
        let mut b = [0u8; 64];
        b[0..4].copy_from_slice(&self.nr.to_ne_bytes());
        b[4..8].copy_from_slice(&self.arch.to_ne_bytes());
        for (i, a) in self.args.iter().enumerate() {
            b[16 + i * 8..24 + i * 8].copy_from_slice(&a.to_ne_bytes());
        }
        let o = offset as usize;
        u32::from_ne_bytes(b[o..o + 4].try_into().unwrap())
    }
}

/// Runs the program like the kernel does.
fn run(program: &[sock_filter], data: &Data) -> u32 {
    let (mut pc, mut a) = (0, 0);
    loop {
        let i = &program[pc];
        pc += 1;
        match u32::from(i.code) {
            c if c == libc::BPF_LD | libc::BPF_W | libc::BPF_ABS => a = data.word(i.k),
            c if c == libc::BPF_ALU | libc::BPF_AND | libc::BPF_K => a &= i.k,
            c if c == libc::BPF_JMP | libc::BPF_JA => pc += i.k as usize,
            c if c == libc::BPF_RET | libc::BPF_K => return i.k,
            c => {
                let taken = match c & 0xf0 {
                    libc::BPF_JEQ => a == i.k,
                    libc::BPF_JGE => a >= i.k,
                    libc::BPF_JGT => a > i.k,
                    op => panic!("unexpected jump {op:x}"),
                };
                pc += usize::from(if taken { i.jt } else { i.jf });
            }
        }
    }
}

fn holds(arch: u32, (arg, op): Condition, args: &[u64; 6]) -> bool {
    let w = |v: u64| if is_64bit(arch) { v } else { v & 0xffff_ffff };
    let a = w(args[arg]);
    match op {
        Compare::Ne(v) => a != w(v),
        Compare::Lt(v) => a < w(v),
        Compare::Le(v) => a <= w(v),
        Compare::Eq(v) => a == w(v),
        Compare::Ge(v) => a >= w(v),
        Compare::Gt(v) => a > w(v),
        Compare::MaskedEq(mask, v) => a & w(mask) == w(v),
    }
}

const VALUES: [u64; 12] = [
    0,
    1,
    2,
    3,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    1 << 32,
    1 << 32 | 2,
    2 << 32 | 1,
    u64::MAX - 1,
    u64::MAX,
];

#[test]
fn comparisons_look_at_the_width_of_the_architecture() {
    let mut ops = vec![
        Compare::MaskedEq(0xffff_ffff, 2),
        Compare::MaskedEq(1 << 33, 1 << 33),
        Compare::MaskedEq(6, 2),
    ];
    for v in VALUES {
        ops.extend([
            Compare::Ne(v),
            Compare::Lt(v),
            Compare::Le(v),
            Compare::Eq(v),
            Compare::Ge(v),
            Compare::Gt(v),
            Compare::MaskedEq(v, v),
        ]);
    }
    let nr = seccomp_syscall_resolve_name("setns").unwrap();
    for arch in [
        SCMP_ARCH_X86_64,
        SCMP_ARCH_X86,
        SCMP_ARCH_X32,
        SCMP_ARCH_AARCH64,
        SCMP_ARCH_ARM,
    ] {
        for op in &ops {
            for second in [None, Some((3, Compare::Eq(1)))] {
                let conditions: Vec<Condition> =
                    [Some((1, *op)), second].into_iter().flatten().collect();
                let mut f = SeccompFilter::new(SCMP_ACT_ALLOW, SCMP_ACT_ALLOW);
                f.add_arch(arch);
                f.rule_add_exact(scmp_act_errno(1), nr, &conditions)
                    .unwrap();
                let program = f.compile();
                for a in VALUES {
                    for b in [1, 2] {
                        let args = [9, a, 9, b, 9, 9];
                        let data = Data {
                            nr: syscall_number(arch, "setns").unwrap(),
                            arch: audit_arch(arch),
                            args,
                        };
                        let matches = conditions.iter().all(|c| holds(arch, *c, &args));
                        let expected = if matches {
                            scmp_act_errno(1)
                        } else {
                            SCMP_ACT_ALLOW
                        };
                        assert_eq!(
                            run(&program, &data),
                            expected,
                            "{arch:x} {conditions:x?} {args:x?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn every_number_gets_its_action() {
    let deny = |name: &str| scmp_act_errno(1 + name.len() as i32);
    for arch in [
        SCMP_ARCH_X86_64,
        SCMP_ARCH_X32,
        SCMP_ARCH_AARCH64,
        SCMP_ARCH_ARM,
    ] {
        let mut f = SeccompFilter::new(scmp_act_errno(libc::ENOSYS), SCMP_ACT_LOG);
        f.add_arch(arch);
        for nr in (0..500).filter(|nr| nr % 3 != 0) {
            let Some(name) = seccomp_syscall_resolve_num_arch(SCMP_ARCH_NATIVE, nr) else {
                continue;
            };
            let r = f.rule_add_exact(deny(name), nr, &[]);
            assert_eq!(r.is_ok(), syscall_number(arch, name).is_some(), "{name}");
        }
        let program = f.compile();
        assert!(program.len() < 2000);
        let x32_bit = if arch == SCMP_ARCH_X32 {
            X32_SYSCALL_BIT
        } else {
            0
        };
        for nr in 0..600 {
            let name = seccomp_syscall_resolve_num_arch(arch, (nr | x32_bit) as i32);
            let handled = name.filter(|n| {
                seccomp_syscall_resolve_name(n).is_some_and(|nr| nr >= 0 && nr < 500 && nr % 3 != 0)
            });
            let expected = handled.map_or(scmp_act_errno(libc::ENOSYS), deny);
            let mut data = Data {
                nr: nr | x32_bit,
                arch: audit_arch(arch),
                args: [0; 6],
            };
            assert_eq!(run(&program, &data), expected, "{arch:x} {nr} {name:?}");
            // The other ABI with the same architecture.
            if audit_arch(arch) == SCMP_ARCH_X86_64 {
                data.nr ^= X32_SYSCALL_BIT;
                assert_eq!(run(&program, &data), SCMP_ACT_LOG);
            }
            data.arch = 1;
            assert_eq!(run(&program, &data), SCMP_ACT_LOG);
        }
    }
}

#[test]
fn multiplexed_calls_are_covered_both_ways() {
    let mut f = SeccompFilter::new(SCMP_ACT_ALLOW, SCMP_ACT_ALLOW);
    f.add_arch(SCMP_ARCH_X86);
    let id = |name| seccomp_syscall_resolve_name(name).unwrap();
    for name in ["accept", "bind", "shmat"] {
        f.rule_add_exact(scmp_act_errno(1), id(name), &[]).unwrap();
    }
    assert_eq!(
        f.rule_add_exact(scmp_act_errno(1), id("socket"), &[(0, Compare::Eq(1))]),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        f.rule_add_exact(SCMP_ACT_ALLOW, id("socket"), &[]),
        Err(Errno::EACCES)
    );
    let run = |f: &SeccompFilter, nr, first| {
        run(
            &f.compile(),
            &Data {
                nr,
                arch: SCMP_ARCH_X86,
                args: [first, 0, 0, 0, 0, 0],
            },
        ) != SCMP_ACT_ALLOW
    };
    let (socketcall, ipc) = (102, 117);
    let subcalls = |f: &SeccompFilter, nr| (0..30).filter(|n| run(f, nr, *n)).collect::<Vec<_>>();
    assert_eq!(subcalls(&f, socketcall), [2, 5]);
    assert_eq!(subcalls(&f, ipc), [21]);
    assert!(run(&f, 361, 0) && run(&f, 397, 0) && !run(&f, 359, 0));
    // A rule about the whole system call replaces the others.
    f.rule_add_exact(scmp_act_errno(1), id("socketcall"), &[])
        .unwrap();
    f.rule_add_exact(scmp_act_errno(1), id("listen"), &[])
        .unwrap();
    assert_eq!(subcalls(&f, socketcall).len(), 30);
}

#[test]
fn unavailable_calls_are_reported() {
    let mut f = SeccompFilter::new(SCMP_ACT_ALLOW, SCMP_ACT_ALLOW);
    f.add_arch(SCMP_ARCH_AARCH64);
    let open = seccomp_syscall_resolve_name("open").unwrap();
    assert_eq!(
        f.rule_add_exact(scmp_act_errno(1), open, &[]),
        Err(Errno::EDOM)
    );
    assert_eq!(
        f.rule_add_exact(scmp_act_errno(1), 100_000, &[]),
        Err(Errno::EFAULT)
    );
}

#[test]
fn a_filter_for_two_abis_of_one_architecture() {
    let mut f = SeccompFilter::new(SCMP_ACT_ALLOW, SCMP_ACT_KILL_THREAD);
    f.add_arch(SCMP_ARCH_X86_64);
    let at = |f: &SeccompFilter, nr, arch| {
        run(
            &f.compile(),
            &Data {
                nr,
                arch,
                args: [0; 6],
            },
        )
    };
    let x32 = X32_SYSCALL_BIT | 1;
    assert_eq!(at(&f, 1, SCMP_ARCH_X86_64), SCMP_ACT_ALLOW);
    assert_eq!(at(&f, x32, SCMP_ARCH_X86_64), SCMP_ACT_KILL_THREAD);
    // A debugger sets -1 to skip a system call.
    assert_eq!(at(&f, u32::MAX, SCMP_ARCH_X86_64), SCMP_ACT_ALLOW);
    assert_eq!(at(&f, 1, SCMP_ARCH_X86), SCMP_ACT_KILL_THREAD);
    f.add_arch(SCMP_ARCH_X32);
    f.add_arch(SCMP_ARCH_X86);
    assert_eq!(at(&f, x32, SCMP_ARCH_X86_64), SCMP_ACT_ALLOW);
    assert_eq!(at(&f, 1, SCMP_ARCH_X86), SCMP_ACT_ALLOW);
}

/// With one of the ways to make the call the arguments are out of reach. The other one is still filtered.
#[test]
fn conditions_on_multiplexed_calls() {
    let deny = scmp_act_errno(1);
    let mut f = SeccompFilter::new(SCMP_ACT_ALLOW, SCMP_ACT_ALLOW);
    f.add_arch(SCMP_ARCH_X86);
    let socket = seccomp_syscall_resolve_name("socket").unwrap();
    f.rule_add(deny, socket, &[(0, Compare::Eq(16)), (2, Compare::Eq(9))])
        .unwrap();
    let program = f.compile();
    let at = |nr, args| {
        let arch = SCMP_ARCH_X86;
        run(&program, &Data { nr, arch, args })
    };
    let direct = syscall_number(SCMP_ARCH_X86, "socket").unwrap();
    assert_eq!(at(direct, [16, 3, 9, 0, 0, 0]), deny);
    assert_eq!(at(direct, [16, 3, 0, 0, 0, 0]), SCMP_ACT_ALLOW);
    assert_eq!(at(direct, [2, 3, 9, 0, 0, 0]), SCMP_ACT_ALLOW);
    let socketcall = syscall_number(SCMP_ARCH_X86, "socketcall").unwrap();
    assert_eq!(at(socketcall, [1, 3, 9, 0, 0, 0]), deny);
    assert_eq!(at(socketcall, [2, 3, 9, 0, 0, 0]), SCMP_ACT_ALLOW);
}

#[test]
fn one_condition_for_each_argument() {
    let mut f = SeccompFilter::new(SCMP_ACT_ALLOW, SCMP_ACT_ALLOW);
    f.add_arch(SCMP_ARCH_X86_64);
    let nr = seccomp_syscall_resolve_name("setns").unwrap();
    let mut add = |conditions: &[Condition]| f.rule_add(scmp_act_errno(1), nr, conditions);
    let c = |arg| (arg, Compare::Ne(1));
    assert_eq!(add(&[c(1), c(1)]), Err(Errno::EINVAL));
    assert_eq!(add(&[c(6)]), Err(Errno::EINVAL));
    assert_eq!(add(&[c(5), c(0)]), Ok(()));
}

/// What libseccomp's own tests found: 12-sim-basic_masked_ops, 08-sim-subtree_checks, 42-sim-adv_chains and 43-sim-a2_order.
#[test]
fn rules_that_only_libseccomps_tests_have() {
    let filter = || {
        let mut f = SeccompFilter::new(SCMP_ACT_ALLOW, SCMP_ACT_ALLOW);
        f.add_arch(NATIVE_ARCH);
        f
    };
    let nr = 1000;
    let at = |f: &SeccompFilter, a: u64, b: u64| {
        run(
            &f.compile(),
            &Data {
                nr,
                arch: audit_arch(NATIVE_ARCH),
                args: [a, b, 0, 0, 0, 0],
            },
        )
    };
    let deny = scmp_act_errno;

    // A number that nobody has a name for yet, and bits of a value that the mask leaves out.
    let mut f = filter();
    f.rule_add_exact(deny(1), nr as i32, &[(0, Compare::MaskedEq(0xf0, 0x3ff))])
        .unwrap();
    assert_eq!(at(&f, 0xff0, 0), deny(1));
    assert_eq!(at(&f, 0xf0, 0), deny(1));
    assert_eq!(at(&f, 0x3e0, 0), SCMP_ACT_ALLOW);

    // The narrower range counts, whichever rule was first.
    let ranges = [512, 128, 256].map(|n| (n, deny(n as i32)));
    let mut f = filter();
    for (n, action) in ranges {
        f.rule_add_exact(action, nr as i32, &[(0, Compare::Lt(n))])
            .unwrap();
        f.rule_add_exact(action, nr as i32, &[(1, Compare::Ge(n))])
            .unwrap();
    }
    for (a, b, action) in [
        (1, 0, 128),
        (128, 0, 256),
        (511, 0, 512),
        // Later arguments come first.
        (1, 300, 256),
        (1, 600, 512),
    ] {
        assert_eq!(at(&f, a, b), deny(action), "{a} {b}");
    }
    assert_eq!(at(&f, 512, 0), SCMP_ACT_ALLOW);

    let mut f = filter();
    let (a, b) = ((0, Compare::Eq(1)), (1, Compare::Eq(1)));
    let mut add =
        |action, conditions: &[Condition]| f.rule_add_exact(action, nr as i32, conditions);
    assert_eq!(add(deny(1), &[a, b]), Ok(()));
    assert_eq!(add(deny(1), &[b, a]), Ok(()));
    assert_eq!(add(deny(2), &[b, a]), Err(Errno::EEXIST));
    assert_eq!(add(deny(2), &[a]), Err(Errno::EEXIST));
    assert_eq!(add(deny(2), &[b]), Ok(()));
    assert_eq!(add(deny(2), &[]), Ok(()));
}
