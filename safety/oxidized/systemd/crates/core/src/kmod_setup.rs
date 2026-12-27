//! `src/core/kmod-setup.c`: kernel modules that are needed before udev could load them.

use nix::unistd::{AccessFlags, access};
use sd_basic::capability_util::{CAP_SYS_MODULE, have_effective_cap};
use sd_basic::efi_api::efi_has_tpm2;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::read_one_line_file;
use sd_basic::glob_util::safe_glob;
use sd_basic::module_util::{module_load_and_warn, module_setup_context};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key};
use sd_basic::recurse_dir::{RecurseDirEvent, RecurseDirFlags, RecurseDirResult, recurse_dir_at};
use sd_basic::stat_util::dir_is_empty;
use sd_basic::strv::strv_fnmatch;
use sd_basic::virt::{Virtualization, detect_vm};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};

fn in_vm(v: Virtualization) -> bool {
    detect_vm() == Ok(v)
}

/// Whether a device below `path` has a modalias that starts with one of these. `descend` is what
/// to do below a device that has another one.
fn has_modalias(name: &str, path: &str, modaliases: &[&str], descend: RecurseDirResult) -> bool {
    // Going through the directories might be slow.
    if in_vm(Virtualization::None) {
        return false;
    }

    let mut found = false;
    let r = recurse_dir_at(
        AT_FDCWD,
        Some(path),
        0,
        Some(3),
        RecurseDirFlags::ENSURE_TYPE,
        &mut |event, item| {
            if event != RecurseDirEvent::Entry
                || item
                    .de
                    .is_none_or(|de| de.kind != libc::DT_REG || de.name() != Some("modalias"))
            {
                return Ok(RecurseDirResult::Continue);
            }
            let path = item.path.unwrap_or_default();
            match read_one_line_file(path) {
                Ok(alias) if modaliases.iter().any(|m| alias.starts_with(m)) => {
                    found = true;
                    Ok(RecurseDirResult::Stop)
                }
                Ok(_) => Ok(descend),
                Err(e) => {
                    log_debug_errno!(e, "Failed to read {path}, ignoring");
                    Ok(descend)
                }
            }
        },
    );
    if let Err(e) = r {
        log_debug_errno!(
            e,
            "Failed to determine whether host has {name} device, ignoring"
        );
    }
    found
}

fn has_virtio_pci_feature(name: &str, modaliases: &[&str]) -> bool {
    has_modalias(
        &format!("{name} PCI"),
        "/sys/devices/pci0000:00",
        modaliases,
        RecurseDirResult::LeaveDirectory,
    )
}

/// The channel devices of s390, below which virtio devices can be found.
fn has_virtio_ccw_feature(name: &str, modaliases: &[&str]) -> bool {
    cfg!(target_arch = "s390x")
        && has_modalias(
            &format!("{name} CCW"),
            "/sys/devices/css0",
            modaliases,
            RecurseDirResult::Continue,
        )
}

fn has_virtio_ccw() -> bool {
    has_virtio_ccw_feature("virtio-ccw", &["ccw:t3832"])
}

fn has_virtio_rng() -> bool {
    has_virtio_pci_feature(
        "virtio-rng",
        &["pci:v00001AF4d00001005", "pci:v00001AF4d00001044"],
    ) || has_virtio_ccw_feature("virtio-rng", &["ccw:t3832m04"])
}

fn has_virtio_pci() -> bool {
    has_virtio_pci_feature("virtio-pci", &["pci:v00001AF4d"])
}

/// Only sees devices that a virtio transport has already registered.
fn has_virtio_bus_device() -> bool {
    if in_vm(Virtualization::None) {
        return false;
    }
    match dir_is_empty("/sys/bus/virtio/devices", false) {
        Ok(empty) => !empty,
        Err(e) => {
            if e != Errno::ENOENT {
                log_debug_errno!(
                    e,
                    "Failed to determine whether host has virtio devices, ignoring"
                );
            }
            false
        }
    }
}

fn has_virtio_mmio() -> bool {
    if in_vm(Virtualization::None) {
        return false;
    }

    match proc_cmdline_get_key("virtio_mmio.device", ProcCmdlineFlags::empty()) {
        Ok(Some(_)) => return true,
        Ok(None) => {}
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to read virtio-mmio device from kernel command line, ignoring"
            );
        }
    }

    let paths = match safe_glob("/sys/bus/platform/devices/*/modalias", 0) {
        Ok(paths) => paths,
        Err(e) => {
            if e != Errno::ENOENT {
                log_debug_errno!(e, "Failed to enumerate platform devices, ignoring");
            }
            return false;
        }
    };
    paths.iter().any(|p| match read_one_line_file(p) {
        Ok(alias) => strv_fnmatch(
            &[
                "acpi*:LNRO0005:*",
                "of:N*T*Cvirtio,mmio",
                "of:N*T*Cvirtio,mmioC*",
            ],
            &alias,
        ),
        Err(e) => {
            log_debug_errno!(e, "Failed to read {p}, ignoring");
            false
        }
    })
}

fn may_have_virtio() -> bool {
    has_virtio_bus_device() || has_virtio_pci() || has_virtio_ccw() || has_virtio_mmio()
}

fn in_qemu() -> bool {
    in_vm(Virtualization::Kvm) || in_vm(Virtualization::Qemu)
}

fn in_vmware() -> bool {
    in_vm(Virtualization::Vmware)
}

fn in_hyperv() -> bool {
    in_vm(Virtualization::Microsoft)
}

fn may_have_vsock_loopback() -> bool {
    may_have_virtio() || in_vmware()
}

struct Kmod {
    module: &'static str,
    /// Exists if the module is there already.
    path: Option<&'static str>,
    warn_if_unavailable: bool,
    warn_if_module: bool,
    condition_fn: Option<fn() -> bool>,
}

const fn kmod(
    module: &'static str,
    path: Option<&'static str>,
    condition_fn: Option<fn() -> bool>,
) -> Kmod {
    Kmod {
        module,
        path,
        warn_if_unavailable: false,
        warn_if_module: false,
        condition_fn,
    }
}

const KMOD_TABLE: [Kmod; 15] = [
    // Loading it on use only works once udev has created the device nodes.
    Kmod {
        warn_if_unavailable: true,
        ..kmod("autofs4", Some("/sys/class/misc/autofs"), None)
    },
    // Is not loaded automatically when we configure ::1 on the loopback device.
    Kmod {
        warn_if_module: true,
        ..kmod("ipv6", Some("/sys/module/ipv6"), None)
    },
    // Real entropy might be needed very early.
    kmod("virtio_rng", None, Some(has_virtio_rng)),
    // For early logging to hvc consoles, and so that getty-generator finds all consoles.
    kmod("virtio_console", None, Some(may_have_virtio)),
    // For sd_notify() messages over vsock as early as possible.
    kmod("vmw_vsock_virtio_transport", None, Some(may_have_virtio)),
    // Provides VMADDR_CID_LOCAL, and no transport module depends on it.
    kmod(
        "vsock_loopback",
        Some("/sys/module/vsock_loopback"),
        Some(may_have_vsock_loopback),
    ),
    kmod("vmw_vsock_vmci_transport", None, Some(in_vmware)),
    kmod("hv_sock", None, Some(in_hyperv)),
    // There are no device nodes to wait for, so the tags have to be there when sysroot.mount is
    // started, see https://gitlab.com/virtio-fs/virtiofsd/-/issues/128.
    kmod(
        "virtiofs",
        Some("/sys/module/virtiofs"),
        Some(may_have_virtio),
    ),
    kmod(
        "virtio_pci",
        Some("/sys/module/virtio_pci"),
        Some(has_virtio_pci),
    ),
    kmod(
        "virtio_ccw",
        Some("/sys/module/virtio_ccw"),
        Some(has_virtio_ccw),
    ),
    kmod(
        "virtio_mmio",
        Some("/sys/module/virtio_mmio"),
        Some(has_virtio_mmio),
    ),
    // Both can have credentials, which are imported super early.
    kmod(
        "qemu_fw_cfg",
        Some("/sys/firmware/qemu_fw_cfg"),
        Some(in_qemu),
    ),
    kmod("dmi-sysfs", Some("/sys/firmware/dmi/entries"), None),
    // For ConditionSecurity=tpm2.
    kmod("tpm", Some("/sys/class/tpmrm"), Some(efi_has_tpm2)),
];

pub fn kmod_setup() -> Result {
    if have_effective_cap(CAP_SYS_MODULE) != Ok(true) {
        return Ok(());
    }

    let mut ctx = None;
    for kmod in &KMOD_TABLE {
        if kmod
            .path
            .is_some_and(|path| access(path, AccessFlags::F_OK).is_ok())
            || kmod.condition_fn.is_some_and(|condition| !condition())
        {
            continue;
        }
        if kmod.warn_if_module {
            log_debug!(
                "Your kernel apparently lacks built-in {} support. Might be a good idea to compile it in. We'll now \
                 try to work around this by loading the module...",
                kmod.module
            );
        }
        let ctx = match &ctx {
            Some(ctx) => ctx,
            None => {
                let new = module_setup_context()
                    .map_err(|e| log_error_errno!(e, "Failed to initialize kmod context"))?;
                ctx.insert(new)
            }
        };
        let _ = module_load_and_warn(ctx, kmod.module, kmod.warn_if_unavailable);
    }
    Ok(())
}
