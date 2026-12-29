//! `src/shared/bootspec.c`: the entries of the boot menu, see <https://uapi-group.org/specifications/specs/boot_loader_specification/>.

use sd_basic::stdio::stdout;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write as _};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::dir::Dir;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, fstat};
use sd_basic::ansi_color::{
    ansi_grey, ansi_highlight, ansi_highlight_green, ansi_highlight_magenta, ansi_highlight_red,
    ansi_normal,
};
use sd_basic::chase::{ChaseFlags, chase, chase_and_access, chase_and_opendirat};
use sd_basic::devnum_util::devnum_set_and_equal;
use sd_basic::dirent_util::read_entries;
use sd_basic::efi_loader::efi_loader_entry_name_valid;
use sd_basic::efivars::{efi_get_variable_string, efi_loader_variable, efivar_path, is_efi_boot};
use sd_basic::env_file::parse_env_data;
use sd_basic::errno::errno_of;
use sd_basic::errno::strerror;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::fd_reopen;
use sd_basic::fileio::LONG_LINE_MAX;
use sd_basic::fileio::read_stripped_line;
use sd_basic::glob_util::fnmatch;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::json::{Value, json};
use sd_basic::log::{LOG_ERR, LOG_WARNING, SyntaxLocation};
use sd_basic::parse_util::safe_atou_full;
use sd_basic::path_util::{
    path_extract_filename, path_is_normalized, path_join, path_make_absolute, path_simplify,
    path_startswith, skip_leading_slash,
};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::stat_util::fd_verify_regular;
use sd_basic::string_util::{
    VersionFlags, endswith_no_case, string_has_cc, strverscmp_improved, version_is_valid,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno, log_syntax,
    log_syntax_errno, log_syntax_errno_field, log_warning_errno, string_table,
};
use sd_shared::log_error_synthetic;
use sd_shared::pretty_print::terminal_urlify_path;
use sd_varlink::json::{Builder, FormatFlags, dump_stdout};

use crate::find_esp::{find_esp_and_warn, find_xbootldr_and_warn};
use crate::pe_binary::{
    PeHeader, SectionHeader, pe_is_addon, pe_is_native, pe_is_uki, pe_load_headers_and_sections,
    pe_read_section_text, pe_section_table_find, pe_section_table_position,
};

/// How many profiles a UKI may have.
const UNIFIED_PROFILES_MAX: u32 = 256;

/// Sections that are of no interest may be larger.
const PE_SECTION_SIZE_MAX: usize = 4 * 1024 * 1024;

string_table! {
    pub enum BootEntryType {
        /// Boot Loader Specification Type #1 entries: *.conf files
        Type1 = "type1",
        /// Boot Loader Specification Type #2 entries: *.efi files (UKIs)
        Type2 = "type2",
        /// Reported in the EFI variable LoaderEntries
        Loader = "loader",
        /// The same, for those that the boot loader finds by itself
        Auto = "auto",
    }
}

impl BootEntryType {
    pub fn description(self) -> &'static str {
        match self {
            Self::Type1 => "Boot Loader Specification Type #1 (.conf)",
            Self::Type2 => "Boot Loader Specification Type #2 (UKI, .efi)",
            Self::Loader => "Reported by Boot Loader",
            Self::Auto => "Automatic",
        }
    }
}

string_table! {
    #[derive(Default)]
    pub enum BootEntrySource {
        #[default]
        Esp = "esp",
        Xbootldr = "xbootldr",
    }
}

impl BootEntrySource {
    pub fn description(self) -> &'static str {
        match self {
            Self::Esp => "EFI System Partition",
            Self::Xbootldr => "Extended Boot Loader Partition",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootEntryExtraType {
    Addon,
    Confext,
    Sysext,
    Credential,
}

/// A resource that is passed to the kernel in addition to those that the entry names.
#[derive(Clone, Debug)]
pub struct BootEntryExtra {
    pub kind: BootEntryExtraType,
    pub location: String,
    /// Only for addons
    pub cmdline: Option<String>,
}

#[derive(Clone, Debug)]
pub struct BootEntry {
    pub kind: BootEntryType,
    pub source: BootEntrySource,
    pub reported_by_loader: bool,
    /// The name of the file, without the counters for tries.
    pub id: String,
    /// What the ID was in older versions, for finding duplicates: without the suffix, or from the os-release fields.
    pub id_old: Option<String>,
    pub id_without_profile: Option<String>,
    /// With the root in front
    pub path: String,
    /// Where the entry was found. The other files are relative to this.
    pub root: Option<String>,
    pub title: Option<String>,
    /// If the title is not unique
    pub show_title: Option<String>,
    pub sort_key: Option<String>,
    pub version: Option<String>,
    pub uname: Option<String>,
    pub machine_id: Option<String>,
    pub architecture: Option<String>,
    pub options: Vec<String>,
    pub local_extras: Vec<BootEntryExtra>,
    pub kernel: Option<String>,
    pub efi: Option<String>,
    pub uki: Option<String>,
    pub uki_url: Option<String>,
    pub initrd: Vec<String>,
    pub device_tree: Option<String>,
    pub device_tree_overlay: Vec<String>,
    pub tries_left: Option<u32>,
    pub tries_done: Option<u32>,
    pub profile: Option<u32>,
}

impl BootEntry {
    fn new(kind: BootEntryType, source: BootEntrySource) -> Self {
        Self {
            kind,
            source,
            reported_by_loader: false,
            id: String::new(),
            id_old: None,
            id_without_profile: None,
            path: String::new(),
            root: None,
            title: None,
            show_title: None,
            sort_key: None,
            version: None,
            uname: None,
            machine_id: None,
            architecture: None,
            options: Vec::new(),
            local_extras: Vec::new(),
            kernel: None,
            efi: None,
            uki: None,
            uki_url: None,
            initrd: Vec::new(),
            device_tree: None,
            device_tree_overlay: Vec::new(),
            tries_left: None,
            tries_done: None,
            profile: None,
        }
    }
}

pub fn boot_entry_title(entry: &BootEntry) -> &str {
    entry
        .show_title
        .as_deref()
        .or(entry.title.as_deref())
        .unwrap_or(&entry.id)
}

/// Whether loader.conf was read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoaderConfStatus {
    #[default]
    NotLoaded,
    Loaded,
    Failed(Errno),
}

#[derive(Debug, Default)]
pub struct BootConfig {
    pub loader_conf_status: LoaderConfStatus,

    pub default_pattern: Option<String>,
    pub preferred_pattern: Option<String>,

    pub entry_oneshot: Option<String>,
    pub entry_preferred: Option<String>,
    pub entry_default: Option<String>,
    pub entry_selected: Option<String>,
    pub entry_sysfail: Option<String>,

    pub entries: Vec<BootEntry>,
    /// For all entries of a [`BootEntrySource`].
    pub global_extras: [Vec<BootEntryExtra>; BootEntrySource::COUNT],

    /// Indexes into `entries`
    pub default_entry: Option<usize>,
    pub selected_entry: Option<usize>,

    inodes_seen: HashSet<(libc::dev_t, libc::ino_t)>,
}

pub fn boot_config_default_entry(config: &BootConfig) -> Option<&BootEntry> {
    config.default_entry.map(|i| &config.entries[i])
}

pub fn boot_config_selected_entry(config: &BootConfig) -> Option<&BootEntry> {
    config.selected_entry.map(|i| &config.entries[i])
}

/// The extra resources all entries of the same origin get.
pub fn boot_entry_global_extras<'a>(
    config: &'a BootConfig,
    entry: &BootEntry,
) -> &'a [BootEntryExtra] {
    match entry.kind {
        BootEntryType::Type1 | BootEntryType::Type2 => &config.global_extras[entry.source as usize],
        BootEntryType::Loader | BootEntryType::Auto => &[],
    }
}

fn boot_entry_extra_type_from_filename(path: &str) -> Result<BootEntryExtraType> {
    [
        (".addon.efi", BootEntryExtraType::Addon),
        (".confext.raw", BootEntryExtraType::Confext),
        (".sysext.raw", BootEntryExtraType::Sysext),
        (".cred", BootEntryExtraType::Credential),
    ]
    .into_iter()
    .find(|(suffix, _)| endswith_no_case(path, suffix).is_some())
    .map(|(_, kind)| kind)
    .ok_or(Errno::EINVAL)
}

/// `None` if it is no path of a file. The specification leaves open whether it starts with a slash.
fn mangle_path(at: SyntaxLocation<'_>, field: &str, p: &str) -> Option<String> {
    let c = path_make_absolute(p, "/");
    if c.ends_with('/') {
        log_syntax!(
            at,
            LOG_WARNING,
            "Path in field '{field}' has trailing slash, ignoring: {c}"
        );
        return None;
    }
    let c = path_simplify(&c);
    if !path_is_normalized(&c) {
        log_syntax!(
            at,
            LOG_WARNING,
            "Path in field '{field}' is not normalized, ignoring: {c}"
        );
        return None;
    }
    Some(c)
}

fn parse_path_many(at: SyntaxLocation<'_>, field: &str, p: &str) -> impl Iterator<Item = String> {
    p.split_ascii_whitespace()
        .filter_map(move |i| mangle_path(at, field, i))
}

fn parse_extra(at: SyntaxLocation<'_>, field: &str, extras: &mut Vec<BootEntryExtra>, p: &str) {
    for c in parse_path_many(at, field, p) {
        match boot_entry_extra_type_from_filename(&c) {
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to determine boot entry extra type of '{c}', skipping"
                );
            }
            // There is no way to pass them from the boot loader to the stub.
            Ok(BootEntryExtraType::Addon) => {
                log_debug!(
                    "EFI addons are currently not supported for Type #1 entries, skipping '{c}'."
                );
            }
            Ok(kind) => extras.push(BootEntryExtra {
                kind,
                location: c,
                cmdline: None,
            }),
        }
    }
}

/// The number at the start of `p`, and what follows.
fn parse_tries(p: &str) -> Result<Option<(u32, &str)>> {
    let n = p.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 {
        return Ok(None);
    }
    let tries = safe_atou_full(&p[..n], 10)?;
    // The limit of sd-boot
    if tries > i32::MAX as u32 {
        return Err(Errno::ERANGE);
    }
    Ok(Some((tries, &p[n..])))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tries {
    /// The name without the counters
    pub stripped: String,
    pub left: Option<u32>,
    pub done: Option<u32>,
}

/// Takes the counters out of a name like `foo+3-1.conf`. Any suffix will do.
pub fn boot_filename_extract_tries(fname: &str) -> Result<Tries> {
    let nothing = || {
        Ok(Tries {
            stripped: fname.to_owned(),
            left: None,
            done: None,
        })
    };
    let Some(suffix) = fname.rfind('.') else {
        return nothing();
    };
    let (name, suffix) = fname.split_at(suffix);
    let Some((name, p)) = name.rsplit_once('+') else {
        return nothing();
    };

    let Some((left, mut p)) = parse_tries(p)? else {
        return nothing();
    };
    let mut done = None;
    if let Some(rest) = p.strip_prefix('-') {
        let Some((n, rest)) = parse_tries(rest)? else {
            return nothing();
        };
        done = Some(n);
        p = rest;
    }
    if !p.is_empty() {
        return nothing();
    }
    Ok(Tries {
        stripped: format!("{name}{suffix}"),
        left: Some(left),
        done,
    })
}

/// Calls `parse` with every field and its value, which is empty if there is none. What it returns is an error of the
/// file, `None` a name it does not know.
fn foreach_field(
    f: &mut dyn BufRead,
    path: &str,
    mut parse: impl FnMut(SyntaxLocation<'_>, &str, &str) -> Option<Result>,
) -> Result {
    for line in 1.. {
        let at = SyntaxLocation {
            unit: None,
            config_file: Some(path),
            config_line: line,
        };
        let buf = match read_stripped_line(f, LONG_LINE_MAX) {
            Err(Errno::ENOBUFS) => {
                log_syntax_errno_field!(at, LOG_ERR, Errno::ENOBUFS, "Line too long.");
                return Err(Errno::ENOBUFS);
            }
            r => r.map_err(|e| log_syntax_errno!(at, LOG_ERR, e, "Error while reading"))?,
        };
        let Some(buf) = buf else { break };
        if buf.is_empty() || buf.starts_with('#') {
            continue;
        }

        let mut p = Some(buf.as_str());
        let field = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Err(e) => {
                log_syntax_errno!(at, LOG_WARNING, e, "Failed to parse, ignoring line");
                continue;
            }
            Ok(None) => {
                log_syntax!(at, LOG_WARNING, "Bad syntax, ignoring line.");
                continue;
            }
            Ok(Some(field)) => field,
        };
        let p = p.unwrap_or_default();
        if p.is_empty() {
            // These can reasonably have an empty value.
            if !matches!(field.as_str(), "options" | "devicetree-overlay") {
                log_syntax!(
                    at,
                    LOG_WARNING,
                    "Field '{field}' without value, ignoring line."
                );
            }
            continue;
        }
        match parse(at, &field, p) {
            None => {
                log_syntax!(at, LOG_WARNING, "Unknown line '{field}', ignoring.");
            }
            Some(r) => r.map_err(|e| log_syntax_errno!(at, LOG_ERR, e, "Error while parsing"))?,
        }
    }
    Ok(())
}

fn boot_entry_load_type1(
    f: &mut dyn BufRead,
    root: &str,
    source: BootEntrySource,
    dir: &str,
    fname: &str,
) -> Result<BootEntry> {
    let mut tmp = BootEntry::new(BootEntryType::Type1, source);
    let tries = boot_filename_extract_tries(fname)
        .map_err(|e| log_error_errno!(e, "Failed to extract tries counters from '{fname}'"))?;
    (tmp.id, tmp.tries_left, tmp.tries_done) = (tries.stripped, tries.left, tries.done);

    if !efi_loader_entry_name_valid(&tmp.id) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid loader entry name: {fname}"
        ));
    }
    let Some(without_suffix) = endswith_no_case(&tmp.id, ".conf") else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid loader entry file suffix: {fname}"
        ));
    };
    tmp.id_old = Some(without_suffix.to_owned());
    tmp.path = path_join(&[dir, fname]);
    tmp.root = Some(root.to_owned());

    let path = tmp.path.clone();
    foreach_field(f, &path, |at, field, p| {
        let text = || Some(p.to_owned());
        let or_keep = |s: &mut Option<String>| {
            if let Some(c) = mangle_path(at, field, p) {
                *s = Some(c);
            }
        };
        match field {
            "title" => tmp.title = text(),
            "sort-key" => tmp.sort_key = text(),
            "version" => {
                if !version_is_valid(p, VersionFlags::ALLOW_UNDERSCORE | VersionFlags::ALLOW_PLUS) {
                    log_syntax!(
                        at,
                        LOG_WARNING,
                        "Version string '{p}' is not a valid version, accepting anyway."
                    );
                }
                tmp.version = text();
            }
            "machine-id" => tmp.machine_id = text(),
            "architecture" => tmp.architecture = text(),
            "options" => tmp.options.push(p.to_owned()),
            "linux" => or_keep(&mut tmp.kernel),
            "efi" => or_keep(&mut tmp.efi),
            "uki" => or_keep(&mut tmp.uki),
            "uki-url" => tmp.uki_url = text(),
            "profile" => match safe_atou_full(p, 10) {
                Ok(profile) => tmp.profile = Some(profile).filter(|p| *p != u32::MAX),
                Err(e) => return Some(Err(e)),
            },
            "initrd" => tmp.initrd.extend(mangle_path(at, field, p)),
            "devicetree" => or_keep(&mut tmp.device_tree),
            "devicetree-overlay" => tmp
                .device_tree_overlay
                .extend(parse_path_many(at, field, p)),
            "extra" => parse_extra(at, field, &mut tmp.local_extras, p),
            _ => return None,
        }
        Some(Ok(()))
    })?;
    Ok(tmp)
}

/// Adds the entry in the file `filename` of the directory `dir`, which has been opened already.
pub fn boot_config_load_type1(
    config: &mut BootConfig,
    f: &mut dyn BufRead,
    root: &str,
    source: BootEntrySource,
    dir: &str,
    filename: &str,
) -> Result {
    config
        .entries
        .push(boot_entry_load_type1(f, root, source, dir, filename)?);
    Ok(())
}

/// Reads loader.conf.
pub fn boot_loader_read_conf(
    config: &mut BootConfig,
    file: &mut dyn BufRead,
    path: &str,
) -> Result {
    foreach_field(file, path, |_, field, p| {
        match field {
            "preferred" => config.preferred_pattern = Some(p.to_owned()),
            "default" => config.default_pattern = Some(p.to_owned()),
            // Only for the boot loader itself
            "timeout"
            | "editor"
            | "auto-entries"
            | "auto-firmware"
            | "auto-poweroff"
            | "auto-reboot"
            | "beep"
            | "reboot-for-bitlocker"
            | "reboot-on-error"
            | "secure-boot-enroll"
            | "secure-boot-enroll-action"
            | "secure-boot-enroll-timeout-sec"
            | "console-mode"
            | "log-level" => {}
            _ => return None,
        }
        Some(Ok(()))
    })
}

/// Opens something below the root, and returns its path as well.
fn chase_open(path: &str, root: &str, flags: OFlag) -> Result<(OwnedFd, String)> {
    let c = chase(
        path,
        Some(root),
        ChaseFlags::PREFIX_ROOT | ChaseFlags::PROHIBIT_SYMLINKS,
    )?;
    Ok((
        fd_reopen(c.fd.ok_or(Errno::EBADF)?.as_fd(), flags | OFlag::O_CLOEXEC)?,
        c.path,
    ))
}

fn boot_loader_read_conf_path(config: &mut BootConfig, root: &str, path: &str) -> Result {
    match chase_open(path, root, OFlag::O_RDONLY) {
        Ok((fd, full)) => {
            config.loader_conf_status = LoaderConfStatus::Loaded;
            boot_loader_read_conf(config, &mut BufReader::new(std::fs::File::from(fd)), &full)
        }
        Err(e) => {
            config.loader_conf_status = LoaderConfStatus::Failed(e);
            if e == Errno::ENOENT {
                return Ok(());
            }
            Err(log_error_errno!(
                e,
                "Failed to open '{root}/{}'",
                skip_leading_slash(path)
            ))
        }
    }
}

/// The best first, by the rules of sd-boot (`boot_entry_compare()` in src/boot/boot.c).
fn boot_entry_compare(a: &BootEntry, b: &BootEntry) -> Ordering {
    let bad = |e: &BootEntry| e.tries_left == Some(0);
    let profile = |e: &BootEntry| e.profile.unwrap_or(0);
    let version = |e: &BootEntry| e.version.clone().unwrap_or_default();
    let id = |e: &BootEntry| e.id_without_profile.clone().unwrap_or_else(|| e.id.clone());

    let mut r = bad(a)
        .cmp(&bad(b))
        .then_with(|| a.sort_key.is_none().cmp(&b.sort_key.is_none()));
    if a.sort_key.is_some() && b.sort_key.is_some() {
        r = r
            .then_with(|| a.sort_key.cmp(&b.sort_key))
            .then_with(|| a.machine_id.cmp(&b.machine_id))
            .then_with(|| strverscmp_improved(&version(a), &version(b)).reverse())
            .then_with(|| profile(a).cmp(&profile(b)));
    }
    r = r.then_with(|| strverscmp_improved(&id(a), &id(b)).reverse());
    if a.id_without_profile.is_some() && b.id_without_profile.is_some() {
        r = r.then_with(|| profile(a).cmp(&profile(b)));
    }
    r
}

/// Whether this is a regular file that did not come up before. `/efi/`, `/boot/` and `/boot/efi/` may well be the
/// same file system, mounted several times or found through a symlink.
fn config_check_inode_relevant_and_unseen(
    config: &mut BootConfig,
    fd: BorrowedFd<'_>,
    fname: &str,
) -> Result<bool> {
    let st = fstat(fd).map_err(|e| log_error_errno!(e, "Failed to stat('{fname}')"))?;
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        log_debug!("File '{fname}' is not a regular file, ignoring.");
        return Ok(false);
    }
    if !config.inodes_seen.insert((st.st_dev, st.st_ino)) {
        log_debug!("Inode '{fname}' already seen before, ignoring.");
        return Ok(false);
    }
    Ok(true)
}

fn boot_entries_find_type1(
    config: &mut BootConfig,
    root: &str,
    source: BootEntrySource,
    dir: &str,
) -> Result {
    let (dir_fd, full) = match chase_open(dir, root, OFlag::O_DIRECTORY) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| {
            log_error_errno!(e, "Failed to open '{root}/{}'", skip_leading_slash(dir))
        })?,
    };
    let dentries = readdir_all(dir_fd.as_fd(), RecurseDirFlags::IGNORE_DOT)
        .map_err(|e| log_error_errno!(e, "Failed to read directory '{full}'"))?;
    for de in dentries {
        let name = de.name.to_string_lossy();
        if !de.is_file() || endswith_no_case(&name, ".conf").is_none() {
            continue;
        }
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NOCTTY;
        let f = match openat(&dir_fd, de.name.as_c_str(), flags, Mode::empty()) {
            Ok(f) => f,
            Err(e) => {
                log_warning_errno!(e, "Failed to open {full}/{name}, ignoring");
                continue;
            }
        };
        if config_check_inode_relevant_and_unseen(config, f.as_fd(), &name)? {
            let mut f = BufReader::new(std::fs::File::from(f));
            let _ = boot_config_load_type1(config, &mut f, root, source, &full, &name);
        }
    }
    Ok(())
}

/// What is known about the operating system of a boot entry.
#[derive(Clone, Debug, Default)]
pub struct BootspecOsRelease {
    pub good_name: String,
    pub good_version: Option<String>,
    pub good_sort_key: Option<String>,
    pub os_id: Option<String>,
    pub os_version_id: Option<String>,
    pub image_id: Option<String>,
    pub image_version: Option<String>,
}

/// Picks title, version and sort key: fields that are precise, and meant for humans, are preferred. This and
/// sd-boot have to agree (`bootspec_pick_name_version_sort_key()` in src/fundamental/bootspec.c).
pub fn bootspec_extract_osrelease(text: &[u8]) -> Result<BootspecOsRelease> {
    let keys = [
        "PRETTY_NAME",
        "IMAGE_ID",
        "NAME",
        "ID",
        "IMAGE_VERSION",
        "VERSION",
        "VERSION_ID",
        "BUILD_ID",
    ];
    let mut fields = parse_env_data(text, "os-release", keys)?;
    for (field, key) in fields.iter_mut().zip(keys) {
        if field
            .as_ref()
            .is_some_and(|s| s.is_empty() || string_has_cc(s, ""))
        {
            log_debug!("OS release field '{key}' is not clean, suppressing.");
            *field = None;
        }
    }
    let [
        os_pretty_name,
        image_id,
        os_name,
        os_id,
        image_version,
        os_version,
        os_version_id,
        os_build_id,
    ] = fields;

    let first = |l: &[&Option<String>]| l.iter().find_map(|s| (*s).clone());
    Ok(BootspecOsRelease {
        good_name: first(&[&os_pretty_name, &image_id, &os_name, &os_id]).ok_or(Errno::EBADMSG)?,
        good_version: first(&[&image_version, &os_version, &os_version_id, &os_build_id]),
        good_sort_key: first(&[&image_id, &os_id]),
        os_id,
        os_version_id,
        image_id,
        image_version,
    })
}

fn boot_entry_load_unified(
    root: &str,
    source: BootEntrySource,
    path: &str,
    profile: u32,
    texts: UkiSections,
) -> Result<BootEntry> {
    let Some(k) = path_startswith(path, root) else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Path is not below root: {path}"
        ));
    };
    let os = bootspec_extract_osrelease(texts.osrelease.as_bytes()).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to extract name/version/sort-key from os-release data from unified kernel image {path}, \
             refusing"
        )
    })?;
    let [profile_id, profile_title] = match &texts.profile {
        Some(text) => {
            parse_env_data(text.as_bytes(), ".profile", ["ID", "TITLE"]).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to parse profile data from unified kernel image '{path}'"
                )
            })?
        }
        None => [None, None],
    };

    let fname = path_extract_filename(path)
        .map_err(|e| log_error_errno!(e, "Failed to extract file name from '{path}'"))?;
    let mut tmp = BootEntry::new(BootEntryType::Type2, source);
    let tries = boot_filename_extract_tries(&fname)
        .map_err(|e| log_error_errno!(e, "Failed to extract tries counters from '{fname}'"))?;
    (tmp.id, tmp.tries_left, tmp.tries_done) = (tries.stripped, tries.left, tries.done);
    if !efi_loader_entry_name_valid(&tmp.id) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid loader entry name: {}",
            tmp.id
        ));
    }

    tmp.profile = Some(profile);
    let suffix = profile_id
        .clone()
        .or_else(|| (profile > 0).then(|| profile.to_string()));
    if let Some(suffix) = suffix {
        let id = format!("{}@{suffix}", tmp.id);
        tmp.id_without_profile = Some(std::mem::replace(&mut tmp.id, id));
    }
    if let (Some(id), Some(version_id)) = (&os.os_id, &os.os_version_id) {
        tmp.id_old = Some(format!("{id}-{version_id}"));
    }
    tmp.path = path.to_owned();
    tmp.root = Some(root.to_owned());
    tmp.kernel = Some(path_make_absolute(k, "/"));
    tmp.options = texts.cmdline.into_iter().collect();
    tmp.uname = texts.uname;

    let good_name = os.good_name;
    tmp.title = Some(match profile_title.or(profile_id) {
        Some(t) => format!("{good_name} ({t})"),
        None if profile > 0 => format!("{good_name} (@{profile})"),
        None => good_name,
    });
    tmp.sort_key = os.good_sort_key;
    tmp.version = os.good_version;
    Ok(tmp)
}

/// The sections of a profile, which start with one named `.profile`. The base profile (`None`) is what comes before
/// the first of them.
fn pe_find_profile_section_table(
    sections: &[SectionHeader],
    profile: Option<u32>,
) -> Option<&[SectionHeader]> {
    if sections.is_empty() {
        return None;
    }
    let mut start = profile.is_none().then_some(0);
    let mut current_profile = None;
    let mut p = 0;
    let end = loop {
        let Some(found) = pe_section_table_position(&sections[p..], ".profile") else {
            break sections.len();
        };
        p += found;
        if current_profile == profile {
            break p;
        }
        current_profile = Some(current_profile.map_or(0, |c| c + 1));
        if current_profile == profile {
            start = Some(p);
        }
        p += 1;
    };
    start.map(|start| &sections[start..end])
}

fn trim_cmdline(cmdline: &str) -> Option<String> {
    const WHITESPACE: [char; 4] = [' ', '\t', '\n', '\r'];
    Some(cmdline.trim_matches(WHITESPACE).to_owned()).filter(|c| !c.is_empty())
}

/// The texts in a unified kernel image.
#[derive(Clone, Debug)]
pub struct UkiSections {
    pub osrelease: String,
    pub profile: Option<String>,
    pub cmdline: Option<String>,
    pub uname: Option<String>,
}

fn load_pe(
    fd: BorrowedFd<'_>,
    path: &str,
    wanted: fn(&PeHeader, &[SectionHeader]) -> bool,
    otherwise: &str,
) -> Result<(PeHeader, Vec<SectionHeader>)> {
    let (pe_header, sections) = pe_load_headers_and_sections(fd)
        .map_err(|e| log_error_errno!(e, "Failed to parse PE file '{path}'"))?;
    if !wanted(&pe_header, &sections) {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Parsed PE file '{path}' is not {otherwise}."
        ));
    }
    Ok((pe_header, sections))
}

/// `None` if the image does not have this profile, or is for another architecture.
pub fn pe_find_uki_sections(
    fd: BorrowedFd<'_>,
    path: &str,
    profile: u32,
) -> Result<Option<UkiSections>> {
    let (pe_header, sections) = load_pe(fd, path, pe_is_uki, "a UKI")?;
    if !pe_is_native(&pe_header) {
        return Ok(None);
    }

    let psections = pe_find_profile_section_table(&sections, Some(profile));
    // Profile 0 is there without being mentioned.
    if psections.is_none() && profile != 0 {
        return Ok(None);
    }
    let psections = psections.unwrap_or_default();
    let bsections = pe_find_profile_section_table(&sections, None).unwrap_or_default();

    let load = |name: &str| {
        let found = pe_section_table_find(psections, name)
            .or_else(|| pe_section_table_find(bsections, name));
        // An empty section hides the one of the base profile.
        found
            .filter(|found| found.virtual_size != 0)
            .map(|found| {
                pe_read_section_text(fd, found, PE_SECTION_SIZE_MAX)
                    .map_err(|e| log_error_errno!(e, "Failed to load contents of section '{name}'"))
            })
            .transpose()
    };
    let osrelease = load(".osrel")?;
    let (profile_text, cmdline, uname) = (load(".profile")?, load(".cmdline")?, load(".uname")?);
    let Some(osrelease) = osrelease else {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Unified kernel image lacks .osrel data for profile @{profile}, refusing."
        ));
    };
    Ok(Some(UkiSections {
        osrelease,
        profile: profile_text,
        cmdline: cmdline.as_deref().and_then(trim_cmdline),
        uname,
    }))
}

/// The command line in an addon for UKIs.
fn pe_find_addon_sections(fd: BorrowedFd<'_>, path: &str) -> Result<Option<String>> {
    let (pe_header, sections) = load_pe(fd, path, pe_is_addon, "an add-on")?;
    if !pe_is_native(&pe_header) {
        return Ok(None);
    }
    let Some(found) = pe_section_table_find(&sections, ".cmdline") else {
        return Ok(None);
    };
    let cmdline = pe_read_section_text(fd, found, PE_SECTION_SIZE_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to load contents of section '.cmdline'"))?;
    Ok(trim_cmdline(&cmdline))
}

/// The names of the files in a directory, in its order: `FOREACH_DIRENT()` with `dirent_is_file()`.
fn dir_files(d: &mut Dir) -> Result<Vec<String>> {
    let entries = read_entries(d)?;
    Ok(entries
        .iter()
        .filter(|de| de.is_file())
        .map(|de| de.name.to_string_lossy().into_owned())
        .collect())
}

/// Finds the resources in `extra_dir`, only those of `only_type` if that is given. Files are counted as seen with
/// `suppress_seen`.
fn boot_entries_find_unified_extras(
    config: &mut BootConfig,
    d_fd: BorrowedFd<'_>,
    extra_dir: &str,
    only_type: Option<BootEntryExtraType>,
    location_prefix: &str,
    suppress_seen: bool,
) -> Result<Vec<BootEntryExtra>> {
    let mut extras = Vec::new();
    let mut d = match chase_and_opendirat(d_fd, d_fd, extra_dir, ChaseFlags::empty()) {
        Err(Errno::ENOENT) => return Ok(extras),
        r => r.map_err(|e| {
            log_error_errno!(
                e,
                "Failed to open '{location_prefix}/{}'",
                skip_leading_slash(extra_dir)
            )
        })?,
    };
    let names =
        dir_files(&mut d).map_err(|e| log_error_errno!(e, "Failed to read '{extra_dir}'"))?;
    for name in names {
        let kind = match boot_entry_extra_type_from_filename(&name) {
            Ok(kind) => kind,
            Err(e) => {
                log_debug_errno_field!(e, "Unrecognized extra file '{name}', skipping.");
                continue;
            }
        };
        if only_type.is_some_and(|only| only != kind) {
            log_debug!("Extra file '{name}' type not permitted in '{extra_dir}', skipping.");
            continue;
        }

        let location = path_join(&[extra_dir, &name]);
        let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        let pin_fd = match openat(&d, name.as_str(), flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(e) => {
                log_debug_errno!(e, "Failed to pin '{location}', ignoring");
                continue;
            }
        };
        if let Err(e) = fd_verify_regular(pin_fd.as_fd()) {
            log_debug_errno_field!(e, "Unrecognized inode type of '{location}', skipping.");
            continue;
        }
        if suppress_seen
            && !config_check_inode_relevant_and_unseen(config, pin_fd.as_fd(), &location)?
        {
            continue;
        }

        let mut cmdline = None;
        if kind == BootEntryExtraType::Addon {
            let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
            match fd_reopen(pin_fd.as_fd(), flags) {
                // The addon is listed even if this fails.
                Ok(fd) => cmdline = pe_find_addon_sections(fd.as_fd(), &location).unwrap_or(None),
                Err(e) => {
                    log_debug_errno!(e, "Failed to open '{location}', ignoring");
                    continue;
                }
            }
        }
        extras.push(BootEntryExtra {
            kind,
            location,
            cmdline,
        });
    }
    Ok(extras)
}

fn boot_entries_find_unified_global_extras(
    config: &mut BootConfig,
    source: BootEntrySource,
    place: &str,
    extra_dir: &str,
    only_type: BootEntryExtraType,
) -> Result {
    let where_fd = match open(place, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, Mode::empty()) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to open '{place}'"))?,
    };
    let extras = boot_entries_find_unified_extras(
        config,
        where_fd.as_fd(),
        extra_dir,
        Some(only_type),
        place,
        true,
    )?;
    config.global_extras[source as usize].extend(extras);
    Ok(())
}

fn boot_entries_find_unified(
    config: &mut BootConfig,
    root: &str,
    source: BootEntrySource,
    dir: &str,
) -> Result {
    let (dir_fd, full) = match chase_open(dir, root, OFlag::O_DIRECTORY) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| {
            log_error_errno!(e, "Failed to open '{root}/{}'", skip_leading_slash(dir))
        })?,
    };
    let mut d = Dir::from_fd(dir_fd).map_err(|e| log_error_errno!(e, "Failed to read {full}"))?;
    let names = dir_files(&mut d).map_err(|e| log_error_errno!(e, "Failed to read {full}"))?;
    for name in names {
        if endswith_no_case(&name, ".efi").is_none() {
            continue;
        }
        let flags = OFlag::O_RDONLY
            | OFlag::O_CLOEXEC
            | OFlag::O_NONBLOCK
            | OFlag::O_NOFOLLOW
            | OFlag::O_NOCTTY;
        let fd = match openat(&d, name.as_str(), flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(e) => {
                log_warning_errno!(e, "Failed to open {full}/{name}, ignoring");
                continue;
            }
        };
        if !config_check_inode_relevant_and_unseen(config, fd.as_fd(), &name)? {
            continue;
        }

        let j = path_join(&[&full, &name]);
        for p in 0..UNIFIED_PROFILES_MAX {
            let texts = match pe_find_uki_sections(fd.as_fd(), &j, p) {
                Ok(None) => break,
                Err(_) => continue,
                Ok(Some(texts)) => texts,
            };
            let Ok(mut entry) = boot_entry_load_unified(root, source, &j, p, texts) else {
                continue;
            };
            let extra_dir = format!("{name}.extra.d");
            let extras =
                boot_entries_find_unified_extras(config, d.as_fd(), &extra_dir, None, &full, false);
            entry.local_extras = extras.unwrap_or_default();
            config.entries.push(entry);
        }
    }
    Ok(())
}

fn find_nonunique(entries: &[BootEntry]) -> Vec<usize> {
    let title = |i: usize| boot_entry_title(&entries[i]);
    (0..entries.len())
        .filter(|i| (0..entries.len()).any(|j| *i != j && title(*i) == title(j)))
        .collect()
}

/// Adds the version to titles that are not unique, then the machine ID, and at last the ID.
fn boot_entries_uniquify(entries: &mut [BootEntry]) {
    let steps: [fn(&BootEntry) -> Option<String>; 3] = [
        |e| e.version.clone(),
        |e| e.machine_id.clone(),
        |e| Some(e.id.clone()),
    ];
    for step in steps {
        for i in find_nonunique(entries) {
            let e = &mut entries[i];
            if let Some(s) = step(e) {
                e.show_title = Some(format!("{} ({s})", boot_entry_title(e)));
            }
        }
    }
}

fn boot_config_find(config: &BootConfig, id: &str) -> Option<usize> {
    let mut id = id;
    if id.starts_with('@') {
        if !id.eq_ignore_ascii_case("@saved") {
            return None;
        }
        id = config.entry_selected.as_deref()?;
    }
    config
        .entries
        .iter()
        .position(|e| fnmatch(id, &e.id, libc::FNM_CASEFOLD))
}

fn boot_entries_select_default(config: &BootConfig) -> Option<usize> {
    if config.entries.is_empty() {
        log_debug!("Found no default boot entry :(");
        return None;
    }
    let found = |i: usize| config.entries[i].id.as_str();
    for (id, variable) in [
        (&config.entry_oneshot, "LoaderEntryOneShot"),
        (&config.entry_preferred, "LoaderEntryPreferred"),
        (&config.entry_default, "LoaderEntryDefault"),
    ] {
        if let Some(i) = id.as_deref().and_then(|id| boot_config_find(config, id)) {
            log_debug!(
                "Found default: id \"{}\" is matched by {variable}",
                found(i)
            );
            return Some(i);
        }
    }
    for (pattern, what) in [
        (&config.preferred_pattern, "preferred"),
        (&config.default_pattern, "default"),
    ] {
        if let Some(pattern) = pattern
            && let Some(i) = boot_config_find(config, pattern)
        {
            log_debug!(
                "Found {what}: id \"{}\" is matched by pattern \"{pattern}\"",
                found(i)
            );
            return Some(i);
        }
    }
    log_debug!("Found default: first entry \"{}\"", found(0));
    Some(0)
}

fn boot_load_efi_entry_pointers(config: &mut BootConfig, skip_efivars: bool) {
    if skip_efivars || !is_efi_boot() {
        return;
    }
    for (name, entry) in [
        ("LoaderEntryOneShot", &mut config.entry_oneshot),
        ("LoaderEntryPreferred", &mut config.entry_preferred),
        ("LoaderEntryDefault", &mut config.entry_default),
        ("LoaderEntrySelected", &mut config.entry_selected),
        ("LoaderEntrySysFail", &mut config.entry_sysfail),
    ] {
        match efi_get_variable_string(&efi_loader_variable(name)) {
            Ok(id) => *entry = Some(id),
            Err(Errno::ENOENT | Errno::ENODATA) => {}
            Err(e) => {
                log_warning_errno!(e, "Failed to read EFI variable \"{name}\", ignoring");
            }
        }
    }
}

/// Finds out which entry will be booted next, and which one was booted.
pub fn boot_config_select_special_entries(config: &mut BootConfig, skip_efivars: bool) {
    boot_load_efi_entry_pointers(config, skip_efivars);
    config.default_entry = boot_entries_select_default(config);
    config.selected_entry = config
        .entry_selected
        .as_deref()
        .and_then(|id| boot_config_find(config, id));
}

pub fn boot_config_finalize(config: &mut BootConfig) {
    config.entries.sort_by(boot_entry_compare);
    boot_entries_uniquify(&mut config.entries);
}

fn boot_entries_load(config: &mut BootConfig, source: BootEntrySource, place: &str) -> Result {
    boot_entries_find_type1(config, place, source, "/loader/entries")?;
    boot_entries_find_unified(config, place, source, "/EFI/Linux/")?;
    for (extra_type, directory) in [
        (BootEntryExtraType::Addon, "/loader/addons/"),
        (BootEntryExtraType::Confext, "/loader/extensions/"),
        (BootEntryExtraType::Sysext, "/loader/extensions/"),
        (BootEntryExtraType::Credential, "/loader/credentials/"),
    ] {
        boot_entries_find_unified_global_extras(config, source, place, directory, extra_type)?;
    }
    Ok(())
}

pub fn boot_config_load(
    config: &mut BootConfig,
    esp_path: Option<&str>,
    xbootldr_path: Option<&str>,
) -> Result {
    if let Some(esp_path) = esp_path {
        boot_loader_read_conf_path(config, esp_path, "/loader/loader.conf")?;
        boot_entries_load(config, BootEntrySource::Esp, esp_path)?;
    }
    if let Some(xbootldr_path) = xbootldr_path {
        boot_entries_load(config, BootEntrySource::Xbootldr, xbootldr_path)?;
    }
    boot_config_finalize(config);
    Ok(())
}

/// Finds the partitions first. In place of them there may be symlinks in `/run/boot-loader-entries/`, for other boot
/// loaders. `ENOKEY` if there is no ESP, which is not logged.
pub fn boot_config_load_auto(
    config: &mut BootConfig,
    override_esp_path: Option<&str>,
    override_xbootldr_path: Option<&str>,
) -> Result {
    if override_esp_path.is_none() && override_xbootldr_path.is_none() {
        const ENTRIES: &str = "/run/boot-loader-entries/";
        if std::fs::exists(ENTRIES).map_err(|e| {
            log_error_errno!(errno_of(&e), "Failed to determine whether {ENTRIES} exists")
        })? {
            return boot_config_load(config, Some(ENTRIES), None);
        }
    }

    let esp = find_esp_and_warn(None, override_esp_path, Some(false))?;
    let xbootldr = match find_xbootldr_and_warn(None, override_xbootldr_path, Some(false)) {
        Err(Errno::ENOKEY) => None,
        r => Some(r?).filter(|x| !devnum_set_and_equal(esp.devid, x.devid)),
    };
    boot_config_load(
        config,
        Some(&esp.path),
        xbootldr.as_ref().map(|x| x.path.as_str()),
    )
}

/// Adds the entries that the boot loader reported and that are not known yet, or only those that it finds by itself.
pub fn boot_config_augment_from_loader(
    config: &mut BootConfig,
    found_by_loader: &[String],
    auto_only: bool,
) {
    const TITLES: &[(&str, &str)] = &[
        ("auto-osx", "macOS"),
        ("auto-windows", "Windows Boot Manager"),
        ("auto-efi-shell", "EFI Shell"),
        ("auto-efi-default", "EFI Default Loader"),
        ("auto-poweroff", "Power Off The System"),
        ("auto-reboot", "Reboot The System"),
        (
            "auto-reboot-to-firmware-setup",
            "Reboot Into Firmware Interface",
        ),
    ];
    for i in found_by_loader {
        if let Some(existing) = boot_config_find_entry(config, i) {
            existing.reported_by_loader = true;
            continue;
        }
        let auto = i.starts_with("auto-");
        if auto_only && !auto {
            continue;
        }
        let kind = if auto {
            BootEntryType::Auto
        } else {
            BootEntryType::Loader
        };
        config.entries.push(BootEntry {
            id: i.clone(),
            title: TITLES
                .iter()
                .find(|(a, _)| a == i)
                .map(|(_, b)| (*b).to_owned()),
            path: efivar_path(&efi_loader_variable("LoaderEntries")),
            reported_by_loader: true,
            ..BootEntry::new(kind, BootEntrySource::default())
        });
    }
}

pub fn boot_config_find_entry<'a>(
    config: &'a mut BootConfig,
    id: &str,
) -> Option<&'a mut BootEntry> {
    config.entries.iter_mut().find(|e| {
        e.id.eq_ignore_ascii_case(id)
            || e.id_old
                .as_ref()
                .is_some_and(|old| old.eq_ignore_ascii_case(id))
    })
}

/// Remembers the first problem with a file.
struct Printer {
    out: String,
    status: Option<Errno>,
}

impl Printer {
    fn line(&mut self, name: &str, value: &str) {
        let _ = writeln!(self.out, "{name:>13}: {value}");
    }

    /// There are two slashes between the root and the file, to show where the path that the entry has starts.
    fn file_list(&mut self, field: Option<&str>, root: &str, p: &str) {
        let r = chase_and_access(
            p,
            Some(root),
            ChaseFlags::PREFIX_ROOT | ChaseFlags::PROHIBIT_SYMLINKS,
            libc::F_OK,
        );
        let colon = if field.is_some() { ":" } else { " " };
        let (grey, normal) = (ansi_grey(), ansi_normal());
        let _ = write!(
            self.out,
            "{:>13}{colon} {grey}{root}/{normal}",
            field.unwrap_or_default()
        );
        let _ = match r {
            Ok(()) => writeln!(self.out, "{p}"),
            Err(e) => writeln!(
                self.out,
                "{}{p}{normal} ({})",
                ansi_highlight_red(),
                strerror(e)
            ),
        };
        self.status = self.status.or(r.err());
    }

    fn cmdline(&mut self, config: &BootConfig, e: &BootEntry, root: &str) {
        let indent = |s: &str| {
            s.lines()
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n              ")
        };

        let mut options = None;
        if !e.options.is_empty() {
            let joined = e.options.join(" ");
            self.line("options", &indent(&joined));
            options = Some(joined);
        }
        let mut combined = options.clone();
        for extra in boot_entry_global_extras(config, e)
            .iter()
            .chain(&e.local_extras)
        {
            self.file_list(Some("extra"), root, &extra.location);
            if let Some(cmdline) = &extra.cmdline {
                self.line("options", &format!("{}{cmdline}", glyph(Glyph::TreeRight)));
                let c = combined.get_or_insert_default();
                c.push(' ');
                c.push_str(cmdline);
            }
        }
        if combined != options
            && let Some(combined) = combined
        {
            self.line("cmdline", &indent(&combined));
        }
    }
}

/// Prints an entry. Returns what is wrong with a file it needs.
pub fn show_boot_entry(
    config: &BootConfig,
    e: &BootEntry,
    show_as_default: bool,
    show_as_selected: bool,
    show_reported: bool,
) -> Option<Errno> {
    let normal = ansi_normal();
    let mut p = Printer {
        out: String::new(),
        status: None,
    };
    let root = e.root.as_deref().unwrap_or_default();

    p.line("type", e.kind.description());

    let mut title = format!("{}{}{normal}", ansi_highlight(), boot_entry_title(e));
    if show_as_default {
        let _ = write!(title, " {}(default){normal}", ansi_highlight_green());
    }
    if show_as_selected {
        let _ = write!(title, " {}(selected){normal}", ansi_highlight_magenta());
    }
    if show_reported {
        if e.kind == BootEntryType::Loader {
            let _ = write!(title, " {}(reported/absent){normal}", ansi_highlight_red());
        } else if !e.reported_by_loader && e.kind != BootEntryType::Auto {
            let _ = write!(
                title,
                " {}(not reported/new){normal}",
                ansi_highlight_green()
            );
        }
    }
    p.line("title", &title);

    match &e.id_without_profile {
        Some(id) if *id != e.id => p.line("id", &format!("{} (without profile: {id})", e.id)),
        _ => p.line("id", &e.id),
    }

    let below_root = e.root.as_deref().and_then(|r| path_startswith(&e.path, r));
    let mut source = below_root.map_or(e.path.clone(), |p| {
        format!("{}{root}/{normal}/{p}", ansi_grey())
    });
    // Only text files can be looked at.
    if e.kind == BootEntryType::Type1 {
        let text = below_root.is_some().then_some(source.as_str());
        if let Ok(link) = terminal_urlify_path(&e.path, text) {
            source = link;
        }
    }
    p.line(
        "source",
        &format!("{source} (on the {})", e.source.description()),
    );

    if let Some(left) = e.tries_left {
        let done = e
            .tries_done
            .map_or(String::new(), |done| format!("; {done} done"));
        p.line("tries", &format!("{left} left{done}"));
    }
    for (name, value) in [
        ("sort-key", &e.sort_key),
        ("version", &e.version),
        ("uname", &e.uname),
        ("machine-id", &e.machine_id),
        ("architecture", &e.architecture),
    ] {
        if let Some(value) = value {
            p.line(name, value);
        }
    }
    for (name, file) in [("linux", &e.kernel), ("efi", &e.efi), ("uki", &e.uki)] {
        if let Some(file) = file {
            p.file_list(Some(name), root, file);
        }
    }
    if let Some(uki_url) = &e.uki_url {
        p.line("uki-url", uki_url);
    }
    if let Some(profile) = e.profile {
        p.line("profile", &profile.to_string());
    }
    for (i, file) in e.initrd.iter().enumerate() {
        p.file_list((i == 0).then_some("initrd"), root, file);
    }
    p.cmdline(config, e, root);
    if let Some(device_tree) = &e.device_tree {
        p.file_list(Some("devicetree"), root, device_tree);
    }
    for (i, file) in e.device_tree_overlay.iter().enumerate() {
        p.file_list((i == 0).then_some("devicetree-overlay"), root, file);
    }

    let _ = stdout().write_all(p.out.as_bytes());
    p.status
}

/// `None` if there is no such entry.
pub fn boot_entry_to_json(c: &BootConfig, i: usize) -> Option<Value> {
    let e = c.entries.get(i)?;
    let options = (!e.options.is_empty()).then(|| e.options.join(" "));

    let mut b = Builder::new()
        .string("type", e.kind.as_str())
        .string("source", e.source.as_str())
        .string("id", e.id.as_str())
        .string("path", e.path.as_str());
    for (name, value) in [
        ("root", e.root.as_deref()),
        ("title", e.title.as_deref()),
        ("showTitle", Some(boot_entry_title(e))),
        ("sortKey", e.sort_key.as_deref()),
        ("version", e.version.as_deref()),
        ("uname", e.uname.as_deref()),
        ("machineId", e.machine_id.as_deref()),
        ("architecture", e.architecture.as_deref()),
        ("options", options.as_deref()),
        ("linux", e.kernel.as_deref()),
        ("efi", e.efi.as_deref()),
        ("uki", e.uki.as_deref()),
        ("ukiUrl", e.uki_url.as_deref()),
    ] {
        b = b.non_null(name, value);
    }
    b = b
        .non_null("profile", e.profile)
        .strv_non_empty("initrd", &e.initrd)
        .non_null("devicetree", e.device_tree.as_deref())
        .strv_non_empty("devicetreeOverlay", &e.device_tree_overlay)
        .boolean("isReported", e.reported_by_loader)
        .non_null("triesLeft", e.tries_left)
        .non_null("triesDone", e.tries_done)
        .non_null("isDefault", c.default_entry.map(|d| d == i))
        .non_null("isSelected", c.selected_entry.map(|s| s == i));

    // Clients still know addons, though "extras" has everything.
    let global = boot_entry_global_extras(c, e);
    let addons: Vec<_> = global
        .iter()
        .map(|extra| ("globalAddon", extra))
        .chain(e.local_extras.iter().map(|extra| ("localAddon", extra)))
        .filter(|(_, extra)| extra.kind == BootEntryExtraType::Addon)
        .collect();
    let mut cmdline = options;
    let mut array = Vec::new();
    for (name, extra) in addons {
        let options = extra.cmdline.as_deref();
        array.push(
            Builder::new()
                .string(name, extra.location.as_str())
                .string_non_empty("options", options)
                .build(),
        );
        if let Some(options) = options {
            let c = cmdline.get_or_insert_default();
            c.push(' ');
            c.push_str(options);
        }
    }
    let addons = if array.is_empty() {
        Value::NULL
    } else {
        json!(array)
    };
    let extras: Vec<_> = global
        .iter()
        .chain(&e.local_extras)
        .map(|extra| extra.location.as_str())
        .collect();
    Some(
        b.pair("addons", addons)
            .non_null("cmdline", cmdline)
            .strv_non_empty("extras", extras)
            .build(),
    )
}

pub fn show_boot_entries(config: &BootConfig, json_format: FormatFlags) -> Result {
    if json_format.enabled() {
        let array: Vec<_> = (0..config.entries.len())
            .filter_map(|i| boot_entry_to_json(config, i))
            .collect();
        return dump_stdout(Some(&json!(array)), json_format | FormatFlags::EMPTY_ARRAY);
    }
    for (n, e) in config.entries.iter().enumerate() {
        if n > 0 {
            let _ = writeln!(stdout());
        }
        show_boot_entry(
            config,
            e,
            config.default_entry == Some(n),
            config.selected_entry == Some(n),
            true,
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/bootspec.rs"]
mod tests;
