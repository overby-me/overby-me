//! `src/core/bpf-devices.c`: DevicePolicy= and DeviceAllow=, as a program that is asked for every
//! access to a device node.

use sd_basic::cgroup_util::cg_get_path;
use sd_basic::devnum_util::{device_major_valid, device_path_parse_major_minor};
use sd_basic::fileio::read_full_virtual_file_string;
use sd_basic::glob_util::fnmatch;
use sd_basic::parse_util::safe_atou;
use sd_basic::path_util::empty_to_root;
use sd_basic::stat_util::stat_verify_device_node;
use sd_basic::string_util::WHITESPACE;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno_field, log_error_errno, log_warning_errno,
    log_warning_errno_field,
};

use crate::bpf_program::*;
use crate::cgroup::{CGroupDevicePermissions, CGroupDevicePolicy};

/// Stands for a jump to where access is granted, until it is known how far that is.
const PASS_JUMP_OFF: i16 = 4096;

// `struct bpf_cgroup_dev_ctx`. The lower half of the first member is the type.
const CTX_ACCESS_TYPE: i16 = 0;
const CTX_MAJOR: i16 = 4;
const CTX_MINOR: i16 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceType {
    Block,
    Char,
}

impl DeviceType {
    /// `BPF_DEVCG_DEV_*`
    fn to_bpf(self) -> i32 {
        match self {
            Self::Block => 1,
            Self::Char => 2,
        }
    }
}

fn extend(prog: &mut BpfProgram, instructions: &[BpfInsn]) -> Result {
    bpf_program_add_instructions(prog, instructions)
        .map_err(|e| log_error_errno!(e, "Extending device control BPF program failed"))
}

/// One entry of the list, for any number if there is none given. The permissions have the same bits
/// as `BPF_DEVCG_ACC_*`.
fn allow_list_device_pattern(
    prog: Option<&mut BpfProgram>,
    device_type: DeviceType,
    major: Option<u32>,
    minor: Option<u32>,
    p: CGroupDevicePermissions,
) -> Result<bool> {
    let Some(prog) = prog else { return Ok(false) };
    if p.is_empty() {
        return Err(Errno::EINVAL);
    }

    // Each check skips the following ones and the final jump if it fails.
    let mut checks = vec![(BPF_REG_2, device_type.to_bpf())];
    checks.extend(major.map(|major| (BPF_REG_4, major as i32)));
    checks.extend(major.and(minor).map(|minor| (BPF_REG_5, minor as i32)));
    let n = checks.len() as i16;

    let mut insn = Vec::new();
    if p != CGroupDevicePermissions::all() {
        insn.extend([
            BpfInsn::mov32_reg(BPF_REG_1, BPF_REG_3),
            BpfInsn::alu32_imm(BPF_AND, BPF_REG_1, p.bits() as i32),
            BpfInsn::jmp_reg(BPF_JNE, BPF_REG_1, BPF_REG_3, n + 1),
        ]);
    }
    insn.extend(
        checks
            .into_iter()
            .zip((1..=n).rev())
            .map(|((r, v), off)| BpfInsn::jmp_imm(BPF_JNE, r, v, off)),
    );
    insn.push(BpfInsn::jmp_a(PASS_JUMP_OFF));
    extend(prog, &insn)?;
    Ok(true)
}

/// `None` if everything is allowed.
pub fn bpf_devices_cgroup_init(
    policy: CGroupDevicePolicy,
    allow_list: bool,
) -> Result<Option<BpfProgram>> {
    if policy == CGroupDevicePolicy::Auto && !allow_list {
        return Ok(None);
    }
    let mut prog = bpf_program_new(BPF_PROG_TYPE_CGROUP_DEVICE, Some("sd_devices"))
        .map_err(|e| log_error_errno!(e, "Loading device control BPF program failed"))?;
    if policy == CGroupDevicePolicy::Closed || allow_list {
        // r2 is the type of the device, r3 the kind of access, r4 and r5 are the numbers.
        extend(
            &mut prog,
            &[
                BpfInsn::ldx_mem(BPF_W, BPF_REG_2, BPF_REG_1, CTX_ACCESS_TYPE),
                BpfInsn::alu32_imm(BPF_AND, BPF_REG_2, 0xFFFF),
                BpfInsn::ldx_mem(BPF_W, BPF_REG_3, BPF_REG_1, CTX_ACCESS_TYPE),
                BpfInsn::alu32_imm(BPF_RSH, BPF_REG_3, 16),
                BpfInsn::ldx_mem(BPF_W, BPF_REG_4, BPF_REG_1, CTX_MAJOR),
                BpfInsn::ldx_mem(BPF_W, BPF_REG_5, BPF_REG_1, CTX_MINOR),
            ],
        )?;
    }
    Ok(Some(prog))
}

fn finish_program(prog: &mut BpfProgram, deny_everything: bool) -> Result {
    if !deny_everything {
        // No entry matched.
        extend(prog, &[BpfInsn::mov64_imm(BPF_REG_0, 0), BpfInsn::jmp_a(1)])?;
        let n = prog.instructions.len();
        for (i, insn) in prog.instructions.iter_mut().enumerate() {
            if insn.code == BPF_JMP | BPF_JA && insn.off == PASS_JUMP_OFF {
                insn.off = (n - i - 1) as i16;
            }
        }
    }
    extend(
        prog,
        &[
            BpfInsn::mov64_imm(BPF_REG_0, i32::from(!deny_everything)),
            BpfInsn::exit(),
        ],
    )
}

/// Replaces the program that is installed. `allow_list` says whether there is any entry.
pub fn bpf_devices_apply_policy(
    prog: Option<BpfProgram>,
    policy: CGroupDevicePolicy,
    allow_list: bool,
    cgroup_path: &str,
    prog_installed: &mut Option<BpfProgram>,
) -> Result {
    let prog = match prog {
        None => None,
        Some(mut prog) => {
            finish_program(
                &mut prog,
                policy == CGroupDevicePolicy::Strict && !allow_list,
            )?;
            let path = cg_get_path(cgroup_path, None);
            bpf_program_cgroup_attach(&mut prog, BPF_CGROUP_DEVICE, &path, BPF_F_ALLOW_MULTI)
                .map_err(|e| {
                    log_error_errno!(
                        e,
                        "Attaching device control BPF program to cgroup {} failed",
                        empty_to_root(Some(cgroup_path))
                    )
                })?;
            Some(prog)
        }
    };
    // This detaches the old one, now that the new one is in place.
    *prog_installed = prog;
    Ok(())
}

/// Returns false if there is no such device.
pub fn bpf_devices_allow_list_device(
    prog: Option<&mut BpfProgram>,
    node: &str,
    p: CGroupDevicePermissions,
) -> Result<bool> {
    // Paths that contain the number work without the device node being there.
    let (mode, rdev) = match device_path_parse_major_minor(node) {
        Ok(x) => x,
        Err(Errno::ENODEV) => {
            let st = match nix::sys::stat::stat(node) {
                Ok(st) => st,
                Err(Errno::ENOENT) => {
                    log_debug_errno_field!(
                        Errno::ENOENT,
                        "Device '{node}' does not exist, skipping."
                    );
                    return Ok(false);
                }
                Err(e) => return Err(log_warning_errno!(e, "Couldn't stat device {node}")),
            };
            if let Err(e) = stat_verify_device_node(&st) {
                log_warning_errno_field!(e, "'{node}' is not a device node.");
                return Err(e);
            }
            (st.st_mode, st.st_rdev)
        }
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "Couldn't parse major/minor from device path '{node}'"
            ));
        }
    };
    let device_type = if mode & libc::S_IFMT == libc::S_IFCHR {
        DeviceType::Char
    } else {
        DeviceType::Block
    };
    allow_list_device_pattern(
        prog,
        device_type,
        Some(libc::major(rdev)),
        Some(libc::minor(rdev)),
        p,
    )
}

/// The numbers in /proc/devices whose names match.
fn majors_by_name(devices: &str, name: &str, device_type: DeviceType) -> Vec<u32> {
    let header = match device_type {
        DeviceType::Char => "Character devices:",
        DeviceType::Block => "Block devices:",
    };
    let mut majors = Vec::new();
    let mut good = false;
    for line in devices.lines() {
        if line == header {
            good = true;
        } else if line.is_empty() {
            good = false;
        } else if good
            && let Some((major, w)) = line.trim().split_once(|c| WHITESPACE.contains(c))
            && let Ok(major) = safe_atou(major)
            && major > 0
            && fnmatch(name, w.trim_start(), 0)
        {
            majors.push(major);
        }
    }
    majors
}

/// `name` can be a number, `*`, or a pattern for names in /proc/devices.
pub fn bpf_devices_allow_list_major(
    mut prog: Option<&mut BpfProgram>,
    name: &str,
    device_type: DeviceType,
    permissions: CGroupDevicePermissions,
) -> Result<bool> {
    if name == "*" {
        return allow_list_device_pattern(prog, device_type, None, None, permissions);
    }
    if let Ok(major) = safe_atou(name)
        && device_major_valid(major)
    {
        return allow_list_device_pattern(prog, device_type, Some(major), None, permissions);
    }

    let devices = read_full_virtual_file_string("/proc/devices")
        .map_err(|e| log_warning_errno!(e, "Cannot open /proc/devices to resolve {name}"))?;
    let mut any = false;
    for major in majors_by_name(&devices, name, device_type) {
        any |= allow_list_device_pattern(
            prog.as_deref_mut(),
            device_type,
            Some(major),
            None,
            permissions,
        ) == Ok(true);
    }
    if !any {
        log_debug!("Device allow list pattern \"{name}\" did not match anything.");
        return Err(Errno::ENOENT);
    }
    Ok(true)
}

/// The devices that every service can expect to work.
pub fn bpf_devices_allow_list_static(mut prog: Option<&mut BpfProgram>) -> Result<bool> {
    const AUTO_DEVICES: [&str; 9] = [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
        "/dev/ptmx",
        // For InaccessiblePaths=.
        "/run/systemd/inaccessible/chr",
        "/run/systemd/inaccessible/blk",
    ];
    // The first error, else whether there was anything.
    let gather = |r: Result<bool>, k: Result<bool>| match (r, k) {
        (Ok(any), Ok(k)) => Ok(any || k),
        (Ok(_), k) => k,
        (r, _) => r,
    };
    let mut r = Ok(false);
    for node in AUTO_DEVICES {
        r = gather(
            r,
            bpf_devices_allow_list_device(
                prog.as_deref_mut(),
                node,
                CGroupDevicePermissions::all(),
            ),
        );
    }
    // Pseudo terminals can be used, but not made.
    let p = CGroupDevicePermissions::READ | CGroupDevicePermissions::WRITE;
    gather(
        r,
        bpf_devices_allow_list_major(prog, "pts", DeviceType::Char, p),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const RW: CGroupDevicePermissions =
        CGroupDevicePermissions::READ.union(CGroupDevicePermissions::WRITE);

    /// Runs the few kinds of instructions there are. Registers 2 to 5 are set up as `init` leaves them.
    fn verdict(
        prog: &BpfProgram,
        device_type: DeviceType,
        access: CGroupDevicePermissions,
        dev: (u32, u32),
    ) -> i64 {
        let ctx = [
            device_type.to_bpf() as u32 | access.bits() << 16,
            dev.0,
            dev.1,
        ];
        let mut r = [0u64; 11];
        let mut pc = 0;
        loop {
            let i = prog.instructions[pc];
            let (dst, src) = ((i.registers & 15) as usize, (i.registers >> 4) as usize);
            pc += 1;
            let mut jump_if = |b: bool| {
                if b {
                    pc = (pc as i64 + i64::from(i.off)) as usize
                }
            };
            match i.code {
                c if c == BPF_LDX | BPF_W | BPF_MEM => r[dst] = u64::from(ctx[i.off as usize / 4]),
                c if c == BPF_ALU | BPF_AND | BPF_K => {
                    r[dst] = u64::from(r[dst] as u32 & i.imm as u32)
                }
                c if c == BPF_ALU | BPF_RSH | BPF_K => r[dst] = u64::from(r[dst] as u32 >> i.imm),
                c if c == BPF_ALU | BPF_MOV | BPF_X => r[dst] = u64::from(r[src] as u32),
                c if c == BPF_ALU64 | BPF_MOV | BPF_K => r[dst] = i.imm as i64 as u64,
                c if c == BPF_JMP | BPF_JNE | BPF_X => jump_if(r[dst] != r[src]),
                c if c == BPF_JMP | BPF_JNE | BPF_K => jump_if(r[dst] != i.imm as i64 as u64),
                c if c == BPF_JMP | BPF_JA => jump_if(true),
                c if c == BPF_JMP | BPF_EXIT => return r[0] as i64,
                c => panic!("unexpected instruction {c:#x}"),
            }
        }
    }

    #[test]
    fn only_what_is_on_the_list_is_allowed() {
        use DeviceType::{Block, Char};
        let mut prog = bpf_devices_cgroup_init(CGroupDevicePolicy::Strict, true)
            .unwrap()
            .unwrap();
        let p = CGroupDevicePermissions::all();
        assert_eq!(
            allow_list_device_pattern(Some(&mut prog), Char, Some(1), Some(3), p),
            Ok(true)
        );
        assert_eq!(
            allow_list_device_pattern(Some(&mut prog), Char, Some(136), None, RW),
            Ok(true)
        );
        assert_eq!(
            allow_list_device_pattern(
                Some(&mut prog),
                Block,
                None,
                None,
                CGroupDevicePermissions::READ
            ),
            Ok(true)
        );
        finish_program(&mut prog, false).unwrap();

        assert_eq!(
            verdict(&prog, Char, CGroupDevicePermissions::all(), (1, 3)),
            1
        );
        assert_eq!(
            verdict(&prog, Char, CGroupDevicePermissions::READ, (1, 3)),
            1
        );
        assert_eq!(
            verdict(&prog, Char, CGroupDevicePermissions::READ, (1, 5)),
            0
        );
        assert_eq!(verdict(&prog, Char, RW, (136, 9)), 1);
        assert_eq!(
            verdict(&prog, Char, CGroupDevicePermissions::MKNOD, (136, 9)),
            0
        );
        assert_eq!(
            verdict(&prog, Block, CGroupDevicePermissions::READ, (8, 1)),
            1
        );
        assert_eq!(verdict(&prog, Block, RW, (8, 1)), 0);
        assert_eq!(
            verdict(&prog, Block, CGroupDevicePermissions::READ, (1, 3)),
            1
        );
    }

    #[test]
    fn without_a_list_strict_denies_everything() {
        let mut prog = bpf_devices_cgroup_init(CGroupDevicePolicy::Strict, false)
            .unwrap()
            .unwrap();
        finish_program(&mut prog, true).unwrap();
        assert_eq!(
            prog.instructions,
            [BpfInsn::mov64_imm(BPF_REG_0, 0), BpfInsn::exit()]
        );
        assert!(
            bpf_devices_cgroup_init(CGroupDevicePolicy::Auto, false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn names_are_looked_up_in_their_section() {
        let devices = "Character devices:\n  1 mem\n136 pts\n180 usb\n189 usb_device\n\nBlock devices:\n  8 sd\n 65 sd\n180 usb-block\n";
        assert_eq!(majors_by_name(devices, "pts", DeviceType::Char), [136]);
        assert_eq!(
            majors_by_name(devices, "usb*", DeviceType::Char),
            [180, 189]
        );
        assert_eq!(majors_by_name(devices, "sd", DeviceType::Block), [8, 65]);
        assert!(majors_by_name(devices, "pts", DeviceType::Block).is_empty());
    }

    /// `test-bpf-devices.c`
    #[test]
    #[ignore = "needs root and a kernel of its own"]
    fn policies_of_the_kernel() {
        use crate::bpf_test_util::TestCgroup;
        use CGroupDevicePolicy::{Closed, Strict};
        const R: CGroupDevicePermissions = CGroupDevicePermissions::READ;
        const W: CGroupDevicePermissions = CGroupDevicePermissions::WRITE;

        bpf_program_supported().unwrap();
        let cgroup = TestCgroup::enter("devices");
        let mut installed = None;
        let mut with_policy =
            |policy, allow_list: bool, any: bool, fill: &dyn Fn(&mut BpfProgram)| {
                let mut prog = bpf_devices_cgroup_init(policy, allow_list)
                    .unwrap()
                    .unwrap();
                fill(&mut prog);
                bpf_devices_apply_policy(Some(prog), policy, any, cgroup.path(), &mut installed)
                    .unwrap();
            };
        let denied = |node: &str, write: bool| {
            let r = std::fs::OpenOptions::new()
                .read(!write)
                .write(write)
                .open(node);
            // Anything else, like ENXIO, does not come from the policy.
            r.err().and_then(|e| e.raw_os_error()) == Some(libc::EPERM)
        };
        let both = |node: &str| (denied(node, false), denied(node, true));

        with_policy(Closed, true, true, &|p| {
            bpf_devices_allow_list_static(Some(p)).unwrap();
        });
        for node in [
            "/dev/null",
            "/dev/zero",
            "/dev/full",
            "/dev/random",
            "/dev/urandom",
            "/dev/tty",
            "/dev/ptmx",
        ] {
            assert_eq!(both(node), (false, false), "{node}");
        }

        with_policy(Strict, true, true, &|p| {
            bpf_devices_allow_list_device(Some(p), "/dev/null", R | W).unwrap();
            bpf_devices_allow_list_device(Some(p), "/dev/random", R).unwrap();
            bpf_devices_allow_list_device(Some(p), "/dev/zero", W).unwrap();
        });
        assert_eq!(both("/dev/null"), (false, false));
        assert_eq!(both("/dev/random"), (false, true));
        assert_eq!(both("/dev/zero"), (true, false));
        assert_eq!(both("/dev/full"), (true, true));

        for pattern in ["mem", "1"] {
            with_policy(Strict, true, true, &|p| {
                bpf_devices_allow_list_major(Some(p), pattern, DeviceType::Char, R | W).unwrap();
            });
            assert_eq!(both("/dev/null"), (false, false));
            assert_eq!(both("/dev/full"), (false, false));
            assert_eq!(both("/dev/tty"), (true, true));
        }
        for (device_type, expected) in [(DeviceType::Char, false), (DeviceType::Block, true)] {
            with_policy(Strict, true, true, &|p| {
                bpf_devices_allow_list_major(Some(p), "*", device_type, R | W).unwrap();
            });
            assert_eq!(both("/dev/null"), (expected, expected));
        }
        for add_mismatched in [false, true] {
            with_policy(Strict, add_mismatched, false, &|p| {
                if add_mismatched {
                    assert!(
                        bpf_devices_allow_list_major(Some(p), "foobarxxx", DeviceType::Char, R | W)
                            .is_err()
                    );
                }
            });
            assert_eq!(both("/dev/null"), (true, true));
        }
        drop(installed);
        assert_eq!(both("/dev/null"), (false, false));
    }

    #[test]
    fn a_missing_program_accepts_nothing() {
        assert_eq!(
            bpf_devices_allow_list_major(None, "*", DeviceType::Char, RW),
            Ok(false)
        );
        assert_eq!(
            bpf_devices_allow_list_device(None, "/dev/char/1:3", RW),
            Ok(false)
        );
    }
}
