//! What an entry of the menu is, and where they come from: files of the boot loader specification (type 1), unified kernel images (type 2),
//! SMBIOS, other systems and tools that are found, and what systemd-boot does itself.

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use super::config::*;
use super::start::{call_boot_windows_bitlocker, call_image_start};
use super::{call_poweroff_system, call_reboot_into_firmware, call_reboot_system};
use crate::bcd::get_bcd_title;
use crate::bootspec::{OsRelease, bootspec_pick_name_version_sort_key};
use crate::config::EFI_MACHINE_TYPE_NAME;
use crate::efi::*;
use crate::efi_efivars::*;
use crate::efi_string::*;
use crate::firmware::locate_handles;
use crate::part_discovery::{XBOOTLDR_GUID, partition_open};
use crate::pe::*;
use crate::proto::file_io::*;
use crate::sbat::SD_MAGIC;
use crate::secure_boot::*;
use crate::smbios::smbios_find_oem_string;
use crate::uki::UNIFIED_PROFILES_MAX;
use crate::url_discovery::disk_get_url;
use crate::util::*;
use crate::vmm::is_confidential_vm;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoaderType {
    /// Another system or tool that was found
    Auto,
    /// Type 1 with the line "efi"
    Efi,
    /// Type 1 with the line "linux"
    Linux,
    /// Type 1 with the line "uki"
    Uki,
    /// Type 1 with the line "uki-url"
    UkiUrl,
    /// A file in \EFI\Linux
    Type2Uki,
    SecureBootKeys,
    Reboot,
    Poweroff,
    Fwsetup,
}

use LoaderType as T;

impl LoaderType {
    /// `LOADER_TYPE_ALLOW_EDITOR()`: whether the command line can be edited.
    pub fn allow_editor(self) -> bool {
        self.may_auto_select()
    }

    /// `LOADER_TYPE_ALLOW_EDITOR_IN_SB()`: and also with Secure Boot, where images only take the one they were signed with.
    pub fn allow_editor_in_sb(self) -> bool {
        matches!(self, T::Efi | T::Linux)
    }

    /// `LOADER_TYPE_MAY_AUTO_SELECT()`: whether it can be the default entry without somebody saying so.
    pub fn may_auto_select(self) -> bool {
        matches!(self, T::Efi | T::Linux | T::Uki | T::UkiUrl | T::Type2Uki)
    }

    /// `LOADER_TYPE_BUMP_COUNTERS()`: whether boots are counted. The system has to find the file to say that it was good.
    fn bump_counters(self) -> bool {
        self.process_random_seed()
    }

    /// `LOADER_TYPE_PROCESS_RANDOM_SEED()`: Linux, and nothing else, uses it.
    pub fn process_random_seed(self) -> bool {
        matches!(self, T::Linux | T::Uki | T::Type2Uki)
    }

    /// `LOADER_TYPE_SAVE_ENTRY()`: whether "@saved" can be this one.
    pub fn save_entry(self) -> bool {
        self == T::Auto || self.may_auto_select()
    }

    /// `LOADER_TYPE_IS_INTERNAL()`: whether we do it ourselves.
    pub fn is_internal(self) -> bool {
        !self.save_entry()
    }
}

/// Boot counting: what the name of a file says about it.
pub struct Tries {
    pub left: u32,
    pub done: u32,
    pub directory: CString16,
    pub current_name: CString16,
    /// What it is called when one more try is gone.
    pub next_name: CString16,
}

/// Starts an entry, and returns if that did not work or its program has ended.
pub type Call = fn(&BootEntry, &File, EFI_HANDLE) -> Result;

pub struct BootEntry {
    /// Unique, most often the name of the file, with the profile behind it if there is one.
    pub id: CString16,
    /// Only there if the ID has one.
    pub id_without_profile: Option<CString16>,
    /// The title that is shown. No other entry has the same.
    pub title_show: CString16,
    pub title: Option<CString16>,
    pub sort_key: Option<CString16>,
    pub version: Option<CString16>,
    pub machine_id: Option<CString16>,
    /// NULL if we do it ourselves
    pub device: EFI_HANDLE,
    pub kind: LoaderType,
    pub loader: Option<CString16>,
    pub url: Option<CString16>,
    pub devicetree: Option<CString16>,
    pub options: Option<CString16>,
    /// The image has these options in it, and gets none from us.
    pub options_implied: bool,
    pub initrd: Vec<CString16>,
    pub extras: Vec<CString16>,
    /// The key in the menu, or 0
    pub key: u16,
    pub call: Call,
    pub tries: Option<Tries>,
    /// Where the keys for Secure Boot are
    pub directory: Option<CString16>,
    pub profile: u32,
}

impl BootEntry {
    pub fn new(kind: LoaderType, id: CString16, call: Call) -> Self {
        Self {
            id,
            id_without_profile: None,
            title_show: CString16::new(),
            title: None,
            sort_key: None,
            version: None,
            machine_id: None,
            device: EFI_HANDLE::NULL,
            kind,
            loader: None,
            url: None,
            devicetree: None,
            options: None,
            options_implied: false,
            initrd: Vec::new(),
            extras: Vec::new(),
            key: 0,
            call,
            tries: None,
            directory: None,
            profile: 0,
        }
    }
}

/// Finds the counters at the end of a name, "foo+LEFT-DONE.conf" or "foo+LEFT.conf", and the ID without them.
///
/// The names of a file are "foo+3.conf", "foo+2-1.conf", "foo+1-2.conf" and "foo+0-3.conf", which is the end.
pub fn boot_entry_parse_tries(
    directory: &CStr16,
    file: &CStr16,
    suffix: &CStr16,
) -> Option<(CString16, Tries)> {
    let small = |n: u64| u32::try_from(n).ok().filter(|n| *n <= i32::MAX as u32);
    let plus = file.iter().rposition(|c| *c == u16::from(b'+'))?;
    let (left, mut tail) = parse_number_tail(&file[plus + 1..])?;
    let left = small(left)?;
    let mut done = 0;
    if let [c, rest @ ..] = tail
        && *c == u16::from(b'-')
    {
        let n;
        (n, tail) = parse_number_tail(rest)?;
        done = small(n)?;
    }
    // Otherwise it is in the middle of the name.
    if !strcaseeq(tail, suffix) {
        return None;
    }
    let next = (left.saturating_sub(1), (done + 1).min(i32::MAX as u32));
    let tries = Tries {
        left,
        done,
        directory: directory.to_cstring16(),
        current_name: file.to_cstring16(),
        next_name: concat16!(file[..=plus], format_args!("{}-{}", next.0, next.1), suffix),
    };
    Some((concat16!(file[..plus], suffix), tries))
}

/// Renames the file of an entry that is about to be started, if its boots are counted.
pub fn boot_entry_bump_counters(entry: &mut BootEntry) -> Result {
    let Some(tries) = entry.tries.as_ref().filter(|_| entry.kind.bump_counters()) else {
        return Ok(());
    };
    let root = open_volume(entry.device)
        .map_err(|err| log_error_status!(err, "Error opening entry root path"))?;
    let old_path = concat16!(tries.directory, "\\", tries.current_name);

    let read_only = || {
        log_debug!("Boot entry '{old_path}' is read-only, skipping boot counter logic.");
        Ok(())
    };
    let handle = match root.open(&old_path, EFI_FILE_MODE_READ | EFI_FILE_MODE_WRITE, 0) {
        Err(err) if EFI_STATUS_IS_WRITE_REFUSED(err) => return read_only(),
        r => r.map_err(|err| log_error_status!(err, "Error opening boot entry '{old_path}'"))?,
    };
    let mut file_info = get_file_info(&handle)
        .map_err(|err| log_error_status!(err, "Error getting boot entry file info"))?;
    if file_info.is_read_only() {
        // Somebody wants it to stay as it is.
        return read_only();
    }

    file_info.set_file_name(&tries.next_name);
    handle.set_info(&file_info).map_err(|err| {
        log_error_status!(
            err,
            "Failed to rename '{old_path}' to '{}', ignoring",
            tries.next_name
        )
    })?;
    handle
        .flush()
        .map_err(|err| log_error_status!(err, "Error flushing boot entry file info"))?;

    // The system needs to know, because it takes the counter away when the boot was good.
    let new_path = concat16!(tries.directory, "\\", tries.next_name);
    let _ = efivar_set_str16(&LOADER_GUID, u!("LoaderBootCountPath"), &new_path, 0);

    // Of a type 2 entry this is the file that is going to be started.
    if entry.loader.as_ref() == Some(&old_path) {
        entry.loader = Some(new_path);
    }
    Ok(())
}

/// An entry that is described by lines of keys and values. None if it is bad, or not for this computer.
pub fn boot_entry_parse_type1(
    content: &[u8],
    id: CString16,
    origin: impl Fn() -> Option<CString16>,
    loaded_image_path: Option<&CStr16>,
) -> Option<BootEntry> {
    let mut e = BootEntry::new(T::Auto, id, call_image_start);
    let mut kind = None;
    let mut pos = 0;
    // The keys are also in `sd_boot_shared::bootspec`, for bootctl and others.
    while let Some((key, value)) = line_get_key_value(content, b" \t", &mut pos) {
        let text = || Some(xstr8_to_16(value));
        // Only one of these keys can be there, but more than once.
        let mut set_kind = |new| (*kind.get_or_insert(new) == new).then_some(());
        match key {
            b"title" => e.title = text(),
            b"sort-key" => e.sort_key = text(),
            b"version" => e.version = text(),
            b"machine-id" => e.machine_id = text(),
            b"profile" => match parse_number(value).and_then(|u| u32::try_from(u).ok()) {
                Some(profile) => e.profile = profile,
                None => log_warning!(
                    "Error parsing 'profile' entry option, ignoring: {}",
                    Str8(value)
                ),
            },
            b"linux" | b"uki" => {
                set_kind(if key == b"linux" { T::Linux } else { T::Uki })?;
                e.loader = Some(xstr8_to_path(value));
                e.key = b'l'.into();
            }
            b"uki-url" => {
                set_kind(T::UkiUrl)?;
                let url = xstr8_to_16(value);
                e.url = if url.starts_with(&[b':'.into()]) {
                    // Relative to where we are from. Without that the entry makes no sense. Upstream does not take the colon away.
                    url_replace_last_component(&origin()?, &url)
                } else {
                    Some(url)
                };
                e.key = b'l'.into();
            }
            b"efi" => {
                set_kind(T::Efi)?;
                let loader = xstr8_to_path(value);
                // That would be ourselves.
                if loaded_image_path.is_some_and(|p| strcaseeq(p, &loader)) {
                    return None;
                }
                e.loader = Some(loader);
            }
            b"architecture" => {
                if !strcaseeq(value, EFI_MACHINE_TYPE_NAME.as_bytes()) {
                    return None;
                }
            }
            b"devicetree" => e.devicetree = Some(xstr8_to_path(value)),
            b"initrd" => e.initrd.push(xstr8_to_path(value)),
            b"extra" => e.extras.push(xstr8_to_path(value)),
            b"options" => {
                let new = xstr8_to_16(value);
                e.options = Some(match e.options.take() {
                    Some(old) => concat16!(old, " ", new),
                    None => new,
                });
            }
            _ => {}
        }
    }
    e.kind = kind?;
    Some(e)
}

/// `path` is the directory of the file, None if it is not from a file.
fn boot_entry_add_type1(
    config: &mut Config,
    device: EFI_HANDLE,
    root_dir: &File,
    path: Option<&CStr16>,
    file: &CStr16,
    content: &[u8],
    loaded_image_path: Option<&CStr16>,
) {
    let origin = || disk_get_url(device);
    let id = file.to_cstring16();
    let Some(mut entry) = boot_entry_parse_type1(content, id, origin, loaded_image_path) else {
        return;
    };
    if let Some(loader) = &entry.loader
        && root_dir.open(loader, EFI_FILE_MODE_READ, 0).is_err()
    {
        return;
    }
    entry.device = device;
    if let Some((id, tries)) = path.and_then(|p| boot_entry_parse_tries(p, file, u!(".conf"))) {
        entry.id = id;
        entry.tries = Some(tries);
    }
    entry.id.make_lowercase();
    config_add_entry(config, entry);
}

fn valid_type1_filename(fname: &CStr16) -> bool {
    !fname.is_empty()
        && fname[0] != u16::from(b'.')
        && endswith_no_case(fname, u!(".conf")).is_some()
        && startswith_no_case(fname, u!("auto-")).is_none()
}

/// The files \loader\entries\*.conf
pub fn config_load_type1_entries(
    config: &mut Config,
    device: EFI_HANDLE,
    root_dir: &File,
    loaded_image_path: Option<&CStr16>,
) {
    let dropin_path = u!("\\loader\\entries");
    let Ok(entries_dir) = open_directory(root_dir, dropin_path) else {
        return;
    };
    let mut f = FileInfo::new();
    while readdir(&entries_dir, &mut f) == Ok(true) {
        let name = f.FileName();
        if f.is_directory() || !valid_type1_filename(name) {
            continue;
        }
        if let Ok(content) = file_read(&entries_dir, name, 0, 0) {
            boot_entry_add_type1(
                config,
                device,
                root_dir,
                Some(dropin_path),
                name,
                &content,
                loaded_image_path,
            );
        }
    }
}

/// Entries of type 1 that the host of a virtual machine has for us.
pub fn config_load_smbios_entries(
    config: &mut Config,
    device: EFI_HANDLE,
    root_dir: &File,
    loaded_image_path: Option<&CStr16>,
) {
    if is_confidential_vm() {
        // There it is not trusted.
        return;
    }
    let mut after = None;
    while let Some(extra) = smbios_find_oem_string(b"io.systemd.boot.entries-extra:", after) {
        after = Some(extra);
        let Some(eq) = strchr(extra, b'=') else {
            continue;
        };
        let fname = xstr8_to_16(&extra[..eq]);
        if valid_type1_filename(&fname) {
            boot_entry_add_type1(
                config,
                device,
                root_dir,
                None,
                &fname,
                &extra[eq + 1..],
                loaded_image_path,
            );
        }
    }
}

/// The order in the menu.
pub fn boot_entry_compare(a: &BootEntry, b: &BootEntry) -> Ordering {
    let bad = |e: &BootEntry| e.tries.as_ref().is_some_and(|t| t.left == 0);
    let version = |e: &BootEntry| e.version.as_ref().map_or(Vec::new(), |v| v.to_vec());
    let id = |e: &BootEntry| e.id_without_profile.as_ref().unwrap_or(&e.id).to_vec();
    let profile = |e: &BootEntry| if e.profile == u32::MAX { 0 } else { e.profile };

    // What has no tries left comes last, and what has a sort key before what has none.
    bad(a)
        .cmp(&bad(b))
        .then_with(|| a.sort_key.is_none().cmp(&b.sort_key.is_none()))
        .then_with(|| {
            if a.sort_key.is_none() || b.sort_key.is_none() {
                return Ordering::Equal;
            }
            // Installations of the same system stay together, newer versions first.
            a.sort_key
                .cmp(&b.sort_key)
                .then_with(|| a.machine_id.cmp(&b.machine_id))
                .then_with(|| strverscmp_improved(&version(b), &version(a)))
                .then_with(|| profile(a).cmp(&profile(b)))
        })
        // Most likely there is a version in the ID.
        .then_with(|| strverscmp_improved(&id(b), &id(a)))
        .then_with(|| {
            if a.id_without_profile.is_some() && b.id_without_profile.is_some() {
                profile(a).cmp(&profile(b))
            } else {
                Ordering::Equal
            }
        })
        // More tries that are left, and then fewer that are gone
        .then_with(|| match (&a.tries, &b.tries) {
            (Some(a), Some(b)) => b.left.cmp(&a.left).then(a.done.cmp(&b.done)),
            _ => Ordering::Equal,
        })
}

/// Marks the titles that more than one entry has. True if there are none.
fn entries_unique(entries: &[BootEntry], unique: &mut [bool]) -> bool {
    let mut is_unique = true;
    for i in 0..entries.len() {
        for k in i + 1..entries.len() {
            if entries[i].title_show == entries[k].title_show {
                unique[i] = false;
                unique[k] = false;
                is_unique = false;
            }
        }
    }
    is_unique
}

/// Makes titles that differ: with the version if necessary, then with the machine ID, and at last with the ID.
pub fn generate_boot_entry_titles(config: &mut Config) {
    for e in &mut config.entries {
        e.title_show = e.title.clone().unwrap_or_else(|| e.id.clone());
    }
    let additions: [fn(&BootEntry) -> Option<CString16>; 3] = [
        |e| e.version.clone(),
        |e| {
            e.machine_id
                .as_ref()
                .map(|m| CString16::from_units(&m[..m.len().min(8)]))
        },
        |e| Some(e.id.clone()),
    ];
    let mut unique = vec![true; config.entries.len()];
    for addition in additions {
        if entries_unique(&config.entries, &mut unique) {
            return;
        }
        for (e, unique) in config.entries.iter_mut().zip(&mut unique) {
            if !core::mem::replace(unique, true)
                && let Some(addition) = addition(e)
            {
                e.title_show = concat16!(e.title_show, " (", addition, ")");
            }
        }
    }
}

/// The whole list, for the system.
pub fn config_write_entries_to_variable(config: &Config) {
    let ids = config.entries.iter().map(|e| e.id.as_bytes_with_nul());
    let buffer = ids.collect::<Vec<_>>().concat();
    let _ = efivar_set_raw(&LOADER_GUID, u!("LoaderEntries"), &buffer, 0);
}

fn is_sd_boot(root_dir: &File, loader_path: &CStr16) -> bool {
    let read = || {
        let handle = root_dir.open(loader_path, EFI_FILE_MODE_READ, 0)?;
        let (section_table, size_in_memory) = pe_section_table_from_file(&handle)?;
        let mut vector = [PeSectionVector::default()];
        pe_locate_profile_sections(
            &section_table,
            &[".sdmagic"],
            None,
            None,
            size_in_memory,
            &mut vector,
        )?;
        if vector[0].memory_size != SD_MAGIC.len() {
            return Err(EFI_NOT_FOUND);
        }
        file_handle_read(&handle, vector[0].file_offset, vector[0].file_size)
    };
    read().is_ok_and(|content| content == SD_MAGIC)
}

/// What is special about a loader that we know.
struct AutoLoader {
    id: &'static CStr16,
    key: u8,
    title: CString16,
    path: &'static CStr16,
}

/// Adds an entry if there is such a file.
fn config_add_entry_loader_auto<'a>(
    config: &'a mut Config,
    device: EFI_HANDLE,
    root_dir: &File,
    loader: AutoLoader,
) -> Option<&'a mut BootEntry> {
    if !config.auto_entries || root_dir.open(loader.path, EFI_FILE_MODE_READ, 0).is_err() {
        return None;
    }
    let mut entry = BootEntry::new(T::Auto, loader.id.to_cstring16(), call_image_start);
    entry.title = Some(loader.title);
    entry.device = device;
    entry.loader = Some(loader.path.to_cstring16());
    entry.key = loader.key.into();
    config_add_entry(config, entry)
}

/// macOS can be on any file system.
fn config_add_entry_osx(config: &mut Config) {
    if !config.auto_entries {
        return;
    }
    for handle in locate_handles::<EFI_SIMPLE_FILE_SYSTEM_PROTOCOL>().unwrap_or_default() {
        let Ok(root) = open_volume(handle) else {
            continue;
        };
        let osx = AutoLoader {
            id: u!("auto-osx"),
            key: b'a',
            title: u!("macOS").to_cstring16(),
            path: u!("\\System\\Library\\CoreServices\\boot.efi"),
        };
        if config_add_entry_loader_auto(config, handle, &root, osx).is_some() {
            return;
        }
    }
}

fn config_add_entry_windows(config: &mut Config, device: EFI_HANDLE, root: &File) {
    if !config.auto_entries {
        return;
    }
    let bcd = file_read(root, u!("\\EFI\\Microsoft\\Boot\\BCD"), 0, 100 * 1024);
    let title = bcd.ok().and_then(|bcd| get_bcd_title(&bcd));
    let windows = AutoLoader {
        id: u!("auto-windows"),
        key: b'w',
        title: title.unwrap_or_else(|| u!("Windows Boot Manager").to_cstring16()),
        path: u!("\\EFI\\Microsoft\\Boot\\bootmgfw.efi"),
    };
    let reboot_for_bitlocker = config.reboot_for_bitlocker;
    if let Some(entry) = config_add_entry_loader_auto(config, device, root, windows)
        && reboot_for_bitlocker
    {
        entry.call = call_boot_windows_bitlocker;
    }
}

/// Other systems, and tools
pub fn config_add_auto_entries(
    config: &mut Config,
    device: EFI_HANDLE,
    root_dir: &File,
    loaded_image_path: Option<&CStr16>,
) {
    config_add_entry_osx(config);
    config_add_entry_windows(config, device, root_dir);
    let shell = AutoLoader {
        id: u!("auto-efi-shell"),
        key: b's',
        title: u!("EFI Shell").to_cstring16(),
        path: u!("\\shell", EFI_MACHINE_TYPE_NAME, ".efi"),
    };
    config_add_entry_loader_auto(config, device, root_dir, shell);

    // The default loader is most often ourselves, or shim, which starts GRUB*.EFI, and that is us then.
    let default = AutoLoader {
        id: u!("auto-efi-default"),
        key: 0,
        title: u!("EFI Default Loader").to_cstring16(),
        path: u!("\\EFI\\BOOT\\BOOT", EFI_MACHINE_TYPE_NAME, ".efi"),
    };
    let grub = u!("\\EFI\\BOOT\\GRUB", EFI_MACHINE_TYPE_NAME, ".EFI");
    if config.auto_entries
        && !loaded_image_path.is_some_and(|p| strcaseeq(p, default.path))
        && !is_sd_boot(root_dir, default.path)
        && !is_sd_boot(root_dir, grub)
    {
        config_add_entry_loader_auto(config, device, root_dir, default);
    }
}

/// `boot_entry_add_type2()`, the part that reads os-release(5).
pub fn parse_osrel(content: &[u8]) -> OsRelease {
    let mut os = OsRelease::default();
    let mut pos = 0;
    while let Some((key, value)) = line_get_key_value(content, b"=", &mut pos) {
        let field = match key {
            b"PRETTY_NAME" => &mut os.PRETTY_NAME,
            b"IMAGE_ID" => &mut os.IMAGE_ID,
            b"NAME" => &mut os.NAME,
            b"ID" => &mut os.ID,
            b"IMAGE_VERSION" => &mut os.IMAGE_VERSION,
            b"VERSION" => &mut os.VERSION,
            b"VERSION_ID" => &mut os.VERSION_ID,
            b"BUILD_ID" => &mut os.BUILD_ID,
            _ => continue,
        };
        *field = Some(xstr8_to_16(value));
    }
    os
}

const SECTION_CMDLINE: usize = 0;
const SECTION_OSREL: usize = 1;
const SECTION_PROFILE: usize = 2;
const SECTION_NAMES: [&str; 3] = [".cmdline", ".osrel", ".profile"];

/// Adds an entry for each profile of an image.
fn boot_entry_add_type2(
    config: &mut Config,
    device: EFI_HANDLE,
    dir: &File,
    path: &CStr16,
    filename: &CStr16,
) {
    let Ok(handle) = dir.open(filename, EFI_FILE_MODE_READ, 0) else {
        return;
    };
    let Ok((section_table, size_in_memory)) = pe_section_table_from_file(&handle) else {
        return;
    };
    let locate = |profile, sections: &mut [PeSectionVector]| {
        pe_locate_profile_sections(
            &section_table,
            &SECTION_NAMES,
            profile,
            None,
            size_in_memory,
            sections,
        )
    };
    let read = |section: &PeSectionVector| {
        file_handle_read(&handle, section.file_offset, section.file_size)
    };
    let mut base_sections = [PeSectionVector::default(); SECTION_NAMES.len()];
    let _ = locate(None, &mut base_sections);

    for profile in 0..UNIFIED_PROFILES_MAX {
        // What a profile does not have is that of the base.
        let mut sections = base_sections;
        // An image without any profile has the first one nevertheless.
        if locate(Some(profile), &mut sections).is_err() && profile > 0 {
            break;
        }
        if !sections[SECTION_OSREL].is_set() {
            continue;
        }
        let Ok(content) = read(&sections[SECTION_OSREL]) else {
            continue;
        };
        let os = parse_osrel(&content);
        let Some((name, version, sort_key)) = bootspec_pick_name_version_sort_key(&os) else {
            continue;
        };

        let (mut profile_id, mut profile_title) = (None, None);
        if sections[SECTION_PROFILE].is_set() {
            let Ok(content) = read(&sections[SECTION_PROFILE]) else {
                continue;
            };
            let mut pos = 0;
            while let Some((key, value)) = line_get_key_value(&content, b"=", &mut pos) {
                match key {
                    b"ID" => profile_id = Some(xstr8_to_16(value)),
                    b"TITLE" => profile_title = Some(xstr8_to_16(value)),
                    _ => {}
                }
            }
        }

        let (mut id, tries) = match boot_entry_parse_tries(path, filename, u!(".efi")) {
            Some((id, tries)) => (id, Some(tries)),
            None => (filename.to_cstring16(), None),
        };
        id.make_lowercase();

        let mut entry = BootEntry::new(T::Type2Uki, id, call_image_start);
        entry.title = Some(match (&profile_title, &profile_id) {
            (Some(title), _) => concat16!(name, " (", title, ")"),
            (None, _) if profile == 0 => name,
            (None, Some(id)) => concat16!(name, " (", id, ")"),
            (None, None) => concat16!(name, format_args!(" (Profile #{})", profile + 1)),
        });
        entry.version = version;
        entry.device = device;
        entry.loader = Some(concat16!(path, "\\", filename));
        entry.sort_key = sort_key;
        entry.key = b'l'.into();
        entry.tries = tries;
        entry.profile = profile;
        if profile > 0 {
            let base = entry.id;
            entry.id = match &profile_id {
                Some(id) => concat16!(base, "@", id),
                None => concat16!(base, format_args!("@{profile}")),
            };
            entry.id.make_lowercase();
            entry.id_without_profile = Some(base);
        }
        // To show them, and for the editor. The image knows them itself.
        if sections[SECTION_CMDLINE].is_set()
            && let Ok(content) = read(&sections[SECTION_CMDLINE])
        {
            entry.options = Some(mangle_stub_cmdline(&xstr8_to_16(&content)));
            entry.options_implied = true;
        }
        config_add_entry(config, entry);
    }
}

/// The files \EFI\Linux\*.efi
pub fn config_load_type2_entries(config: &mut Config, device: EFI_HANDLE, root_dir: &File) {
    let dropin_path = u!("\\EFI\\Linux");
    let Ok(linux_dir) = open_directory(root_dir, dropin_path) else {
        return;
    };
    let mut f = FileInfo::new();
    while readdir(&linux_dir, &mut f) == Ok(true) {
        let name = f.FileName();
        if name.first() != Some(&b'.'.into())
            && !f.is_directory()
            && endswith_no_case(name, u!(".efi")).is_some()
            && startswith_no_case(name, u!("auto-")).is_none()
        {
            boot_entry_add_type2(config, device, &linux_dir, dropin_path, name);
        }
    }
}

/// Both types from the partition XBOOTLDR of the disk, if there is one.
pub fn config_load_xbootldr(config: &mut Config, device: EFI_HANDLE) {
    if let Ok((new_device, root_dir)) = partition_open(&XBOOTLDR_GUID, device) {
        config_load_type2_entries(config, new_device, &root_dir);
        config_load_type1_entries(config, new_device, &root_dir, None);
    }
}

/// What the firmware can do
pub fn config_add_system_entries(config: &mut Config) {
    let firmware = get_os_indications_supported() & EFI_OS_INDICATIONS_BOOT_TO_FW_UI != 0;
    let system: [(bool, LoaderType, &CStr16, &CStr16, Call); 3] = [
        (
            config.auto_firmware && firmware,
            T::Fwsetup,
            u!("auto-reboot-to-firmware-setup"),
            u!("Reboot Into Firmware Interface"),
            call_reboot_into_firmware,
        ),
        (
            config.auto_poweroff,
            T::Poweroff,
            u!("auto-poweroff"),
            u!("Power Off The System"),
            call_poweroff_system,
        ),
        (
            config.auto_reboot,
            T::Reboot,
            u!("auto-reboot"),
            u!("Reboot The System"),
            call_reboot_system,
        ),
    ];
    for (wanted, kind, id, title, call) in system {
        if wanted {
            let mut entry = BootEntry::new(kind, id.to_cstring16(), call);
            entry.title = Some(title.to_cstring16());
            config_add_entry(config, entry);
        }
    }
}

fn call_secure_boot_enroll(entry: &BootEntry, root_dir: &File, _parent: EFI_HANDLE) -> Result {
    let directory = entry.directory.as_ref().ok_or(EFI_INVALID_PARAMETER)?;
    secure_boot_enroll_at(
        root_dir,
        directory,
        true,
        secure_boot_enroll_action::Reboot,
        ENROLL_TIMEOUT_DEFAULT,
    )
}

/// Adds an entry for each directory with keys, if the firmware is waiting for some. The one with the name "auto" can be put into the firmware
/// right away, which does not return unless it fails.
pub fn secure_boot_discover_keys(config: &mut Config, root_dir: &File) -> Result {
    if config.secure_boot_enroll == secure_boot_enroll::Off
        || ![SecureBootMode::Setup, SecureBootMode::Audit].contains(&secure_boot_mode())
    {
        return Ok(());
    }
    let keys_basedir = match open_directory(root_dir, u!("\\loader\\keys")) {
        Err(EFI_NOT_FOUND) => return Ok(()),
        r => r?,
    };
    let mut dirent = FileInfo::new();
    while readdir(&keys_basedir, &mut dirent)? {
        let name = dirent.FileName();
        if name.first() == Some(&b'.'.into()) || !dirent.is_directory() {
            continue;
        }
        let id = concat16!("secure-boot-keys-", name);
        let directory = concat16!("\\loader\\keys\\", name);
        let mut entry = BootEntry::new(T::SecureBootKeys, id, call_secure_boot_enroll);
        entry.title = Some(concat16!("Enroll Secure Boot keys: ", name));
        entry.directory = Some(directory.clone());
        config_add_entry(config, entry);

        let force = config.secure_boot_enroll == secure_boot_enroll::Force;
        if (force || config.secure_boot_enroll == secure_boot_enroll::IfSafe)
            && strcaseeq(name, u!("auto"))
        {
            let _ = secure_boot_enroll_at(
                root_dir,
                &directory,
                force,
                config.secure_boot_enroll_action,
                config.secure_boot_enroll_timeout_sec,
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/boot/entries.rs"]
mod tests;
