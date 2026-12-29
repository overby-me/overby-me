//! `src/boot/stub.c`: systemd-stub, the program in a unified kernel image that starts the kernel in it, with the command line, the initrds and
//! the device tree of the image, and with what is next to it on the ESP.

use alloc::borrow::Cow;
use alloc::vec::Vec;

use crate::boot_secret::prepare_boot_secret;
use crate::config::GIT_VERSION;
use crate::console::cmdline_append_console;
use crate::cpio::*;
use crate::device_path_util::{device_path_to_str, make_file_device_path};
use crate::devicetree::{devicetree_install_from_memory, devicetree_state};
use crate::efi::*;
use crate::efi_efivars::*;
use crate::efi_log::log_set_max_level_from_smbios;
use crate::efi_string::*;
use crate::export_vars::export_common_variables;
use crate::firmware::handle_protocol;
use crate::graphics::graphics_mode;
use crate::initrd::{combine_initrds, initrd_read_previous};
use crate::linux::linux_exec;
use crate::measure::*;
use crate::measure_smbios::measure_smbios;
use crate::part_discovery::{ESP_GUID, disk_get_part_uuid, partition_open};
use crate::pe::*;
use crate::proto::file_io::{File, FileInfo};
use crate::proto::loaded_image::LoadedImage;
use crate::proto::shell_parameters::EFI_SHELL_PARAMETERS_PROTOCOL;
use crate::random_seed::process_random_seed;
use crate::secure_boot::secure_boot_enabled;
use crate::shim::shim_load_image;
use crate::smbios::smbios_find_oem_string;
use crate::splash::graphics_splash;
use crate::tpm2_pcr::*;
use crate::uki::{UNIFIED_SECTIONS, UnifiedSection};
use crate::url_discovery::disk_get_url;
use crate::util::*;
use crate::vmm::is_confidential_vm;

/// The initrds that become one, in this order.
#[derive(Clone, Copy)]
enum InitrdIndex {
    /// From the image
    Ucode,
    /// What somebody has registered before us
    Previous,
    /// From the image
    Base,
    Credential,
    GlobalCredential,
    Sysext,
    GlobalSysext,
    Confext,
    GlobalConfext,
    Pcrsig,
    Pcrpkey,
    Osrel,
    Profile,
    BootSecret,
}

const INITRD_MAX: usize = InitrdIndex::BootSecret as usize + 1;

/// Those from the image are borrowed. What is not there is empty.
type Initrds = [Cow<'static, [u8]>; INITRD_MAX];

/// Whether everything was measured that there was to measure. None as long as there was nothing.
type Measured = Option<bool>;

fn combine_measured_flag(value: &mut Measured, measured: bool) {
    *value = Some(value.unwrap_or(true) && measured);
}

/// What was measured into which PCR.
#[derive(Default)]
struct AllMeasured {
    sections: Measured,
    parameters: Measured,
    sysext: Measured,
    confext: Measured,
}

/// The image that we are a part of, and where its sections for the selected profile are.
struct Uki {
    loaded_image: LoadedImage,
    sections: Vec<PeSectionVector>,
}

impl Uki {
    fn section(&self, section: UnifiedSection) -> Option<&'static [u8]> {
        section_of(self.loaded_image, &self.sections, section)
    }
}

/// None if there is no such section. An empty one is the same.
fn section_of<'a>(
    loaded_image: LoadedImage,
    sections: &[PeSectionVector],
    section: UnifiedSection,
) -> Option<&'a [u8]> {
    sections[section as usize].data(loaded_image.image())
}

fn mangle_section(section: &[u8]) -> CString16 {
    mangle_stub_cmdline(&xstr8_to_16(section))
}

/// Appends `more` with a space before it.
fn append(cmdline: &mut Option<CString16>, more: CString16) {
    *cmdline = Some(match cmdline.take() {
        Some(old) if !old.is_empty() => concat16!(old, " ", more),
        _ => more,
    });
}

fn export_stub_variables(loaded_image: LoadedImage, profile: u32) {
    const STUB_FEATURES: u64 = stub_feature::REPORT_BOOT_PARTITION
        | stub_feature::PICK_UP_CREDENTIALS
        | stub_feature::PICK_UP_SYSEXTS
        | stub_feature::PICK_UP_CONFEXTS
        | stub_feature::THREE_PCRS
        | stub_feature::RANDOM_SEED
        | stub_feature::CMDLINE_ADDONS
        | stub_feature::CMDLINE_SMBIOS
        | stub_feature::DEVICETREE_ADDONS
        | stub_feature::MULTI_PROFILE_UKI
        | stub_feature::REPORT_STUB_PARTITION
        | stub_feature::REPORT_URL
        | stub_feature::SMBIOS_MEASURED;

    // These are ours, so whatever is there is replaced.
    let export = |name: &CStr16, value: &CStr16| {
        let _ = efivar_set_str16(&LOADER_GUID, name, value, 0);
    };
    export(u!("StubInfo"), u!("systemd-stub ", GIT_VERSION));
    let _ = efivar_set_uint64_le(&LOADER_GUID, u!("StubFeatures"), STUB_FEATURES, 0);
    let _ = efivar_set_uint64_str16(&LOADER_GUID, u!("StubProfile"), profile.into(), 0);

    let device = loaded_image.DeviceHandle;
    if !device.is_null() {
        if let Some(uuid) = disk_get_part_uuid(device) {
            export(u!("StubDevicePartUUID"), &uuid);
        }
        if let Some(url) = disk_get_url(device) {
            export(u!("StubDeviceURL"), &url);
        }
    }
    if let Some(s) = loaded_image
        .file_path()
        .and_then(|path| device_path_to_str(&path).ok())
    {
        export(u!("StubImageIdentifier"), &s);
    }
}

/// "@5 foo" is profile 5 with the command line "foo". Only one space goes away: whoever puts a profile before a command line should get the
/// same measurement of the rest.
fn parse_profile_from_cmdline(cmdline: &[u16]) -> Option<(u32, &[u16])> {
    let number = cmdline.strip_prefix(&[u16::from(b'@')])?;
    let (u, tail) = parse_number_tail(number)?;
    let profile = u32::try_from(u).ok()?;
    match tail {
        [] => Some((profile, tail)),
        [c, rest @ ..] if *c == u16::from(b' ') => Some((profile, rest)),
        _ => None,
    }
}

/// "@5"
fn parse_profile_from_argument(arg: &[u16]) -> Option<u32> {
    let number = arg.strip_prefix(&[u16::from(b'@')])?;
    u32::try_from(parse_number(number)?).ok()
}

/// The profile and the command line in the options of the image. Some firmware has binary data there, then there is neither.
fn process_load_options(load_options: &[u8]) -> (u32, Option<CString16>) {
    let units: Vec<u16> = load_options
        .as_chunks::<2>()
        .0
        .iter()
        .map(|u| u16::from_le_bytes(*u))
        .collect();
    let units = cut(&units);
    if load_options.len() < 2 || units.iter().any(|c| *c <= 0x1f) {
        return (0, None);
    }
    let (profile, cmdline) = parse_profile_from_cmdline(units).unwrap_or((0, units));
    let cmdline = CString16::from_units(cmdline);
    (profile, Some(mangle_stub_cmdline(&cmdline)))
}

/// The same for arguments, the first of which is the name of the program.
fn process_shell_arguments(argv: &[CString16]) -> (u32, Option<CString16>) {
    let mut arguments = argv.get(1..).unwrap_or_default();
    let mut profile = 0;
    if let [first, rest @ ..] = arguments
        && let Some(n) = parse_profile_from_argument(first)
    {
        (profile, arguments) = (n, rest);
    }
    let mut cmdline = None;
    if let [first, rest @ ..] = arguments {
        let mut s = first.clone();
        for arg in rest {
            s = concat16!(s, " ", arg);
        }
        cmdline = Some(s);
    }
    (profile, cmdline)
}

fn process_arguments(
    stub_image: EFI_HANDLE,
    loaded_image: LoadedImage,
) -> (u32, Option<CString16>) {
    // The options of a program that was started from the UEFI shell begin with its path. But the shell has a protocol with the arguments.
    match handle_protocol::<EFI_SHELL_PARAMETERS_PROTOCOL>(stub_image) {
        Ok(shell) => process_shell_arguments(&shell.arguments()),
        Err(_) => process_load_options(loaded_image.load_options()),
    }
}

fn load_addons_from_dir(root: &File, prefix: &CStr16) -> Result<Vec<CString16>> {
    let mut items = Vec::new();
    let extra_dir = match open_directory(root, prefix) {
        Ok(dir) => dir,
        Err(EFI_NOT_FOUND) => return Ok(items),
        Err(err) => {
            return Err(log_error_status!(
                err,
                "Failed to open addons directory '{prefix}'"
            ));
        }
    };
    let mut dirent = FileInfo::new();
    while readdir(&extra_dir, &mut dirent)
        .map_err(|err| log_error_status!(err, "Failed to read addons directory of loaded image"))?
    {
        let name = dirent.FileName();
        if name.first() == Some(&b'.'.into())
            || dirent.is_directory()
            || !is_ascii(name)
            // Linux allows no longer name.
            || name.len() > 255
            || endswith_no_case(name, u!(".addon.efi")).is_none()
        {
            continue;
        }
        items.push(name.to_cstring16());
    }
    Ok(items)
}

/// A section of an addon, and the name of the file that it is from.
struct NamedAddon {
    filename: CString16,
    blob: Vec<u8>,
}

/// What all addons together have.
#[derive(Default)]
struct Addons {
    cmdline: Option<CString16>,
    devicetree: Vec<NamedAddon>,
    initrd: Vec<NamedAddon>,
    ucode: Vec<NamedAddon>,
}

fn install_addon_devicetrees(
    dt_state: &mut devicetree_state,
    addons: &[NamedAddon],
    parameters_measured: &mut Measured,
) {
    for a in addons {
        if let Err(err) = devicetree_install_from_memory(dt_state, &a.blob) {
            log_error_status!(err, "Error loading addon devicetree, ignoring");
            continue;
        }
        if !measure_addon(a, DEVICETREE_ADDON_EVENT_TAG_ID, "DTB", parameters_measured) {
            return;
        }
    }
}

/// False if that failed.
fn measure_addon(a: &NamedAddon, event_id: u32, kind: &str, measured: &mut Measured) -> bool {
    match tpm_log_tagged_event(TPM2_PCR_KERNEL_CONFIG, &a.blob, event_id, &a.filename) {
        Ok(m) => {
            combine_measured_flag(measured, m);
            true
        }
        Err(err) => {
            log_error_status!(
                err,
                "Unable to extend PCR {} with {kind} addon '{}'",
                TPM2_PCR_KERNEL_CONFIG,
                a.filename
            );
            false
        }
    }
}

/// Measures the addons and appends their initrds. After a failure nothing more is appended: what was not measured is not used.
fn measure_and_append_addons(
    all_initrds: &mut Vec<Cow<'static, [u8]>>,
    addons: impl IntoIterator<Item = NamedAddon>,
    event_id: u32,
    kind: &str,
    measured: &mut Measured,
) {
    for a in addons {
        if !measure_addon(&a, event_id, kind, measured) {
            return;
        }
        all_initrds.push(a.blob.into());
    }
}

fn cmdline_append_and_measure_addons(
    cmdline_addon: Option<&CString16>,
    cmdline_append: &mut Option<CString16>,
    parameters_measured: &mut Measured,
) {
    let Some(copy) = cmdline_addon.map(|c| mangle_stub_cmdline(c)) else {
        return;
    };
    measure_and_append_cmdline(copy, cmdline_append, parameters_measured);
}

fn measure_and_append_cmdline(
    more: CString16,
    cmdline: &mut Option<CString16>,
    parameters_measured: &mut Measured,
) {
    if more.is_empty() {
        return;
    }
    let m = tpm_log_load_options(&more).unwrap_or(false);
    combine_measured_flag(parameters_measured, m);
    append(cmdline, more);
}

/// Whoever has registered it has measured it, too.
fn acquire_previous_initrd(initrds: &mut Initrds) {
    match initrd_read_previous() {
        Ok(initrd) => {
            log_debug!(
                "Successfully loaded previously registered initrd ({} bytes).",
                initrd.len()
            );
            initrds[InitrdIndex::Previous as usize] = initrd.into();
        }
        Err(EFI_NOT_FOUND) => log_debug!("No previous initrd registered."),
        Err(_) => log_warning!("Failed to read previously registered initrd, ignoring."),
    }
}

/// Adds what the addons in a directory have.
fn load_addons(
    stub_image: EFI_HANDLE,
    loaded_image: LoadedImage,
    prefix: &CStr16,
    uname: Option<&[u8]>,
    addons: &mut Addons,
) -> Result {
    let device = loaded_image.DeviceHandle;
    if device.is_null() {
        return Ok(());
    }
    let root = match open_volume(device) {
        Ok(root) => root,
        // A boot loader that does not implement the file system protocol for its device.
        Err(EFI_UNSUPPORTED) => return Ok(()),
        Err(err) => return Err(log_error_status!(err, "Unable to open root directory")),
    };

    let mut items = load_addons_from_dir(&root, prefix)?;
    // The order in the directory is arbitrary, that of the measurements must not be.
    sort_pointer_array(&mut items, Ord::cmp);

    for item in items {
        let addon_spath = concat16!(prefix, "\\", item);
        let addon_path = make_file_device_path(device, &addon_spath)
            .map_err(|err| log_error_status!(err, "Error making device path for {addon_spath}"))?;

        // The addon can be signed for the firmware or for shim, and there may be no shim.
        let addon = match shim_load_image(stub_image, &addon_path, false) {
            Ok(addon) => addon,
            Err(err) => {
                log_error_status!(
                    err,
                    "Failed to read '{item}' from '{addon_spath}', ignoring"
                );
                continue;
            }
        };
        let loaded_addon = LoadedImage::of(addon.handle())
            .map_err(|err| log_error_status!(err, "Failed to find protocol in {item}"))?;
        load_addon(loaded_addon, &item, uname, addons);
    }
    Ok(())
}

/// Copies the sections of one addon, which is not going to stay loaded.
fn load_addon(
    loaded_addon: LoadedImage,
    filename: &CString16,
    uname: Option<&[u8]>,
    addons: &mut Addons,
) {
    use UnifiedSection::*;

    let sections = match pe_memory_locate_sections(loaded_addon.image(), &UNIFIED_SECTIONS) {
        Ok(sections) => sections,
        Err(err) => {
            log_error_status!(
                err,
                "Unable to locate embedded .cmdline/.dtb/.dtbauto/.efifw/.initrd/.ucode sections in {filename}, ignoring"
            );
            return;
        }
    };
    let section = |s| section_of(loaded_addon, &sections, s);

    if [Cmdline, Dtb, Dtbauto, Initrd, Ucode]
        .into_iter()
        .all(|s| section(s).is_none())
    {
        log_debug!(
            "No applicable .cmdline/.dtb/.dtbauto/.initrd/.ucode sections found in {filename}, ignoring."
        );
        return;
    }
    if section(Linux).is_some() {
        log_error!("{filename} is a UKI, not an addon, ignoring.");
        return;
    }
    // For addons that only fit to one kernel.
    if let (Some(uname), Some(addon_uname)) = (uname, section(Uname))
        && !strneq(uname, addon_uname, addon_uname.len())
    {
        log_error!(".uname mismatch between {filename} and UKI, ignoring");
        return;
    }

    if let Some(cmdline) = section(Cmdline) {
        append(&mut addons.cmdline, mangle_section(cmdline));
    }
    let named = |blob: &[u8]| NamedAddon {
        filename: filename.clone(),
        blob: blob.to_vec(),
    };
    let devicetree = section(Dtbauto).or_else(|| section(Dtb));
    addons.devicetree.extend(devicetree.map(named));
    addons.initrd.extend(section(Initrd).map(named));
    addons.ucode.extend(section(Ucode).map(named));
}

/// Like systemd-boot does, unless that has done it already.
fn refresh_random_seed(loaded_image: LoadedImage) {
    if loaded_image.DeviceHandle.is_null() {
        return;
    }
    let features = efivar_get_uint64_le(&LOADER_GUID, u!("LoaderFeatures")).unwrap_or(0);
    if features & loader_feature::RANDOM_SEED != 0 {
        return;
    }
    // Without a seed the system starts as well.
    if let Ok((_, esp_dir)) = partition_open(&ESP_GUID, loaded_image.DeviceHandle) {
        let _ = process_random_seed(&esp_dir);
    }
}

/// Measures what is in the image into a PCR where nobody else measures anything, so that its value can be calculated in advance.
fn measure_sections(uki: &Uki, sections_measured: &mut Measured) {
    for section in UnifiedSection::ALL {
        let Some(data) = uki.section(section).filter(|_| section.measure()) else {
            continue;
        };
        let name = section.name();
        let name_with_nul = [name.as_bytes(), &[0]].concat();
        for buffer in [&name_with_nul[..], data] {
            let m = tpm_log_ipl_event_ascii(TPM2_PCR_KERNEL_BOOT, buffer, name).unwrap_or(false);
            combine_measured_flag(sections_measured, m);
        }
    }
}

fn cmdline_append_and_measure_smbios(
    cmdline: &mut Option<CString16>,
    parameters_measured: &mut Measured,
) {
    // The host has written these. It is not trusted there, and the attestation does not cover them.
    if is_confidential_vm() {
        return;
    }
    let Some(extra) = smbios_find_oem_string(b"io.systemd.stub.kernel-cmdline-extra=", None) else {
        return;
    };
    // They are in PCR 1 too, but what else is in there nobody can foresee.
    measure_and_append_cmdline(mangle_section(extra), cmdline, parameters_measured);
}

/// Archives of the files next to the image, and of those for all images.
fn generate_sidecar_initrds(
    loaded_image: LoadedImage,
    initrds: &mut Initrds,
    measured: &mut AllMeasured,
) {
    let credentials = Some(u!("\\loader\\credentials"));
    let extensions = Some(u!("\\loader\\extensions"));
    let cred = u!(".cred");
    // It should be ".sysext.raw", but older versions took all of these.
    let raw = u!(".raw");
    let confext = u!(".confext.raw");

    // Whether it was measured, or None if that failed.
    let mut pack = |index, dir, suffix, exclude, target, description| {
        let (buffer, m) = pack_cpio(
            loaded_image,
            dir,
            Some(suffix),
            exclude,
            target,
            Some(description),
        )
        .ok()?;
        initrds[index as usize] = buffer.into();
        Some(m)
    };
    let parameters = [
        pack(
            InitrdIndex::Credential,
            None,
            cred,
            None,
            &cpio_target_credentials,
            u!("Credentials initrd"),
        ),
        pack(
            InitrdIndex::GlobalCredential,
            credentials,
            cred,
            None,
            &cpio_target_global_credentials,
            u!("Global credentials initrd"),
        ),
    ];
    let sysext = [
        pack(
            InitrdIndex::Sysext,
            None,
            raw,
            Some(confext),
            &cpio_target_sysext,
            u!("System extension initrd"),
        ),
        pack(
            InitrdIndex::GlobalSysext,
            extensions,
            raw,
            Some(confext),
            &cpio_target_global_sysext,
            u!("Global system extension initrd"),
        ),
    ];
    let confext = [
        pack(
            InitrdIndex::Confext,
            None,
            confext,
            None,
            &cpio_target_confext,
            u!("Configuration extension initrd"),
        ),
        pack(
            InitrdIndex::GlobalConfext,
            extensions,
            confext,
            None,
            &cpio_target_global_confext,
            u!("Global configuration extension initrd"),
        ),
    ];
    for (flag, all) in [
        (&mut measured.parameters, parameters),
        (&mut measured.sysext, sysext),
        (&mut measured.confext, confext),
    ] {
        for m in all.into_iter().flatten() {
            combine_measured_flag(flag, m);
        }
    }
}

/// Sections that the system wants to see as files. They are not measured as such: .pcrsig cannot be, and the others were as sections.
fn generate_embedded_initrds(uki: &Uki, initrds: &mut Initrds) {
    for (section, index, filename) in [
        (
            UnifiedSection::Pcrsig,
            InitrdIndex::Pcrsig,
            u!("tpm2-pcr-signature.json"),
        ),
        (
            UnifiedSection::Pcrpkey,
            InitrdIndex::Pcrpkey,
            u!("tpm2-pcr-public-key.pem"),
        ),
        (UnifiedSection::Profile, InitrdIndex::Profile, u!("profile")),
        (UnifiedSection::Osrel, InitrdIndex::Osrel, u!("os-release")),
    ] {
        if let Some(data) = uki.section(section) {
            pack_literal(data, &cpio_target_meta, filename, index, initrds);
        }
    }
}

fn pack_literal(
    data: &[u8],
    target: &CpioTarget,
    filename: &CStr16,
    index: InitrdIndex,
    initrds: &mut Initrds,
) {
    if let Ok((buffer, _)) = pack_cpio_literal(data, target, filename, None) {
        initrds[index as usize] = buffer.into();
    }
}

fn lookup_embedded_initrds(uki: &Uki, initrds: &mut Initrds) {
    for (section, index) in [
        (UnifiedSection::Initrd, InitrdIndex::Base),
        (UnifiedSection::Ucode, InitrdIndex::Ucode),
    ] {
        if let Some(data) = uki.section(section) {
            initrds[index as usize] = data.into();
        }
    }
}

/// Tells the system which PCRs were used, if everything was measured.
fn export_pcr_variables(measured: &AllMeasured) {
    for (measured, name, pcr) in [
        (
            measured.sections,
            u!("StubPcrKernelImage"),
            TPM2_PCR_KERNEL_BOOT,
        ),
        (
            measured.parameters,
            u!("StubPcrKernelParameters"),
            TPM2_PCR_KERNEL_CONFIG,
        ),
        (
            measured.sysext,
            u!("StubPcrInitRDSysExts"),
            TPM2_PCR_SYSEXTS,
        ),
        (
            measured.confext,
            u!("StubPcrInitRDConfExts"),
            TPM2_PCR_KERNEL_CONFIG,
        ),
    ] {
        if measured == Some(true) {
            let _ = efivar_set_uint64_str16(&LOADER_GUID, name, pcr.into(), 0);
        }
    }
}

fn install_embedded_devicetree(uki: &Uki, dt_state: &mut devicetree_state) {
    // The one that was chosen for this machine comes first.
    let dtb = uki
        .section(UnifiedSection::Dtbauto)
        .or_else(|| uki.section(UnifiedSection::Dtb));
    if let Some(Err(err)) = dtb.map(|dtb| devicetree_install_from_memory(dt_state, dtb)) {
        log_error_status!(err, "Error loading embedded devicetree, ignoring");
    }
}

fn load_all_addons(image: EFI_HANDLE, loaded_image: LoadedImage, uname: Option<&[u8]>) -> Addons {
    let mut addons = Addons::default();
    if let Err(err) = load_addons(
        image,
        loaded_image,
        u!("\\loader\\addons"),
        uname,
        &mut addons,
    ) {
        log_error_status!(err, "Error loading global addons, ignoring");
    }
    // Some boot loaders do not say which file the image is from.
    if let Some(dropin_dir) = get_extra_dir(loaded_image.file_path().as_deref())
        && let Err(err) = load_addons(image, loaded_image, &dropin_dir, uname, &mut addons)
    {
        log_error_status!(err, "Error loading UKI-specific addons, ignoring");
    }
    addons
}

/// Finds the sections of the base profile, and those of the selected one, which replace them.
fn find_sections(loaded_image: LoadedImage, profile: u32) -> Result<Vec<PeSectionVector>> {
    let image = loaded_image.image();
    let (section_table, size_in_memory) = pe_section_table_from_base(image)
        .map_err(|err| log_error_status!(err, "Unable to locate PE section table"))?;
    let mut sections = alloc::vec![PeSectionVector::default(); UNIFIED_SECTIONS.len()];
    let mut locate = |profile| {
        pe_locate_profile_sections(
            &section_table,
            &UNIFIED_SECTIONS,
            profile,
            Some(image),
            size_in_memory,
            &mut sections,
        )
    };
    locate(None)
        .map_err(|err| log_error_status!(err, "Unable to locate embedded base PE sections"))?;
    // In upstream this number stands for the base profile.
    if profile != u32::MAX {
        match locate(Some(profile)) {
            // An image without profiles has the first one nevertheless.
            Err(EFI_NOT_FOUND) if profile == 0 => {}
            r => r.map_err(|err| {
                log_error_status!(err, "Unable to locate embedded per-profile PE sections")
            })?,
        }
    }
    Ok(sections)
}

/// Decides between the command line that we were given and that in the image, and measures the former.
fn settle_command_line(
    uki: &Uki,
    cmdline: &mut Option<CString16>,
    parameters_measured: &mut Measured,
) {
    if let Some(custom) = cmdline
        && !custom.is_empty()
    {
        if secure_boot_enabled()
            && (uki.section(UnifiedSection::Cmdline).is_some() || is_confidential_vm())
        {
            *cmdline = None;
        } else {
            // systemd-boot may have done that already, but other boot loaders have not.
            let m = tpm_log_load_options(custom).unwrap_or(false);
            combine_measured_flag(parameters_measured, m);
        }
    }
    if cmdline.as_ref().is_none_or(|c| c.is_empty()) {
        *cmdline = uki.section(UnifiedSection::Cmdline).map(mangle_section);
    }
}

fn measure_profile(profile: u32, parameters_measured: &mut Measured) {
    // Without a profile nothing was measured before there were any, and it stays like that.
    if profile == 0 {
        return;
    }
    let s = xasprintf!("{profile}");
    let m = tpm_log_tagged_event(
        TPM2_PCR_KERNEL_CONFIG,
        s.as_bytes_with_nul(),
        UKI_PROFILE_EVENT_TAG_ID,
        &s,
    );
    combine_measured_flag(parameters_measured, m.unwrap_or(false));
}

/// Does not return if everything goes well.
pub fn run(image: EFI_HANDLE) -> Result {
    let mut measured = AllMeasured::default();
    let mut dt_state = devicetree_state::default();

    log_set_max_level_from_smbios();

    let loaded_image = LoadedImage::of(image)
        .map_err(|err| log_error_status!(err, "Error getting a LoadedImageProtocol handle"))?;
    let (profile, mut cmdline) = process_arguments(image, loaded_image);
    let uki = Uki {
        loaded_image,
        sections: find_sections(loaded_image, profile)?,
    };
    let kernel = uki
        .section(UnifiedSection::Linux)
        .ok_or_else(|| log_error_synthetic!(EFI_NOT_FOUND, "Image lacks .linux section."))?;

    measure_profile(profile, &mut measured.parameters);
    measure_sections(&uki, &mut measured.sections);

    // As early as possible, but not before it is measured
    if let Some(splash) = uki.section(UnifiedSection::Splash) {
        let _ = graphics_splash(splash);
    }

    refresh_random_seed(loaded_image);
    let boot_secret = prepare_boot_secret(loaded_image, uki.section(UnifiedSection::Osrel))
        .ok()
        .flatten();

    settle_command_line(&uki, &mut cmdline, &mut measured.parameters);

    // The command line goes from what is built in to what is most dynamic: the image, addons for all images, those for this one, SMBIOS.
    let uname = uki.section(UnifiedSection::Uname);
    let addons = load_all_addons(image, loaded_image, uname);
    let parameters_measured = &mut measured.parameters;
    cmdline_append_and_measure_addons(addons.cmdline.as_ref(), &mut cmdline, parameters_measured);
    cmdline_append_and_measure_smbios(&mut cmdline, parameters_measured);
    cmdline_append_console(&mut cmdline);

    export_common_variables(loaded_image);
    export_stub_variables(loaded_image, profile);

    measure_smbios();

    install_embedded_devicetree(&uki, &mut dt_state);
    install_addon_devicetrees(&mut dt_state, &addons.devicetree, &mut measured.parameters);

    let mut initrds = Initrds::default();
    acquire_previous_initrd(&mut initrds);
    generate_sidecar_initrds(loaded_image, &mut initrds, &mut measured);
    generate_embedded_initrds(&uki, &mut initrds);
    if let Some(secret) = boot_secret {
        pack_literal(
            &secret[..],
            &cpio_target_meta_secret,
            u!("boot-secret"),
            InitrdIndex::BootSecret,
            &mut initrds,
        );
    }
    lookup_embedded_initrds(&uki, &mut initrds);

    // A file in a later initrd replaces one in an earlier one, so that addons win. With microcode the first one counts, thus the addons with
    // it are at the beginning, and from the last to the first.
    let mut all_initrds = Vec::new();
    measure_and_append_addons(
        &mut all_initrds,
        addons.ucode.into_iter().rev(),
        UCODE_ADDON_EVENT_TAG_ID,
        "UCODE",
        &mut measured.parameters,
    );
    all_initrds.extend(initrds);
    measure_and_append_addons(
        &mut all_initrds,
        addons.initrd,
        INITRD_ADDON_EVENT_TAG_ID,
        "INITRD",
        &mut measured.parameters,
    );
    all_initrds.retain(|i| !i.is_empty());

    export_pcr_variables(&measured);

    let mut combined = None;
    if all_initrds.len() > 1 {
        let all: Vec<&[u8]> = all_initrds.iter().map(|i| &**i).collect();
        combined =
            Some(combine_initrds(&all).map_err(|err| {
                log_error_status!(err, "Failed to allocate memory for the initrds")
            })?);
        // They can be large, and Linux may need the memory.
        all_initrds.clear();
    }
    let final_initrd = match &combined {
        Some((pages, size)) => &pages.as_slice()[..*size],
        None => all_initrds.first().map_or(&[][..], |i| i),
    };

    let r = linux_exec(image, cmdline.as_deref(), kernel, final_initrd);
    let _ = graphics_mode(false);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(s: &str) -> (u32, Option<alloc::string::String>) {
        let bytes: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let (profile, cmdline) = process_load_options(&bytes);
        (profile, cmdline.map(|c| alloc::format!("{c}")))
    }

    fn arguments(argv: &[&str]) -> (u32, Option<alloc::string::String>) {
        let argv: Vec<CString16> = argv.iter().map(|a| xstr8_to_16(a.as_bytes())).collect();
        let (profile, cmdline) = process_shell_arguments(&argv);
        (profile, cmdline.map(|c| alloc::format!("{c}")))
    }

    #[test]
    fn load_options() {
        let some = |s: &str| Some(s.into());
        for (input, expected) in [
            ("", (0, None)),
            ("\0foo", (0, some(""))),
            ("foo bar", (0, some("foo bar"))),
            ("  foo\u{7f}bar  \0baz", (0, some("foo bar"))),
            // Not a text
            ("foo\nbar", (0, None)),
            ("foo\0\nbar", (0, some("foo"))),
            ("@5", (5, some(""))),
            ("@5 foo", (5, some("foo"))),
            ("@5  foo", (5, some("foo"))),
            ("@4294967295 foo", (u32::MAX, some("foo"))),
            // Not a profile
            ("@4294967296 foo", (0, some("@4294967296 foo"))),
            ("@5foo", (0, some("@5foo"))),
            ("@ foo", (0, some("@ foo"))),
            (" @5 foo", (0, some("@5 foo"))),
        ] {
            assert_eq!(options(input), expected, "{input:?}");
        }
        // Half a character
        assert_eq!(process_load_options(b"a"), (0, None));
        assert_eq!(
            process_load_options(b"a\0b"),
            (0, Some(u!("a").to_cstring16()))
        );
    }

    #[test]
    fn shell_arguments() {
        let some = |s: &str| Some(s.into());
        for (argv, expected) in [
            (&[][..], (0, None)),
            (&["x.efi"], (0, None)),
            (&["x.efi", "@3"], (3, None)),
            (&["x.efi", "@3", "a", "b c"], (3, some("a b c"))),
            (&["x.efi", "@3x", " a"], (0, some("@3x  a"))),
            (&["x.efi", "a", "@3"], (0, some("a @3"))),
        ] {
            assert_eq!(arguments(argv), expected, "{argv:?}");
        }
    }

    #[test]
    fn measured_flag() {
        let combine = |all: &[bool]| {
            let mut value = None;
            all.iter()
                .for_each(|m| combine_measured_flag(&mut value, *m));
            value
        };
        assert_eq!(combine(&[]), None);
        assert_eq!(combine(&[true, true]), Some(true));
        assert_eq!(combine(&[true, false, true]), Some(false));
        assert_eq!(combine(&[false, true]), Some(false));
    }
}
