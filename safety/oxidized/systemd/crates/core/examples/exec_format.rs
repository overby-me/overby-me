//! Checks the format of invocations against upstream's executor and manager.
//!
//! - `exec_format roundtrip DIR` reads what upstream's PID 1 sent, as stored by executor_capture.rs,
//!   and checks that reading and writing it reproduces every byte.
//! - `exec_format self` checks that our own invocations can be read back.
//! - `exec_format oracle EXECUTOR` hands our own invocations, which have every setting in one of
//!   them, to upstream's executor. That one shows what it understood when it asks for confirmation.
//!   Has to be root in a virtual machine.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Command, Stdio};
use std::rc::Rc;

use sd_basic::cgroup_util::CGroupMask;
use sd_basic::cpu_set_util::parse_cpu_set;
use sd_basic::fd_util::fd_cloexec;
use sd_basic::fdset::FdSet;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::id128::Id128;
use sd_basic::image_policy::image_policy_from_string;
use sd_basic::in_addr_util::in_addr_prefix_from_string_auto;
use sd_basic::mount_options::MountOptions;
use sd_basic::numa_util::Mpol;
use sd_basic::open_file::open_file_parse;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::serialize::{finish_serialization_fd, open_serialization_fd};
use sd_basic::socket_util::socketpair;
use sd_basic::unit_def::ExecDirectoryType;
use systemd_core::cgroup::*;
use systemd_core::dynamic_user::{DynamicCreds, DynamicUser};
use systemd_core::exec_credential::*;
use systemd_core::execute::*;
use systemd_core::execute_serialize::*;
use systemd_core::namespace::*;

/// What is left of the line if it refers to descriptors.
fn fd_numbers(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    let has_fds = key.starts_with("exec-parameters-")
        && (key.ends_with("-fd") || key.ends_with("-fds"))
        && !key.contains("-n-")
        || key == "exec-parameters-idle-pipe"
        || key.starts_with("exec-runtime-") && key.ends_with("-storage-socket");
    if has_fds {
        return Some((key, value));
    }
    // "NAME FD FD"
    let is_user = matches!(
        key,
        "exec-runtime-dynamic-creds-user" | "exec-runtime-dynamic-creds-group"
    );
    is_user
        .then(|| value.split_once(' '))
        .flatten()
        .map(|(_, fds)| (key, fds))
}

/// Descriptors have other numbers after each step. Numbers them in the order they appear.
fn normalize(text: &[u8]) -> Vec<u8> {
    let mut numbers = BTreeMap::new();
    let mut out = Vec::new();
    for line in text.split_inclusive(|b| *b == b'\n') {
        let Some((_, fds)) = std::str::from_utf8(line).ok().and_then(fd_numbers) else {
            out.extend_from_slice(line);
            continue;
        };
        out.extend_from_slice(&line[..line.len() - fds.len()]);
        let names: Vec<String> = fds
            .split_whitespace()
            .map(|n| {
                let next = numbers.len();
                format!("<{}>", numbers.entry(n.to_string()).or_insert(next))
            })
            .collect();
        out.extend_from_slice(names.join(" ").as_bytes());
        out.push(b'\n');
    }
    out
}

/// Descriptors with the numbers from the text, all of /dev/null.
fn make_fds(text: &[u8]) -> FdSet {
    let null = std::fs::File::open("/dev/null").unwrap();
    // Out of the way of the numbers we need.
    // SAFETY: plain system calls with descriptors of our own, and nothing else uses the numbers.
    unsafe {
        let source =
            OwnedFd::from_raw_fd(libc::fcntl(null.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 1000));
        drop(null);
        let lines = text
            .split(|b| *b == b'\n')
            .filter_map(|l| std::str::from_utf8(l).ok());
        let numbers = lines
            .filter_map(fd_numbers)
            .flat_map(|(_, fds)| fds.split_whitespace());
        numbers
            .map(|n| {
                let n: RawFd = n.parse().unwrap();
                assert_eq!(libc::dup3(source.as_raw_fd(), n, libc::O_CLOEXEC), n);
                OwnedFd::from_raw_fd(n)
            })
            .collect()
    }
}

fn reserialize(text: &[u8]) -> sd_basic::Result<Vec<u8>> {
    let mut fds = make_fds(text);
    let mut i = exec_deserialize_invocation(text, &mut fds)?;
    assert!(fds.is_empty(), "{} descriptors were not used", fds.len());
    let mut out = Vec::new();
    let mut out_fds = FdSet::new();
    let r = exec_serialize_invocation(
        &mut out,
        &mut out_fds,
        &i.context,
        &i.command,
        &i.params,
        Some(&i.runtime),
        Some(&i.cgroup_context),
    );
    exec_params_deep_clear(&mut i.params);
    r.map(|()| out)
}

fn lossy(l: &[u8]) -> String {
    String::from_utf8_lossy(l).into_owned()
}

fn sorted(text: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = text.split(|b| *b == b'\n').collect();
    lines.sort_unstable();
    lines
}

/// The lines that cannot be read even if they are the only one. Among them can be some that depend on
/// others.
fn culprits(text: &[u8]) -> String {
    let lines: Vec<&[u8]> = text.split_inclusive(|b| *b == b'\n').collect();
    let alone = |i: usize| -> Vec<u8> {
        lines
            .iter()
            .enumerate()
            .filter(|(j, l)| *j == i || **l == b"\n")
            .flat_map(|(_, l)| l.to_vec())
            .collect()
    };
    let unreadable = |t: Vec<u8>| exec_deserialize_invocation(&t, &mut make_fds(&t)).is_err();
    let bad = (0..lines.len()).filter(|i| unreadable(alone(*i)));
    bad.map(|i| lossy(lines[i])).collect()
}

/// Upstream's reader puts some lists together back to front, and so does ours: these need a second
/// round to come out right.
fn roundtrip_one(text: &[u8]) -> Result<bool, String> {
    let once = reserialize(text).map_err(|e| format!("cannot be read: {e}\n{}", culprits(text)))?;
    let (a, b) = (normalize(text), normalize(&once));
    if a == b {
        return Ok(true);
    }
    let (sa, sb) = (sorted(&a), sorted(&b));
    if sa == sb {
        let twice = reserialize(&once).map_err(|e| format!("cannot be read again: {e}"))?;
        if normalize(&twice) == a {
            return Ok(false);
        }
    }
    let lost: Vec<String> = sa
        .iter()
        .filter(|l| !sb.contains(l))
        .map(|l| format!("- {}", lossy(l)))
        .collect();
    let new: Vec<String> = sb
        .iter()
        .filter(|l| !sa.contains(l))
        .map(|l| format!("+ {}", lossy(l)))
        .collect();
    Err(format!("differs:\n{}\n{}", lost.join("\n"), new.join("\n")))
}

fn roundtrip(dir: &str) -> bool {
    let (mut exact, mut reversed, mut failed) = (0, 0, 0);
    let mut keys = std::collections::BTreeSet::new();
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    for path in names {
        let text = std::fs::read(&path).unwrap();
        for line in text.split(|b| *b == b'\n') {
            if let Some(i) = line.iter().position(|b| *b == b'=') {
                keys.insert(lossy(&line[..i]));
            }
        }
        match roundtrip_one(&text) {
            Ok(true) => exact += 1,
            Ok(false) => reversed += 1,
            Err(e) => {
                failed += 1;
                let unit = text
                    .split(|b| *b == b'\n')
                    .find(|l| l.starts_with(b"exec-parameters-unit-id="));
                println!("{} {} {e}", path.display(), lossy(unit.unwrap_or_default()));
            }
        }
    }
    println!(
        "ROUNDTRIP: {exact} byte by byte, {reversed} after a second round, {failed} failed; {} keys",
        keys.len()
    );
    for key in keys {
        println!("KEY {key}");
    }
    failed == 0 && exact > 0
}

fn strings(l: &[&str]) -> Vec<String> {
    l.iter().map(|s| (*s).into()).collect()
}

fn options(l: &[(PartitionDesignator, &str)]) -> Option<MountOptions> {
    let mut o = MountOptions::default();
    for (d, s) in l {
        o.set(*d, Some((*s).into()));
    }
    Some(o)
}

/// The least the format allows.
fn minimal() -> ExecContext {
    ExecContext {
        private_var_tmp: Some(PrivateTmp::No),
        ..Default::default()
    }
}

/// Every setting has a value that is not its default. Texts have whatever needs an escape. (Upstream
/// cannot read back quotes in bind mounts and colons in extension images, though.) Sets have a
/// single element, as upstream dumps them in random order. `same_pgrp` is left out, with that upstream does
/// not ask.
fn everything() -> ExecContext {
    let mut c = ExecContext {
        environment: strings(&[
            "A=b c",
            "D=\"quoted\" \\ back",
            "E=\u{e4}\u{1f600}",
            "TAB=\t.",
        ]),
        environment_files: strings(&["-/etc/env ironment"]),
        pass_environment: strings(&["PASS"]),
        unset_environment: strings(&["UNSET", "UN=SET"]),
        working_directory: Some("/work dir/\u{e4}\\x".into()),
        root_directory: Some("/root:dir \"x\"".into()),
        root_image: Some("/root image".into()),
        root_verity: Some("/verity".into()),
        root_hash_path: Some("/hash".into()),
        root_hash_sig_path: Some("/hash.sig".into()),
        root_hash: vec![0, 1, 0xfe, 0xff],
        root_hash_sig: vec![1, 2, 3, 4, 5],
        root_image_options: options(&[
            (PartitionDesignator::Root, "ro,dev"),
            (PartitionDesignator::Usr, "nosuid"),
        ])
        .map(Box::new),
        root_mstack: Some("/m stack".into()),
        root_ephemeral: true,
        working_directory_missing_ok: true,
        working_directory_home: true,
        oom_score_adjust_set: true,
        coredump_filter_set: true,
        nice_set: true,
        ioprio_is_set: true,
        cpu_sched_set: true,
        cpu_sched_reset_on_fork: true,
        non_blocking: true,
        umask: 0o7,
        oom_score_adjust: -500,
        nice: -5,
        ioprio: 3 << 13 | 7,
        cpu_sched_policy: libc::SCHED_RR,
        cpu_sched_priority: 5,
        coredump_filter: 0x3f,
        cpu_set: parse_cpu_set("0 2-4").unwrap(),
        cpu_affinity_from_numa: true,
        std_input: ExecInput::File,
        std_output: ExecOutput::FileAppend,
        std_error: ExecOutput::JournalAndConsole,
        root_directory_as_fd: true,
        stdio_file: [Some("/in \\ file".into()), Some("/out:file".into()), None],
        timer_slack_nsec: 12345,
        tty_path: Some("/dev/tty-that-is-not-there".into()),
        tty_reset: true,
        tty_vhangup: true,
        tty_vt_disallocate: true,
        tty_rows: 25,
        tty_cols: 80,
        ignore_sigpipe: false,
        keyring_mode: ExecKeyringMode::Shared,
        user: Some("us-er".into()),
        group: Some("gr-oup".into()),
        supplementary_groups: strings(&["adm", "audio"]),
        set_login_environment: Some(false),
        pam_name: Some("login".into()),
        utmp_id: Some("tty1".into()),
        utmp_mode: ExecUtmpMode::User,
        no_new_privileges: true,
        selinux_context_ignore: true,
        smack_process_label_ignore: true,
        selinux_context: Some("a_u:b_r:c_t".into()),
        apparmor_profile: Some("profile".into()),
        smack_process_label: Some("label".into()),
        read_write_paths: strings(&["-/rw", "+/rw 2"]),
        read_only_paths: strings(&["/ro"]),
        inaccessible_paths: strings(&["/inaccessible"]),
        exec_paths: strings(&["/exec"]),
        no_exec_paths: strings(&["/"]),
        exec_search_path: strings(&["/a", "/b"]),
        mount_propagation_flag: libc::MS_SLAVE,
        temporary_filesystems: vec![
            TemporaryFileSystem {
                path: "/tmpfs".into(),
                options: Some("size=10%,mode=0700".into()),
            },
            TemporaryFileSystem {
                path: "/plain".into(),
                options: None,
            },
        ],
        extension_directories: strings(&["-/ext dir"]),
        capability_bounding_set: 0x3f,
        capability_ambient_set: 0x21,
        secure_bits: 0b11_0011,
        syslog_priority: libc::LOG_LOCAL3 | libc::LOG_ERR,
        syslog_level_prefix: false,
        syslog_identifier: Some("ident".into()),
        log_extra_fields: vec![b"FOO=bar".to_vec(), b"BAR=\xff\xfe raw".to_vec()],
        log_filter_allowed_patterns: ["^ok .*$".to_string()].into(),
        log_filter_denied_patterns: ["bad".to_string()].into(),
        log_level_max: Some(libc::LOG_NOTICE),
        log_namespace: Some("ns".into()),
        protect_proc: ProtectProc::Ptraceable,
        proc_subset: ProcSubset::Pid,
        private_bpf: PrivateBPF::Yes,
        bpf_delegate_commands: 0b1001_0001,
        bpf_delegate_maps: 1 << 5,
        bpf_delegate_programs: 1 << 31 | 1,
        bpf_delegate_attachments: u64::MAX,
        private_mounts: Some(false),
        mount_apivfs: Some(true),
        bind_log_sockets: Some(false),
        memory_ksm: Some(true),
        memory_thp: ExecMemoryThp::Madvise,
        private_tmp: PrivateTmp::Disconnected,
        private_var_tmp: Some(PrivateTmp::Connected),
        private_network: true,
        private_devices: true,
        private_users: PrivateUsers::Identity,
        private_ipc: true,
        protect_kernel_tunables: true,
        protect_kernel_modules: true,
        protect_kernel_logs: true,
        protect_clock: true,
        protect_control_groups: ProtectControlGroups::Strict,
        protect_system: ProtectSystem::Full,
        protect_home: ProtectHome::Tmpfs,
        private_pids: PrivatePIDs::Yes,
        protect_hostname: ProtectHostname::Private,
        private_hostname: Some("host".into()),
        dynamic_user: true,
        remove_ipc: true,
        memory_deny_write_execute: true,
        restrict_realtime: true,
        restrict_suid_sgid: true,
        lock_personality: true,
        personality: 8,
        restrict_namespaces: libc::CLONE_NEWNET as u64 | libc::CLONE_NEWUTS as u64,
        delegate_namespaces: libc::CLONE_NEWNS as u64,
        restrict_filesystems: ["ext4".to_string()].into(),
        restrict_filesystems_allow_list: true,
        syscall_filter: [(0, libc::EPERM)].into(),
        syscall_archs: [0xc000_003e].into(),
        syscall_errno: libc::EINVAL,
        syscall_log: [(1, -1)].into(),
        syscall_log_allow_list: true,
        address_families: [libc::AF_INET6].into(),
        address_families_allow_list: true,
        user_namespace_path: Some("/run/userns".into()),
        network_namespace_path: Some("/run/netns/x".into()),
        ipc_namespace_path: Some("/run/ipcns".into()),
        runtime_directory_preserve_mode: ExecPreserveMode::Restart,
        timeout_clean_usec: 90_000_000,
        root_image_policy: Some(
            image_policy_from_string("root=verity+signed:usr=absent", false).unwrap(),
        ),
        mount_image_policy: Some(image_policy_from_string("*", false).unwrap()),
        extension_image_policy: Some(image_policy_from_string("~", false).unwrap()),
        ..Default::default()
    };
    c.log_ratelimit.interval = 5_000_000;
    c.log_ratelimit.burst = 77;
    c.numa_policy.policy_type = Some(Mpol::Bind);
    c.numa_policy.nodes = parse_cpu_set("0").unwrap();
    for (i, limit) in c.rlimit.iter_mut().enumerate() {
        let rlim_max = if i % 2 == 0 {
            libc::RLIM_INFINITY
        } else {
            100 + i as u64
        };
        *limit = Some(libc::rlimit {
            rlim_cur: i as u64 + 1,
            rlim_max,
        });
    }
    // These two are read as levels and priorities, which have a maximum.
    c.rlimit[libc::RLIMIT_NICE as usize] = Some(libc::rlimit {
        rlim_cur: 10,
        rlim_max: 20,
    });
    c.rlimit[libc::RLIMIT_RTPRIO as usize] = Some(libc::rlimit {
        rlim_cur: 1,
        rlim_max: 99,
    });

    for (i, (source, recursive)) in [("/src:1", true), ("/src 2", false)]
        .into_iter()
        .enumerate()
    {
        c.bind_mounts.push(BindMount {
            source: source.into(),
            destination: format!("/dst:{i}"),
            recursive,
            read_only: i == 1,
            ignore_enoent: i == 0,
            ..Default::default()
        });
    }
    c.mount_images.push(MountImage {
        source: "/image one".into(),
        destination: Some("/mnt\\here".into()),
        mount_options: options(&[(PartitionDesignator::Home, "ro")]),
        ignore_enoent: true,
        kind: MountImageType::Discrete,
    });
    c.extension_images.push(MountImage {
        source: "/ext image".into(),
        destination: None,
        mount_options: options(&[(PartitionDesignator::Var, "noexec,rw")]),
        ignore_enoent: false,
        kind: MountImageType::Extension,
    });

    for (i, t) in ExecDirectoryType::ALL.iter().enumerate() {
        let d = &mut c.directories[*t as usize];
        d.mode = 0o700 + i as u32;
        exec_directory_add(d, "a:dir", Some("link:1"), ExecDirectoryFlags::empty()).unwrap();
        exec_directory_add(
            d,
            "a:dir",
            Some("link \"2\""),
            ExecDirectoryFlags::READ_ONLY,
        )
        .unwrap();
        exec_directory_add(d, "b/c d", None, ExecDirectoryFlags::ONLY_CREATE).unwrap();
    }
    let state = &mut c.directories[ExecDirectoryType::State as usize].exec_quota;
    *state = ExecQuotaLimit {
        quota_absolute: 1 << 30,
        quota_scale: 7,
        quota_enforce: true,
        quota_accounting: false,
    };
    c.directories[ExecDirectoryType::Logs as usize]
        .exec_quota
        .quota_accounting = true;

    exec_context_put_load_credential(&mut c, "load", "/etc/cred", false).unwrap();
    exec_context_put_load_credential(&mut c, "load2", "inherited", true).unwrap();
    exec_context_put_set_credential(&mut c, "set", b"\0secret\xff".to_vec(), false).unwrap();
    exec_context_put_set_credential(&mut c, "empty", Vec::new(), true).unwrap();
    exec_context_put_import_credential(&mut c, "import.*", None).unwrap();
    exec_context_put_import_credential(&mut c, "import.*", Some("renamed.")).unwrap();
    c
}

/// Settings that exclude those in `everything()`, or lists with several elements.
fn variants() -> Vec<(&'static str, ExecContext)> {
    let data = ExecContext {
        std_input: ExecInput::Data,
        stdin_data: b"line 1\n\0line 2".to_vec(),
        std_output: ExecOutput::File,
        std_error: ExecOutput::FileTruncate,
        stdio_file: [None, Some("/o".into()), Some("/e rr".into())],
        apparmor_profile_ignore: true,
        apparmor_profile: Some("x".into()),
        selinux_context: Some("y".into()),
        ..minimal()
    };
    let fds = ExecContext {
        std_input: ExecInput::NamedFd,
        std_output: ExecOutput::NamedFd,
        std_error: ExecOutput::Inherit,
        stdio_fdname: [Some("one".into()), Some("two".into()), None],
        stdio_as_fds: true,
        ..minimal()
    };
    let deny = ExecContext {
        syscall_allow_list: true,
        syscall_filter: [
            (0, -1),
            (1, -1),
            (2, libc::ENOSYS),
            (9, SECCOMP_ERROR_NUMBER_KILL),
        ]
        .into(),
        syscall_archs: [0, 0xc000_003e, 0x4000_0003].into(),
        restrict_namespaces: 0,
        address_families: [libc::AF_UNIX, libc::AF_INET, libc::AF_NETLINK].into(),
        log_filter_allowed_patterns: ["a".to_string(), "b c".to_string()].into(),
        private_mounts: Some(true),
        bind_log_sockets: Some(true),
        set_login_environment: Some(true),
        cpu_sched_set: true,
        cpu_sched_policy: libc::SCHED_BATCH,
        ..minimal()
    };
    vec![
        ("minimal", minimal()),
        ("data", data),
        ("named fds", fds),
        ("lists", deny),
        ("everything", everything()),
    ]
}

fn everything_cgroup() -> CGroupContext {
    let prefix = |s| in_addr_prefix_from_string_auto(s).unwrap();
    let mut c = CGroupContext {
        io_accounting: true,
        memory_accounting: true,
        tasks_accounting: true,
        ip_accounting: true,
        memory_oom_group: true,
        delegate: true,
        delegate_controllers: CGroupMask::CPU | CGroupMask::MEMORY,
        disable_controllers: CGroupMask::IO,
        delegate_subgroup: Some("sub".into()),
        cpu_weight: 11,
        startup_cpu_weight: 12,
        cpu_quota_per_sec_usec: 13,
        cpu_quota_period_usec: 14,
        cpuset_cpus: parse_cpu_set("0-1").unwrap(),
        startup_cpuset_cpus: parse_cpu_set("2").unwrap(),
        cpuset_mems: parse_cpu_set("0").unwrap(),
        startup_cpuset_mems: parse_cpu_set("0").unwrap(),
        cpuset_partition: Some(CpuSetPartition::Isolated),
        io_weight: 15,
        startup_io_weight: 16,
        memory_min: 17,
        memory_low: 18,
        startup_memory_low: 19,
        memory_high: 20,
        startup_memory_high: 21,
        memory_max: 22,
        startup_memory_max: 23,
        memory_swap_max: 24,
        startup_memory_swap_max: 25,
        memory_zswap_max: 26,
        startup_memory_zswap_max: 27,
        startup_memory_low_set: true,
        startup_memory_high_set: true,
        startup_memory_max_set: true,
        startup_memory_swap_max_set: true,
        startup_memory_zswap_max_set: true,
        memory_zswap_writeback: false,
        ip_address_allow: [prefix("127.0.0.0/8"), prefix("::1/128")].into(),
        ip_address_deny: [prefix("0.0.0.0/0")].into(),
        ip_address_allow_reduced: true,
        ip_address_deny_reduced: true,
        ip_filters_ingress: strings(&["/sys/fs/bpf/in gress"]),
        ip_filters_egress: strings(&["/sys/fs/bpf/egress"]),
        bpf_foreign_programs: vec![CGroupBpfForeignProgram {
            attach_type: 1,
            bpffs_path: "/sys/fs/bpf/p".into(),
        }],
        restrict_network_interfaces: ["lo".to_string()].into(),
        restrict_network_interfaces_is_allow_list: true,
        device_policy: CGroupDevicePolicy::Strict,
        device_allow: vec![
            CGroupDeviceAllow {
                path: "/dev/null".into(),
                permissions: CGroupDevicePermissions::all(),
            },
            CGroupDeviceAllow {
                path: "char-pts".into(),
                permissions: CGroupDevicePermissions::READ,
            },
        ],
        io_device_weights: vec![CGroupIoDeviceWeight {
            path: "/dev/vda".into(),
            weight: 28,
        }],
        io_device_latencies: vec![CGroupIoDeviceLatency {
            path: "/dev/vda".into(),
            target_usec: 29,
        }],
        io_device_limits: vec![CGroupIoDeviceLimit {
            path: "/dev/vda".into(),
            limits: [30, 31, 32, 33],
        }],
        bind_network_interface: Some("lo".into()),
        tasks_max: CGroupTasksMax {
            value: 34,
            scale: 35,
        },
        moom_swap: ManagedOomMode::Kill,
        moom_mem_pressure: ManagedOomMode::Kill,
        moom_mem_pressure_limit: 36,
        moom_mem_pressure_duration_usec: 37,
        moom_preference: ManagedOomPreference::Avoid,
        moom_rules: strings(&["rule"]),
        ..Default::default()
    };
    for (i, p) in c.pressure.iter_mut().enumerate() {
        *p = CGroupPressure {
            watch: Some(CGroupPressureWatch::ALL[i + 1]),
            threshold_usec: 38 + i as u64,
        };
    }
    let bind = |address_family, ip_protocol, nr_ports, port_min| CGroupSocketBindItem {
        address_family,
        ip_protocol,
        nr_ports,
        port_min,
    };
    c.socket_bind_allow = vec![
        bind(libc::AF_INET, libc::IPPROTO_TCP, 11, 80),
        bind(libc::AF_INET6, 0, 1, 22),
    ];
    c.socket_bind_deny = vec![bind(0, 0, 0, 0)];
    c
}

fn pair() -> [OwnedFd; 2] {
    let (a, b) = socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0).unwrap();
    [a, b]
}

fn everything_runtime() -> ExecRuntime {
    let mut shared = ExecSharedRuntime::new("un-it.service");
    shared.tmp_dir = Some("/tmp/x".into());
    shared.var_tmp_dir = Some("/var/tmp/x".into());
    shared.netns_storage_socket = Some(pair());
    shared.ipcns_storage_socket = Some(pair());
    shared.userns_storage_socket = Some(pair());
    let user = |name: &str| {
        Some(Rc::new(DynamicUser {
            name: name.into(),
            storage_socket: pair(),
        }))
    };
    ExecRuntime {
        shared: Some(Rc::new(shared)),
        dynamic_creds: Some(DynamicCreds {
            user: user("us-er"),
            group: user("gr-oup"),
        }),
        ephemeral_copy: Some("/var/lib/systemd/ephemeral-trees/x".into()),
        ephemeral_storage_socket: Some(pair()),
    }
}

/// Reads from the terminal until `end` shows up, which is not in the result.
fn read_until(fd: BorrowedFd<'_>, end: &str) -> Result<String, String> {
    let mut text = Vec::new();
    let mut f = std::fs::File::from(fd.try_clone_to_owned().unwrap());
    loop {
        let mut p = [nix::poll::PollFd::new(fd, nix::poll::PollFlags::POLLIN)];
        if nix::poll::poll(&mut p, 20_000u16) != Ok(1) {
            return Err(format!("timeout, got {:?}", lossy(&text)));
        }
        let mut buf = [0; 4096];
        match f.read(&mut buf) {
            Ok(n) if n > 0 => text.extend_from_slice(&buf[..n]),
            r => return Err(format!("{r:?}, got {:?}", lossy(&text))),
        }
        let s = lossy(&text);
        if let Some(i) = s.find(end) {
            return Ok(s[..i].into());
        }
    }
}

/// The order of the words in these lines is random in upstream.
fn canonical(dump: &str) -> Vec<String> {
    dump.lines()
        .map(|l| {
            let l = l.trim_end_matches('\r');
            if [
                "SystemCallFilter:",
                "SystemCallArchitectures:",
                "LogFilterPatterns:",
            ]
            .iter()
            .any(|k| l.contains(k))
            {
                let mut words: Vec<&str> = l.split_whitespace().collect();
                words[1..].sort_unstable();
                return words.join(" ");
            }
            l.into()
        })
        .collect()
}

/// The log of the kernel, where the executor writes to.
struct Kmsg(std::fs::File);

impl Kmsg {
    fn new() -> Self {
        use std::io::Seek;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/kmsg")
            .unwrap();
        f.seek(std::io::SeekFrom::End(0)).unwrap();
        Self(f)
    }

    fn messages_of(mut self, pid: u32) -> String {
        let mut out = String::new();
        let mut buf = [0; 8192];
        // One message at a time.
        while let Ok(n) = self.0.read(&mut buf) {
            let message = lossy(&buf[..n]);
            if message.contains(&format!("[{pid}]")) {
                out += message.split_once(';').map_or(message.as_str(), |m| m.1);
            }
        }
        out
    }
}

fn invocation(
    name: &str,
    c: &ExecContext,
    tty: String,
) -> Result<(Vec<u8>, FdSet, ExecParameters), String> {
    let everything = name == "everything";

    let command = ExecCommand {
        path: "/usr/bin/true".into(),
        argv: strings(&["true", "with a space", ""]),
        flags: ExecCommandFlags::IGNORE_FAILURE | ExecCommandFlags::VIA_SHELL,
        ..Default::default()
    };
    let mut p = ExecParameters {
        runtime_scope: Some(RuntimeScope::System),
        flags: ExecFlags::APPLY_SANDBOXING | ExecFlags::APPLY_CHROOT,
        prefix: [
            Some("/run".into()),
            Some("/var/lib".into()),
            Some("/var/cache".into()),
            None,
            Some("/etc".into()),
        ],
        cgroup_path: Some("/system.slice/x.service".into()),
        cgroup_id: 77,
        confirm_spawn: Some(tty),
        shall_confirm_spawn: true,
        unit_id: Some("un-it.service".into()),
        invocation_id: Id128::make("0123456789abcdef0123456789abcdef"),
        ..Default::default()
    };
    let null = std::fs::File::open("/dev/null").unwrap();
    let extra: Vec<OwnedFd> = (0..12)
        .map(|_| null.as_fd().try_clone_to_owned().unwrap())
        .collect();
    let raw = |i: usize| Some(extra[i].as_raw_fd());
    if everything || name == "named fds" {
        p.fds = extra[..3].iter().map(AsRawFd::as_raw_fd).collect();
        p.fd_names = strings(&["one", "two", "th ree"]);
        (p.n_socket_fds, p.n_stashed_fds) = (2, 1);
    }
    if everything {
        p.environment = strings(&["X=y z", "ESC=\\"]);
        p.files_env = strings(&["FROM=file"]);
        p.received_credentials_directory = Some("/run/credentials/a".into());
        p.received_encrypted_credentials_directory = Some("/run/credentials/b".into());
        p.watchdog_usec = 30_000_000;
        p.notify_socket = Some("/run/systemd/notify".into());
        p.open_files = vec![
            open_file_parse("/etc/passwd:pass:read-only").unwrap(),
            open_file_parse("/etc/no\\x3asuch:name:graceful").unwrap(),
        ];
        p.fallback_smack_process_label = Some("fallback".into());
        p.debug_invocation = true;
        p.selinux_context_net = true;
        (p.stdin_fd, p.stdout_fd, p.stderr_fd) = (raw(3), raw(4), raw(5));
        (p.root_directory_fd, p.exec_fd, p.user_lookup_fd) = (raw(6), raw(7), raw(8));
        (
            p.handoff_timestamp_fd,
            p.pidref_transport_fd,
            p.bpf_restrict_fs_map_fd,
        ) = (raw(9), raw(10), raw(11));
    }
    let runtime = everything.then(everything_runtime);
    let cgroup = if everything {
        everything_cgroup()
    } else {
        CGroupContext::default()
    };

    let mut text = Vec::new();
    let mut fds = FdSet::new();
    exec_serialize_invocation(
        &mut text,
        &mut fds,
        c,
        &command,
        &p,
        runtime.as_ref(),
        Some(&cgroup),
    )
    .map_err(|e| format!("cannot be written: {e}"))?;
    Ok((text, fds, p))
}

/// Checks that what we write can be read by ourselves.
fn check_self() -> bool {
    let mut ok = true;
    for (name, c) in variants() {
        let r = invocation(name, &c, "/dev/pts/0".into()).and_then(|(text, fds, _)| {
            drop(fds);
            roundtrip_one(&text)
        });
        println!("SELF: {name}: {r:?}");
        ok &= r.is_ok();
    }
    ok
}

fn ask_upstream(executor: &str, name: &str, c: &ExecContext) -> Result<(), String> {
    let pty = nix::pty::openpty(None, None).unwrap();
    let tty = nix::unistd::ttyname(&pty.slave)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let (text, fds, p) = invocation(name, c, tty)?;
    let memfd = open_serialization_fd("sd-executor-state").unwrap();
    std::fs::File::from(memfd.try_clone().unwrap())
        .write_all(&text)
        .unwrap();
    finish_serialization_fd(memfd.as_fd()).unwrap();
    fd_cloexec(memfd.as_fd(), false).unwrap();
    fds.cloexec(false).unwrap();
    let kmsg = Kmsg::new();
    let mut child = Command::new(executor)
        .args([
            "--deserialize",
            &memfd.as_raw_fd().to_string(),
            "--log-level",
            "debug",
            "--log-target",
            "kmsg",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    drop(fds);

    let master = std::fs::File::from(pty.master);
    let dialog = || -> Result<String, String> {
        read_until(master.as_fd(), "help] ")?;
        (&master).write_all(b"D").unwrap();
        let dump = read_until(master.as_fd(), "help] ")?;
        (&master).write_all(b"s").unwrap();
        Ok(dump)
    };
    let dump = dialog();
    if dump.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    let log = kmsg.messages_of(child.id());
    // Only now are the numbers in the text free to be used again.
    roundtrip_one(&text).map_err(|e| format!("our own reader: {e}"))?;
    let dump = dump.map_err(|e| format!("{e}\n{log}"))?;
    if !status.success() || log.contains("Failed to parse") || log.contains("Failed to deserialize")
    {
        return Err(format!("{status}\n{log}"));
    }

    let start = dump
        .find("  Unit: ")
        .ok_or_else(|| format!("no dump: {dump:?}"))?;
    // mount_options_to_string() of 262.2 has its format string end up in the output.
    let mut theirs = canonical(&dump[start..].replace("%s:%s:", ""));
    // The question follows.
    theirs.truncate(
        theirs
            .iter()
            .rposition(|l| l.contains("Execute "))
            .unwrap_or(theirs.len()),
    );
    let mut ours = String::from("  Unit: un-it.service\n");
    exec_context_dump(c, &mut ours, "  ");
    // The executor has opened the files of OpenFile= that are there by then.
    let opened = p
        .open_files
        .iter()
        .filter(|f| std::path::Path::new(&f.path).exists());
    let mut p = p.clone();
    p.fd_names.extend(opened.map(|f| f.fdname.clone()));
    exec_params_dump(&p, &mut ours, "  ");
    let ours = canonical(&ours);
    if theirs != ours {
        let lost: Vec<String> = theirs
            .iter()
            .filter(|l| !ours.contains(l))
            .map(|l| format!("- {l}"))
            .collect();
        let new: Vec<String> = ours
            .iter()
            .filter(|l| !theirs.contains(l))
            .map(|l| format!("+ {l}"))
            .collect();
        return Err(format!(
            "differs from upstream's dump:\n{}\n{}",
            lost.join("\n"),
            new.join("\n")
        ));
    }
    println!(
        "ORACLE: {name}: upstream dumps the same {} lines",
        ours.len()
    );
    Ok(())
}

fn oracle(executor: &str) -> bool {
    let mut ok = true;
    for (name, c) in variants() {
        if let Err(e) = ask_upstream(executor, name, &c) {
            println!("ORACLE: {name}: {e}");
            ok = false;
        }
    }
    ok
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let ok = match args[..] {
        ["roundtrip", dir] => roundtrip(dir),
        ["self"] => check_self(),
        ["oracle", executor] => oracle(executor),
        _ => {
            eprintln!("usage: exec_format roundtrip DIR | self | oracle EXECUTOR");
            false
        }
    };
    std::process::exit(i32::from(!ok));
}
