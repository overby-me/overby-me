//! `src/vmspawn/vmspawn-util.c`: what QEMU and its firmware can do on this machine.

use std::fs::File;
use std::os::fd::{AsRawFd, BorrowedFd};

use indexmap::IndexSet;
use nix::unistd::{AccessFlags, access};
use sd_basic::architecture::{Architecture, native_architecture};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::errno::{errno_is_device_absent, errno_is_privilege, errno_of};
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_lookup::xdg_user_config_dir;
use sd_basic::path_util::find_executable;
use sd_basic::random_util::random_u64_range;
use sd_basic::sd_path::{SdPath, sd_path_lookup_strv};
use sd_basic::siphash24::Siphash;
use sd_basic::strv::strv_uniq;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full_errno_field};
use sd_varlink::json::{
    self, DispatchField, DispatchFlags, ParseFlags, Value, VariantType, dispatch_string,
    dispatch_strv, parse_file,
};

pub const ARCHITECTURE_SUPPORTS_SMBIOS: bool = cfg!(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "arm",
    target_arch = "aarch64"
));
pub const ARCHITECTURE_SUPPORTS_VMGENID: bool = X86;
pub const ARCHITECTURE_SUPPORTS_TPM: bool = cfg!(any(
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64"
));
pub const ARCHITECTURE_SUPPORTS_SMM: bool = X86;
pub const ARCHITECTURE_SUPPORTS_HPET: bool = X86;
pub const ARCHITECTURE_SUPPORTS_CXL: bool =
    cfg!(any(target_arch = "x86_64", target_arch = "aarch64"));
pub const ARCHITECTURE_SUPPORTS_FW_CFG: bool = ARCHITECTURE_SUPPORTS_SMBIOS || RISCV || LOONGARCH64;

const X86: bool = cfg!(any(target_arch = "x86_64", target_arch = "x86"));
const RISCV: bool = cfg!(any(target_arch = "riscv32", target_arch = "riscv64"));
const LOONGARCH64: bool = cfg!(target_arch = "loongarch64");
const ARM: bool = cfg!(any(target_arch = "arm", target_arch = "aarch64"));

/// Without the NUL byte that QEMU counts as well.
pub const QEMU_FW_CFG_MAX_KEY_LEN: usize = 55;

/// `COMMAND_LINE_SIZE` of the kernel.
pub const KERNEL_CMDLINE_SIZE: usize = if LOONGARCH64 {
    4096
} else if X86 || cfg!(target_arch = "aarch64") {
    2048
} else if cfg!(target_arch = "arm") || RISCV {
    1024
} else {
    512
};

pub const QEMU_MACHINE_TYPE: &str = if X86 {
    "q35"
} else if ARM || RISCV || LOONGARCH64 || cfg!(target_arch = "m68k") {
    "virt"
} else if cfg!(target_arch = "s390x") {
    "s390-ccw-virtio"
} else if cfg!(any(target_arch = "powerpc", target_arch = "powerpc64")) {
    "pseries"
} else if cfg!(any(target_arch = "mips", target_arch = "mips64")) {
    "malta"
} else if cfg!(any(target_arch = "sparc", target_arch = "sparc64")) {
    "sun4u"
} else {
    "none"
};

/// Machines with PCIe only take new devices at bridges that are there from the start. "virt" of m68k has no PCIe.
pub const ARCHITECTURE_NEEDS_PCIE_ROOT_PORTS: bool = X86 || ARM || RISCV || LOONGARCH64;

pub const QEMU_SERIAL_CONSOLE_NAME: &str = if ARM { "ttyAMA0" } else { "ttyS0" };

/// Sets of descriptors that QEMU gets on its command line. Those that it gets later are numbered after these.
#[derive(Clone, Copy)]
pub enum QemuFdset {
    Kvm,
    EfiVars,
}

pub const QEMU_FDSET_MAX: u64 = 2;

pub fn format_qemu_fdset_path(fdset: QemuFdset) -> String {
    format!("/dev/fdset/{}", fdset as u32)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkStack {
    Tap,
    User,
    None,
}

pub fn native_arch_as_qemu() -> Result<&'static str> {
    use Architecture as A;
    Ok(match native_architecture() {
        A::Arm64 => "aarch64",
        A::Arm => "arm",
        A::Alpha => "alpha",
        A::X86_64 => "x86_64",
        A::X86 => "i386",
        A::LoongArch64 => "loongarch64",
        A::Mips64Le => "mips64el",
        A::MipsLe => "mipsel",
        A::Parisc => "hppa",
        // It runs little-endian guests, too.
        A::Ppc64Le | A::Ppc64 => "ppc64",
        A::Ppc => "ppc",
        A::RiscV32 => "riscv32",
        A::RiscV64 => "riscv64",
        A::S390x => "s390x",
        a => {
            log_debug!("Architecture {} not supported by qemu", a.as_str());
            return Err(Errno::EOPNOTSUPP);
        }
    })
}

#[derive(Debug, Default)]
pub struct OvmfConfig {
    pub path: String,
    pub format: Option<String>,
    pub vars: Option<String>,
    pub device: Option<String>,
    pub mode: Option<String>,
    pub features: Vec<String>,
}

/// Firmware that is mapped into memory has no variables. In flash it has, unless it says that it has not: without a mode
/// they are in a file of their own, and "combined" has them next to the program.
fn firmware_is_stateless(device: Option<&str>, mode: Option<&str>) -> bool {
    device == Some("memory") || (device == Some("flash") && mode == Some("stateless"))
}

impl OvmfConfig {
    pub fn has_feature(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    pub fn is_stateless(&self) -> bool {
        firmware_is_stateless(self.device.as_deref(), self.mode.as_deref())
    }

    pub fn format(&self) -> &str {
        self.format.as_deref().unwrap_or("raw")
    }
}

pub fn qemu_check_kvm_support() -> Result<bool> {
    match access("/dev/kvm", AccessFlags::F_OK) {
        Ok(()) => Ok(true),
        Err(e @ Errno::ENOENT) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "/dev/kvm not found. Not using KVM acceleration."
            );
            Ok(false)
        }
        Err(e) if errno_is_privilege(e) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Permission denied to access /dev/kvm. Not using KVM acceleration."
            );
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Opens the device, since it may be there without a driver behind it: systemd-tmpfiles creates it at boot.
pub fn qemu_check_vsock_support() -> Result<bool> {
    let e = match File::options()
        .read(true)
        .write(true)
        .open("/dev/vhost-vsock")
    {
        Ok(_) => return Ok(true),
        Err(e) => errno_of(&e),
    };
    if errno_is_device_absent(e) {
        log_full_errno_field!(
            LOG_DEBUG,
            e,
            "/dev/vhost-vsock device doesn't exist. Not adding a vsock device to the virtual machine."
        );
        return Ok(false);
    }
    if errno_is_privilege(e) {
        log_full_errno_field!(
            LOG_DEBUG,
            e,
            "Permission denied to access /dev/vhost-vsock. Not adding a vsock device to the virtual machine."
        );
        return Ok(false);
    }
    Err(e)
}

#[derive(Default)]
struct FirmwareTarget {
    architecture: Option<String>,
    machines: Vec<String>,
}

/// A description of firmware, see `docs/interop/firmware.json` of QEMU.
#[derive(Default)]
struct FirmwareData {
    interface_types: Vec<String>,
    features: Vec<String>,
    firmware: Option<String>,
    firmware_format: Option<String>,
    vars: Option<String>,
    vars_format: Option<String>,
    device: Option<String>,
    mode: Option<String>,
    targets: Vec<FirmwareTarget>,
}

impl FirmwareData {
    /// Machine types are patterns there, such as "pc-q35-*", while we tell QEMU the short name for the latest version. No
    /// pattern matches that, hence it only has to be a part of one.
    fn matches_machine(&self, arch: &str, machine: &str) -> bool {
        self.targets.iter().any(|t| {
            t.architecture.as_deref() == Some(arch)
                && t.machines.iter().any(|m| m.contains(machine))
        })
    }
}

/// For a field that is taken apart by a function that fills in more than one member.
const fn nested(
    name: &'static str,
    field_type: VariantType,
    callback: json::DispatchFn<FirmwareData>,
    flags: DispatchFlags,
) -> DispatchField<FirmwareData> {
    DispatchField {
        name,
        field_type: Some(field_type),
        callback: Some(callback),
        flags,
    }
}

const fn text(
    name: &'static str,
    callback: json::DispatchFn<FirmwareData>,
    flags: DispatchFlags,
) -> DispatchField<FirmwareData> {
    nested(name, VariantType::String, callback, flags)
}

fn firmware_executable(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    fwd: &mut FirmwareData,
) -> Result {
    static TABLE: &[DispatchField<FirmwareData>] = sd_varlink::dispatch_table! { FirmwareData;
        "filename", VariantType::String, dispatch_string, firmware, json::MANDATORY;
        "format", VariantType::String, dispatch_string, firmware_format, json::MANDATORY;
    };
    json::dispatch_nested(v, TABLE, flags, fwd)
}

fn firmware_nvram_template(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    fwd: &mut FirmwareData,
) -> Result {
    static TABLE: &[DispatchField<FirmwareData>] = sd_varlink::dispatch_table! { FirmwareData;
        "filename", VariantType::String, dispatch_string, vars, json::MANDATORY;
        "format", VariantType::String, dispatch_string, vars_format, json::MANDATORY;
    };
    json::dispatch_nested(v, TABLE, flags, fwd)
}

fn firmware_mapping(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    fwd: &mut FirmwareData,
) -> Result {
    const DEVICE: DispatchField<FirmwareData> = text(
        "device",
        |n, v, f, fwd| dispatch_string(n, v, f, &mut fwd.device),
        DispatchFlags::MANDATORY,
    );
    static TABLE_FLASH: &[DispatchField<FirmwareData>] = &[
        DEVICE,
        text(
            "mode",
            |n, v, f, fwd| dispatch_string(n, v, f, &mut fwd.mode),
            DispatchFlags::empty(),
        ),
        nested(
            "executable",
            VariantType::Object,
            firmware_executable,
            DispatchFlags::MANDATORY,
        ),
        nested(
            "nvram-template",
            VariantType::Object,
            firmware_nvram_template,
            DispatchFlags::empty(),
        ),
    ];
    static TABLE_MEMORY: &[DispatchField<FirmwareData>] = &[
        DEVICE,
        text(
            "filename",
            |n, v, f, fwd| dispatch_string(n, v, f, &mut fwd.firmware),
            DispatchFlags::MANDATORY,
        ),
    ];

    match v.get("device").and_then(Value::as_str) {
        None => {
            log_debug!("Firmware mapping lacks a device type.");
            Err(Errno::EINVAL)
        }
        Some("flash") => json::dispatch_nested(v, TABLE_FLASH, flags, fwd),
        Some("memory") => json::dispatch_nested(v, TABLE_MEMORY, flags, fwd),
        Some(device) => {
            log_debug!("Unsupported firmware mapping device type '{device}'.");
            Err(Errno::EOPNOTSUPP)
        }
    }
}

fn dispatch_targets(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    targets: &mut Vec<FirmwareTarget>,
) -> Result {
    static TABLE: &[DispatchField<FirmwareTarget>] = sd_varlink::dispatch_table! { FirmwareTarget;
        "architecture", VariantType::String, dispatch_string, architecture, json::MANDATORY;
        "machines", VariantType::Array, dispatch_strv, machines, json::MANDATORY;
    };
    for e in v.as_array().into_iter().flatten() {
        let mut t = FirmwareTarget::default();
        json::dispatch_nested(e, TABLE, flags, &mut t)?;
        targets.push(t);
    }
    Ok(())
}

/// The more specific ones come first.
fn get_firmware_search_dirs() -> Result<Vec<String>> {
    let mut l = vec![
        xdg_user_config_dir(Some("/qemu/firmware"))?,
        "/etc/qemu/firmware".to_owned(),
    ];
    l.extend(sd_path_lookup_strv(
        SdPath::SearchShared,
        Some("/qemu/firmware"),
    )?);
    // Even if $XDG_DATA_DIRS lacks it.
    l.push("/usr/share/qemu/firmware".to_owned());
    strv_uniq(&mut l);
    Ok(l)
}

pub fn list_ovmf_config() -> Result<Vec<String>> {
    let search_dirs = get_firmware_search_dirs()?;
    let flags = ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::REGULAR;
    conf_files_list_strv(Some(".json"), None, flags, &search_dirs)
        .map_err(|e| log_debug_errno!(e, "Failed to list firmware files"))
}

fn load_firmware_data(path: &str) -> Result<(FirmwareData, Value)> {
    static TABLE: &[DispatchField<FirmwareData>] = &[
        DispatchField {
            name: "description",
            field_type: Some(VariantType::String),
            callback: None,
            flags: DispatchFlags::MANDATORY,
        },
        nested(
            "interface-types",
            VariantType::Array,
            |n, v, f, fwd| dispatch_strv(n, v, f, &mut fwd.interface_types),
            DispatchFlags::MANDATORY,
        ),
        nested(
            "mapping",
            VariantType::Object,
            firmware_mapping,
            DispatchFlags::MANDATORY,
        ),
        nested(
            "targets",
            VariantType::Array,
            |n, v, f, fwd| dispatch_targets(n, v, f, &mut fwd.targets),
            DispatchFlags::MANDATORY,
        ),
        nested(
            "features",
            VariantType::Array,
            |n, v, f, fwd| dispatch_strv(n, v, f, &mut fwd.features),
            DispatchFlags::MANDATORY,
        ),
        DispatchField {
            name: "tags",
            field_type: Some(VariantType::Array),
            callback: None,
            flags: DispatchFlags::MANDATORY,
        },
    ];

    let mut f = File::open(path).map_err(|e| errno_of(&e))?;
    let json = parse_file(&mut f, Some(path), ParseFlags::MUST_BE_OBJECT)?;
    let mut fwd = FirmwareData::default();
    json::dispatch(&json, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut fwd)?;
    Ok((fwd, json))
}

pub fn list_ovmf_firmware_features() -> Result<Vec<String>> {
    let mut features = Vec::new();
    for file in list_ovmf_config()? {
        match load_firmware_data(&file) {
            Ok((fwd, _)) => features.extend(fwd.features),
            Err(e) => {
                log_debug_errno!(e, "Failed to load JSON file '{file}', skipping");
            }
        }
    }
    features.sort();
    features.dedup();
    Ok(features)
}

fn ovmf_config_make(fwd: FirmwareData) -> OvmfConfig {
    OvmfConfig {
        path: fwd.firmware.unwrap_or_default(),
        format: fwd.firmware_format,
        vars: fwd.vars,
        device: fwd.device,
        mode: fwd.mode,
        features: fwd.features,
    }
}

pub fn load_ovmf_config(path: &str) -> Result<OvmfConfig> {
    load_firmware_data(path).map(|(fwd, _)| ovmf_config_make(fwd))
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug)]
    pub struct FindOvmfConfigFlags: u32 {
        /// Firmware without variables, which QEMU loads with `-bios`, instead of flash with a template for them.
        const STATELESS = 1 << 0;
        /// `-bios` cannot load anything else.
        const REQUIRE_RAW = 1 << 1;
    }
}

/// The first firmware for UEFI on this machine that has all of `features_include` and, apart from these, none of
/// `features_exclude`, together with its description. `ENOENT` if there is none.
pub fn find_ovmf_config(
    features_include: &IndexSet<String>,
    features_exclude: &IndexSet<String>,
    flags: FindOvmfConfigFlags,
) -> Result<(OvmfConfig, Value)> {
    let native_arch_qemu = native_arch_as_qemu()?;

    for file in list_ovmf_config()? {
        let (fwd, json) = match load_firmware_data(&file) {
            Ok(r) => r,
            Err(e) => {
                log_debug_errno!(e, "Failed to load JSON file '{file}', skipping");
                continue;
            }
        };
        if !fwd.interface_types.iter().any(|t| t == "uefi") {
            log_debug!("Skipping {file}, firmware is not a UEFI firmware.");
            continue;
        }
        if flags.contains(FindOvmfConfigFlags::STATELESS) {
            if !firmware_is_stateless(fwd.device.as_deref(), fwd.mode.as_deref()) {
                log_debug!("Skipping {file}, firmware is not stateless.");
                continue;
            }
        } else if fwd.vars.is_none() {
            log_debug!("Skipping {file}, firmware does not have an NVRAM template.");
            continue;
        }
        // What is mapped into memory has no format, that is always raw.
        if flags.contains(FindOvmfConfigFlags::REQUIRE_RAW)
            && fwd.firmware_format.as_deref().is_some_and(|f| f != "raw")
        {
            log_debug!("Skipping {file}, firmware image is not in raw format.");
            continue;
        }
        if !fwd.matches_machine(native_arch_qemu, QEMU_MACHINE_TYPE) {
            log_debug!(
                "Skipping {file}, firmware doesn't support the native architecture or machine type."
            );
            continue;
        }

        let mut skip = false;
        for feature in features_include {
            if !fwd.features.contains(feature) {
                log_debug!("Skipping {file}, firmware is missing required feature '{feature}'.");
                skip = true;
            }
        }
        if skip {
            continue;
        }
        for feature in features_exclude {
            if fwd.features.contains(feature) && !features_include.contains(feature) {
                log_debug!("Skipping {file}, firmware has excluded feature '{feature}'.");
                skip = true;
            }
        }
        if skip {
            continue;
        }

        log_debug!("Selected firmware definition {file}.");
        return Ok((ovmf_config_make(fwd), json));
    }
    Err(Errno::ENOENT)
}

/// `ENOENT` if there is none, `EOPNOTSUPP` if there is none for this architecture.
pub fn find_qemu_binary() -> Result<String> {
    for s in ["qemu", "qemu-kvm", "/usr/libexec/qemu-kvm"] {
        match find_executable(s) {
            Err(Errno::ENOENT) => {}
            r => return r,
        }
    }
    find_executable(&format!("qemu-system-{}", native_arch_as_qemu()?))
}

nix::ioctl_write_ptr!(vhost_vsock_set_guest_cid, 0xAF, 0x60, u64);

fn set_guest_cid(fd: BorrowedFd<'_>, cid: u32) -> Result {
    let cid = u64::from(cid);
    // SAFETY: the kernel reads the number that the pointer refers to.
    unsafe { vhost_vsock_set_guest_cid(fd.as_raw_fd(), &raw const cid) }.map(drop)
}

/// Reserves the given CID for the guest. For `VMADDR_CID_ANY` that is one that depends on the name of the machine and on
/// what is in use, or a random one if there are too many of these.
pub fn vsock_fix_child_cid(
    vhost_device_fd: BorrowedFd<'_>,
    machine_cid: u32,
    machine: &str,
) -> Result<u32> {
    const SIP_KEY: [u8; 16] = [
        0x03, 0xad, 0xf0, 0xa4, 0x59, 0x2c, 0x77, 0x11, 0xda, 0x39, 0x0c, 0xba, 0xf5, 0x4c, 0x80,
        0x52,
    ];
    // Without the three that are special, and VMADDR_CID_ANY.
    const RANGE: u64 = u32::MAX as u64 - 4;

    if machine_cid != libc::VMADDR_CID_ANY {
        set_guest_cid(vhost_device_fd, machine_cid).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to set CID for child vsock with user provided CID {machine_cid}"
            )
        })?;
        return Ok(machine_cid);
    }

    let mut machine_hash_state = Siphash::new(&SIP_KEY);
    machine_hash_state.compress_string(machine);
    let from_name = (0..64u32).map(|i| {
        let mut state = machine_hash_state;
        state.compress(i.to_ne_bytes());
        state.finalize() % RANGE
    });
    let at_random = (0..64).map(|_| random_u64_range(RANGE));
    for offset in from_name.chain(at_random) {
        let cid = 3 + offset as u32;
        match set_guest_cid(vhost_device_fd, cid) {
            Ok(()) => return Ok(cid),
            Err(Errno::EADDRINUSE) => {}
            Err(e) => return Err(e),
        }
    }
    log_debug!("Failed to assign a CID to the guest vsock");
    Err(Errno::EADDRNOTAVAIL)
}

#[cfg(test)]
#[path = "tests/vmspawn_util.rs"]
mod tests;
