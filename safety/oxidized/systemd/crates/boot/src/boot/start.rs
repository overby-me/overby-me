//! Starting an entry: its image, its initrds, the command line.

use alloc::vec::Vec;
use core::ptr;

use super::entries::{BootEntry, LoaderType};
use crate::cpio::*;
use crate::device_path_util::*;
use crate::devicetree::{devicetree_install, devicetree_state};
use crate::drivers::reconnect_all_drivers;
use crate::efi::*;
use crate::efi_efivars::*;
use crate::efi_string::*;
use crate::firmware::*;
use crate::graphics::graphics_mode;
use crate::initrd::{combine_initrds, initrd_read_previous, initrd_register};
use crate::measure::{tpm_log_ipl_event, tpm_log_load_options, tpm_present};
use crate::memory_util::ALIGN4;
use crate::pe::pe_kernel_info;
use crate::proto::block_io::EFI_BLOCK_IO_PROTOCOL;
use crate::proto::disk_io::EFI_DISK_IO_PROTOCOL;
use crate::proto::file_io::{EFI_FILE_MODE_READ, File};
use crate::proto::load_file::EFI_LOAD_FILE_PROTOCOL;
use crate::proto::loaded_image::{EFI_IMAGE_ENTRY_POINT, LoadedImage};
use crate::runtime::{BS, system_table};
use crate::secure_boot::secure_boot_enabled;
use crate::shim::shim_load_image;
use crate::smbios::smbios_find_oem_string;
use crate::util::*;
use crate::vmm::is_confidential_vm;

/// Extra files that are larger are refused. Nothing depends on it, but it makes no sense.
const EXTRA_SIZE_MAX: u64 = 1024 * 1024 * 1536;

/// Initrds in memory, and how many bytes they are.
type Initrds = (Pages, usize);

/// Reads the initrds of an entry. The options have an initrd= for each, for kernels that are too old to ask the firmware. They can go away
/// together with `linux_x86.c`.
fn initrd_prepare(root: &File, entry: &BootEntry) -> Result<(Option<CString16>, Initrds)> {
    // The order matters: the kernel looks for microcode only in the first one.
    let mut options: Option<CString16> = None;
    let mut files = Vec::new();
    let mut size = 0usize;
    for (i, path) in entry.initrd.iter().enumerate() {
        let handle = root.open(path, EFI_FILE_MODE_READ, 0)?;
        let file_size = get_file_info(&handle)?.FileSize();
        if file_size == 0 {
            continue;
        }
        options = Some(match options {
            Some(o) => concat16!(o, " initrd=", path),
            None => concat16!("initrd=", path),
        });
        let file_size = usize::try_from(file_size).map_err(|_e| EFI_OUT_OF_RESOURCES)?;
        // Without the padding of the last one: it would change the hash that the kernel measures
        // (https://github.com/systemd/systemd/issues/35439, https://bugzilla.suse.com/show_bug.cgi?id=1233752).
        let last = i + 1 == entry.initrd.len();
        let place = if last { file_size } else { ALIGN4(file_size) };
        files.push((handle, size, file_size));
        size = size.checked_add(place).ok_or(EFI_OUT_OF_RESOURCES)?;
    }
    if files.is_empty() {
        return Ok((None, (Pages::default(), 0)));
    }

    let mut pages = xmalloc_initrd_pages(size.checked_add(3).ok_or(EFI_OUT_OF_RESOURCES)?)?;
    let memory = pages.as_mut_slice();
    for (handle, offset, file_size) in files {
        let place = &mut memory[offset..offset + file_size];
        if chunked_read(&handle, place)? != file_size {
            return Err(EFI_END_OF_FILE);
        }
        let end = offset + file_size;
        memory[end..ALIGN4(end)].fill(0);
    }
    if let (Some(o), Some(entry_options)) = (&options, &entry.options) {
        options = Some(concat16!(o, " ", entry_options));
    }
    Ok((options, (pages, size)))
}

/// What a file that goes with an entry is, by the end of its name.
struct ExtraResource {
    suffix: &'static CStr16,
    target: CpioTarget,
    tpm_description: &'static CStr16,
    archive: Vec<u8>,
}

/// Puts the extra files of an entry into archives, behind an initrd that somebody else has registered.
fn load_extras(root: &File, entry: &BootEntry) -> Result<Initrds> {
    let mut table = [
        ExtraResource {
            suffix: u!(".cred"),
            target: cpio_target_credentials,
            tpm_description: u!("Entry credentials initrd"),
            archive: Vec::new(),
        },
        ExtraResource {
            suffix: u!(".sysext.raw"),
            target: cpio_target_sysext,
            tpm_description: u!("Entry system extension initrd"),
            archive: Vec::new(),
        },
        ExtraResource {
            suffix: u!(".confext.raw"),
            target: cpio_target_confext,
            tpm_description: u!("Entry configuration extension initrd"),
            archive: Vec::new(),
        },
    ];
    let mut inode = 1;
    for path in &entry.extras {
        load_extra(root, path, &mut table, &mut inode)?;
    }
    if table.iter().all(|x| x.archive.is_empty()) {
        return Ok((Pages::default(), 0));
    }

    for x in table.iter_mut().filter(|x| !x.archive.is_empty()) {
        pack_cpio_trailer(&mut x.archive);
        tpm_log_ipl_event(x.target.tpm_pcr, &x.archive, Some(x.tpm_description)).map_err(
            |err| {
                log_error_status!(
                    err,
                    "Unable to add cpio TPM measurement for PCR {} ({})",
                    x.target.tpm_pcr,
                    x.tpm_description
                )
            },
        )?;
    }

    let previous = initrd_read_previous();
    match &previous {
        Ok(p) => log_debug!(
            "Successfully loaded previously installed initrd ({} bytes).",
            p.len()
        ),
        Err(EFI_NOT_FOUND) => log_debug!("No previous initrd installed."),
        Err(_) => log_warning!("Failed to read previously registered initrd, ignoring."),
    }
    let [credentials, sysext, confext] = &table;
    combine_initrds(&[
        &previous.unwrap_or_default(),
        &credentials.archive,
        &sysext.archive,
        &confext.archive,
    ])
    .map_err(|err| log_error_status!(err, "Failed to combine previous with extra initrds"))
}

/// Appends a file to the archive that it belongs to. One that is no good is left out.
fn load_extra(root: &File, path: &CStr16, table: &mut [ExtraResource], inode: &mut u32) -> Result {
    let handle = match root.open(path, EFI_FILE_MODE_READ, 0) {
        Ok(handle) => handle,
        Err(err) => {
            log_warning_status!(err, "Failed to open extra file '{path}', ignoring");
            return Ok(());
        }
    };
    let info = match get_file_info(&handle) {
        Ok(info) => info,
        Err(err) => {
            log_warning_status!(
                err,
                "Failed to get information about file '{path}', ignoring"
            );
            return Ok(());
        }
    };
    let name = info.FileName();
    if info.is_directory() {
        log_warning!("Extra file '{path}' is a directory, ignoring.");
        return Ok(());
    }
    if info.FileSize() == 0 {
        log_warning!("Extra file '{path}' is empty, ignoring.");
        return Ok(());
    }
    if info.FileSize() > EXTRA_SIZE_MAX {
        log_warning!("Extra file '{path}' is larger than allowed extra file size, ignoring.");
        return Ok(());
    }
    if !is_ascii(name) {
        log_warning!("Extra file name '{path}' is not valid ASCII, ignoring.");
        return Ok(());
    }
    // Linux allows no longer name.
    if name.len() > 255 {
        log_warning!("Filename '{path}' too long, ignoring.");
        return Ok(());
    }
    let Some(x) = table
        .iter_mut()
        .find(|x| endswith_no_case(name, x.suffix).is_some())
    else {
        log_warning!("Unrecognized type of extra file '{name}', ignoring.");
        return Ok(());
    };
    let content = match file_handle_read(&handle, 0, info.FileSize()) {
        Ok(content) => content,
        Err(err) => {
            log_warning_status!(err, "Failed to read '{path}', ignoring");
            return Ok(());
        }
    };
    // The directories have to come first. That they come again with each file does not matter.
    pack_cpio_prefix(&x.target, inode, &mut x.archive).map_err(|err| {
        log_error_status!(err, "Failed to pack cpio prefix '{}'", x.target.directory)
    })?;
    pack_cpio_one(name, &content, &x.target, inode, &mut x.archive)
        .map_err(|err| log_error_status!(err, "Failed to pack cpio file '{name}'"))
}

/// Finds the network device that has something for a URL, and lets it download that. The result is a path with both in it.
fn expand_path(parent_image: EFI_HANDLE, path: &DevicePath) -> Result<DevicePathBuf> {
    let handles = match locate_handles::<EFI_LOAD_FILE_PROTOCOL>() {
        Err(EFI_NOT_FOUND) => Vec::new(),
        r => r.map_err(|err| {
            log_error_status!(err, "Failed to get list of LoadFile protocol handles")
        })?,
    };
    let not_for_this = |err| [EFI_NOT_FOUND, EFI_INVALID_PARAMETER].contains(&err);
    for handle in handles {
        let load_file = match open_protocol::<EFI_LOAD_FILE_PROTOCOL>(handle, parent_image) {
            Ok(load_file) => load_file,
            Err(err) => {
                if !not_for_this(err) {
                    log_warning_status!(err, "Failed to get LoadFile() protocol, ignoring");
                }
                continue;
            }
        };
        // Without a buffer it only downloads the file and tells its size. For an empty file some firmware says that this has worked.
        let mut size = 0;
        // SAFETY: there is a place for the size, and the path has an end.
        let status = unsafe {
            (load_file.LoadFile)(
                load_file.as_ptr(),
                path.as_ptr(),
                true.into(),
                &raw mut size,
                ptr::null_mut(),
            )
        };
        if ![EFI_SUCCESS, EFI_BUFFER_TOO_SMALL].contains(&status) {
            if !not_for_this(status) {
                log_warning_status!(
                    status,
                    "Failed to get file via LoadFile() protocol, ignoring"
                );
            }
            continue;
        }
        // The path has become longer by this.
        return handle_device_path(handle)
            .map_err(|err| log_error_status!(err, "Failed to get LoadFile() device path"));
    }
    Err(EFI_NOT_FOUND)
}

/// The path of an image in the network, with the network device if we can find it.
fn url_path(url: &CStr16, parent_image: EFI_HANDLE) -> Result<DevicePathBuf> {
    let path = make_url_device_path(url)
        .map_err(|err| log_error_status!(err, "Error making URL device path"))?;
    for attempt in 0.. {
        match expand_path(parent_image, &path) {
            Ok(expanded) => return Ok(expanded),
            Err(err) if err != EFI_NOT_FOUND || attempt > 5 => {
                log_warning_status!(err, "Failed to expand device path, ignoring");
                break;
            }
            // Maybe nobody has used the network yet, and it has to be set up first.
            Err(_) => {
                let _ = reconnect_all_drivers();
            }
        }
    }
    // Most firmware does not know what to do with only a URL, but some may.
    Ok(path)
}

/// Loads the image of an entry, and opens the file system that it is on.
fn load_entry(entry: &BootEntry, parent_image: EFI_HANDLE) -> Result<(Image, Option<File>)> {
    if let Some(url) = &entry.url {
        let path = url_path(url, parent_image)?;
        // With the boot policy the firmware takes the protocol for HTTP boot.
        let image = shim_load_image(parent_image, &path, true).map_err(|err| {
            if err == EFI_NOT_FOUND {
                log_info!("Unable to boot remote UKI {url}, is networking available?");
                err
            } else {
                log_error_status!(err, "Error loading loading remote UKI {url}")
            }
        })?;
        return Ok((image, None));
    }
    let loader = entry.loader.as_ref().ok_or(EFI_INVALID_PARAMETER)?;
    let root = open_volume(entry.device)
        .map_err(|err| log_error_status!(err, "Error opening root path"))?;
    let path = make_file_device_path(entry.device, loader)
        .map_err(|err| log_error_status!(err, "Error making file device path"))?;
    let image = shim_load_image(parent_image, &path, false)
        .map_err(|err| log_error_status!(err, "Error loading EFI binary {loader}"))?;
    Ok((image, Some(root)))
}

/// The command line. None if the image has its own, or needs none.
fn load_options(entry: &BootEntry, options_initrd: Option<CString16>) -> Option<CString16> {
    let own = || entry.options.clone().filter(|_| !entry.options_implied);
    let mut options = options_initrd.or_else(own);
    if entry.kind == LoaderType::Linux
        && !is_confidential_vm()
        && let Some(extra) = smbios_find_oem_string(b"io.systemd.boot.kernel-cmdline-extra=", None)
    {
        let extra = xstr8_to_16(extra);
        options = Some(match options {
            Some(o) if !o.is_empty() => concat16!(o, " ", extra),
            _ => extra,
        });
    }
    if entry.profile > 0 {
        let profile = xasprintf!("@{}", entry.profile);
        options = Some(match options {
            Some(o) if !o.is_empty() => concat16!(profile, " ", o),
            _ => profile,
        });
    }
    options
}

pub fn call_image_start(entry: &BootEntry, _root_dir: &File, parent_image: EFI_HANDLE) -> Result {
    let mut dtstate = devicetree_state::default();
    // It is checked before anything else of the entry is used.
    let (image, image_root) = load_entry(entry, parent_image)?;

    let mut options_initrd = None;
    let mut initrds = (Pages::default(), 0);
    if let Some(root) = &image_root {
        // The kernel uses it early, and it can map any memory. Nobody has signed it, so there is none with Secure Boot.
        if let Some(devicetree) = &entry.devicetree
            && !secure_boot_enabled()
        {
            devicetree_install(&mut dtstate, root, devicetree)
                .map_err(|err| log_error_status!(err, "Error loading {devicetree}"))?;
        }
        match entry.kind {
            LoaderType::Linux => {
                (options_initrd, initrds) = initrd_prepare(root, entry)
                    .map_err(|err| log_error_status!(err, "Error preparing initrd"))?;
            }
            LoaderType::Uki | LoaderType::UkiUrl => initrds = load_extras(root, entry)?,
            _ => {}
        }
    }
    let (pages, size) = &initrds;
    // This takes them away from the firmware before the pages are freed.
    let _initrd = initrd_register(&pages.as_slice()[..*size])
        .map_err(|err| log_error_status!(err, "Error registering initrd"))?;

    let loaded_image = LoadedImage::of(image.handle())
        .map_err(|err| log_error_status!(err, "Error getting LoadedImageProtocol handle"))?;
    let options = load_options(entry, options_initrd);
    if let Some(options) = &options {
        // SAFETY: they stay until the end, when the image is unloaded.
        unsafe { loaded_image.set_load_options(options) };
        // In particular if somebody has edited them.
        let _ = tpm_log_load_options(options);
    }

    efivar_set_time_usec(&LOADER_GUID, u!("LoaderTimeExecUSec"), 0);
    let mut status = start_image(image.handle());
    let _ = graphics_mode(false);
    if status == EFI_UNSUPPORTED && entry.kind == LoaderType::Linux {
        status = start_compat(image.handle())?;
    }
    status.ok().map_err(|err| {
        let none = CString16::new();
        let what = entry.loader.as_ref().or(entry.url.as_ref());
        log_error_status!(
            err,
            "Failed to execute {} ({})",
            entry.title_show,
            what.unwrap_or(&none)
        )
    })
}

/// Starts a kernel at the entry point that it has for our kind of firmware, if there is one.
fn start_compat(image: EFI_HANDLE) -> Result<EFI_STATUS> {
    // If it was started and returned this itself, the firmware has unloaded it. Upstream looks into its memory all the same.
    let Ok(loaded_image) = LoadedImage::of(image) else {
        return Ok(EFI_UNSUPPORTED);
    };
    let address = match pe_kernel_info(loaded_image.image()) {
        Ok(info) if info.compat_entry_point > 0 => info.compat_entry_point,
        Ok(_) | Err(EFI_UNSUPPORTED) => return Ok(EFI_UNSUPPORTED),
        Err(err) => {
            return Err(log_error_status!(
                err,
                "Error finding kernel compat entry address"
            ));
        }
    };
    let entry = loaded_image.ImageBase.wrapping_add(address as usize);
    // SAFETY: pe_kernel_info() has checked that this is in the image, which says that it is a function of this type.
    let entry = unsafe { core::mem::transmute::<*mut u8, EFI_IMAGE_ENTRY_POINT>(entry) };
    // SAFETY: this is how the firmware starts an image.
    let status = unsafe { entry(image, system_table()) };
    let _ = graphics_mode(false);
    Ok(status)
}

/// Lets the firmware start Windows after a reboot. Then PCRs do not have us in them, and BitLocker gets its key from the TPM.
///
/// Upstream calls this an experiment.
pub fn call_boot_windows_bitlocker(
    entry: &BootEntry,
    root_dir: &File,
    parent: EFI_HANDLE,
) -> Result {
    let _ = (entry, root_dir, parent);
    // Without a TPM the key cannot be in it.
    if !tpm_present() {
        return Err(EFI_NOT_FOUND);
    }
    let has_bitlocker = |handle: EFI_HANDLE| {
        let block_io = handle_protocol::<EFI_BLOCK_IO_PROTOCOL>(handle).ok()?;
        let media = block_io.media();
        if !(512..=4096).contains(&media.BlockSize) {
            return None;
        }
        let disk_io = handle_protocol::<EFI_DISK_IO_PROTOCOL>(handle)
            .map_err(|err| log_debug_status!(err, "Failed to get disk I/O protocol"))
            .ok()?;
        let mut magic = [0; 8];
        disk_io.read_disk(media.MediaId, 3, &mut magic).ok()?;
        (magic == *b"-FVE-FS-").then_some(())
    };
    if !locate_handles::<EFI_BLOCK_IO_PROTOCOL>()?
        .into_iter()
        .any(|h| has_bitlocker(h).is_some())
    {
        return Err(EFI_NOT_FOUND);
    }

    let vendor = &EFI_GLOBAL_VARIABLE_GUID;
    let boot_order = efivar_get_raw(vendor, u!("BootOrder"))?;
    let (boot_order, incomplete) = boot_order.as_chunks::<2>();
    if !incomplete.is_empty() {
        // Upstream returns this, too.
        return Ok(());
    }
    for number in boot_order {
        let name = xasprintf!("Boot{:04x}", u16::from_le_bytes(*number));
        // An EFI_LOAD_OPTION: attributes, a length, and the description
        let is_windows = efivar_get_raw(vendor, &name).is_ok_and(|option| {
            let description = u!("Windows Boot Manager").as_bytes_with_nul();
            option.get(6..).is_some_and(|d| d.starts_with(description))
        });
        if is_windows {
            efivar_set_raw(vendor, u!("BootNext"), number, EFI_VARIABLE_NON_VOLATILE)?;
            super::reset(EfiResetWarm);
        }
    }
    Err(EFI_NOT_FOUND)
}

/// `OpenProtocol()`, which unlike `HandleProtocol()` says who wants to know.
fn open_protocol<P: Protocol>(handle: EFI_HANDLE, agent: EFI_HANDLE) -> Result<Interface<P>> {
    let mut p = ptr::null_mut();
    // SAFETY: there is a place for the result, and the firmware checks the handles.
    unsafe {
        (BS().OpenProtocol)(
            handle,
            &P::GUID,
            &raw mut p,
            agent,
            EFI_HANDLE::NULL,
            EFI_OPEN_PROTOCOL_GET_PROTOCOL,
        )
    }
    .ok()?;
    // SAFETY: the trait says that its type is right.
    unsafe { Interface::new(p.cast()) }.ok_or(EFI_NOT_FOUND)
}
