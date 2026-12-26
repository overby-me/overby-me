//! `src/basic/virt.c`

use std::sync::atomic::{AtomicU8, Ordering};

use nix::unistd::{AccessFlags, access};

use crate::env_util::{getenv, getenv_bool};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fileio::{get_proc_field, read_full_virtual_file, read_one_line_file};
use crate::namespace_util::{NamespaceType, namespace_is_init};
use crate::parse_util::parse_pid;
use crate::process_util::getenv_for_pid;
use crate::stat_util::{inode_same, proc_mounted};
use crate::{Errno, Result};

crate::string_table! {
    pub enum Virtualization {
        None = "none",

        Kvm = "kvm",
        Amazon = "amazon",
        Qemu = "qemu",
        Bochs = "bochs",
        Xen = "xen",
        Uml = "uml",
        Vmware = "vmware",
        Oracle = "oracle",
        Microsoft = "microsoft",
        Zvm = "zvm",
        Parallels = "parallels",
        Bhyve = "bhyve",
        Qnx = "qnx",
        Acrn = "acrn",
        Powervm = "powervm",
        Apple = "apple",
        Sre = "sre",
        Google = "google",
        VmOther = "vm-other",

        SystemdNspawn = "systemd-nspawn",
        LxcLibvirt = "lxc-libvirt",
        Lxc = "lxc",
        Openvz = "openvz",
        Docker = "docker",
        Podman = "podman",
        Rkt = "rkt",
        Wsl = "wsl",
        Proot = "proot",
        Pouch = "pouch",
        ContainerOther = "container-other",
    }
}

impl Virtualization {
    /// Upstream's `VIRTUALIZATION_IS_VM()`.
    pub fn is_vm(self) -> bool {
        self >= Self::Kvm && self <= Self::VmOther
    }

    /// Upstream's `VIRTUALIZATION_IS_CONTAINER()`.
    pub fn is_container(self) -> bool {
        self >= Self::SystemdNspawn
    }
}

/// A result that is worked out once.
struct Cache(AtomicU8);

impl Cache {
    const fn new() -> Self {
        Self(AtomicU8::new(u8::MAX))
    }

    fn get(&self) -> Option<Virtualization> {
        Virtualization::ALL
            .get(usize::from(self.0.load(Ordering::Relaxed)))
            .copied()
    }

    fn set(&self, v: Virtualization) -> Virtualization {
        self.0.store(v as u8, Ordering::Relaxed);
        v
    }
}

fn exists(path: &str) -> Result<bool> {
    match access(path, AccessFlags::F_OK) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// `None` if there is no such file.
fn read_one_line(path: &str) -> Result<Option<String>> {
    match read_one_line_file(path) {
        Err(Errno::ENOENT) => Ok(None),
        r => r.map(Some),
    }
}

/// `None` if the processor does not have this leaf.
#[cfg(target_arch = "x86_64")]
#[allow(unused_unsafe)]
fn cpuid(leaf: u32) -> Option<std::arch::x86_64::CpuidResult> {
    use std::arch::x86_64::{__cpuid_count, __get_cpuid_max};
    // SAFETY: every x86-64 processor has the instruction.
    unsafe {
        let (max, _) = __get_cpuid_max(leaf & 0x8000_0000);
        (max >= leaf).then(|| __cpuid_count(leaf, 0))
    }
}

#[cfg(target_arch = "x86_64")]
fn detect_vm_cpuid() -> Virtualization {
    const VM_TABLE: [(&[u8; 12], Virtualization); 11] = [
        (b"XenVMMXenVMM", Virtualization::Xen),
        (b"KVMKVMKVM\0\0\0", Virtualization::Kvm),
        // KVM with Hyper-V enlightenments
        (b"Linux KVM Hv", Virtualization::Kvm),
        // QEMU without KVM
        (b"TCGTCGTCGTCG", Virtualization::Qemu),
        (b"VMwareVMware", Virtualization::Vmware),
        // https://docs.microsoft.com/en-us/virtualization/hyper-v-on-windows/reference/tlfs
        (b"Microsoft Hv", Virtualization::Microsoft),
        (b"bhyve bhyve ", Virtualization::Bhyve),
        (b"QNXQVMBSQG\0\0", Virtualization::Qnx),
        (b"ACRNACRNACRN", Virtualization::Acrn),
        // https://www.lockheedmartin.com/en-us/products/Hardened-Security-for-Intel-Processors.html
        (b"SRESRESRESRE", Virtualization::Sre),
        (b"Apple VZ\0\0\0\0", Virtualization::Apple),
    ];

    let Some(leaf1) = cpuid(1) else {
        return Virtualization::None;
    };
    if leaf1.ecx & 0x8000_0000 == 0 {
        crate::log_debug!("No virtualization found in CPUID");
        return Virtualization::None;
    }
    // This range is not covered by the maximum that the processor reports.
    #[allow(unused_unsafe)]
    // SAFETY: every x86-64 processor has the instruction.
    let r = unsafe { std::arch::x86_64::__cpuid(0x4000_0000) };
    let mut sig = [0u8; 12];
    for (out, reg) in sig.as_chunks_mut().0.iter_mut().zip([r.ebx, r.ecx, r.edx]) {
        *out = reg.to_le_bytes();
    }
    let text = String::from_utf8_lossy(&sig);
    let text = text.trim_end_matches('\0');
    crate::log_debug!("Virtualization found, CPUID={text}");
    if let Some((_, id)) = VM_TABLE.iter().find(|(s, _)| **s == sig) {
        return *id;
    }
    crate::log_debug!("Unknown virtualization with CPUID={text}. Add to vm_table[]?");
    Virtualization::VmOther
}

#[cfg(not(target_arch = "x86_64"))]
fn detect_vm_cpuid() -> Virtualization {
    crate::log_debug!("No virtualization found in CPUID");
    Virtualization::None
}

#[cfg(any(
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "powerpc64",
    target_arch = "riscv64"
))]
fn detect_vm_device_tree() -> Result<Virtualization> {
    if let Some(hvtype) = read_one_line("/proc/device-tree/hypervisor/compatible")? {
        crate::log_debug!(
            "Virtualization {hvtype} found in /proc/device-tree/hypervisor/compatible"
        );
        // Properties end with a NUL byte.
        return Ok(match hvtype.trim_end_matches('\0') {
            "linux,kvm" => Virtualization::Kvm,
            t if t.contains("xen") => Virtualization::Xen,
            t if t.contains("vmware") => Virtualization::Vmware,
            _ => Virtualization::VmOther,
        });
    }

    let there = |path| exists(path) == Ok(true);
    if there("/proc/device-tree/ibm,partition-name")
        && there("/proc/device-tree/hmc-managed?")
        && !there("/proc/device-tree/chosen/qemu,graphic-width")
    {
        return Ok(Virtualization::Powervm);
    }

    let dir = match std::fs::read_dir("/proc/device-tree") {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::log_full_errno_field!(
                crate::log::LOG_DEBUG,
                e,
                "/proc/device-tree/ does not exist"
            );
            return Ok(Virtualization::None);
        }
        Err(e) => {
            return Err(crate::log_debug_errno!(
                e,
                "Opening /proc/device-tree/ failed"
            ));
        }
    };
    for de in dir {
        let de = de.map_err(|e| {
            crate::log_debug_errno!(e, "Failed to enumerate /proc/device-tree/ contents")
        })?;
        let name = de.file_name();
        let name = name.to_string_lossy();
        if name.contains("fw-cfg") {
            crate::log_debug!(
                "Virtualization QEMU: \"fw-cfg\" present in /proc/device-tree/{name}"
            );
            return Ok(Virtualization::Qemu);
        }
    }

    let compat = read_one_line("/proc/device-tree/compatible")
        .map_err(|e| crate::log_debug_errno!(e, "Failed to read /proc/device-tree/compatible"))?;
    match compat
        .as_deref()
        .map(|c| c.split('\0').next().unwrap_or_default())
    {
        Some(compat @ "qemu,pseries") => {
            crate::log_debug!("Virtualization {compat} found in /proc/device-tree/compatible");
            Ok(Virtualization::Qemu)
        }
        // https://www.kernel.org/doc/Documentation/devicetree/bindings/arm/linux%2Cdummy-virt.yaml
        Some(compat @ "linux,dummy-virt") => {
            crate::log_debug!(
                "Generic virtualization {compat} found in /proc/device-tree/compatible"
            );
            Ok(Virtualization::VmOther)
        }
        _ => {
            crate::log_debug!("No virtualization found in /proc/device-tree/*");
            Ok(Virtualization::None)
        }
    }
}

#[cfg(not(any(
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "powerpc64",
    target_arch = "riscv64"
)))]
fn detect_vm_device_tree() -> Result<Virtualization> {
    crate::log_debug!("This platform does not support /proc/device-tree");
    Ok(Virtualization::None)
}

const HAS_DMI: bool = cfg!(any(
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "riscv64"
));

fn dmi_vendor_from_string(s: &str) -> Option<Virtualization> {
    // By what the string starts with.
    const DMI_VENDOR_TABLE: [(&str, Virtualization); 18] = [
        ("KVM", Virtualization::Kvm),
        // The next two are only needed where there is no CPUID.
        ("OpenStack", Virtualization::Kvm),
        ("KubeVirt", Virtualization::Kvm),
        // Not just "Alibaba Cloud", which physical machines have too.
        ("Alibaba Cloud ECS", Virtualization::Kvm),
        ("Amazon EC2", Virtualization::Amazon),
        ("QEMU", Virtualization::Qemu),
        ("VMware", Virtualization::Vmware),
        ("VMW", Virtualization::Vmware),
        ("innotek GmbH", Virtualization::Oracle),
        ("VirtualBox", Virtualization::Oracle),
        ("Oracle Corporation", Virtualization::Oracle),
        ("Xen", Virtualization::Xen),
        ("Bochs", Virtualization::Bochs),
        ("Parallels", Virtualization::Parallels),
        ("BHYVE", Virtualization::Bhyve),
        ("Hyper-V", Virtualization::Microsoft),
        ("Apple Virtualization", Virtualization::Apple),
        ("Google Compute Engine", Virtualization::Google),
    ];
    DMI_VENDOR_TABLE
        .iter()
        .find(|(vendor, _)| s.starts_with(vendor))
        .map(|(_, id)| *id)
}

fn detect_vm_dmi_vendor() -> Result<Virtualization> {
    const DMI_VENDORS: [&str; 5] = [
        // Before sys_vendor, to tell KVM from QEMU.
        "/sys/class/dmi/id/product_name",
        "/sys/class/dmi/id/sys_vendor",
        "/sys/class/dmi/id/board_vendor",
        "/sys/class/dmi/id/bios_vendor",
        // For Hyper-V.
        "/sys/class/dmi/id/product_version",
    ];
    for vendor in DMI_VENDORS {
        let Some(s) = read_one_line(vendor)? else {
            continue;
        };
        if let Some(id) = dmi_vendor_from_string(&s) {
            crate::log_debug!("Virtualization {s} found in DMI ({vendor})");
            return Ok(id);
        }
    }
    crate::log_debug!("No virtualization found in DMI vendor table.");
    Ok(Virtualization::None)
}

/// The bit of the BIOS Characteristics Extension Byte 2 that marks a virtual machine (section
/// 2.1.2.2 of the SMBIOS specification). Not every virtual machine sets it. `None` if unknown.
fn detect_vm_smbios() -> Option<bool> {
    const PATH: &str = "/sys/firmware/dmi/entries/0-0/raw";
    let s = read_full_virtual_file(PATH)
        .map_err(|e| {
            crate::log_debug_errno!(
                e,
                "Unable to read {PATH}, using the virtualization information found in DMI vendor table, ignoring"
            )
        })
        .ok()?;
    // Byte 1 is the size of the table.
    if s.len() < 20 || s[1] < 20 {
        crate::log_debug!(
            "Only read {} bytes from {PATH} (expected 20). \
             Using the virtualization information found in DMI vendor table.",
            s.len()
        );
        return None;
    }
    let set = s[19] & 1 << 4 != 0;
    crate::log_debug!(
        "DMI BIOS Extension table {} virtualization.",
        if set {
            "indicates"
        } else {
            "does not indicate"
        }
    );
    Some(set)
}

fn detect_vm_dmi() -> Result<Virtualization> {
    if !HAS_DMI {
        return Ok(Virtualization::None);
    }
    let r = detect_vm_dmi_vendor()?;
    match r {
        // The bare-metal instances have the same vendor.
        Virtualization::Amazon => Ok(match detect_vm_smbios() {
            Some(true) => Virtualization::Amazon,
            Some(false) => Virtualization::None,
            // Only root may read that, but everybody may read the product name. When in doubt
            // assume the more common case.
            None => match read_full_virtual_file("/sys/class/dmi/id/product_name") {
                Err(e) => {
                    crate::log_debug_errno!(
                        e,
                        "Can't read /sys/class/dmi/id/product_name, assuming virtualized"
                    );
                    Virtualization::Amazon
                }
                Ok(s) => {
                    let s = String::from_utf8_lossy(&s);
                    let line = s.split(['\n', '\r']).next().unwrap_or_default();
                    match line.split_once(".metal") {
                        Some((_, e)) if e.is_empty() || e.starts_with('-') => {
                            crate::log_debug!(
                                "DMI product name has '.metal', assuming no virtualization"
                            );
                            Virtualization::None
                        }
                        _ => Virtualization::Amazon,
                    }
                }
            },
        }),
        Virtualization::None if detect_vm_smbios() == Some(true) => Ok(Virtualization::VmOther),
        _ => Ok(r),
    }
}

/// Whether we are the hardware domain, that is not in a virtual machine.
fn detect_vm_xen_dom0() -> Result<bool> {
    const PATH_FEATURES: &str = "/sys/hypervisor/properties/features";
    const XENFEAT_DOM0: u32 = 11;

    if let Some(domcap) = read_one_line(PATH_FEATURES)? {
        if let Ok(features) = u64::from_str_radix(domcap.trim(), 16) {
            let r = features >> XENFEAT_DOM0 & 1 != 0;
            crate::log_debug!(
                "Virtualization XEN, found {PATH_FEATURES} with value {features:08x}, \
                 XENFEAT_dom0 (indicating the 'hardware domain') is{} set.",
                if r { "" } else { " not" }
            );
            return Ok(r);
        }
        crate::log_debug!(
            "Virtualization XEN, found {PATH_FEATURES}, unhandled content '{domcap}'"
        );
    }

    let Some(domcap) = read_one_line("/proc/xen/capabilities")? else {
        crate::log_debug!("Virtualization XEN because /proc/xen/capabilities does not exist");
        return Ok(false);
    };
    let mut p = Some(domcap.as_str());
    while let Some(cap) = extract_first_word(&mut p, Some(","), ExtractFlags::empty())? {
        if cap == "control_d" {
            crate::log_debug!("Virtualization XEN Dom0 ignored (/proc/xen/capabilities)");
            return Ok(true);
        }
    }
    crate::log_debug!("Virtualization XEN DomU found (/proc/xen/capabilities)");
    Ok(false)
}

fn detect_vm_xen() -> bool {
    let found = access("/proc/xen", AccessFlags::F_OK).is_ok();
    if found {
        crate::log_debug!("Virtualization XEN found (/proc/xen exists)");
    } else {
        crate::log_debug!("Virtualization XEN not found, /proc/xen does not exist");
    }
    found
}

fn detect_vm_hypervisor() -> Result<Virtualization> {
    let Some(hvtype) = read_one_line("/sys/hypervisor/type")? else {
        return Ok(Virtualization::None);
    };
    crate::log_debug!("Virtualization {hvtype} found in /sys/hypervisor/type");
    Ok(if hvtype == "xen" {
        Virtualization::Xen
    } else {
        Virtualization::VmOther
    })
}

/// User-Mode Linux
fn detect_vm_uml() -> Result<bool> {
    let cpuinfo = match std::fs::read("/proc/cpuinfo") {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::log_debug!("/proc/cpuinfo not found, assuming no UML virtualization.");
            return Ok(false);
        }
        Err(e) => return Err(crate::errno::errno_of(&e)),
    };
    let vendor = cpuinfo
        .split(|b| *b == b'\n')
        .find_map(|l| l.strip_prefix(b"vendor_id\t: "));
    let found = vendor.is_some_and(|v| v.starts_with(b"User Mode Linux"));
    if found {
        crate::log_debug!("UML virtualization found in /proc/cpuinfo");
    } else {
        crate::log_debug!("UML virtualization not found in /proc/cpuinfo.");
    }
    Ok(found)
}

fn detect_vm_zvm() -> Result<Virtualization> {
    if !cfg!(target_arch = "s390x") {
        crate::log_debug!("This platform does not support /proc/sysinfo");
        return Ok(Virtualization::None);
    }
    let t = match get_proc_field("/proc/sysinfo", "VM00 Control Program") {
        Err(Errno::ENOENT | Errno::ENODATA) => return Ok(Virtualization::None),
        r => r?,
    };
    crate::log_debug!("Virtualization {t} found in /proc/sysinfo");
    Ok(if t == "z/VM" {
        Virtualization::Zvm
    } else {
        Virtualization::Kvm
    })
}

/// The virtual machine we are in, or `None`.
pub fn detect_vm() -> Result<Virtualization> {
    static CACHE: Cache = Cache::new();
    if let Some(v) = CACHE.get() {
        return Ok(v);
    }
    let finish = |v| {
        crate::log_debug!("Found VM virtualization {v}");
        Ok(CACHE.set(v))
    };

    // First the ones that DMI identifies even though they use KVM, and Xen, which may claim to be
    // Hyper-V. Its PV mode does not change CPUID when nested in another hypervisor. UML is a
    // process that runs inside of any other.
    let dmi = detect_vm_dmi();
    match dmi {
        Ok(
            v @ (Virtualization::Oracle
            | Virtualization::Xen
            | Virtualization::Amazon
            | Virtualization::Parallels),
        ) => return finish(v),
        // Physical machines have the same vendor, which only CPUID can tell apart.
        Ok(v @ Virtualization::Google) if !cfg!(target_arch = "x86_64") => return finish(v),
        _ => {}
    }

    if detect_vm_uml()? {
        return finish(Virtualization::Uml);
    }

    let mut xen_dom0 = false;
    if detect_vm_xen() {
        xen_dom0 = detect_vm_xen_dom0()?;
        // Dom0 itself may be nested in something that CPUID tells.
        if !xen_dom0 {
            return finish(Virtualization::Xen);
        }
    }

    // CPUID says KVM no matter which program uses that, and whatever DMI pretends.
    let (mut other, mut hyperv) = (false, false);
    let v = detect_vm_cpuid();
    match v {
        // Possibly QEMU with enlightenments, so first see what else there is.
        Virtualization::Microsoft => hyperv = true,
        Virtualization::VmOther => other = true,
        Virtualization::Kvm if dmi == Ok(Virtualization::Google) => {
            return Ok(Virtualization::Google);
        }
        Virtualization::None => {}
        _ => return finish(v),
    }

    let fallback = |v: Virtualization, other: bool| match v {
        Virtualization::None if hyperv => Virtualization::Microsoft,
        Virtualization::None if other => Virtualization::VmOther,
        _ => v,
    };
    if xen_dom0 {
        return finish(fallback(v, other));
    }

    match dmi? {
        Virtualization::VmOther => other = true,
        // Google without KVM is a physical machine.
        Virtualization::None | Virtualization::Google => {}
        v => return finish(v),
    }
    for detect in [detect_vm_hypervisor, detect_vm_device_tree] {
        match detect()? {
            Virtualization::VmOther => other = true,
            Virtualization::None => {}
            v => return finish(v),
        }
    }
    finish(fallback(detect_vm_zvm()?, other))
}

fn running_in_pidns() -> Result<bool> {
    namespace_is_init(NamespaceType::Pid)
        .map(|b| !b)
        .map_err(|e| {
            crate::log_debug_errno!(e, "Failed to test if in root PID namespace, ignoring")
        })
}

fn detect_container_files() -> Virtualization {
    const CONTAINER_FILE_TABLE: [(&str, Virtualization); 2] = [
        // https://github.com/containers/podman/issues/6192
        ("/run/.containerenv", Virtualization::Podman),
        // Last, since images may contain it by accident.
        ("/.dockerenv", Virtualization::Docker),
    ];
    for (path, id) in CONTAINER_FILE_TABLE {
        match exists(path) {
            Ok(true) => return id,
            Ok(false) => {}
            Err(e) => {
                crate::log_debug_errno!(e, "Checking if {path} exists failed, ignoring");
            }
        }
    }
    Virtualization::None
}

fn container_from_name(e: &str) -> Virtualization {
    // Some images set container=oci, which is not a manager but a standard.
    if e == "oci" {
        return match detect_container_files() {
            Virtualization::None => Virtualization::ContainerOther,
            v => v,
        };
    }
    Virtualization::from_string(e)
        .filter(|v| v.is_container() && *v != Virtualization::Openvz)
        .unwrap_or(Virtualization::ContainerOther)
}

/// The container manager's name if any of the usual places holds one, empty if one of them says
/// that this is no container.
fn container_name() -> Result<Option<String>> {
    let read = |path: &str| {
        read_one_line(path)
            .map(|m| m.filter(|m| !m.is_empty()))
            .map_err(|e| crate::log_debug_errno!(e, "Failed to read {path}"))
    };
    // This one needs no privileges.
    if let Some(m) = read("/run/host/container-manager")? {
        return Ok(Some(m));
    }
    // If we are PID 1 then our own environment is authoritative.
    if std::process::id() == 1 {
        return Ok(getenv("container"));
    }
    if let Some(m) = read("/run/systemd/container")? {
        return Ok(Some(m));
    }
    // PID 1 may be something else than systemd. Without CAP_SYS_PTRACE this fails.
    match getenv_for_pid(1, "container") {
        // Only in our own environment an empty value means that there is no container.
        Ok(m) => Ok(m.map(|m| if m.is_empty() { "other".to_owned() } else { m })),
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to read $container of PID 1, ignoring");
            Ok(None)
        }
    }
}

fn is_openvz() -> bool {
    // /proc/bc only exists outside of the container.
    match exists("/proc/vz") {
        Ok(false) => false,
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to check if /proc/vz exists, ignoring");
            false
        }
        Ok(true) => match exists("/proc/bc") {
            Ok(b) => !b,
            Err(e) => {
                crate::log_debug_errno!(e, "Failed to check if /proc/bc exists, ignoring");
                false
            }
        },
    }
}

fn is_wsl() -> bool {
    // https://github.com/Microsoft/WSL/issues/423#issuecomment-221627364
    match read_one_line_file("/proc/sys/kernel/osrelease") {
        Ok(o) => o.contains("Microsoft") || o.contains("WSL"),
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to read /proc/sys/kernel/osrelease, ignoring");
            false
        }
    }
}

/// proot has no PID namespace, so it is simply our tracer.
fn is_proot() -> bool {
    let p = match get_proc_field("/proc/self/status", "TracerPid") {
        Ok(p) => p,
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to read our own trace PID, ignoring");
            return false;
        }
    };
    if p == "0" {
        return false;
    }
    let pid = match parse_pid(&p) {
        Ok(pid) => pid,
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to parse our own tracer PID, ignoring");
            return false;
        }
    };
    let pf = format!("/proc/{pid}/comm");
    match read_one_line_file(&pf) {
        Ok(comm) => comm.starts_with("proot"),
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to read {pf}, ignoring");
            false
        }
    }
}

/// The container we are in, or `None`.
pub fn detect_container() -> Result<Virtualization> {
    static CACHE: Cache = Cache::new();
    if let Some(v) = CACHE.get() {
        return Ok(v);
    }

    let v = if is_openvz() {
        Virtualization::Openvz
    } else if is_wsl() {
        Virtualization::Wsl
    } else if is_proot() {
        Virtualization::Proot
    } else {
        match container_name()?.as_deref() {
            Some("") => Virtualization::None,
            Some(name) => container_from_name(name),
            None => match detect_container_files() {
                Virtualization::None if running_in_pidns() == Ok(true) => {
                    crate::log_debug!(
                        "Running in a pid namespace, assuming unknown container manager."
                    );
                    Virtualization::ContainerOther
                }
                v => v,
            },
        }
    };
    crate::log_debug!("Found container virtualization {v}.");
    Ok(CACHE.set(v))
}

/// What upstream writes as `detect_container() > 0`.
pub fn in_container() -> bool {
    detect_container().is_ok_and(Virtualization::is_container)
}

/// The container, or else the virtual machine.
pub fn detect_virtualization() -> Result<Virtualization> {
    match detect_container()? {
        Virtualization::None => detect_vm(),
        v => Ok(v),
    }
}

pub fn running_in_userns() -> Result<bool> {
    namespace_is_init(NamespaceType::User)
        .map(|b| !b)
        .map_err(|e| {
            crate::log_debug_errno!(e, "Failed to test if in root user namespace, ignoring")
        })
}

/// Without /proc this can only be guessed: PID 1 has not mounted it yet, anybody else must be in
/// a chroot. `ENOSYS` if /proc is not what it seems to be.
pub fn running_in_chroot() -> Result<bool> {
    match getenv_bool("SYSTEMD_IN_CHROOT") {
        Ok(b) => return Ok(b),
        Err(Errno::ENXIO) => {}
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to parse $SYSTEMD_IN_CHROOT, ignoring");
        }
    }
    // Deprecated.
    if getenv_bool("SYSTEMD_IGNORE_CHROOT") == Ok(true) {
        return Ok(false);
    }

    let e = match inode_same("/proc/1/root", "/", 0) {
        Ok(same) => return Ok(!same),
        Err(e) => e,
    };
    if e == Errno::ENOENT {
        match proc_mounted() {
            Ok(false) if std::process::id() == 1 => return Ok(false),
            Ok(false) => {
                crate::log_debug!("/proc/ is not mounted, assuming we're in a chroot.");
                return Ok(true);
            }
            Ok(true) => return Err(Errno::ENOSYS),
            Err(e) => {
                return Err(crate::log_debug_errno!(
                    e,
                    "Failed to check if /proc/1/root and / are the same inode"
                ));
            }
        }
    }
    Err(crate::log_debug_errno!(
        e,
        "Failed to check if /proc/1/root and / are the same inode"
    ))
}

/// Whether the processor has a feature, named like in /proc/cpuinfo.
#[cfg(target_arch = "x86_64")]
pub fn has_cpu_with_flag(flag: &str) -> bool {
    const LEAF1_EDX: &[(u32, &str)] = &[
        (0, "fpu"),
        (1, "vme"),
        (2, "de"),
        (3, "pse"),
        (4, "tsc"),
        (5, "msr"),
        (6, "pae"),
        (7, "mce"),
        (8, "cx8"),
        (9, "apic"),
        (11, "sep"),
        (12, "mtrr"),
        (13, "pge"),
        (14, "mca"),
        (15, "cmov"),
        (16, "pat"),
        (17, "pse36"),
        (19, "clflush"),
        (23, "mmx"),
        (24, "fxsr"),
        (25, "sse"),
        (26, "sse2"),
        (28, "ht"),
    ];
    const LEAF1_ECX: &[(u32, &str)] = &[
        (0, "pni"),
        (1, "pclmul"),
        (3, "monitor"),
        (9, "ssse3"),
        (12, "fma3"),
        (13, "cx16"),
        (19, "sse4_1"),
        (20, "sse4_2"),
        (22, "movbe"),
        (23, "popcnt"),
        (25, "aes"),
        (26, "xsave"),
        (27, "osxsave"),
        (28, "avx"),
        (29, "f16c"),
        (30, "rdrand"),
    ];
    const LEAF7_EBX: &[(u32, &str)] = &[
        (3, "bmi1"),
        (5, "avx2"),
        (8, "bmi2"),
        (18, "rdseed"),
        (19, "adx"),
        (29, "sha_ni"),
    ];
    const LEAF81_EDX: &[(u32, &str)] = &[(11, "syscall"), (27, "rdtscp"), (29, "lm")];
    const LEAF81_ECX: &[(u32, &str)] = &[(0, "lahf_lm"), (5, "abm")];
    const LEAF87_EDX: &[(u32, &str)] = &[(8, "constant_tsc")];

    let has = |leaf: u32, tables: [&[(u32, &str)]; 3]| {
        cpuid(leaf).is_some_and(|r| {
            [r.ebx, r.ecx, r.edx]
                .iter()
                .zip(tables)
                .any(|(reg, table)| {
                    table
                        .iter()
                        .any(|(bit, name)| reg >> bit & 1 != 0 && *name == flag)
                })
        })
    };
    has(1, [&[], LEAF1_ECX, LEAF1_EDX])
        || has(7, [LEAF7_EBX, &[], &[]])
        || has(0x8000_0001, [&[], LEAF81_ECX, LEAF81_EDX])
        || has(0x8000_0007, [&[], &[], LEAF87_EDX])
}

/// Whether the processor has a feature, named like in /proc/cpuinfo.
#[cfg(target_arch = "aarch64")]
pub fn has_cpu_with_flag(flag: &str) -> bool {
    // Indexed by the bit of the respective value in the auxiliary vector.
    const HWCAP: &[&str] = &[
        "fp",
        "asimd",
        "evtstrm",
        "aes",
        "pmull",
        "sha1",
        "sha2",
        "crc32",
        "atomics",
        "fphp",
        "asimdhp",
        "cpuid",
        "asimdrdm",
        "jscvt",
        "fcma",
        "lrcpc",
        "dcpop",
        "sha3",
        "sm3",
        "sm4",
        "asimddp",
        "sha512",
        "sve",
        "asimdfhm",
        "dit",
        "uscat",
        "ilrcpc",
        "flagm",
        "ssbs",
        "sb",
        "paca",
        "pacg",
        "gcs",
        "cmpbr",
        "fprcvt",
        "f8mm8",
        "f8mm4",
        "svef16mm",
        "sveeltperm",
        "sveaes2",
        "svebfscale",
        "sve2p2",
        "sme2p2",
        "smesbitperm",
        "smeaes",
        "smesfexpa",
        "smestmop",
        "smesmop4",
    ];
    const HWCAP2: &[&str] = &[
        "dcpodp",
        "sve2",
        "sveaes",
        "svepmull",
        "svebitperm",
        "svesha3",
        "svesm4",
        "flagm2",
        "frint",
        "svei8mm",
        "svef32mm",
        "svef64mm",
        "svebf16",
        "i8mm",
        "bf16",
        "dgh",
        "rng",
        "bti",
        "mte",
        "ecv",
        "afp",
        "rpres",
        "mte3",
        "sme",
        "smei16i64",
        "smef64f64",
        "smei8i32",
        "smef16f32",
        "smeb16f32",
        "smef32f32",
        "smefa64",
        "wfxt",
        "ebf16",
        "sveebf16",
        "cssc",
        "rprfm",
        "sve2p1",
        "sme2",
        "sme2p1",
        "smei16i32",
        "smebi32i32",
        "smeb16b16",
        "smef16f16",
        "mops",
        "hbc",
        "sveb16b16",
        "lrcpc3",
        "lse128",
        "fpmr",
        "lut",
        "faminmax",
        "f8cvt",
        "f8fma",
        "f8dp4",
        "f8dp2",
        "f8e4m3",
        "f8e5m2",
        "smelutv2",
        "smef8f16",
        "smef8f32",
        "smesf8fma",
        "smesf8dp4",
        "smesf8dp2",
        "poe",
    ];
    const HWCAP3: &[&str] = &[
        "mtefar",
        "mtestoreonly",
        "lsfe",
        "ls64",
        "sveb16mm",
        "sve2p3",
        "smelut6",
        "sme2p3",
        "f16mm",
        "f16f32dot",
        "f16f32mm",
        "svelut6",
    ];
    const AT_HWCAP3: libc::c_ulong = 29;

    [
        (libc::AT_HWCAP, HWCAP),
        (libc::AT_HWCAP2, HWCAP2),
        (AT_HWCAP3, HWCAP3),
    ]
    .iter()
    .any(|(entry, names)| {
        // SAFETY: returns 0 for an entry that does not exist.
        let val = unsafe { libc::getauxval(*entry) };
        names
            .iter()
            .position(|n| *n == flag)
            .is_some_and(|bit| val >> bit & 1 != 0)
    })
}

/// Not supported here.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn has_cpu_with_flag(_flag: &str) -> bool {
    false
}

#[cfg(test)]
#[path = "tests/virt.rs"]
mod tests;
