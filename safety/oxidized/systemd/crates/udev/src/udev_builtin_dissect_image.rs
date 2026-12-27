//! `src/udev/udev-builtin-dissect_image.c`: which partitions of a disk are for this system, according to their types.

use std::cell::RefCell;

use nix::fcntl::OFlag;
use sd_basic::errno::errno_is_device_absent;
use sd_basic::gpt::{PartitionDesignator, partition_verity_hash_of, partition_verity_sig_of};
use sd_basic::hexdecoct::{base64mem, hexmem, unhexmem};
use sd_basic::image_policy::{
    IMAGE_POLICY_HOST, ImagePolicy, image_policy_from_string, image_policy_ignore_designators,
    image_policy_to_string,
};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::LOG_DEBUG;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key};
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno};
use sd_device::{
    Device, log_device_debug, log_device_debug_errno, log_device_full_errno_field,
    log_device_warning,
};
use sd_dissect::blockdev_util::{block_device_is_whole_disk, blockdev_partscan_enabled};
use sd_dissect::dissect_image::{
    DissectImageFlags, DissectedImage, ImageFilter, VeritySettings, dissect_loop_device,
    dissected_image_architecture, dissected_image_guess_verity_roothash,
    dissected_image_load_verity_sig_partition, image_filter_parse,
};
use sd_dissect::loop_util::loop_device_open;

use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_event::UdevEvent;

/// What the kernel command line says about images.
#[derive(Default)]
struct Settings {
    image_policy: Option<ImagePolicy>,
    verity: VeritySettings,
    image_filter: Option<ImageFilter>,
}

thread_local! {
    static SETTINGS: RefCell<Settings> = RefCell::default();
}

fn read_switch(name: &str) -> Result<Option<String>> {
    proc_cmdline_get_key(name, ProcCmdlineFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to read {name}= kernel command line switch"))
}

fn acquire_image_policy() -> Result<Option<ImagePolicy>> {
    let Some(value) = read_switch("systemd.image_policy")? else {
        return Ok(None);
    };
    let policy = image_policy_from_string(&value, false)
        .map_err(|e| log_error_errno!(e, "Failed to parse image policy '{value}'"))?;
    log_debug!(
        "Loaded image policy: {}",
        image_policy_to_string(Some(&policy), true)
    );
    Ok(Some(policy))
}

fn acquire_verity_settings() -> Result<VeritySettings> {
    let (roothash, usrhash) = (read_switch("roothash")?, read_switch("usrhash")?);
    let (hash, designator) = match (roothash, usrhash) {
        (Some(_), Some(_)) => {
            log_error!("Both roothash= and usrhash= specified, refusing.");
            return Err(Errno::EINVAL);
        }
        (Some(hash), None) => (hash, PartitionDesignator::Root),
        (None, Some(hash)) => (hash, PartitionDesignator::Usr),
        (None, None) => return Ok(VeritySettings::default()),
    };
    let root_hash = unhexmem(&hash).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to parse root hash from kernel command line switch"
        )
    })?;
    Ok(VeritySettings {
        root_hash,
        designator: Some(designator),
        ..VeritySettings::default()
    })
}

fn acquire_image_filter() -> Result<Option<ImageFilter>> {
    let Some(value) = read_switch("systemd.image_filter")? else {
        return Ok(None);
    };
    image_filter_parse(&value)
        .map_err(|e| log_error_errno!(e, "Failed to parse image filter '{value}'"))
}

fn add(event: &UdevEvent, key: &str, value: &str) {
    let _ = udev_builtin_add_property(event, key, Some(value));
}

fn add_partition_properties(
    event: &UdevEvent,
    image: &DissectedImage,
    verity: &VeritySettings,
    diskseq: u64,
) {
    for d in PartitionDesignator::ALL.iter().copied() {
        let p = image.partition(d);
        let Some(partno) = p.partno.filter(|_| p.found) else {
            continue;
        };
        let key = |suffix: &str| format!("ID_DISSECT_PART{partno}_{suffix}");
        add(event, &key("DESIGNATOR"), d.as_str());
        if let Some(a) = p.architecture {
            add(event, &key("ARCHITECTURE"), a.as_str());
        }

        // Verity data need not come from another partition, hence whether there is any and where it is are different
        // properties.
        for (other, has, device) in [
            (partition_verity_hash_of(d), "HAS_VERITY", "VERITY_DEVICE"),
            (
                partition_verity_sig_of(d),
                "HAS_VERITY_SIG",
                "VERITY_SIG_DEVICE",
            ),
        ] {
            if let Some(other) = other
                .map(|o| image.partition(o))
                .filter(|o| o.found)
                .and_then(|o| o.partno)
            {
                add(event, &key(has), "1");
                let node = format!("/dev/disk/by-diskseq/{diskseq}-part{other}");
                add(event, &key(device), &node);
            }
        }

        if verity.designator == Some(d) {
            if !verity.root_hash.is_empty() {
                add(event, &key("ROOTHASH"), &hexmem(&verity.root_hash));
            }
            if !verity.root_hash_sig.is_empty() {
                add(
                    event,
                    &key("ROOTHASH_SIG"),
                    &base64mem(&verity.root_hash_sig),
                );
            }
        }
    }
}

/// Looks at the partition table of a whole disk. The properties of each partition have its number in their names, and
/// "copy" takes them over for the partition later.
fn verb_probe(event: &UdevEvent, dev: &Device, settings: &Settings) -> Result {
    let devnode = dev
        .devname()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device node"))?;
    if block_device_is_whole_disk(dev) != Ok(true) {
        log_device_debug!(
            dev,
            "Must be invoked on whole block device (was invoked in '{devnode}), ignoring."
        );
        return Ok(());
    }
    let diskseq = dev
        .diskseq()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get diskseq of '{devnode}'"))?;
    let has_partscan = blockdev_partscan_enabled(dev).map_err(|e| {
        log_device_debug_errno!(
            dev,
            e,
            "Failed to determine if block device '{devnode}' supports partitions"
        )
    })?;
    if !has_partscan {
        log_device_debug!(
            dev,
            "Invoked on block device '{devnode}' that lacks partition scanning, ignoring."
        );
        return Ok(());
    }

    let loop_device = match loop_device_open(dev, OFlag::O_RDONLY, libc::LOCK_SH) {
        Err(e) if errno_is_device_absent(e) => {
            log_device_debug!(
                dev,
                "Device absent while opening block device '{devnode}', ignoring."
            );
            return Ok(());
        }
        r => r.map_err(|e| {
            log_device_debug_errno!(dev, e, "Failed to open block device '{devnode}")
        })?,
    };

    let dissect = |policy: &ImagePolicy| {
        dissect_loop_device(
            &loop_device,
            Some(&settings.verity),
            None,
            Some(policy),
            settings.image_filter.as_ref(),
            DissectImageFlags::READ_ONLY
                | DissectImageFlags::GPT_ONLY
                | DissectImageFlags::USR_NO_ROOT
                | DissectImageFlags::ALLOW_EMPTY,
        )
    };
    let policy = settings.image_policy.clone().unwrap_or(IMAGE_POLICY_HOST);
    let mut r = dissect(&policy);
    if r.as_ref().err() == Some(&Errno::ERFKILL) && !in_initrd() {
        // Once the system is up the choice of root and /usr/ was made, so it makes no sense to insist on the policy.
        const IGNORE: [PartitionDesignator; 6] = [
            PartitionDesignator::Root,
            PartitionDesignator::RootVerity,
            PartitionDesignator::RootVeritySig,
            PartitionDesignator::Usr,
            PartitionDesignator::UsrVerity,
            PartitionDesignator::UsrVeritySig,
        ];
        let mangled = image_policy_ignore_designators(&policy, &IGNORE);
        if mangled != policy {
            log_device_debug!(
                dev,
                "Couldn't dissect block device with regular policy '{}', retrying with policy where root/usr are set to ignore '{}'.",
                image_policy_to_string(Some(&policy), false),
                image_policy_to_string(Some(&mangled), false)
            );
            r = dissect(&mangled);
        }
    }
    let mut image = match r {
        Err(e @ (Errno::ENOPKG | Errno::ENOMSG | Errno::ENXIO | Errno::ENOTUNIQ)) => {
            log_device_full_errno_field!(
                dev,
                LOG_DEBUG,
                e,
                "Device does not carry a GPT disk label with suitable partitions, ignoring."
            );
            return Ok(());
        }
        Err(e @ Errno::ERFKILL) => {
            log_device_full_errno_field!(
                dev,
                LOG_DEBUG,
                e,
                "Device carries GPT disk label that doesn't match our image policy, ignoring."
            );
            return Ok(());
        }
        r => r.map_err(|e| log_device_debug_errno!(dev, e, "Failed to dissect disk image"))?,
    };

    let mut verity = settings.verity.clone();
    dissected_image_load_verity_sig_partition(&mut image, loop_device.fd(), &mut verity).map_err(
        |e| log_device_debug_errno!(dev, e, "Failed to load verity signature data from image"),
    )?;
    dissected_image_guess_verity_roothash(&mut image, &mut verity)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to guess root hash from image"))?;

    add(event, "ID_DISSECT_IMAGE", "1");
    if let Some(a) = dissected_image_architecture(&image) {
        add(event, "ID_DISSECT_IMAGE_ARCHITECTURE", a.as_str());
    }
    add_partition_properties(event, &image, &verity, diskseq);
    Ok(())
}

/// Takes over what "probe" found about a partition from the whole disk.
fn verb_copy(event: &UdevEvent, dev: &Device) -> Result {
    let devnode = dev
        .devname()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device node"))?;
    let is_partition = dev
        .is_subsystem_devtype(Some("block"), Some("partition"))
        .map_err(|e| {
            log_device_debug_errno!(
                dev,
                e,
                "Failed to check if the device '{devnode}' is a partition, refusing"
            )
        })?;
    if !is_partition {
        log_device_debug!(
            dev,
            "Invoked on non-partition device '{devnode}', refusing."
        );
        return Err(Errno::EINVAL);
    }
    let parent = dev
        .parent()
        .map_err(|e| log_error_errno!(e, "Failed to get parent of device '{devnode}'"))?;
    let is_disk = parent.is_subsystem_devtype(Some("block"), Some("disk")).map_err(|e| {
        log_device_debug_errno!(
            dev,
            e,
            "Failed to check if the parent of block device '{devnode}' is a whole block device, refusing"
        )
    })?;
    if !is_disk {
        log_device_debug!(
            dev,
            "Parent of block device '{devnode}' is not a whole block device, refusing."
        );
        return Err(Errno::EINVAL);
    }
    let partn = dev.property_value("PARTN").map_err(|e| {
        log_device_debug_errno!(
            dev,
            e,
            "Failed to get partition number of partition block device '{devnode}'"
        )
    })?;

    for f in [
        "DESIGNATOR",
        "ARCHITECTURE",
        "HAS_VERITY",
        "HAS_VERITY_SIG",
        "ROOTHASH",
        "ROOTHASH_SIG",
        "VERITY_DEVICE",
        "VERITY_SIG_DEVICE",
    ] {
        let name = format!("ID_DISSECT_PART{partn}_{f}");
        match parent.property_value(&name) {
            Err(Errno::ENOENT) => {}
            Err(e) => {
                return Err(log_device_debug_errno!(
                    dev,
                    e,
                    "Failed to get '{name}' property of parent of '{devnode}'"
                ));
            }
            // Without the number.
            Ok(value) => add(event, &format!("ID_DISSECT_PART_{f}"), &value),
        }
    }
    Ok(())
}

fn builtin_dissect_image(event: &mut UdevEvent, argv: &[String]) -> Result {
    let dev = event.dev.clone();
    if argv.len() != 2 {
        log_device_warning!(&dev, "{}: expected single argument.", argv[0]);
        return Err(Errno::EINVAL);
    }
    match argv[1].as_str() {
        "probe" => SETTINGS.with_borrow(|settings| verb_probe(event, &dev, settings)),
        "copy" => verb_copy(event, &dev),
        verb => {
            log_device_warning!(&dev, "{}: unknown verb '{verb}'", argv[0]);
            Err(Errno::EINVAL)
        }
    }
}

fn builtin_dissect_image_init() {
    let mut settings = Settings::default();
    let mut acquire = || -> Result {
        settings.image_policy = acquire_image_policy()?;
        settings.verity = acquire_verity_settings()?;
        settings.image_filter = acquire_image_filter()?;
        Ok(())
    };
    let _ = acquire();
    SETTINGS.set(settings);
}

fn builtin_dissect_image_exit() {
    SETTINGS.take();
}

pub const UDEV_BUILTIN_DISSECT_IMAGE: UdevBuiltin = UdevBuiltin {
    name: "dissect_image",
    cmd: builtin_dissect_image,
    help: "Dissect Disk Images",
    init: Some(builtin_dissect_image_init),
    exit: Some(builtin_dissect_image_exit),
    should_reload: None,
    run_once: true,
};
