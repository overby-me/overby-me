//! systemd-repart: `src/repart/repart.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libblkid.so.1", "libfdisk.so.1";
    recommended: "libcrypto.so.4", "libcryptsetup.so.12", "libselinux.so.1";
}

mod arguments;
mod iso9660;
mod list_candidate_devices;
mod repart;
mod varlink;

use arguments::{arg, parse_argv, set_arg};
use nix::mount::MntFlags;
use repart::sources::Restrict;
use repart::types::Context;
use sd_basic::ask_password_api::AskPasswordRequest;
use sd_basic::constants::conf_paths;
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{LOG_ERR, LOG_INFO};
use sd_basic::mount_util::umount_recursive;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_error_errno, log_notice};
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_dissect::factory_reset::{FactoryResetMode, factory_reset_mode};
use sd_dissect::fdisk_util::dlopen_fdisk;
use sd_dissect::loop_util::LoopDevice;
use sd_shared::crypto_util::{
    CertificateSourceType, KeySourceType, openssl_load_private_key_with_request,
    openssl_load_x509_certificate,
};
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::parse_argument::parse_path_argument;
use std::ffi::OsString;
use std::process::ExitCode;
use std::rc::Rc;

/// "Root block device not found, so not doing anything", which isn't really an error at boot.
const EXIT_NO_ROOT: i32 = 76;
/// "Not GPT, so not doing anything", likewise.
const EXIT_NOT_GPT: i32 = 77;

/// Unless it is specified on our own command line. Never outside of the initrd.
fn parse_proc_cmdline_factory_reset() -> Result<Option<bool>> {
    if !in_initrd() {
        return Ok(None);
    }
    let on = match factory_reset_mode()
        .map_err(|e| log_error_errno!(e, "Failed to determine factory reset status"))?
    {
        FactoryResetMode::Unspecified => return Ok(None),
        mode => mode == FactoryResetMode::On,
    };
    if on {
        log_notice!("Honouring factory reset requested via kernel command line or EFI variable.");
    }
    Ok(Some(on))
}

fn context_load_keys(context: &mut Context) -> Result {
    // Files are named by paths, relative to the working directory.
    let path = |s: &str, is_file: bool| -> Result<String> {
        if !is_file {
            return Ok(s.to_owned());
        }
        Ok(parse_path_argument(s, false)?.unwrap_or_default())
    };
    if let Some(certificate) = &arg().certificate {
        let source = &arg().certificate_source;
        let certificate = path(certificate, source.kind == CertificateSourceType::File)?;
        context.certificate = Some(openssl_load_x509_certificate(source, &certificate).map_err(
            |e| log_error_errno!(e, "Failed to load X.509 certificate from {certificate}"),
        )?);
    }
    if let Some(private_key) = &arg().private_key {
        let source = &arg().private_key_source;
        let private_key = path(private_key, source.kind == KeySourceType::File)?;
        let request = AskPasswordRequest {
            message: None,
            keyring: Some(&private_key),
            icon: None,
            id: Some("repart-private-key-pin"),
            credential: Some("repart.private-key-pin"),
            flag_file: None,
            tty_fd: None,
            hup_fd: None,
            until: USEC_INFINITY,
        };
        context.private_key = Some(
            openssl_load_private_key_with_request(source, &private_key, &request).map_err(|e| {
                log_error_errno!(e, "Failed to load private key from {private_key}")
            })?,
        );
    }
    Ok(())
}

/// The definitions of a DDI type, `EXAMPLE.repart.d` in one of the directories.
fn find_ddi_definitions(type_: &str) -> Result<String> {
    conf_paths("systemd/repart/definitions")
        .into_iter()
        .map(|d| format!("{d}/{type_}.repart.d/"))
        .find(|d| std::fs::exists(d).unwrap_or(false))
        .ok_or_else(|| log_error_errno!(Errno::ENOENT, "DDI type '{type_}' is not defined"))
}

/// Unmounts it again, whatever happens.
struct MountedDirectory(String);

impl Drop for MountedDirectory {
    fn drop(&mut self) {
        let _ = umount_recursive(&self.0, MntFlags::empty());
    }
}

struct Image {
    // The mounts have to go before the device.
    _mounted_dir: MountedDirectory,
    loop_device: Rc<LoopDevice>,
    /// The device whose partition table we change is this one, so its file can be grown.
    is_node: bool,
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let Some(mut a) = parse_argv(argv)? else {
        return Ok(0);
    };
    dlopen_fdisk(LOG_ERR)?;

    if a.varlink {
        set_arg(a);
        return varlink::vl_server().map(|()| 0);
    }

    if a.factory_reset.is_none() {
        a.factory_reset = parse_proc_cmdline_factory_reset()?;
    }

    let mut image = None;
    if let Some(path) = &a.image {
        use DissectImageFlags as F;
        // Strictly read-only: we modify the partition table, not the file systems.
        let mut flags = F::MOUNT_READ_ONLY
            | F::GPT_ONLY
            | F::RELAX_VAR_CHECK
            | F::USR_NO_ROOT
            | F::REQUIRE_ROOT
            | F::ALLOW_USERSPACE_VERITY;
        flags.set(F::DEVICE_READ_ONLY, a.node.is_some());
        let (mounted_dir, _, loop_device) =
            mount_image_privately_interactively(path, a.image_policy.as_ref(), flags)?;
        a.root = Some(mounted_dir.clone());
        let is_node = a.node.is_none() && !a.node_none;
        if is_node {
            a.node = Some(loop_device.node.clone());
        }
        image = Some(Image {
            _mounted_dir: MountedDirectory(mounted_dir),
            loop_device,
            is_node,
        });
    }
    if a.copy_source.is_none() {
        a.copy_source.clone_from(&a.root);
    }

    set_arg(a);
    repartition(image.as_ref())
}

fn repartition(image: Option<&Image>) -> Result<i32> {
    let a = arg();
    // What can be grown behind the loop device
    let backing = image
        .filter(|i| i.is_node)
        .and_then(|i| Some((a.image.as_deref()?, &*i.loop_device)));

    let mut context = Context::new(&a.definitions, a.empty, a.dry_run, a.seed);
    context_load_keys(&mut context)?;
    context.defer_partitions_empty = a.defer_partitions_empty;
    context.defer_partitions_factory_reset = a.defer_partitions_factory_reset;

    context.context_read_seed(a.root.as_deref())?;
    context.context_copy_from()?;

    if let Some(type_) = &a.make_ddi {
        context.definitions.push(find_ddi_definitions(type_)?);
    } else {
        sd_basic::strv::strv_uniq(&mut context.definitions);
    }
    context.context_read_definitions()?;

    match context.find_root() {
        Err(Errno::ENODEV) => return Ok(EXIT_NO_ROOT),
        r => r?,
    }

    if context.node.is_some() {
        context.resize_backing_fd(a.size, backing)?;
        context.from_scratch = match context.context_load_partition_table() {
            Err(Errno::EHWPOISON) => return Ok(EXIT_NOT_GPT),
            r => r?,
        };
    } else {
        context.context_load_fallback_metrics();
        context.from_scratch = true;
    }

    context.check_mkfs()?;

    if a.can_factory_reset {
        return Ok(if context.context_can_factory_reset() {
            libc::EXIT_SUCCESS
        } else {
            libc::EXIT_FAILURE
        });
    }

    if context.context_factory_reset()? {
        // Reload the reduced partition table
        context.context_unload_partition_table();
        context.context_load_partition_table()?;
    }

    // Now, since we want to take their size into consideration
    context.context_open_copy_block_paths(match image {
        Some(i) => Restrict::To(i.loop_device.devno),
        // Unless it was set automatically because we are in the initrd
        None if a.root.is_some() && !a.relax_copy_block_security => Restrict::Everything,
        None => Restrict::Nothing,
    })?;
    context.context_open_btrfs_filesystems()?;

    context.context_acquire_partition_uuids_and_labels();
    context.context_fstab()?;
    context.context_crypttab(false)?;
    context.context_update_verity_size()?;
    context.context_minimize()?;

    if a.node_none {
        let _ = context.determine_auto_size(LOG_INFO);
        return Ok(0);
    }

    if a.size_auto {
        let size = context.determine_auto_size(LOG_INFO)?.minimal;
        // Grow the file first, then start afresh
        context.context_unload_partition_table();
        context.resize_backing_fd(size, backing)?;
        context.context_load_partition_table()?;
    }

    context.context_verify_eltorito_overlap()?;
    if let Err(e) = context.context_ponder() {
        if e == Errno::ENOSPC {
            // Tell the user the minimal size.
            let _ = context.determine_auto_size(LOG_INFO);
        }
        return Err(e);
    }

    let _ = context.context_dump(false);
    context.context_write_partition_table()?;
    context.context_write_eltorito()?;
    context.context_split()?;
    context.context_crypttab(true)?;
    let _ = context.context_dump(true);
    context.disarm_auto_removal();
    Ok(0)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
