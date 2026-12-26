use super::*;

#[test]
fn kinds() {
    use Virtualization as V;
    assert_eq!(V::ALL.iter().filter(|v| v.is_vm()).count(), 19);
    assert_eq!(V::ALL.iter().filter(|v| v.is_container()).count(), 11);
    assert!(!V::None.is_vm() && !V::None.is_container());
    assert_eq!(V::from_string("systemd-nspawn"), Some(V::SystemdNspawn));
}

#[test]
fn dmi_vendors() {
    assert_eq!(dmi_vendor_from_string("QEMU"), Some(Virtualization::Qemu));
    assert_eq!(
        dmi_vendor_from_string("VMware7,1"),
        Some(Virtualization::Vmware)
    );
    assert_eq!(dmi_vendor_from_string("Alibaba Cloud"), None);
    assert_eq!(
        dmi_vendor_from_string("Alibaba Cloud ECS"),
        Some(Virtualization::Kvm)
    );
    assert_eq!(dmi_vendor_from_string("Some QEMU"), None);
}

#[test]
fn container_names() {
    assert_eq!(
        container_from_name("lxc-libvirt"),
        Virtualization::LxcLibvirt
    );
    for name in ["kvm", "none", "openvz", "container-other", "whatever"] {
        assert_eq!(
            container_from_name(name),
            Virtualization::ContainerOther,
            "{name}"
        );
    }
}

#[test]
fn this_system() {
    assert!(!detect_vm().unwrap().is_container());
    assert!(!detect_container().unwrap().is_vm());
    assert_eq!(detect_vm(), detect_vm());
    if detect_container() == Ok(Virtualization::None) {
        assert_eq!(detect_virtualization(), detect_vm());
    }
    running_in_userns().unwrap();
}

#[test]
#[cfg(target_arch = "x86_64")]
fn processor() {
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap();
    let flags = cpuinfo
        .lines()
        .find_map(|l| l.strip_prefix("flags\t\t: "))
        .unwrap();
    // The names /proc/cpuinfo has for the others are different.
    for flag in [
        "fpu", "sse2", "cx16", "sse4_2", "aes", "avx", "avx2", "bmi2", "sha_ni", "syscall", "lm",
        "abm",
    ] {
        assert_eq!(
            has_cpu_with_flag(flag),
            flags.split(' ').any(|f| f == flag),
            "{flag}"
        );
    }
    assert!(!has_cpu_with_flag("no-such-flag"));
}
