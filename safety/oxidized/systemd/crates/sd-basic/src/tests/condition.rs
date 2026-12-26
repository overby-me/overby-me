use super::*;
use crate::strv::strv_new;
use crate::tmpfile_util::mkdtemp_malloc;
use ConditionType as T;

fn test_with(t: T, parameter: &str, negate: bool, env: &[String]) -> Result<bool> {
    let mut c = Condition::new(t, parameter, false, negate);
    let r = condition_test(&mut c, env);
    let expected = match r {
        Ok(true) => ConditionResult::Succeeded,
        Ok(false) => ConditionResult::Failed,
        Err(_) => ConditionResult::Error,
    };
    assert_eq!(c.result, expected);
    r
}

fn test(t: T, parameter: &str) -> Result<bool> {
    test_with(t, parameter, false, &[])
}

/// Type, parameter, whether to negate it, and the result: `Err(None)` for any error.
type Case = (
    T,
    &'static str,
    bool,
    std::result::Result<bool, Option<Errno>>,
);

fn check(cases: &[Case]) {
    for (t, parameter, negate, expected) in cases {
        let r = test_with(*t, parameter, *negate, &[]);
        match expected {
            Err(None) => assert!(r.is_err(), "{t}={parameter:?} {r:?}"),
            Err(Some(e)) => assert_eq!(r, Err(*e), "{t}={parameter:?}"),
            Ok(b) => assert_eq!(r, Ok(*b), "{t}={parameter:?} negate={negate}"),
        }
    }
}

const PATHS: &[Case] = &[
    // condition_test_path
    (T::PathExists, "/bin/sh", false, Ok(true)),
    (T::PathExists, "/bin/s?", false, Ok(false)),
    (T::PathExistsGlob, "/bin/s?", false, Ok(true)),
    (T::PathExistsGlob, "/bin/s?", true, Ok(false)),
    (T::PathExists, "/thiscertainlywontexist", false, Ok(false)),
    (T::PathExists, "/thiscertainlywontexist", true, Ok(true)),
    (T::PathIsDirectory, "/bin", false, Ok(true)),
    (T::DirectoryNotEmpty, "/bin", false, Ok(true)),
    (T::FileNotEmpty, "/bin/sh", false, Ok(true)),
    (T::FileIsExecutable, "/bin/sh", false, Ok(true)),
    (T::FileIsExecutable, "/etc/passwd", false, Ok(false)),
    (T::PathIsMountPoint, "/proc", false, Ok(true)),
    (T::PathIsMountPoint, "/", false, Ok(true)),
    (T::PathIsMountPoint, "/bin", false, Ok(false)),
    (T::PathIsReadWrite, "/tmp", false, Ok(true)),
    (T::PathIsEncrypted, "/sys", false, Ok(false)),
    (
        T::PathIsSocket,
        "/run/dbus/system_bus_socket",
        false,
        Ok(true),
    ),
    (T::PathIsSocket, "/sys", false, Ok(false)),
    (T::PathIsSymbolicLink, "/dev/stdout", false, Ok(true)),
];

const VERSIONS: &[Case] = &[
    // condition_test_kernel_version
    (
        T::Version,
        "*thisreallyshouldntbeinthekernelversion*",
        false,
        Ok(false),
    ),
    (T::Version, "*", false, Ok(true)),
    (T::Version, "", false, Ok(true)),
    (T::Version, "> 0.1.2", false, Ok(true)),
    (T::Version, ">0.1.2", false, Ok(true)),
    (T::Version, "'>0.1.2' '<9.0.0'", false, Ok(true)),
    (
        T::Version,
        "> 0.1.2 < 9.0.0",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (T::Version, ">", false, Err(Some(Errno::EINVAL))),
    (T::Version, ">= 0.1.2", false, Ok(true)),
    (T::Version, "< 0.1.2", false, Ok(false)),
    (T::Version, "<= 0.1.2", false, Ok(false)),
    (T::Version, "= 0.1.2", false, Ok(false)),
    (T::Version, "< 4711.8.15", false, Ok(true)),
    (T::Version, "<= 4711.8.15", false, Ok(true)),
    (T::Version, "= 4711.8.15", false, Ok(false)),
    (T::Version, "> 4711.8.15", false, Ok(false)),
    (T::Version, " >= 4711.8.15", false, Ok(false)),
    // condition_test_version
    (
        T::Version,
        "systemd *thisreallyshouldntbeinthesystemdversion*",
        false,
        Ok(false),
    ),
    (T::Version, "systemd *", false, Ok(true)),
    (T::Version, "", false, Ok(true)),
    (T::Version, "systemd > 42", false, Ok(true)),
    (T::Version, "systemd>42", false, Ok(true)),
    (T::Version, "systemd '>42' '<9000'", false, Ok(true)),
    (
        T::Version,
        "systemd > 42 < 9000",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (T::Version, "systemd>", false, Err(Some(Errno::EINVAL))),
    (T::Version, "systemd >= 42", false, Ok(true)),
    (T::Version, "systemd < 42", false, Ok(false)),
    (T::Version, "systemd <= 42", false, Ok(false)),
    (T::Version, "systemd = 42", false, Ok(false)),
    (T::Version, "systemd < 9000", false, Ok(true)),
    (T::Version, "systemd <= 9000", false, Ok(true)),
    (T::Version, "systemd = 9000", false, Ok(false)),
    (T::Version, "systemd > 9000", false, Ok(false)),
    (T::Version, "systemd >= 9000", false, Ok(false)),
    (T::Version, "glibc < 9999", false, Ok(true)),
    (T::Version, "glibc > 9999", false, Ok(false)),
];

const MISC: &[Case] = &[
    // condition_test_control_group_hierarchy
    (T::ControlGroupController, "v1", false, Ok(false)),
    (T::ControlGroupController, "v2", false, Ok(true)),
    // condition_test_architecture
    (T::Architecture, "garbage value", false, Ok(false)),
    // condition_test_firmware
    (T::Firmware, "", false, Ok(false)),
    // condition_test_firmware_smbios
    (
        T::Firmware,
        "smbios-field()",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::Firmware,
        "smbios-field(malformed)",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::Firmware,
        "smbios-field(malformed",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::Firmware,
        "smbios-field(malformed=)",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::Firmware,
        "smbios-field(malformed=)",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::Firmware,
        "smbios-field(not_existing=nothing garbage)",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::Firmware,
        "smbios-field(not_existing=nothing)",
        false,
        Ok(false),
    ),
    // condition_test_cpufeature
    (T::CpuFeature, "fpu", false, Ok(true)),
    (T::CpuFeature, "x86.fpu", false, Ok(true)),
    (T::CpuFeature, "bogus.fpu", false, Ok(false)),
    (T::CpuFeature, "fpu", false, Ok(true)),
    (T::CpuFeature, "x86-64.fpu", false, Ok(true)),
    (T::CpuFeature, "bogus.fpu", false, Ok(false)),
    (T::CpuFeature, "bogus.asimd", false, Ok(false)),
    (
        T::CpuFeature,
        "bogus.featurethatshouldnotexist",
        false,
        Ok(false),
    ),
    (
        T::CpuFeature,
        "somecpufeaturethatreallydoesntmakesense",
        false,
        Ok(false),
    ),
    (T::CpuFeature, "a", false, Ok(false)),
    // condition_test_security
    (T::Security, "garbage oifdsjfoidsjoj", false, Ok(false)),
    // condition_test_kernel_module_loaded
    (T::KernelModuleLoaded, "", false, Ok(false)),
    (T::KernelModuleLoaded, "..", false, Ok(false)),
    (
        T::KernelModuleLoaded,
        "idefinitelydontexist",
        false,
        Ok(false),
    ),
];

const OS_RELEASE: &[Case] = &[
    // condition_test_os_release
    (
        T::OsRelease,
        "_THISHOPEFULLYWONTEXIST=01234 56789",
        false,
        Ok(false),
    ),
    (
        T::OsRelease,
        "WRONG FORMAT",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::OsRelease,
        "WRONG!<>=FORMAT",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::OsRelease,
        "WRONG FORMAT=",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::OsRelease,
        "WRONG =FORMAT",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::OsRelease,
        "WRONG = FORMAT",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::OsRelease,
        "WRONGFORMAT=   ",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (
        T::OsRelease,
        "WRO NG=FORMAT",
        false,
        Err(Some(Errno::EINVAL)),
    ),
    (T::OsRelease, "", false, Ok(true)),
    (
        T::OsRelease,
        "ID_LIKE$=*THISHOPEFULLYWONTEXIST*",
        false,
        Ok(false),
    ),
    (
        T::OsRelease,
        "ID_THISHOPEFULLYWONTEXIST$=*rhel*",
        false,
        Ok(false),
    ),
    (
        T::OsRelease,
        "ID_LIKE!$=*THISHOPEFULLYWONTEXIST*",
        false,
        Ok(true),
    ),
    (
        T::OsRelease,
        "ID_THISHOPEFULLYWONTEXIST!$=*rhel*",
        false,
        Ok(true),
    ),
];

const PRESSURE: &[Case] = &[
    // condition_test_psi
    (T::MemoryPressure, "", false, Err(None)),
    (T::CpuPressure, "sbarabau", false, Err(None)),
    (T::MemoryPressure, "10%sbarabau", false, Err(None)),
    (T::CpuPressure, "10% sbarabau", false, Err(None)),
    (T::CpuPressure, "-10", false, Err(None)),
    (T::CpuPressure, "10%/10min", false, Err(None)),
    (T::CpuPressure, "10min/10%", false, Err(None)),
    (T::CpuPressure, "10% 5min", false, Err(None)),
    (T::CpuPressure, "/5min", false, Err(None)),
    (T::IoPressure, "10s /   ", false, Err(None)),
    (T::MemoryPressure, " : / ", false, Err(None)),
    (
        T::CpuPressure,
        "hopefullythisisnotarealone.slice:100% / 10sec",
        false,
        Ok(true),
    ),
];

#[test]
fn paths_are_looked_at() {
    check(PATHS);
    if access("/run/dbus/system_bus_socket", AccessFlags::F_OK).is_ok() {
        assert_eq!(
            test(T::PathIsSocket, "/run/dbus/system_bus_socket"),
            Ok(true)
        );
    }
}

#[test]
fn versions_are_compared() {
    check(VERSIONS);

    let release = uname().unwrap().release().to_string_lossy().into_owned();
    let systemd = PROJECT_VERSION.to_string();
    let glibc = libc_version();
    for (parameter, expected) in [
        (release.clone(), true),
        (format!("{}*", &release[..4]), true),
        (format!(">={release}"), true),
        (format!("=  {release}"), true),
        (format!("<={release}"), true),
        (format!("> {release}"), false),
        (format!("<   {release}"), false),
        (format!("kernel = {release}"), true),
        (format!("systemd>={systemd}"), true),
        (format!("systemd =  {systemd}"), true),
        (format!("systemd<={systemd}"), true),
        (format!("systemd > {systemd}"), false),
        (format!("systemd  <   {systemd}"), false),
        ("glibc > 1".into(), true),
        ("glibc < 2".into(), false),
        (format!("glibc = {glibc}"), true),
        (format!("glibc != {glibc}"), false),
        ("glibc $= ?*".into(), true),
        ("glibc !$= ?*".into(), false),
    ] {
        assert_eq!(test(T::Version, &parameter), Ok(expected), "{parameter:?}");
    }
}

#[test]
fn fixed_answers() {
    // What the table says about features is about the processors it names.
    let features = if cfg!(target_arch = "x86_64") {
        "x86.fpu"
    } else {
        "fpu"
    };
    let cases: Vec<Case> = MISC
        .iter()
        .copied()
        .filter(|c| c.1 != features || c.0 != T::CpuFeature)
        .collect();
    check(&cases);
    assert_eq!(
        test(T::CpuFeature, "x86.fpu"),
        Ok(uname_architecture() == Architecture::X86)
    );

    let arch = uname_architecture().as_str();
    assert_eq!(test(T::Architecture, arch), Ok(true));
    assert_eq!(
        test(T::Architecture, "native"),
        Ok(uname_architecture() == native_architecture())
    );
    assert_eq!(test_with(T::Architecture, arch, true, &[]), Ok(false));
    assert_eq!(test(T::Firmware, "uefi"), Ok(is_efi_boot()));

    for (name, expected) in [
        ("selinux", mac_selinux_use()),
        ("apparmor", mac_apparmor_use()),
        ("tomoyo", mac_tomoyo_use()),
        ("ima", use_ima()),
        ("smack", mac_smack_use()),
        ("audit", use_audit()),
        ("uefi-secureboot", is_efi_secure_boot()),
        (
            "cvm",
            detect_confidential_virtualization() != ConfidentialVirtualization::None,
        ),
    ] {
        assert_eq!(test(T::Security, name), Ok(expected), "{name}");
        assert_eq!(
            test_with(T::Security, name, true, &[]),
            Ok(!expected),
            "{name}"
        );
    }

    assert_eq!(test(T::Capability, "CAP_NOTHING"), Err(Errno::EINVAL));
    assert_eq!(test(T::AcPower, "true"), on_ac_power());
    assert_eq!(test(T::AcPower, "false"), on_ac_power().map(|b| !b));
    assert_eq!(test(T::AcPower, "maybe"), Err(Errno::EINVAL));
}

#[test]
fn the_kernel_command_line_has_words() {
    for parameter in [
        "thisreallyshouldntbeonthekernelcommandline",
        "andthis=neither",
    ] {
        match test(T::KernelCommandLine, parameter) {
            Err(Errno::EACCES | Errno::EPERM) => {}
            r => assert_eq!(r, Ok(false)),
        }
    }
}

#[test]
fn assignments_match_by_name_or_completely() {
    let env = strv_new(["EXISTINGENVVAR=foo", "EMPTY="]);
    for (parameter, expected) in [
        ("MISSINGENVVAR", false),
        ("MISSINGENVVAR=foo", false),
        ("MISSINGENVVAR=", false),
        ("EXISTINGENVVAR", true),
        ("EXISTINGENV", false),
        ("EXISTINGENVVAR=foo", true),
        ("EXISTINGENVVAR=fo", false),
        ("EXISTINGENVVAR=bar", false),
        ("EXISTINGENVVAR=", false),
        ("EMPTY=", true),
    ] {
        assert_eq!(
            test_with(T::Environment, parameter, false, &env),
            Ok(expected),
            "{parameter:?}"
        );
    }
}

#[test]
fn quantities_are_compared() {
    let check_all = |t: T, value: &str, less: bool| {
        // By default at least that much is asked for.
        for (operator, expected) in [
            ("< ", less),
            ("<= ", less),
            ("!= ", true),
            ("= ", false),
            (">= ", !less),
            ("> ", !less),
            ("", !less),
        ] {
            assert_eq!(
                test(t, &format!("{operator}{value}")),
                Ok(expected),
                "{t}={operator}{value}"
            );
        }
    };
    for (t, exact) in [
        (T::Cpus, cpus_in_affinity_mask().unwrap() as u64),
        (T::Memory, physical_memory()),
    ] {
        check_all(t, "0", false);
        for (operator, expected) in [
            ("=", true),
            ("<=", true),
            (">=", true),
            ("!=", false),
            ("<", false),
            (">", false),
        ] {
            assert_eq!(
                test(t, &format!("{operator} {exact}")),
                Ok(expected),
                "{t}={operator} {exact}"
            );
        }
        assert!(test(t, "= x").is_err());
    }
    check_all(T::Cpus, "100000", true);
    for value in ["18446744073709547520", "100T", "100 T", "100 T 1 G"] {
        check_all(T::Memory, value, true);
    }
}

#[test]
fn device_trees_are_looked_at() {
    let has_device_tree = access("/sys/firmware/devicetree/", AccessFlags::F_OK).is_ok();
    assert_eq!(test(T::Firmware, "device-tree"), Ok(has_device_tree));
    if !has_device_tree {
        assert_eq!(test(T::Firmware, "device-tree-compatible()"), Ok(false));
    }
    let compatible = read_full_virtual_file("/proc/device-tree/compatible").unwrap_or_default();
    for c in compatible.split(|b| *b == 0).filter(|c| !c.is_empty()) {
        let parameter = format!("device-tree-compatible({})", String::from_utf8_lossy(c));
        assert_eq!(test(T::Firmware, &parameter), Ok(true));
    }
}

#[test]
fn smbios_fields_are_compared() {
    let read = |name: &str| {
        let (v, _) = read_virtual_file(&format!("/sys/class/dmi/id/{name}"), None).ok()?;
        Some(strstrip(&String::from_utf8(v).ok()?).to_owned()).filter(|v| !v.is_empty())
    };
    let Some(vendor) = read("bios_vendor") else {
        return;
    };
    for (expression, expected) in [
        (format!("bios_vendor $= \"{vendor}\""), true),
        (format!("bios_vendor$=\"{vendor}\""), true),
        (format!("bios_vendor !$= \"{vendor}\""), false),
        (format!("bios_vendor!$=\"{vendor}\""), false),
        (format!("bios_vendor $= \"{vendor}*\""), true),
    ] {
        assert_eq!(
            test(T::Firmware, &format!("smbios-field({expression})")),
            Ok(expected),
            "{expression}"
        );
    }
    let Some(version) = read("bios_version") else {
        return;
    };
    for (expression, expected) in [
        (format!("bios_version = \"{version}\""), true),
        (format!("bios_version != \"{version}\""), false),
        (format!("bios_version <= \"{version}\""), true),
        (format!("bios_version >= \"{version}\""), true),
        (format!("bios_version < \"{version}.1\""), true),
        (format!("bios_version > \"{version}.1\""), false),
    ] {
        assert_eq!(
            test(T::Firmware, &format!("smbios-field({expression})")),
            Ok(expected),
            "{expression}"
        );
    }
}

#[test]
fn the_host_has_a_name_and_ids() {
    let id = match sd_id128_get_machine() {
        // Missing in a build environment.
        Err(Errno::ENOENT | Errno::ENOMEDIUM | Errno::ENOPKG) => return,
        r => r.unwrap(),
    };
    assert_eq!(test(T::Host, &id.to_string()), Ok(true));
    assert_eq!(test_with(T::Host, &id.to_string(), true, &[]), Ok(false));
    assert_eq!(test(T::Host, "garbage value jjjjjjjjjjjjjj"), Ok(false));
    let hostname = gethostname_malloc();
    assert_eq!(test(T::Host, &hostname), Ok(true));
    assert_eq!(
        test(T::Host, &format!("{}*", hostname.to_uppercase())),
        Ok(true)
    );
}

#[test]
fn a_fraction_of_machines_matches() {
    for tag in ["", "sometag "] {
        assert_eq!(test(T::Fraction, &format!("{tag}0%")), Ok(false));
        assert_eq!(test(T::Fraction, &format!("{tag}100%")), Ok(true));
    }
    assert_eq!(test_with(T::Fraction, "100%", true, &[]), Ok(false));
    assert_eq!(test_with(T::Fraction, "0%", true, &[]), Ok(true));
    for bad in ["", "abc", "30", "30 %", "150%", "tag 30% extra", "a b 30%"] {
        assert!(test(T::Fraction, bad).is_err(), "{bad:?}");
    }
    if sd_id128_get_machine().is_err() {
        return;
    }
    // The text varies here instead of the machine, which has to give the same distribution.
    for percent in [1, 20, 50, 80] {
        let n = 10_000;
        let matching = (0..n)
            .filter(|i| test(T::Fraction, &format!("tag-{i} {percent}%")).unwrap())
            .count() as i64;
        assert!(
            (matching - percent * n / 100).abs() <= 3 * n / 100,
            "{percent}%: {matching} of {n}"
        );
    }
}

#[test]
fn control_group_controllers_are_supported_or_not() {
    let Ok(system_mask) = cg_mask_supported() else {
        return;
    };
    assert_eq!(
        test(T::ControlGroupController, "thisisnotarealcontroller"),
        Ok(true)
    );
    assert_eq!(
        test_with(
            T::ControlGroupController,
            "thisisnotarealcontroller",
            true,
            &[]
        ),
        Ok(false)
    );
    for name in ["cpu", "cpuset", "io", "memory", "pids"] {
        let supported = system_mask.contains(cg_mask_from_string(name).unwrap());
        assert_eq!(
            test(T::ControlGroupController, name),
            Ok(supported),
            "{name}"
        );
        assert_eq!(
            test_with(T::ControlGroupController, name, true, &[]),
            Ok(!supported),
            "{name}"
        );
    }
    let all = crate::cgroup_util::cg_mask_to_string(system_mask).unwrap_or_default();
    assert_eq!(test(T::ControlGroupController, &all), Ok(true));
}

#[test]
fn virtualization_is_detected() {
    use crate::virt::{detect_container, detect_vm};
    match test(T::Virtualization, "garbage oifdsjfoidsjoj") {
        Err(Errno::EACCES | Errno::EPERM) => return,
        r => assert_eq!(r, Ok(false)),
    }
    let in_container = detect_container().unwrap() != Virtualization::None;
    let in_vm = detect_vm().unwrap() != Virtualization::None;
    assert_eq!(test(T::Virtualization, "container"), Ok(in_container));
    assert_eq!(test(T::Virtualization, "vm"), Ok(in_vm && !in_container));
    assert_eq!(test(T::Virtualization, "yes"), Ok(in_vm || in_container));
    assert_eq!(test(T::Virtualization, "no"), Ok(!in_vm && !in_container));
    assert_eq!(
        test(T::Virtualization, "private-users"),
        running_in_userns()
    );
    for v in Virtualization::ALL
        .iter()
        .filter(|v| **v != Virtualization::None)
    {
        assert_eq!(
            test(T::Virtualization, v.as_str()),
            Ok(detect_virtualization() == Ok(*v))
        );
    }
}

#[test]
fn users_and_groups_match_by_name_and_id() {
    let uid = getuid().as_raw();
    assert_eq!(test(T::User, "garbage oifdsjfoidsjoj"), Ok(false));
    assert_eq!(test(T::User, "65535"), Ok(false));
    assert_eq!(test(T::User, &uid.to_string()), Ok(true));
    assert_eq!(test(T::User, &(uid + 1).to_string()), Ok(false));
    assert_eq!(test(T::User, &getusername_malloc()), Ok(true));
    let other = if geteuid().is_root() {
        NOBODY_USER_NAME
    } else {
        "root"
    };
    assert_eq!(test(T::User, other), Ok(false));
    assert_eq!(
        test(T::User, "@system"),
        Ok(uid_is_system(uid) || uid_is_system(geteuid().as_raw()))
    );

    assert_eq!(test(T::Group, "65535"), Ok(false));
    let gid = nix::unistd::getgid().as_raw();
    assert_eq!(test(T::Group, &gid.to_string()), Ok(true));
    let mut gids = crate::user_util::getgroups_alloc().unwrap();
    gids.push(gid);
    for gid in &gids {
        assert_eq!(test(T::Group, &gid.to_string()), Ok(true));
        assert_eq!(
            test(T::Group, &crate::user_util::gid_to_name(*gid)),
            Ok(true),
            "{gid}"
        );
    }
    assert_eq!(
        test(T::Group, &(gids.iter().max().unwrap() + 1).to_string()),
        Ok(false)
    );
    // The groups of the user are mapped to nobody in an unprivileged user namespace.
    if in_group("nobody") != Ok(true) || in_group("root") != Ok(true) {
        let other = if nix::unistd::getegid().as_raw() == 0 {
            "nobody"
        } else {
            "root"
        };
        assert_eq!(test(T::Group, other), Ok(false));
    }
}

#[test]
fn os_release_fields_are_compared() {
    let Ok(pairs) = crate::os_util::load_os_release_pairs(None) else {
        return;
    };
    let [name, value, ..] = &pairs[..] else {
        return;
    };
    check(OS_RELEASE);

    let quoted = format!("\"{value}\"");
    for (operator, expected) in [("=", true), ("!=", false), ("$=", true), ("!$=", false)] {
        assert_eq!(
            test(T::OsRelease, &format!("{name}{operator}{quoted}")),
            Ok(expected),
            "{operator}"
        );
    }
    let Ok([Some(version)]) = parse_os_release(None, ["VERSION_ID"]) else {
        return;
    };
    for (parameter, expected) in [
        (format!("VERSION_ID={version}"), true),
        (format!("VERSION_ID!={version}"), false),
        (format!("VERSION_ID<={version}"), true),
        (format!("VERSION_ID>={version}"), true),
        (format!("VERSION_ID<{version}.1"), true),
        (format!("VERSION_ID>{version}.1"), false),
        (format!("VERSION_ID={version} {name}={quoted}"), true),
        (format!("VERSION_ID!={version} {name}={quoted}"), false),
        (format!("VERSION_ID={version} {name}!={quoted}"), false),
        (format!("VERSION_ID!={version} {name}!={quoted}"), false),
        (format!("VERSION_ID<{version}.1 {name}={quoted}"), true),
    ] {
        assert_eq!(test(T::OsRelease, &parameter), Ok(expected), "{parameter}");
    }
}

#[test]
fn machine_tags_match_as_globs() {
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/machine-info");
    for (content, cases) in [
        (
            "TAGS=\"webserver:frontend:berlin\"\n",
            &[("webserver", true), ("front*", true), ("database", false)][..],
        ),
        // Invalid tags are ignored.
        (
            "TAGS=\"in valid:good\"\n",
            &[("in valid", false), ("good", true)],
        ),
        ("PRETTY_HOSTNAME=\"x\"\n", &[("webserver", false)]),
        (
            "TAGS=\"role=webserver:env=prod:berlin\"\n",
            &[
                ("role=webserver", true),
                ("role=web*", true),
                ("*=prod", true),
                ("role", false),
                ("role=database", false),
                ("berlin", true),
            ],
        ),
        // Of several values for the same key the first one in alphabetical order counts.
        (
            "TAGS=\"env=staging:env=prod\"\n",
            &[("env=prod", true), ("env=staging", false)],
        ),
        (
            "TAGS=\"bad-=x:role=good\"\n",
            &[("bad-=x", false), ("role=good", true)],
        ),
    ] {
        std::fs::write(&path, content).unwrap();
        for (parameter, expected) in cases {
            assert_eq!(
                machine_has_tag(&path, parameter),
                *expected,
                "{content:?} {parameter:?}"
            );
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!machine_has_tag(&path, "*"));
}

/// The variables with the directories are changed by other tests too, hence this runs in a process
/// of its own.
#[test]
fn credentials_are_found_in_both_directories() {
    const MARKER: &str = "SD_BASIC_TEST_CONDITION_CREDENTIAL";
    if std::env::var_os(MARKER).is_some() {
        for (name, expected) in [
            ("stillmissing", false),
            ("..", false),
            ("existing", true),
            ("existing-encrypted", true),
        ] {
            assert_eq!(test(T::Credential, name), Ok(expected), "{name}");
        }
        return;
    }
    let (plain, encrypted) = (mkdtemp_malloc(None).unwrap(), mkdtemp_malloc(None).unwrap());
    std::fs::write(format!("{plain}/existing"), "").unwrap();
    std::fs::write(format!("{encrypted}/existing-encrypted"), "").unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "condition::tests::credentials_are_found_in_both_directories",
        ])
        .env(MARKER, "1")
        .env("CREDENTIALS_DIRECTORY", &plain)
        .env("ENCRYPTED_CREDENTIALS_DIRECTORY", &encrypted)
        .output()
        .unwrap();
    std::fs::remove_dir_all(plain).unwrap();
    std::fs::remove_dir_all(encrypted).unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn pressure_is_compared_to_a_limit() {
    if is_pressure_supported() == Ok(false) {
        return;
    }
    for (t, parameter, _, expected) in PRESSURE {
        let r = test(*t, parameter);
        match expected {
            Err(_) => assert!(r.is_err(), "{t}={parameter:?}"),
            Ok(b) => assert_eq!(r, Ok(*b), "{t}={parameter:?}"),
        }
    }
    for (t, parameter) in [
        (T::MemoryPressure, "100%"),
        (T::MemoryPressure, "0%"),
        (T::MemoryPressure, "0.0%"),
        (T::CpuPressure, "100%"),
        (T::CpuPressure, "0%"),
        (T::CpuPressure, "0.01%"),
        (T::CpuPressure, "0.0%/10sec"),
        (T::CpuPressure, "100.0% / 1min"),
        (T::IoPressure, "50.0% / 1min"),
    ] {
        assert!(test(t, parameter).is_ok(), "{t}={parameter:?}");
    }
    let wanted = CGroupMask::MEMORY | CGroupMask::CPU;
    if !cg_mask_supported().is_ok_and(|mask| mask.contains(wanted)) {
        return;
    }
    assert!(test(T::MemoryPressure, " : / ").is_err());
    assert_eq!(
        test(
            T::CpuPressure,
            "hopefullythisisnotarealone.slice:100% / 10sec"
        ),
        Ok(true)
    );
}

#[test]
fn kernel_modules_are_loaded_or_not() {
    for m in ["random", "vfat", "fat", "cec", "binfmt_misc", "binfmt-misc"] {
        assert!(test(T::KernelModuleLoaded, m).is_ok(), "{m}");
    }
}

#[test]
fn lists_combine_conditions() {
    let arch = uname_architecture().as_str();
    let other = if arch == "x86-64" { "arm64" } else { "x86-64" };
    let bad = "smbios-field(malformed)";
    let list = |l: &[(T, &str, bool)]| {
        let mut l: Vec<_> = l
            .iter()
            .map(|(t, p, trigger)| Condition::new(*t, p, *trigger, false))
            .collect();
        condition_test_list(&mut l, &[], condition_type_to_string, None)
    };
    let missing = "/thiscertainlywontexist";
    assert_eq!(list(&[]), Ok(true));
    for (l, expected) in [
        (&[(T::Firmware, bad, false)][..], Err(Errno::EINVAL)),
        (
            &[(T::Firmware, bad, true), (T::Architecture, arch, true)],
            Ok(true),
        ),
        (
            &[(T::Architecture, arch, true), (T::Firmware, bad, true)],
            Ok(true),
        ),
        (&[(T::Firmware, bad, true)], Err(Errno::EINVAL)),
        (
            &[(T::Firmware, bad, true), (T::PathExists, missing, false)],
            Ok(false),
        ),
        (
            &[(T::Firmware, bad, true), (T::PathExists, "/bin/sh", false)],
            Err(Errno::EINVAL),
        ),
        (
            &[(T::PathExists, missing, false), (T::Firmware, bad, false)],
            Ok(false),
        ),
        (
            &[(T::Firmware, bad, false), (T::PathExists, missing, false)],
            Ok(false),
        ),
        (
            &[
                (T::PathExists, "/bin/sh", false),
                (T::Architecture, arch, false),
            ],
            Ok(true),
        ),
        (
            &[(T::Firmware, bad, false), (T::Architecture, arch, true)],
            Err(Errno::EINVAL),
        ),
        (
            &[(T::Firmware, bad, false), (T::Architecture, other, true)],
            Ok(false),
        ),
    ] {
        assert_eq!(list(l), expected, "{l:?}");
    }
}

#[test]
fn results_are_logged_and_remembered() {
    let mut l = [
        Condition::new(T::PathExists, "/", false, false),
        Condition::new(T::Firmware, "smbios-field(malformed)", true, true),
        Condition::new(T::PathExists, "/", false, true),
        Condition::new(T::PathExists, "/", false, false),
    ];
    let mut messages = Vec::new();
    let mut logger =
        |level: i32, e: Option<Errno>, message: &str| messages.push((level, e, message.to_owned()));
    assert_eq!(
        condition_test_list(&mut l, &[], assert_type_to_string, Some(&mut logger)),
        Ok(false)
    );
    assert_eq!(
        messages,
        [
            (LOG_DEBUG, None, "AssertPathExists=/ succeeded.".to_owned()),
            (
                LOG_WARNING,
                Some(Errno::EINVAL),
                "Couldn't determine result for AssertFirmware=|!smbios-field(malformed): Invalid argument".to_owned()
            ),
            (LOG_DEBUG, None, "AssertPathExists=!/ failed.".to_owned()),
        ]
    );
    let results = l.each_ref().map(|c| c.result);
    use ConditionResult as R;
    assert_eq!(results, [R::Succeeded, R::Error, R::Failed, R::Untested]);

    let mut out = String::new();
    condition_dump_list(&l[1..3], &mut out, "x", condition_type_to_string).unwrap();
    assert_eq!(
        out,
        "x\tConditionFirmware: |!smbios-field(malformed) error\nx\tConditionPathExists: !/ failed\n"
    );
    assert!(
        !condition_test_list_net(&mut l[..1], &[], condition_type_to_string, None),
        "not for the network"
    );
}

#[test]
fn names_round_trip() {
    for t in T::ALL {
        assert_eq!(
            condition_type_from_string(condition_type_to_string(*t)),
            Some(*t)
        );
        assert_eq!(assert_type_from_string(assert_type_to_string(*t)), Some(*t));
    }
    assert_eq!(
        condition_type_from_string("ConditionKernelVersion"),
        Some(T::Version)
    );
    assert_eq!(
        assert_type_from_string("AssertKernelVersion"),
        Some(T::Version)
    );
    assert_eq!(condition_type_from_string("AssertPathExists"), None);
}
