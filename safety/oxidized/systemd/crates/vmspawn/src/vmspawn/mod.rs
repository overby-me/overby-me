//! `src/vmspawn/vmspawn.c`: runs an operating system in a virtual machine of QEMU.
//!
//! With its 4400 lines that file is split up here: `options` parses the command line, `helpers` has what starts or prepares
//! something else, `cmdline` parts of QEMU's command line, `events` what the event loop handles. `prepare` and `run` are the two
//! halves of `run_virtual_machine()`.

mod cmdline;
mod events;
mod helpers;
mod options;
mod prepare;
mod run;

use std::ffi::OsString;
use std::os::fd::{FromRawFd, OwnedFd};

use nix::fcntl::AT_FDCWD;
use sd_basic::ansi_color::{ansi_grey, ansi_highlight, ansi_normal};
use sd_basic::architecture::{Architecture, native_architecture};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hostname_setup::gethostname_malloc;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_cleanup, hostname_is_valid};
use sd_basic::log::{LOG_ERR, log_setup};
use sd_basic::os_util::ImageClass;
use sd_basic::path_util::{path_equal, path_extract_filename, safe_getcwd};
use sd_basic::random_util::random_u64;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds_with_names};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info, log_notice,
    log_warning,
};
use sd_boot_shared::kernel_image::{KernelImageType, inspect_kernel};
use sd_machine_shared::discover_image::{ImageType, image_find};
use sd_machine_shared::machine_util::{DiskType, ImageFormat};
use sd_shared::log_error_synthetic;
use sd_shared::pretty_print::terminal_urlify_path;
use sd_varlink::json::{FormatFlags, dump_stdout};

use self::helpers::discover_boot_entry;
use self::options::{Args, StateMode, parse_argv};
pub use self::run::VirtualMachine;
use self::run::{discover_ovmf_config, run_virtual_machine};
use crate::vmspawn_settings::{ConfidentialComputing, ConsoleMode, Firmware};

/// The image that is called like the machine.
fn find_image(args: &mut Args, machine: &str) -> Result {
    // Users may start images of the system as well, but not the other way round.
    let scope = (args.runtime_scope != RuntimeScope::User).then_some(args.runtime_scope);
    let i = image_find(scope, ImageClass::Machine, machine, None).map_err(|e| match e {
        Errno::ENOENT => log_full_errno_field!(LOG_ERR, e, "No image for machine '{machine}'."),
        e => log_error_errno!(e, "Failed to find image for machine '{machine}'"),
    })?;
    match i.image_type {
        ImageType::Raw | ImageType::Block => args.image = Some(i.path),
        ImageType::Directory | ImageType::Subvolume => args.directory = Some(i.path),
        ImageType::Mstack => {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Image '{machine}' at '{}' has unsupported type '{}'. Please use 'systemd-nspawn -M {machine}' instead.",
                i.path,
                i.image_type
            ));
        }
    }
    Ok(())
}

fn determine_names(args: &mut Args) -> Result {
    if args.directory.is_none() && args.image.is_none() {
        if let Some(machine) = args.machine.clone() {
            find_image(args, &machine)?;
        } else {
            args.directory = Some(
                safe_getcwd()
                    .map_err(|e| log_error_errno!(e, "Failed to determine current directory"))?,
            );
        }
    }
    if args.machine.is_some() {
        return Ok(());
    }

    let path = args.image.as_deref().or(args.directory.as_deref());
    let path = path.unwrap_or_default();
    let mut machine = if args
        .directory
        .as_deref()
        .is_some_and(|d| path_equal(d, "/"))
    {
        gethostname_malloc()
    } else {
        let name = path_extract_filename(path)
            .map_err(|e| log_error_errno!(e, "Failed to extract file name from '{path}'"))?;
        match name.strip_suffix(".raw") {
            Some(stem) if args.image.is_some() => stem.to_owned(),
            _ => name,
        }
    };
    // Several can run at once then.
    if args.ephemeral {
        machine += &format!("-{:016x}", random_u64());
    }
    let machine = hostname_cleanup(&machine);
    if !hostname_is_valid(&machine, ValidHostnameFlags::empty()) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Failed to determine machine name automatically, please use -M."
        ));
    }
    args.machine = Some(machine);
    Ok(())
}

fn determine_kernel(args: &mut Args) -> Result {
    if args.linux.is_none()
        && let Some(directory) = &args.directory
    {
        // They would be replaced by those that belong to the kernel we find.
        if !args.initrds.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "--initrd= cannot be used with --directory= unless --linux= is also specified."
            ));
        }
        let (linux, initrds) = discover_boot_entry(directory).map_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e,
                "Failed to locate UKI in directory type image, please specify one with --linux=."
            )
        })?;
        log_debug!("Discovered UKI image at {linux}");
        (args.linux, args.initrds) = (Some(linux), initrds);
    }

    if let Some(linux) = &args.linux {
        let kind = inspect_kernel(AT_FDCWD, linux)
            .map_err(|e| log_error_errno!(e, "Failed to determine '{linux}' kernel image type"))?
            .kind;
        args.linux_image_type = Some(kind);
        if kind == KernelImageType::Unknown {
            if args.firmware_type == Some(Firmware::Uefi) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Kernel image '{linux}' is not a PE binary, --firmware=uefi (or a firmware path) is not supported."
                ));
            }
            args.firmware_type.get_or_insert(Firmware::None);
        }
    }
    args.firmware_type.get_or_insert(Firmware::Uefi);
    Ok(())
}

fn verify_confidential_computing(args: &Args) -> Result {
    let coco = args.confidential_computing;
    if coco == ConfidentialComputing::No {
        return Ok(());
    }
    if args.efi_nvram_template.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--efi-nvram-template= cannot be used with --coco=, confidential computing firmware is stateless."
        ));
    }
    if args.efi_nvram_state_mode == StateMode::Path {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "An explicit --efi-nvram-state= path cannot be used with --coco=, confidential computing firmware is \
             stateless. Use 'off' or 'auto'."
        ));
    }
    if native_architecture() != Architecture::X86_64 {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "--coco={coco} is only supported on x86_64."
        ));
    }
    if args.kvm == Some(false) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--coco={coco} requires KVM, remove --kvm=no."
        ));
    }
    if let Some(firmware) = args.firmware_type.filter(|f| *f != Firmware::Uefi) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--coco={coco} can't be used with {firmware} firmware"
        ));
    }
    if args.tpm == Some(true) {
        log_warning!("TPM can't be trusted by the confidential computing guest");
    }
    // What a boot loader reads from the disk is not measured there.
    if coco == ConfidentialComputing::SevSnp && args.linux.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--coco=sev-snp requires --linux= so kernel, initrd and cmdline are covered by the launch measurement."
        ));
    }
    Ok(())
}

fn verify_arguments(args: &Args) -> Result {
    if !args.initrds.is_empty() && args.linux.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Option --initrd= cannot be used without --linux=."
        ));
    }
    if args.firmware_type != Some(Firmware::Uefi)
        && args.linux_image_type == Some(KernelImageType::Uki)
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Booting a UKI requires --firmware=uefi."
        ));
    }
    if args.firmware_type == Some(Firmware::None) && args.linux.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--firmware=none requires --linux= to be specified."
        ));
    }

    if args.image_disk_type == DiskType::VirtioScsiCdrom {
        for (option, given) in [
            ("--ephemeral", args.ephemeral),
            ("--discard-disk", args.discard_disk),
            ("--grow-image", args.grow_image > 0),
        ] {
            if given {
                log_warning!(
                    "{option} has no effect with --image-disk-type=scsi-cd (CD-ROMs are read-only)."
                );
            }
        }
    }
    // An overlay is created with that size, whatever the format of the image.
    if args.grow_image > 0 && args.image_format == ImageFormat::Qcow2 && !args.ephemeral {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--grow-image is not supported for qcow2 images, use 'qemu-img resize FILE SIZE'."
        ));
    }
    verify_confidential_computing(args)
}

fn announce(args: &Args) {
    if args.quiet || args.console_mode == ConsoleMode::Gui {
        return;
    }
    let path = args.image.as_deref().or(args.directory.as_deref());
    let path = path.unwrap_or_default();
    let u = terminal_urlify_path(path, Some(path)).unwrap_or_else(|_| path.to_owned());
    let (shade, grey, normal) = (glyph(Glyph::LightShade), ansi_grey(), ansi_normal());
    let highlight = ansi_highlight();
    let machine = args.machine.as_deref().unwrap_or_default();
    log_info!("{shade} {grey}Spawning VM {machine} on {u}.{normal}");
    match args.console_mode {
        ConsoleMode::Interactive => {
            log_info!(
                "{shade} {grey}Press {highlight}Ctrl-]{grey} three times within 1s to kill VM.{normal}"
            );
        }
        ConsoleMode::Native => {
            log_info!("{shade} {grey}Press {highlight}Ctrl-a x{grey} to kill VM.{normal}");
        }
        _ => {}
    }
}

/// `/dev/kvm` and `/dev/vhost-vsock`, if the service manager has passed them.
fn take_listen_fds() -> Result<(Option<OwnedFd>, Option<OwnedFd>)> {
    let names = sd_listen_fds_with_names(true)
        .map_err(|e| log_error_errno!(e, "Failed to get passed file descriptors"))?;
    let (mut kvm_device_fd, mut vhost_device_fd) = (None, None);
    for (raw, name) in (SD_LISTEN_FDS_START..).zip(names) {
        // SAFETY: it was opened for us, and nobody else in this process knows of it.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        match name.as_str() {
            "kvm" => kvm_device_fd = Some(fd),
            "vhost-vsock" => vhost_device_fd = Some(fd),
            _ => {
                log_notice!(
                    "Couldn't recognize passed fd {raw} ({name}), closing fd and ignoring..."
                );
            }
        }
    }
    Ok((kvm_device_fd, vhost_device_fd))
}

pub fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if args.firmware_describe {
        let (_, json) = discover_ovmf_config(&mut args)?;
        dump_stdout(Some(&json), FormatFlags::PRETTY | FormatFlags::COLOR_AUTO)
            .map_err(|e| log_error_errno!(e, "Failed to output JSON"))?;
        return Ok(0);
    }

    determine_names(&mut args)?;
    determine_kernel(&mut args)?;
    verify_arguments(&args)?;
    announce(&args);

    let (kvm_device_fd, vhost_device_fd) = take_listen_fds()?;
    run_virtual_machine(&mut args, kvm_device_fd, vhost_device_fd)
}
