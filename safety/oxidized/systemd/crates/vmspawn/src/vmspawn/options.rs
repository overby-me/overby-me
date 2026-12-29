//! The command line: `parse_environment()` and `parse_argv()` of vmspawn.c.

use std::ffi::OsString;
use std::io::Write;

use indexmap::IndexSet;
use nix::sys::stat::stat;
use nix::unistd::getuid;
use sd_basic::env_util::getenv;
use sd_basic::ether_addr_util::{ETHER_ADDR_NULL, EtherAddr, parse_ether_addr};
use sd_basic::extract_word::{ExtractFlags, extract_many_words};
use sd_basic::fork_notify::JournalRemoteLimits;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::id128::{Id128, id128_from_string_nonzero};
use sd_basic::log::LOG_ERR;
use sd_basic::machine_credential::{
    MachineCredentialContext, machine_credential_load, machine_credential_set,
};
use sd_basic::namespace_util::parse_userns_uid_range;
use sd_basic::parse_util::{
    UserShell, parse_boolean, parse_size, parse_user_shell, safe_atou, safe_atou64,
};
use sd_basic::path_util::{path_is_absolute, path_is_valid};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::socket_address::{vsock_cid_is_regular, vsock_parse_cid};
use sd_basic::stat_util::stat_verify_directory;
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::strv::{strv_split, strv_uniq};
use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle_with_suffix};
use sd_basic::user_util::{UID_INVALID, ValidUserFlags, valid_user_group_name};
use sd_basic::{Errno, Result, log_error_errno, log_full_errno_field};
use sd_boot_shared::kernel_image::KernelImageType;
use sd_machine_shared::machine_util::{
    BindVolume, DiskType, ImageFormat, bind_volume_parse, parse_disk_spec,
};
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, NO_ASK_PASSWORD, NO_PAGER, Opt, OptionParser, VERSION, option,
    option_group, option_long,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{
    parse_background_argument, parse_boolean_argument, parse_path_argument,
    parse_tristate_argument_with_auto,
};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::json::FormatFlags;

use crate::vmspawn_bind_volume::disk_type_from_bind_volume_config;
use crate::vmspawn_mount::{RuntimeMount, runtime_mount_parse};
use crate::vmspawn_settings::{
    ConfidentialComputing, ConsoleMode, ConsoleTransport, ExtraDrive, Firmware,
};
use crate::vmspawn_util::{NetworkStack, list_ovmf_config, list_ovmf_firmware_features};

/// Where the state of the TPM and the variables of the firmware are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateMode {
    Off,
    /// Next to the image or directory, unless nothing is to be kept.
    Auto,
    Path,
}

/// The `arg_*` variables of vmspawn.c.
pub struct Args {
    pub quiet: bool,
    pub pager_flags: PagerFlags,
    pub directory: Option<String>,
    pub image: Option<String>,
    pub image_format: ImageFormat,
    pub machine: Option<String>,
    pub slice: Option<String>,
    pub property: Vec<String>,
    pub cpus: Option<String>,
    pub ram: u64,
    /// 0 if no memory can be added later.
    pub ram_max: u64,
    pub ram_slots: u32,
    pub kvm: Option<bool>,
    pub vsock: Option<bool>,
    pub vsock_cid: u32,
    pub tpm: Option<bool>,
    pub linux: Option<String>,
    pub linux_image_type: Option<KernelImageType>,
    pub initrds: Vec<String>,
    pub console_mode: ConsoleMode,
    pub console_transport: ConsoleTransport,
    pub network_stack: NetworkStack,
    pub credentials: MachineCredentialContext,
    pub uid_shift: libc::uid_t,
    pub uid_range: libc::uid_t,
    pub runtime_mounts: Vec<RuntimeMount>,
    /// A description of firmware.
    pub firmware: Option<String>,
    pub firmware_type: Option<Firmware>,
    pub firmware_describe: bool,
    pub firmware_features_include: IndexSet<String>,
    pub firmware_features_exclude: IndexSet<String>,
    pub confidential_computing: ConfidentialComputing,
    pub forward_journal: Option<String>,
    pub forward_journal_limits: JournalRemoteLimits,
    pub register: Option<bool>,
    pub keep_unit: bool,
    pub uuid: Id128,
    pub kernel_cmdline_extra: Vec<String>,
    pub extra_drives: Vec<ExtraDrive>,
    pub bind_volumes: Vec<BindVolume>,
    pub background: Option<String>,
    pub pass_ssh_key: bool,
    pub ssh_key_type: Option<String>,
    pub discard_disk: bool,
    pub image_disk_type: DiskType,
    pub network_provided_mac: EtherAddr,
    pub smbios11: Vec<String>,
    pub grow_image: u64,
    pub tpm_state_path: Option<String>,
    pub tpm_state_mode: StateMode,
    pub efi_nvram_template: Option<String>,
    pub efi_nvram_state_path: Option<String>,
    pub efi_nvram_state_mode: StateMode,
    pub ask_password: bool,
    pub notify_ready: bool,
    pub bind_user: Vec<String>,
    pub bind_user_shell: Option<String>,
    pub bind_user_shell_copy: bool,
    pub bind_user_groups: Vec<String>,
    pub ephemeral: bool,
    pub runtime_scope: RuntimeScope,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            quiet: false,
            pager_flags: PagerFlags::empty(),
            directory: None,
            image: None,
            image_format: ImageFormat::Raw,
            machine: None,
            slice: None,
            property: Vec::new(),
            cpus: None,
            ram: 2 << 30,
            ram_max: 0,
            ram_slots: 0,
            kvm: None,
            vsock: None,
            vsock_cid: libc::VMADDR_CID_ANY,
            tpm: None,
            linux: None,
            linux_image_type: None,
            initrds: Vec::new(),
            console_mode: ConsoleMode::Interactive,
            console_transport: ConsoleTransport::Virtio,
            network_stack: NetworkStack::None,
            credentials: MachineCredentialContext::default(),
            uid_shift: UID_INVALID,
            uid_range: 0x10000,
            runtime_mounts: Vec::new(),
            firmware: None,
            firmware_type: None,
            firmware_describe: false,
            firmware_features_include: IndexSet::new(),
            // Firmware that has keys already is known to cause trouble.
            firmware_features_exclude: IndexSet::from(["enrolled-keys".to_owned()]),
            confidential_computing: ConfidentialComputing::No,
            forward_journal: None,
            forward_journal_limits: JournalRemoteLimits::default(),
            register: None,
            keep_unit: false,
            uuid: Id128::NULL,
            kernel_cmdline_extra: Vec::new(),
            extra_drives: Vec::new(),
            bind_volumes: Vec::new(),
            background: None,
            pass_ssh_key: true,
            ssh_key_type: None,
            discard_disk: true,
            image_disk_type: DiskType::VirtioBlk,
            network_provided_mac: ETHER_ADDR_NULL,
            smbios11: Vec::new(),
            grow_image: 0,
            tpm_state_path: None,
            tpm_state_mode: StateMode::Auto,
            efi_nvram_template: None,
            efi_nvram_state_path: None,
            efi_nvram_state_mode: StateMode::Auto,
            ask_password: true,
            notify_ready: true,
            bind_user: Vec::new(),
            bind_user_shell: None,
            bind_user_shell_copy: false,
            bind_user_groups: Vec::new(),
            ephemeral: false,
            runtime_scope: if getuid().is_root() {
                RuntimeScope::System
            } else {
                RuntimeScope::User
            },
        }
    }
}

static OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("q", "quiet", "", "Do not show status information"),
    NO_PAGER,
    NO_ASK_PASSWORD,
    option_long("system", "", "Run in the system service manager scope"),
    option_long("user", "", "Run in the user service manager scope"),
    option_group("Image"),
    option("D", "directory", "PATH", "Root directory for the VM"),
    option(
        "x",
        "ephemeral",
        "",
        "Run VM with snapshot of the disk or directory",
    ),
    option(
        "i",
        "image",
        "FILE|DEVICE",
        "Root file system disk image or device for the VM",
    ),
    option_long(
        "image-format",
        "FORMAT",
        "Specify disk image format (raw, qcow2; default: raw)",
    ),
    option_long(
        "image-disk-type",
        "TYPE",
        "Specify disk type (virtio-blk, virtio-scsi, nvme, scsi-cd; default: virtio-blk)",
    ),
    option_long(
        "discard-disk",
        "BOOL",
        "Control processing of discard requests",
    ),
    option(
        "G",
        "grow-image",
        "BYTES",
        "Grow image file to specified size in bytes",
    ),
    option_group("Host Configuration"),
    option_long("cpus", "CPUS", "Configure number of CPUs in guest"),
    option_long("qemu-smp", "CPUS", ""),
    option_long(
        "ram",
        "BYTES[:MAXBYTES[:SLOTS]]",
        "Configure guest's RAM size (and max/slots for hotplug)",
    ),
    option_long("qemu-mem", "BYTES", ""),
    option_long("kvm", "BOOL", "Enable use of KVM"),
    option_long("qemu-kvm", "BOOL", ""),
    option_long("vsock", "BOOL", "Override autodetection of VSOCK support"),
    option_long("qemu-vsock", "BOOL", ""),
    option_long(
        "vsock-cid",
        "CID",
        "Specify the CID to use for the guest's VSOCK support",
    ),
    option_long("tpm", "BOOL", "Enable use of a virtual TPM"),
    option_long("tpm-state", "off|auto|PATH", "Where to store TPM state"),
    option_long(
        "efi-nvram-template",
        "PATH",
        "Set the path to the EFI NVRAM template file to use",
    ),
    option_long(
        "efi-nvram-state",
        "off|auto|PATH",
        "Where to store EFI Variable NVRAM state",
    ),
    option_long(
        "secure-boot",
        "BOOL|auto",
        "Enable searching for firmware supporting SecureBoot",
    ),
    option_long(
        "firmware",
        "auto|uefi|bios|none|PATH|list|describe",
        "Select firmware to use, or a firmware definition file (or list/describe available)",
    ),
    option_long(
        "firmware-features",
        "FEATURE,...|list",
        "Require/exclude specific firmware features",
    ),
    option_long(
        "coco",
        "no|sev-snp|tdx",
        "Run the guest as a confidential VM",
    ),
    option_group("Networking"),
    option("n", "network-tap", "", "Create a TAP device for networking"),
    option_long("network-user-mode", "", "Use user mode networking"),
    option_group("Execution"),
    option_long(
        "linux",
        "PATH",
        "Specify the linux kernel for direct kernel boot",
    ),
    option_long(
        "initrd",
        "PATH",
        "Specify the initrd for direct kernel boot",
    ),
    option(
        "s",
        "smbios11",
        "STRING",
        "Pass an arbitrary SMBIOS Type #11 string to the VM",
    ),
    option_long(
        "notify-ready",
        "BOOL",
        "Wait for ready notification from the VM",
    ),
    option_group("System Identity"),
    option("M", "machine", "NAME", "Set the machine name for the VM"),
    option_long("uuid", "UUID", "Set a specific machine UUID for the VM"),
    option_group("Properties"),
    option("S", "slice", "SLICE", "Place the VM in the specified slice"),
    option_long("property", "NAME=VALUE", "Set scope unit property"),
    option_long("register", "BOOLEAN", "Register VM as machine"),
    option_long(
        "keep-unit",
        "",
        "Do not register a scope for the machine, reuse the service unit vmspawn is running in",
    ),
    option_group("User Namespacing"),
    option_long(
        "private-users",
        "UIDBASE[:NUIDS]",
        "Configure the UID/GID range to map into the virtiofsd namespace",
    ),
    option_group("Mounts"),
    option_long(
        "bind",
        "SOURCE[:TARGET]",
        "Mount a file or directory from the host into the VM",
    ),
    option_long(
        "bind-ro",
        "SOURCE[:TARGET]",
        "Mount a file or directory, but read-only",
    ),
    option_long(
        "extra-drive",
        "[FORMAT:][DISKTYPE:]PATH",
        "Adds an additional disk to the VM",
    ),
    option_long(
        "bind-volume",
        "PROVIDER:VOLUME[:CONFIG][:KEY=VALUE,...]",
        "Acquire a storage volume from a StorageProvider and attach it to the VM",
    ),
    option_long(
        "bind-user",
        "NAME",
        "Bind user from host to virtual machine",
    ),
    option_long(
        "bind-user-shell",
        "BOOL|PATH",
        "Configure the shell to use for --bind-user= users",
    ),
    option_long(
        "bind-user-group",
        "GROUP",
        "Add an auxiliary group to --bind-user= users",
    ),
    option_group("Logging"),
    option_long(
        "forward-journal",
        "FILE|DIR",
        "Forward the VM's journal to the host",
    ),
    option_long(
        "forward-journal-max-use",
        "BYTES",
        "Maximum disk space for forwarded journal",
    ),
    option_long(
        "forward-journal-keep-free",
        "BYTES",
        "Minimum disk space to keep free",
    ),
    option_long(
        "forward-journal-max-file-size",
        "BYTES",
        "Maximum size of individual journal files",
    ),
    option_long(
        "forward-journal-max-files",
        "N",
        "Maximum number of journal files to keep",
    ),
    option_group("SSH"),
    option_long("pass-ssh-key", "BOOL", "Create an SSH key to access the VM"),
    option_long(
        "ssh-key-type",
        "TYPE",
        "Choose what type of SSH key to pass",
    ),
    option_group("Input/Output"),
    option_long(
        "console",
        "MODE",
        "Console mode (interactive, native, gui, read-only or headless)",
    ),
    option_long(
        "console-transport",
        "TRANSPORT",
        "Console transport (virtio or serial)",
    ),
    option_long("qemu-gui", "", ""),
    option_long("background", "COLOR", "Set ANSI color for background"),
    option_group("Credentials"),
    option_long(
        "set-credential",
        "ID:VALUE",
        "Pass a credential with literal value to the VM",
    ),
    option_long(
        "load-credential",
        "ID:PATH",
        "Load credential for the VM from file or AF_UNIX stream socket",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-vmspawn"],
        abstract_: "Spawn a command or OS in a virtual machine.",
        argspec: &["[ARGUMENTS…]"],
        man_pages: &["systemd-vmspawn(1)"],
        ..CommandDescription::EMPTY
    })],
    options: OPTIONS,
};

/// For `return log_error_errno(SYNTHETIC_ERRNO(EINVAL), ...)`.
macro_rules! invalid {
    ($($arg:tt)+) => { return Err(log_error_synthetic!(Errno::EINVAL, $($arg)+)) };
}

/// For `log_error_errno(r, ...)` without `%m`, as an argument of `map_err()`.
macro_rules! error_field {
    ($($arg:tt)+) => { |e| log_full_errno_field!(LOG_ERR, e, $($arg)+) };
}

fn print_lines(lines: &[String]) {
    let mut out = sd_basic::stdio::stdout();
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
}

fn parse_environment(args: &mut Args) -> Result {
    if let Some(e) = getenv("SYSTEMD_VMSPAWN_NETWORK_MAC") {
        args.network_provided_mac = parse_ether_addr(&e).map_err(error_field!(
            "Failed to parse provided MAC address via environment variable"
        ))?;
    }
    Ok(())
}

fn parse_ram(args: &mut Args, s: &str) -> Result {
    let failed = |e: Errno| log_error_errno!(e, "Failed to parse --ram={s}");
    let mut p = Some(s);
    let words: [Option<String>; 3] =
        extract_many_words(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
            .map_err(failed)?;
    let [Some(ram), ram_max, ram_slots] = words else {
        invalid!("Failed to parse --ram={s}");
    };
    if p.is_some_and(|p| !p.is_empty()) {
        invalid!("Unexpected trailing data in --ram={s}");
    }

    args.ram = parse_size(&ram, 1024).map_err(failed)?;
    args.ram_max = match ram_max.filter(|m| !m.is_empty()) {
        Some(m) => parse_size(&m, 1024).map_err(failed)?,
        None => 0,
    };
    args.ram_slots = match ram_slots.filter(|m| !m.is_empty()) {
        Some(m) => safe_atou(&m).map_err(failed)?,
        None => 0,
    };
    Ok(())
}

/// The argument of `--tpm-state=` and `--efi-nvram-state=`.
fn parse_state(option: &str, a: &str) -> Result<(StateMode, Option<String>)> {
    let keep = match a {
        "" => Ok(false),
        "auto" => Ok(true),
        a => parse_boolean(a),
    };
    if let Ok(keep) = keep {
        let mode = if keep {
            StateMode::Auto
        } else {
            StateMode::Off
        };
        return Ok((mode, None));
    }
    if !path_is_valid(a) {
        invalid!("Invalid path in --{option}= parameter: {a}");
    }
    if !path_is_absolute(a) && !a.starts_with("./") {
        invalid!("Path in --{option}= parameter must be absolute or start with './': {a}");
    }
    Ok((StateMode::Path, parse_path_argument(a, false)?))
}

/// Returns whether that was all.
fn parse_firmware(args: &mut Args, a: &str) -> Result<bool> {
    let (firmware, firmware_type, describe) = match (a, Firmware::from_string(a)) {
        ("" | "auto", _) => (None, None, false),
        ("list", _) => {
            let l =
                list_ovmf_config().map_err(|e| log_error_errno!(e, "Failed to list firmwares"))?;
            print_lines(&l);
            return Ok(true);
        }
        // Later, since --firmware-features= matters for it.
        ("describe", _) => (None, Some(Firmware::Uefi), true),
        (_, Some(f)) => (None, Some(f), false),
        (a, None) => {
            if !path_is_absolute(a) && !a.starts_with("./") {
                invalid!(
                    "Expected one of 'auto', 'uefi', 'bios', 'none', 'list', 'describe', or an absolute path or path \
                     starting with './', got: {a}"
                );
            }
            (parse_path_argument(a, false)?, Some(Firmware::Uefi), false)
        }
    };
    (args.firmware, args.firmware_type, args.firmware_describe) =
        (firmware, firmware_type, describe);
    Ok(false)
}

/// Returns whether that was all.
fn parse_firmware_features(args: &mut Args, a: &str) -> Result<bool> {
    if a.is_empty() {
        args.firmware_features_include.clear();
        args.firmware_features_exclude.clear();
        return Ok(false);
    }
    if a == "list" {
        let l = list_ovmf_firmware_features()
            .map_err(|e| log_error_errno!(e, "Failed to list firmware features"))?;
        print_lines(&l);
        return Ok(true);
    }
    for feature in strv_split(a, Some(",")) {
        match feature.strip_prefix('~') {
            Some(f) => args.firmware_features_exclude.insert(f.to_owned()),
            None => args.firmware_features_include.insert(feature),
        };
    }
    Ok(false)
}

fn parse_secure_boot(args: &mut Args, a: &str) -> Result {
    let b = parse_tristate_argument_with_auto("--secure-boot=", a)?;
    for features in [
        &mut args.firmware_features_include,
        &mut args.firmware_features_exclude,
    ] {
        features.shift_remove("secure-boot");
    }
    let features = match b {
        None => return Ok(()),
        Some(true) => &mut args.firmware_features_include,
        Some(false) => &mut args.firmware_features_exclude,
    };
    features.insert("secure-boot".to_owned());
    Ok(())
}

fn parse_bind_volume(args: &mut Args, a: &str) -> Result {
    let bv = bind_volume_parse(a)
        .map_err(|e| log_error_errno!(e, "Failed to parse --bind-volume= argument '{a}'"))?;
    if disk_type_from_bind_volume_config(bv.config.as_deref()).is_none() {
        let valid: Vec<&str> = DiskType::ALL.iter().map(|t| t.as_str()).collect();
        invalid!(
            "Unknown device type '{}' for --bind-volume=. Valid values: {}.",
            bv.config.as_deref().unwrap_or_default(),
            valid.join(", ")
        );
    }
    let same = |it: &BindVolume| it.provider == bv.provider && it.volume == bv.volume;
    if args.bind_volumes.iter().any(same) {
        invalid!(
            "Volume '{}:{}' specified more than once for --bind-volume=.",
            bv.provider,
            bv.volume
        );
    }
    args.bind_volumes.push(bv);
    Ok(())
}

/// Those that say something about the machine as such. Returns whether that was all.
fn parse_option(args: &mut Args, name: &str, a: &str) -> Result<bool> {
    let text = || Some(a.to_owned()).filter(|a| !a.is_empty());
    match name {
        "directory" => args.directory = parse_path_argument(a, false)?,
        "ephemeral" => args.ephemeral = true,
        "image" => args.image = parse_path_argument(a, false)?,
        "image-format" => {
            args.image_format = ImageFormat::from_string(a)
                .ok_or(Errno::EINVAL)
                .map_err(error_field!("Invalid image format: {a}"))?;
        }
        "image-disk-type" => {
            args.image_disk_type = DiskType::from_string(a)
                .ok_or(Errno::EINVAL)
                .map_err(error_field!("Invalid image disk type: {a}"))?;
        }
        "discard-disk" => {
            args.discard_disk = parse_boolean_argument("--discard-disk=", Some(a))?;
        }
        "grow-image" => {
            args.grow_image = 0;
            if !a.is_empty() {
                let size = parse_size(a, 1024)
                    .map_err(error_field!("Failed to parse --grow-image= parameter: {a}"))?;
                args.grow_image = size.checked_next_multiple_of(4096).ok_or_else(|| {
                    log_error_synthetic!(
                        Errno::ERANGE,
                        "Specified --grow-image= size too large: {a}"
                    )
                })?;
            }
        }

        "cpus" | "qemu-smp" => args.cpus = Some(a.to_owned()),
        "ram" | "qemu-mem" => parse_ram(args, a)?,
        "kvm" | "qemu-kvm" => args.kvm = parse_tristate_argument_with_auto("--kvm=", a)?,
        "vsock" | "qemu-vsock" => args.vsock = parse_tristate_argument_with_auto("--vsock=", a)?,
        "vsock-cid" => {
            args.vsock_cid = libc::VMADDR_CID_ANY;
            if !a.is_empty() {
                let cid =
                    vsock_parse_cid(a).map_err(error_field!("Failed to parse --vsock-cid: {a}"))?;
                if !vsock_cid_is_regular(cid) {
                    invalid!("Specified CID is not regular, refusing: {cid}");
                }
                args.vsock_cid = cid;
            }
        }
        "tpm" => args.tpm = parse_tristate_argument_with_auto("--tpm=", a)?,
        "tpm-state" => (args.tpm_state_mode, args.tpm_state_path) = parse_state(name, a)?,
        "efi-nvram-template" => {
            if !a.is_empty() && !path_is_absolute(a) && !a.starts_with("./") {
                invalid!("Absolute path or path starting with './' required.");
            }
            args.efi_nvram_template = parse_path_argument(a, false)?;
        }
        "efi-nvram-state" => {
            (args.efi_nvram_state_mode, args.efi_nvram_state_path) = parse_state(name, a)?;
        }
        "secure-boot" => parse_secure_boot(args, a)?,
        "firmware" => return parse_firmware(args, a),
        "firmware-features" => return parse_firmware_features(args, a),
        "coco" => {
            args.confidential_computing = ConfidentialComputing::from_string(a)
                .ok_or(Errno::EINVAL)
                .map_err(error_field!("Unknown --coco= value: {a}"))?;
        }

        "network-tap" => args.network_stack = NetworkStack::Tap,
        "network-user-mode" => args.network_stack = NetworkStack::User,

        "linux" => args.linux = parse_path_argument(a, false)?,
        "initrd" => args.initrds.extend(parse_path_argument(a, false)?),
        "smbios11" => match text() {
            Some(s) => args.smbios11.push(s),
            None => args.smbios11.clear(),
        },
        "notify-ready" => {
            args.notify_ready = parse_boolean_argument("--notify-ready=", Some(a))?;
        }

        "machine" => {
            if !a.is_empty() && !hostname_is_valid(a, ValidHostnameFlags::empty()) {
                invalid!("Invalid machine name: {a}");
            }
            args.machine = text();
        }
        "uuid" => {
            args.uuid = id128_from_string_nonzero(a).map_err(|e| match e {
                Errno::ENXIO => {
                    log_error_synthetic!(Errno::EINVAL, "Machine UUID may not be all zeroes.")
                }
                e => log_full_errno_field!(LOG_ERR, e, "Invalid UUID: {a}"),
            })?;
        }

        "slice" => {
            let mangled = unit_name_mangle_with_suffix(a, None, UnitNameMangle::WARN, ".slice")
                .map_err(|e| log_error_errno!(e, "Failed to turn '{a}' into unit name"))?;
            args.slice = Some(mangled);
        }
        "property" => args.property.push(a.to_owned()),
        "register" => args.register = parse_tristate_argument_with_auto("--register=", a)?,
        "keep-unit" => args.keep_unit = true,

        "private-users" => (args.uid_shift, args.uid_range) = parse_userns_uid_range(a)?,

        "bind" | "bind-ro" => {
            runtime_mount_parse(&mut args.runtime_mounts, a, name == "bind-ro")
                .map_err(|e| log_error_errno!(e, "Failed to parse --{name}= argument {a}"))?;
        }
        "extra-drive" => {
            let (format, disk_type, path) = parse_disk_spec(a)?;
            args.extra_drives.push(ExtraDrive {
                path: path.unwrap_or_default(),
                format: format.unwrap_or(ImageFormat::Raw),
                disk_type,
            });
        }
        "bind-volume" => parse_bind_volume(args, a)?,
        "bind-user" => {
            if !valid_user_group_name(a, ValidUserFlags::empty()) {
                invalid!("Invalid user name to bind: {a}");
            }
            args.bind_user.push(a.to_owned());
        }
        "bind-user-shell" => {
            (args.bind_user_shell, args.bind_user_shell_copy) = match parse_user_shell(a)
                .map_err(error_field!("Invalid user shell to bind: {a}"))?
            {
                UserShell::Path(shell) => (Some(shell), false),
                UserShell::Copy(copy) => (None, copy),
            };
        }
        "bind-user-group" => {
            if !valid_user_group_name(a, ValidUserFlags::empty()) {
                invalid!("Invalid bind user auxiliary group name: {a}");
            }
            args.bind_user_groups.push(a.to_owned());
        }
        #[expect(
            clippy::unreachable,
            reason = "the parser only gives names that are in OPTIONS"
        )]
        _ => unreachable!("the option {name} is not handled"),
    }
    Ok(false)
}

fn parse_journal_limit(args: &mut Args, name: &str, a: &str) -> Result {
    let limits = &mut args.forward_journal_limits;
    let limit = match name {
        "forward-journal-max-use" => &mut limits.max_use,
        "forward-journal-keep-free" => &mut limits.keep_free,
        "forward-journal-max-file-size" => &mut limits.max_file_size,
        _ => &mut limits.max_files,
    };
    let value = if name == "forward-journal-max-files" {
        safe_atou64(a)
    } else {
        parse_size(a, 1024)
    }
    .map_err(error_field!("Failed to parse --{name}= value: {a}"))?;
    // That is how upstream says that there is no limit.
    *limit = Some(value).filter(|v| *v != u64::MAX);
    Ok(())
}

fn check(args: &mut Args) -> Result {
    strv_uniq(&mut args.bind_user);
    strv_uniq(&mut args.bind_user_groups);

    if args.bind_user_shell.is_some() && args.bind_user.is_empty() {
        invalid!("Cannot use --bind-user-shell= without --bind-user=");
    }
    if !args.bind_user_groups.is_empty() && args.bind_user.is_empty() {
        invalid!("Cannot use --bind-user-group= without --bind-user=");
    }
    if args.ram_max > 0 && args.ram_max < args.ram {
        invalid!("Maximum RAM size must be greater than or equal to initial RAM size");
    }
    if args.ram_slots > 0 && args.ram_max == 0 {
        invalid!("Memory hotplug slots require a maximum RAM size");
    }
    let l = &args.forward_journal_limits;
    if [l.max_use, l.keep_free, l.max_file_size, l.max_files] != [None; 4]
        && args.forward_journal.is_none()
    {
        invalid!(
            "--forward-journal-max-use=/--forward-journal-keep-free=/--forward-journal-max-file-size=/\
             --forward-journal-max-files= require --forward-journal=."
        );
    }
    if args.ephemeral && !args.extra_drives.is_empty() {
        invalid!("Cannot use --ephemeral with --extra-drive=");
    }
    if args.uid_shift != UID_INVALID && args.directory.is_none() {
        invalid!("--private-users= is only supported in combination with --directory=.");
    }
    if let Some(directory) = args
        .directory
        .as_deref()
        .filter(|_| args.uid_shift == UID_INVALID)
    {
        let st =
            stat(directory).map_err(|e| log_error_errno!(e, "Failed to stat '{directory}'"))?;
        stat_verify_directory(&st)
            .map_err(|e| log_error_errno!(e, "'{directory}' is not a directory"))?;
        (args.uid_shift, args.uid_range) = (st.st_uid, 0x10000);
    }
    Ok(())
}

/// `None` if there is nothing left to do.
pub fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args::default();
    parse_environment(&mut args)?;

    // What is no option goes to the kernel, whose arguments never begin with a dash. So there is no reason to stop at the first
    // of them.
    let mut opts: OptionParser = CLI.option_parser(argv);
    while let Some(name) = opts.option_parse()? {
        let arg = opts.optional_arg().map(str::to_owned);
        let a = arg.as_deref().unwrap_or_default();
        match name {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "quiet" => args.quiet = true,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-ask-password" => args.ask_password = false,
            "system" => args.runtime_scope = RuntimeScope::System,
            "user" => args.runtime_scope = RuntimeScope::User,

            "smbios11" if opts.arg_os().to_str().is_none() => {
                invalid!("SMBIOS Type 11 string is not UTF-8 clean, refusing: {a}");
            }

            "forward-journal" => args.forward_journal = parse_path_argument(a, false)?,
            "forward-journal-max-use"
            | "forward-journal-keep-free"
            | "forward-journal-max-file-size"
            | "forward-journal-max-files" => parse_journal_limit(&mut args, name, a)?,

            "pass-ssh-key" => {
                args.pass_ssh_key = parse_boolean_argument("--pass-ssh-key=", Some(a))?;
            }
            "ssh-key-type" => {
                if !a.is_empty() && !string_is_safe(a, StringSafeFlags::ALLOW_GLOBS) {
                    invalid!("Invalid value for --ssh-key-type=: {a}");
                }
                args.ssh_key_type = arg.filter(|a| !a.is_empty());
            }

            "console" => {
                args.console_mode = ConsoleMode::from_string(a)
                    .ok_or(Errno::EINVAL)
                    .map_err(error_field!("Failed to parse specified console mode: {a}"))?;
            }
            "console-transport" => {
                args.console_transport = ConsoleTransport::from_string(a)
                    .ok_or(Errno::EINVAL)
                    .map_err(error_field!(
                        "Failed to parse specified console transport: {a}"
                    ))?;
            }
            "qemu-gui" => args.console_mode = ConsoleMode::Gui,
            "background" => args.background = Some(parse_background_argument(a)?),

            "set-credential" => machine_credential_set(&mut args.credentials, a)?,
            "load-credential" => machine_credential_load(&mut args.credentials, a)?,

            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            name => {
                if parse_option(&mut args, name, a)? {
                    return Ok(None);
                }
            }
        }
    }

    check(&mut args)?;
    args.kernel_cmdline_extra = opts.args();
    Ok(Some(args))
}
