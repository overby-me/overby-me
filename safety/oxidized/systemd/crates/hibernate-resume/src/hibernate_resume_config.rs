//! `src/hibernate-resume/hibernate-resume-config.c`: where the image is, from the kernel command line, or from an EFI variable
//! that systemd-sleep leaves behind.

use sd_basic::device_nodes::devnode_same;
use sd_basic::efivars::{efi_get_variable_string, efi_systemd_variable, is_efi_boot};
use sd_basic::fstab_util::fstab_node_to_udev_node;
use sd_basic::id128::Id128;
use sd_basic::log::LOG_DEBUG;
use sd_basic::os_util::parse_os_release;
use sd_basic::parse_util::safe_atou64;
use sd_basic::path_util::path_equal;
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse, proc_cmdline_value_missing,
};
use sd_basic::{
    Errno, Result, log_error_errno, log_full_errno_field, log_info, log_notice, log_warning,
    log_warning_errno,
};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{self, DispatchFlags, ParseFlags, VariantType};

/// What the kernel command line says.
#[derive(Debug, Default)]
pub struct KernelHibernateLocation {
    pub device: String,
    pub offset: u64,
}

/// What the EFI variable says.
#[derive(Debug, Default)]
pub struct EfiHibernateLocation {
    pub device: String,
    pub uuid: Id128,
    pub offset: u64,
    /// The swap space was found by its partition type, so nothing is configured that would unlock it.
    pub auto_swap: bool,
    pub kernel_version: Option<String>,
    pub id: Option<String>,
    pub image_id: Option<String>,
    pub version_id: Option<String>,
    pub image_version: Option<String>,
}

#[derive(Debug, Default)]
pub struct HibernateInfo {
    /// That of `cmdline`, or else of `efi`.
    pub device: String,
    pub offset: u64,
    pub cmdline: Option<KernelHibernateLocation>,
    pub efi: Option<EfiHibernateLocation>,
}

fn get_kernel_hibernate_location() -> Result<Option<KernelHibernateLocation>> {
    let mut device = None;
    let mut offset = None;
    let parse_item = |key: &str, value: Option<&str>| -> Result {
        if key == "resume" {
            if !proc_cmdline_value_missing(key, value) {
                device = value.map(fstab_node_to_udev_node);
            }
        } else if proc_cmdline_key_streq(key, "resume_offset")
            && !proc_cmdline_value_missing(key, value)
        {
            let value = value.unwrap_or_default();
            offset = Some(
                safe_atou64(value)
                    .map_err(|e| log_error_errno!(e, "Failed to parse resume_offset={value}"))?,
            );
        }
        Ok(())
    };
    proc_cmdline_parse(parse_item, ProcCmdlineFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to parse kernel command line"))?;

    match (device, offset) {
        (None, Some(offset)) => Err(log_error_synthetic!(
            Errno::EINVAL,
            "Found resume_offset={offset} but resume= is unset, refusing."
        )),
        (None, None) => Ok(None),
        (Some(device), offset) => Ok(Some(KernelHibernateLocation {
            device,
            offset: offset.unwrap_or(0),
        })),
    }
}

/// The version of the kernel may differ: the one that reads the image is replaced by the one that wrote it.
fn validate_efi_hibernate_location(e: &EfiHibernateLocation) -> bool {
    let [id, image_id] = parse_os_release(None, ["ID", "IMAGE_ID"]).unwrap_or_else(|e| {
        log_warning_errno!(e, "Failed to parse os-release");
        [None, None]
    });
    if id != e.id || image_id != e.image_id {
        log_notice!(
            "HibernateLocation system identifier doesn't match currently running system, would not resume from it."
        );
        return false;
    }
    true
}

const DEBUG: u32 = DispatchFlags::DEBUG.bits();

static DISPATCH_TABLE: &[json::DispatchField<EfiHibernateLocation>] = sd_varlink::dispatch_table! { EfiHibernateLocation;
    "uuid",                  VariantType::String,  json::dispatch_id128,   uuid,           json::MANDATORY;
    "offset",                _,                    json::dispatch_uint64,  offset,         json::MANDATORY;
    "autoSwap",              VariantType::Boolean, json::dispatch_bool,    auto_swap,      0;
    "kernelVersion",         VariantType::String,  json::dispatch_version, kernel_version, json::PERMISSIVE;
    "osReleaseId",           VariantType::String,  json::dispatch_string,  id,             json::PERMISSIVE;
    "osReleaseImageId",      VariantType::String,  json::dispatch_string,  image_id,       json::PERMISSIVE;
    "osReleaseVersionId",    VariantType::String,  json::dispatch_version, version_id,     json::PERMISSIVE | DEBUG;
    "osReleaseImageVersion", VariantType::String,  json::dispatch_version, image_version,  json::PERMISSIVE | DEBUG;
};

fn describe(e: &EfiHibernateLocation) -> String {
    [
        ("ID", &e.id),
        ("IMAGE_ID", &e.image_id),
        ("VERSION_ID", &e.version_id),
        ("IMAGE_VERSION", &e.image_version),
        ("kernel", &e.kernel_version),
    ]
    .iter()
    .filter_map(|(name, value)| value.as_ref().map(|v| format!(" {name}={v}")))
    .collect()
}

/// None if there is none, or if it is about another system.
pub fn get_efi_hibernate_location() -> Result<Option<EfiHibernateLocation>> {
    if !is_efi_boot() {
        return Ok(None);
    }
    let location = match efi_get_variable_string(&efi_systemd_variable("HibernateLocation")) {
        Err(e @ Errno::ENOENT) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "EFI variable HibernateLocation is not set, skipping."
            );
            return Ok(None);
        }
        location => location
            .map_err(|e| log_error_errno!(e, "Failed to get EFI variable HibernateLocation"))?,
    };
    let v = json::parse(&location, ParseFlags::empty())
        .map_err(|e| log_error_errno!(e.errno, "Failed to parse HibernateLocation JSON object"))?;

    let mut e = EfiHibernateLocation::default();
    let flags = DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS;
    json::dispatch(&v, DISPATCH_TABLE, flags, &mut e)?;
    let uuid = e.uuid.to_uuid_string();
    log_info!(
        "Reported hibernation image:{} UUID={uuid} offset={}",
        describe(&e),
        e.offset
    );

    if !validate_efi_hibernate_location(&e) {
        return Ok(None);
    }
    e.device = format!("/dev/disk/by-uuid/{uuid}");
    Ok(Some(e))
}

/// The two may name the same device in different ways.
pub fn compare_hibernate_location_and_warn(info: &HibernateInfo) {
    let (Some(cmdline), Some(efi)) = (&info.cmdline, &info.efi) else {
        return;
    };
    if !path_equal(&cmdline.device, &efi.device) {
        match devnode_same(&cmdline.device, &efi.device) {
            Ok(true) => {}
            Ok(false) => log_warning!(
                "resume={} doesn't match with EFI HibernateLocation device '{}', proceeding anyway with resume=.",
                cmdline.device,
                efi.device
            ),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to check if resume={} is the same device as EFI HibernateLocation device '{}', ignoring",
                    cmdline.device,
                    efi.device
                );
            }
        }
    }
    if cmdline.offset != efi.offset {
        log_warning!(
            "resume_offset={} doesn't match with EFI HibernateLocation offset {}, proceeding anyway with resume_offset=.",
            cmdline.offset,
            efi.offset
        );
    }
}

/// `ENODEV` if there is nothing to resume from.
pub fn acquire_hibernate_info() -> Result<HibernateInfo> {
    let cmdline = get_kernel_hibernate_location()?;
    let efi = get_efi_hibernate_location()?;
    let (device, offset) = match (&cmdline, &efi) {
        (Some(k), _) => (k.device.clone(), k.offset),
        (None, Some(e)) => (e.device.clone(), e.offset),
        (None, None) => return Err(Errno::ENODEV),
    };
    Ok(HibernateInfo {
        device,
        offset,
        cmdline,
        efi,
    })
}
