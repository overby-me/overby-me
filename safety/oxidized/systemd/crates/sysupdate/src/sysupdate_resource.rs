//! `src/sysupdate/sysupdate-resource.c`: where versions come from and go to.

use std::cmp::Ordering;
use std::os::fd::{AsFd, AsRawFd};
use std::rc::Rc;

use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::{FileStat, Mode, fstat, fstatat, stat};

use sd_basic::blockdev_util::block_get_whole_disk;
use sd_basic::build_path::invoke_callout_binary;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::dirent_util::{Dirent, read_entries_no_type};
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::fd_util::fd_reopen;
use sd_basic::fileio::{ReadFullFileFlags, read_full_fd, xopendirat};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hexdecoct::unhexmem;
use sd_basic::id128::Id128;
use sd_basic::os_util::ImageClass;
use sd_basic::path_util::{
    empty_to_root, last_path_component, path_compare, path_is_absolute, path_is_normalized,
    path_join,
};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork_full, pidref_wait_for_terminate_and_check,
};
use sd_basic::string_util::{string_has_cc, strverscmp_improved};
use sd_basic::time::{USEC_INFINITY, format_timestamp, now, parse_calendar_date, timespec_load};
use sd_basic::utf8::utf8_is_valid;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_info, log_warning,
    log_warning_errno_field, string_table,
};
use sd_boot_shared::find_esp::{find_esp_and_warn, find_xbootldr_and_warn};
use sd_device::devname_from_devnum;
use sd_dissect::blockdev_util::{get_block_device_harder, get_block_device_harder_fd};
use sd_dissect::extension_util::extension_overlay_block;
use sd_shared::gpt::GptPartitionType;
use sd_shared::import_util::import_url_append_component;
use sd_shared::log_error_synthetic;

use crate::sysupdate_cache::WebCache;
use crate::sysupdate_instance::{Instance, InstanceMetadata};
use crate::sysupdate_partition::{
    PartitionInfo, gpt_partition_type_uuid_for_sysupdate_partial,
    gpt_partition_type_uuid_for_sysupdate_pending, read_partitions,
};
use crate::sysupdate_pattern::{
    PatternMatch, pattern_match_many, pattern_skip_glob_directory_prefix,
};

pub use sd_basic::config::SYSTEMD_PULL_PATH;

string_table! {
    pub enum ResourceType {
        UrlFile = "url-file",
        UrlTar = "url-tar",
        Tar = "tar",
        Partition = "partition",
        RegularFile = "regular-file",
        Directory = "directory",
        Subvolume = "subvolume",
    }
}

impl ResourceType {
    pub fn is_source(self) -> bool {
        self != Self::Partition
    }

    pub fn is_target(self) -> bool {
        matches!(
            self,
            Self::Partition | Self::RegularFile | Self::Directory | Self::Subvolume
        )
    }

    /// Whether this is about file system objects, and not about something below the file system.
    pub fn is_filesystem(self) -> bool {
        matches!(
            self,
            Self::Tar | Self::RegularFile | Self::Directory | Self::Subvolume
        )
    }

    pub fn is_tar(self) -> bool {
        matches!(self, Self::Tar | Self::UrlTar)
    }

    pub fn is_url(self) -> bool {
        matches!(self, Self::UrlTar | Self::UrlFile)
    }
}

string_table! {
    pub enum PathRelativeTo {
        Root = "root",
        Esp = "esp",
        Xbootldr = "xbootldr",
        /// `$BOOT` of the Boot Loader Specification.
        Boot = "boot",
        Explicit = "explicit",
    }
}

/// The section a resource is configured in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceSide {
    Source,
    Target,
}

#[derive(Debug)]
pub struct Resource {
    pub side: ResourceSide,
    pub resource_type: ResourceType,

    pub path: Option<String>,
    /// Find the block device of the root file system, only for targets.
    pub path_auto: bool,
    pub path_relative_to: PathRelativeTo,
    pub patterns: Vec<String>,
    pub partition_type: Option<GptPartitionType>,

    pub instances: Vec<Rc<Instance>>,

    /// Of a partition table: how many slots are unassigned.
    pub n_empty: usize,
}

impl Resource {
    pub fn new(side: ResourceSide, resource_type: ResourceType) -> Self {
        Self {
            side,
            resource_type,
            path: None,
            path_auto: false,
            path_relative_to: PathRelativeTo::Root,
            patterns: Vec::new(),
            partition_type: None,
            instances: Vec::new(),
            n_empty: 0,
        }
    }

    /// Only empty before the paths are resolved.
    pub fn path(&self) -> &str {
        self.path.as_deref().unwrap_or_default()
    }

    fn instance(&self, path: String, metadata: InstanceMetadata) -> Instance {
        Instance {
            resource_type: self.resource_type,
            side: self.side,
            metadata,
            path,
            partition_info: PartitionInfo::default(),
            is_partial: false,
            is_pending: false,
        }
    }
}

pub fn resource_has_glob_directory_pattern(rr: &Resource) -> bool {
    rr.patterns
        .iter()
        .any(|p| pattern_skip_glob_directory_prefix(p).is_some())
}

/// Where we are below the path of the resource.
struct Position {
    relpath: String,
    /// Without the prefixes `.sysupdate.partial.` and the like, so that the patterns of the user still apply.
    relpath_for_matching: String,
    is_partial: bool,
    is_pending: bool,
}

fn join(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_string()
    } else {
        path_join(&[directory, name])
    }
}

/// `None` if the entry is of no interest.
fn stat_entry(rr: &Resource, d: &Dir, de: &Dirent, m: libc::mode_t) -> Result<Option<FileStat>> {
    match de.kind {
        libc::DT_UNKNOWN | libc::DT_DIR => {}
        libc::DT_REG if m == libc::S_IFREG => {}
        _ => return Ok(None),
    }
    let flags = AtFlags::AT_NO_AUTOMOUNT | AtFlags::AT_SYMLINK_NOFOLLOW;
    let st = match fstatat(d.as_fd(), de.name.as_c_str(), flags) {
        Ok(st) => st,
        // Gone by now?
        Err(Errno::ENOENT) => return Ok(None),
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to stat {}/{}",
                rr.path(),
                de.name.to_string_lossy()
            ));
        }
    };
    let format = st.st_mode & libc::S_IFMT;
    let may_descend = format == libc::S_IFDIR && m == libc::S_IFREG;
    Ok((may_descend || format == m).then_some(st))
}

fn resource_load_from_directory_recursive(
    rr: &mut Resource,
    d: &mut Dir,
    m: libc::mode_t,
    parent: &Position,
) -> Result {
    let entries = read_entries_no_type(d)
        .map_err(|e| log_error_errno!(e, "Failed to read directory '{}'", rr.path()))?;
    for de in entries {
        let Some(st) = stat_entry(rr, d, &de, m)? else {
            continue;
        };
        let is_dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
        let Some(name) = de.name() else {
            // Patterns are text, and match other names only through the glob directory prefix.
            log_debug!(
                "Name of '{}/{}' is not valid UTF-8, skipping.",
                rr.path(),
                join(&parent.relpath, &de.name.to_string_lossy())
            );
            continue;
        };

        let (stripped, is_partial, is_pending) =
            if let Some(stripped) = name.strip_prefix(".sysupdate.partial.") {
                (stripped, true, false)
            } else if let Some(stripped) = name.strip_prefix(".sysupdate.pending.") {
                (stripped, false, true)
            } else {
                (name, parent.is_partial, parent.is_pending)
            };
        let position = Position {
            relpath: join(&parent.relpath, name),
            relpath_for_matching: join(&parent.relpath_for_matching, stripped),
            is_partial,
            is_pending,
        };

        // Regular files are looked for in all subdirectories if a pattern has the glob directory prefix.
        let mut descend = is_dir && m == libc::S_IFREG && resource_has_glob_directory_pattern(rr);
        let mut fields = InstanceMetadata::default();
        if !descend {
            match pattern_match_many(&rr.patterns, &position.relpath_for_matching)
                .map_err(|e| log_error_errno!(e, "Failed to match pattern"))?
            {
                PatternMatch::No => continue,
                // The pattern continues with '/'.
                PatternMatch::Retry if !is_dir => continue,
                PatternMatch::Retry => descend = true,
                PatternMatch::Yes(found) => fields = found,
                PatternMatch::YesAndRetry(found) => {
                    // A directory cannot be an instance here, but another pattern wants to descend.
                    descend = is_dir && m != libc::S_IFDIR;
                    fields = found;
                }
            }
        }

        if descend {
            let mut subdir = match xopendirat(d.as_fd(), name, OFlag::O_NOFOLLOW) {
                Ok(subdir) => subdir,
                // Gone by now?
                Err(Errno::ENOENT) => continue,
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to open directory {}/{}",
                        rr.path(),
                        position.relpath
                    ));
                }
            };
            resource_load_from_directory_recursive(rr, &mut subdir, m, &position)?;
            continue;
        }
        if is_dir && m != libc::S_IFDIR {
            continue;
        }

        // Inherited from the source, if not explicitly overwritten.
        if fields.mtime == USEC_INFINITY {
            let mtime = libc::timespec {
                tv_sec: st.st_mtime,
                tv_nsec: st.st_mtime_nsec,
            };
            fields.mtime = match timespec_load(&mtime) {
                0 => USEC_INFINITY,
                mtime => mtime,
            };
        }
        // Without world-writability, suid and the like, for safety.
        fields.mode = fields.mode.or(Some(st.st_mode & 0o775));

        let mut instance = rr.instance(path_join(&[rr.path(), &position.relpath]), fields);
        instance.is_partial = is_partial;
        instance.is_pending = is_pending;
        rr.instances.push(Rc::new(instance));
    }
    Ok(())
}

fn resource_load_from_directory(rr: &mut Resource, m: libc::mode_t) -> Result {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut d = match Dir::open(rr.path(), flags, Mode::empty()) {
        Ok(d) => d,
        Err(Errno::ENOENT) => {
            log_debug_errno!(
                Errno::ENOENT,
                "Directory {} does not exist, not loading any resources",
                rr.path()
            );
            return Ok(());
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to open directory '{}'",
                rr.path()
            ));
        }
    };
    let start = Position {
        relpath: String::new(),
        relpath_for_matching: String::new(),
        is_partial: false,
        is_pending: false,
    };
    resource_load_from_directory_recursive(rr, &mut d, m, &start)
}

/// The types that stand for a transfer that is not finished, see sysupdate_partition.rs.
pub(crate) fn derived_partition_types(uuid: Id128) -> Result<(Id128, Id128)> {
    let partial = gpt_partition_type_uuid_for_sysupdate_partial(uuid)
        .map_err(|e| log_error_errno!(e, "Failed to derive partial partition type UUID"))?;
    let pending = gpt_partition_type_uuid_for_sysupdate_pending(uuid)
        .map_err(|e| log_error_errno!(e, "Failed to derive pending partition type UUID"))?;
    Ok((partial, pending))
}

fn resource_load_from_blockdev(rr: &mut Resource) -> Result {
    for pinfo in read_partitions(rr.path())? {
        let (mut is_partial, mut is_pending) = (false, false);
        if let Some(t) = &rr.partition_type {
            let (partial_type, pending_type) = derived_partition_types(t.uuid)?;
            if pinfo.partition_type == partial_type {
                is_partial = true;
            } else if pinfo.partition_type == pending_type {
                is_pending = true;
            } else if pinfo.partition_type != t.uuid {
                continue;
            }
        }

        let label = pinfo.label.as_deref().unwrap_or_default();
        // Not used so far.
        if label == "_empty" {
            rr.n_empty += 1;
            continue;
        }

        let mut fields = match pattern_match_many(&rr.patterns, label)
            .map_err(|e| log_error_errno!(e, "Failed to match pattern"))?
        {
            PatternMatch::No | PatternMatch::Retry => continue,
            PatternMatch::Yes(fields) | PatternMatch::YesAndRetry(fields) => fields,
        };
        // Inherited from the source, if not configured explicitly.
        fields.partition_uuid = fields.partition_uuid.or(Some(pinfo.uuid));
        fields.partition_flags = fields.partition_flags.or(Some(pinfo.flags));
        fields.read_only = fields.read_only.or(Some(pinfo.read_only));

        let mut instance = rr.instance(pinfo.device.clone().unwrap_or_default(), fields);
        instance.partition_info = pinfo;
        instance.is_partial = is_partial;
        instance.is_pending = is_pending;
        rr.instances.push(Rc::new(instance));
    }
    Ok(())
}

/// Downloads a SHA256SUMS file.
fn download_manifest(url: &str, verify_signature: bool) -> Result<Vec<u8>> {
    let suffixed_url = import_url_append_component(url, Some("SHA256SUMS"))
        .map_err(|e| log_error_errno!(e, "Failed to append SHA256SUMS to URL"))?;
    let (read, write) = nix::unistd::pipe2(OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to allocate pipe"))?;

    log_info!(
        "{} Acquiring manifest file {suffixed_url}{}",
        glyph(Glyph::Download),
        glyph(Glyph::Ellipsis)
    );

    let verify = if verify_signature { "signature" } else { "no" };
    let cmdline = [
        SYSTEMD_PULL_PATH,
        "raw",
        // Just the specified URL, nothing else.
        "--direct",
        "--verify",
        verify,
        &suffixed_url,
        "-",
    ]
    .map(str::to_string);
    let child = pidref_safe_fork_full(
        "(sd-pull)",
        Some([-1, write.as_raw_fd(), libc::STDERR_FILENO]),
        &mut [],
        ForkFlags::RESET_SIGNALS
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::DEATHSIG_SIGTERM
            | ForkFlags::REARRANGE_STDIO
            | ForkFlags::LOG,
    )?;
    let pidref = match child {
        ForkResult::Parent(pidref) => pidref,
        ForkResult::Child(_) => {
            let e = invoke_callout_binary(SYSTEMD_PULL_PATH, &cmdline);
            log_error_errno!(e, "Failed to execute {SYSTEMD_PULL_PATH} tool");
            // SAFETY: the parent does not expect anything of the child but its exit status.
            unsafe { libc::_exit(libc::EXIT_FAILURE) }
        }
    };
    drop(write);

    // The tool can validate the download only when it is complete, but passes on the data as it runs. So the exit
    // status has to be checked before anybody looks at the data.
    let buffer = read_full_fd(read.as_fd(), None, None, ReadFullFileFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to read manifest file from child"))?;
    drop(read);

    match pidref_wait_for_terminate_and_check(Some("(sd-pull)"), &pidref, WaitFlags::LOG)? {
        0 => Ok(buffer),
        _ => Err(Errno::EPROTO),
    }
}

/// Of an empty file.
const EXPECTED_HASH: [u8; 32] = [
    0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9, 0x24,
    0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55,
];

/// Validates the files `BEST-BEFORE-*` of a manifest, of which only the name counts for now. Any of them with a date in
/// the past is a failure. Returns whether this was such a file, which is not matched against patterns then.
fn process_magic_file(name: &str, hash: &[u8]) -> Result<bool> {
    let Some(date) = name.strip_prefix("BEST-BEFORE-") else {
        return Ok(false);
    };

    // The contents are ignored, but people shall not rely on that: maybe they will mean something one day.
    if hash != EXPECTED_HASH {
        log_warning!(
            "Hash of best before marker file '{name}' has unexpected value, proceeding anyway."
        );
    }

    let best_before = match parse_calendar_date(date) {
        Ok(v) => v,
        Err(e) => {
            log_warning_errno_field!(
                e,
                "Found best before marker with an invalid date, ignoring: {name}"
            );
            return Ok(false);
        }
    };
    let nw = now(libc::CLOCK_REALTIME);
    if best_before < nw {
        let [best_before, nw] = [best_before, nw].map(|t| format_timestamp(t).unwrap_or_default());
        match secure_getenv_bool("SYSTEMD_SYSUPDATE_VERIFY_FRESHNESS") {
            Ok(false) => {
                log_warning!(
                    "Best before marker indicates out-of-date file list, but told to ignore this, hence ignoring ({best_before} < {nw})."
                );
                return Ok(true);
            }
            Ok(true) | Err(Errno::ENXIO) => {}
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to parse $SYSTEMD_SYSUPDATE_VERIFY_FRESHNESS, ignoring"
                );
            }
        }
        return Err(log_error_synthetic!(
            Errno::ESTALE,
            "Best before marker indicates out-of-date file list, refusing ({best_before} < {nw})."
        ));
    }

    log_info!("Found best before marker, and it checks out, proceeding.");
    Ok(true)
}

/// Splits off the first line, which is the hash of a file and its name.
fn parse_manifest_line(p: &str, line_nr: usize) -> Result<([u8; 32], &str, &str)> {
    let refuse = |e: Errno, what: &str| {
        log_error!("{what} at manifest line {line_nr}, refusing.");
        e
    };

    // 64 characters of the hash, separator, filename and newline.
    if p.len() < 67 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Corrupt manifest at line {line_nr}, refusing."
        ));
    }
    if p.starts_with('\\') {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "File names with escapes not supported in manifest at line {line_nr}, refusing."
        ));
    }
    let (digest, rest) = p.as_bytes().split_at(64);
    let h = unhexmem(digest).map_err(|e| refuse(e, "Failed to parse digest"))?;
    let h: [u8; 32] = h.try_into().map_err(|h: Vec<u8>| {
        log_error_synthetic!(
            Errno::EINVAL,
            "Manifest hash at line {line_nr} decoded to {} bytes, refusing.",
            h.len()
        )
    })?;

    if rest[0] != b' ' {
        return Err(refuse(Errno::EINVAL, "Missing space separator"));
    }
    if !matches!(rest[1], b'*' | b' ') {
        return Err(refuse(Errno::EINVAL, "Missing binary/text input marker"));
    }
    // What was cut off is ASCII.
    let p = &p[66..];
    let Some((name, rest)) = p.split_once('\n') else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Truncated manifest file at line {line_nr}, refusing."
        ));
    };
    if name.is_empty() {
        return Err(refuse(Errno::EINVAL, "Empty filename specified"));
    }
    // Plain names and relative subpaths are fine. '%' would end up in the URL as it is, and curl's decoding of it could
    // lead to ".." after our check.
    if path_is_absolute(name) || !path_is_normalized(name) || name.contains('%') {
        return Err(refuse(Errno::EINVAL, "Invalid filename specified"));
    }
    if string_has_cc(name, "") {
        return Err(refuse(
            Errno::EINVAL,
            "Filename contains control characters",
        ));
    }
    Ok((h, name, rest))
}

fn resource_load_from_web(
    rr: &mut Resource,
    verify: bool,
    web_cache: Option<&mut WebCache>,
) -> Result {
    let cached = web_cache
        .as_ref()
        .and_then(|c| c.get_item(rr.path(), verify))
        .map(|i| i.data.clone());
    let hit = cached.is_some();
    log_debug!(
        "Manifest web cache {} for {}.",
        if hit { "hit" } else { "miss" },
        rr.path()
    );
    let manifest = match cached {
        Some(manifest) => manifest,
        None => download_manifest(rr.path(), verify)?,
    };

    if manifest.contains(&0) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Manifest file has embedded NUL byte, refusing."
        ));
    }
    // Stricter than str, which may have noncharacters.
    let Some(mut left) = std::str::from_utf8(&manifest)
        .ok()
        .filter(|m| utf8_is_valid(m))
    else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Manifest file is not valid UTF-8, refusing."
        ));
    };

    let mut line_nr = 1;
    while !left.is_empty() {
        let (h, name, rest) = parse_manifest_line(left, line_nr)?;
        if name.contains('/') && last_path_component(name).starts_with("BEST-BEFORE-") {
            log_warning!(
                "Ignoring best-before marker '{name}' in subdirectory at manifest line {line_nr}."
            );
        }

        if !process_magic_file(name, &h)?
            && let PatternMatch::Yes(mut fields) | PatternMatch::YesAndRetry(mut fields) =
                pattern_match_many(&rr.patterns, name)
                    .map_err(|e| log_error_errno!(e, "Failed to match pattern"))?
        {
            let path = import_url_append_component(rr.path(), Some(name))
                .map_err(|e| log_error_errno!(e, "Failed to build instance URL"))?;
            if fields.sha256sum.is_some_and(|sum| sum != h) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "SHA256 sum parsed from filename and manifest don't match at line {line_nr}, refusing."
                ));
            }
            fields.sha256sum = Some(h);
            rr.instances.push(Rc::new(rr.instance(path, fields)));
        }

        left = rest;
        line_nr += 1;
    }

    if let Some(web_cache) = web_cache.filter(|_| !hit) {
        match web_cache.add_item(rr.path(), verify, &manifest) {
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to add manifest '{}' to cache, ignoring",
                    rr.path()
                );
            }
            Ok(_) => log_debug!("Added manifest '{}' to cache.", rr.path()),
        }
    }
    Ok(())
}

/// The newest version first. Instances do not have to be unique, not even in directories since there can be several
/// patterns, hence the path as second criterion.
fn instance_cmp(a: &Instance, b: &Instance) -> Ordering {
    strverscmp_improved(b.version(), a.version()).then_with(|| path_compare(&a.path, &b.path))
}

pub fn resource_load_instances(
    rr: &mut Resource,
    verify: bool,
    web_cache: Option<&mut WebCache>,
) -> Result {
    match rr.resource_type {
        ResourceType::Tar | ResourceType::RegularFile => {
            resource_load_from_directory(rr, libc::S_IFREG)
        }
        ResourceType::Directory | ResourceType::Subvolume => {
            resource_load_from_directory(rr, libc::S_IFDIR)
        }
        ResourceType::Partition => resource_load_from_blockdev(rr),
        ResourceType::UrlFile | ResourceType::UrlTar => {
            resource_load_from_web(rr, verify, web_cache)
        }
    }?;

    rr.instances.sort_by(|a, b| instance_cmp(a, b));

    // The same version can be there twice for several reasons: patterns of a transition between naming schemes, copies in
    // subdirectories, or markers like @s and @t for which the files have different values. That may be a surprise.
    for (a, b) in rr.instances.iter().zip(rr.instances.iter().skip(1)) {
        if strverscmp_improved(a.version(), b.version()).is_ne() || a.path == b.path {
            continue;
        }
        let suffix = if a.version() == b.version() {
            String::new()
        } else {
            format!("/'{}'", b.version())
        };
        log_info!(
            "Multiple instances of version '{}'{suffix} found at '{}' and '{}'.",
            a.version(),
            a.path,
            b.path
        );
    }
    Ok(())
}

/// If there are several of one version, it depends on the way the search goes which of them is found. So this has to be
/// bsearch() of glibc.
pub fn resource_find_instance(rr: &Resource, version: &str) -> Option<Rc<Instance>> {
    let (mut l, mut u) = (0, rr.instances.len());
    while l < u {
        let i = usize::midpoint(l, u);
        match strverscmp_improved(rr.instances[i].version(), version) {
            Ordering::Less => u = i,
            Ordering::Greater => l = i + 1,
            Ordering::Equal => return Some(Rc::clone(&rr.instances[i])),
        }
    }
    None
}

/// The device of the file system that has the operating system. If the root mount was replaced by a volatile file system
/// the original device is symlinked in /run. The root file system itself does not count, as it might be a tmpfs, with the
/// operating system in /usr/ alone.
fn find_root_device() -> Result<libc::dev_t> {
    match stat("/run/systemd/volatile-root") {
        Err(Errno::ENOENT) => {
            let d = match get_block_device_harder("/usr/") {
                // Maybe an overlayfs of system extensions.
                Ok(None) => extension_overlay_block("/usr/", ImageClass::Sysext),
                r => r,
            };
            d.map(Option::unwrap_or_default)
                .map_err(|e| log_error_errno!(e, "Failed to determine block device of file system"))
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to stat /run/systemd/volatile-root"
        )),
        Ok(st) if st.st_mode & libc::S_IFMT != libc::S_IFBLK => Err(log_error_synthetic!(
            Errno::ENOTBLK,
            "/run/systemd/volatile-root is not linked to a block device."
        )),
        Ok(st) => Ok(st.st_rdev),
    }
}

/// `None` if the path is fine as it is. Else the device of the file system, which has to be resolved to the whole disk.
fn resolve_partition_path(
    rr: &mut Resource,
    root: Option<&str>,
    node: Option<&str>,
) -> Result<Option<libc::dev_t>> {
    let path = rr.path().to_string();
    let chased = chase(
        &path,
        root,
        ChaseFlags::PREFIX_ROOT | ChaseFlags::TRIGGER_AUTOFS,
    )
    .and_then(|c| Ok((c.path, c.fd.ok_or(Errno::ENOENT)?)));
    let (resolved, fd) = chased.map_err(|e| log_error_errno!(e, "Failed to resolve '{path}'"))?;
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat '{resolved}'"))?;
    let format = st.st_mode & libc::S_IFMT;

    if format == libc::S_IFBLK && root.is_some() {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "When using --root= or --image= access to device nodes is prohibited."
        ));
    }
    if matches!(format, libc::S_IFREG | libc::S_IFBLK) {
        // No need to find a backing device.
        rr.path = Some(resolved);
        return Ok(None);
    }
    if format != libc::S_IFDIR {
        return Err(log_error_synthetic!(
            Errno::ENOTDIR,
            "Target path '{path}' does not refer to regular file, directory or block device, refusing."
        ));
    }
    // With --image= all file systems are on the same loopback device.
    if let Some(node) = node {
        rr.path = Some(node.to_string());
        return Ok(None);
    }

    let real_fd = fd_reopen(
        fd.as_fd(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to convert O_PATH file descriptor for {path} to regular file descriptor"
        )
    })?;
    let d = get_block_device_harder_fd(real_fd.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to determine block device of file system"))?;
    Ok(Some(d.unwrap_or_default()))
}

fn resolve_boot_path(relative_to: PathRelativeTo, root: Option<&str>) -> Result<String> {
    let xbootldr = match relative_to {
        PathRelativeTo::Boot | PathRelativeTo::Xbootldr => find_xbootldr_and_warn(root, None, None),
        _ => Err(Errno::ENOKEY),
    };
    let p = match xbootldr {
        Err(Errno::ENOKEY) => find_esp_and_warn(root, None, None),
        r => r,
    }
    .map_err(|e| log_error_errno!(e, "Failed to resolve $BOOT"))?;
    log_debug!("Resolved $BOOT to '{}'", p.path);
    Ok(p.path)
}

fn resolve_filesystem_path(
    rr: &mut Resource,
    root: Option<&str>,
    relative_to_directory: Option<&str>,
) -> Result {
    let mut chase_flags =
        ChaseFlags::NONEXISTENT | ChaseFlags::PREFIX_ROOT | ChaseFlags::TRIGGER_AUTOFS;
    let relative_to = match rr.path_relative_to {
        // Without the directory the definition would have been refused.
        PathRelativeTo::Explicit => relative_to_directory.unwrap_or_default().to_string(),
        PathRelativeTo::Root => empty_to_root(root).to_string(),
        relative_to => {
            // The firmware reads this partition, so there should be no symlinks.
            chase_flags |= ChaseFlags::PROHIBIT_SYMLINKS;
            resolve_boot_path(relative_to, root)?
        }
    };
    let chased = chase(rr.path(), Some(&relative_to), chase_flags).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to resolve '{}' (relative to '{relative_to}')",
            rr.path()
        )
    })?;
    rr.path = Some(chased.path);
    Ok(())
}

pub fn resource_resolve_path(
    rr: &mut Resource,
    root: Option<&str>,
    relative_to_directory: Option<&str>,
    node: Option<&str>,
) -> Result {
    use {PathRelativeTo as P, ResourceType as T};
    if matches!(rr.path_relative_to, P::Esp | P::Xbootldr | P::Boot)
        && !matches!(rr.resource_type, T::RegularFile | T::Directory)
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Paths relative to {} are only allowed for regular-file or directory resources.",
            rr.path_relative_to
        ));
    }

    let d = if rr.path_auto {
        if rr.resource_type != T::Partition {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Automatic root path discovery only supported for partition resources."
            ));
        }
        if let Some(node) = node {
            rr.path = Some(node.to_string());
            return Ok(());
        }
        if root.is_some() {
            return Err(log_error_synthetic!(
                Errno::EPERM,
                "Block device is not allowed when using --root= mode."
            ));
        }
        find_root_device()?
    } else if rr.resource_type == T::Partition {
        match resolve_partition_path(rr, root, node)? {
            Some(d) => d,
            None => return Ok(()),
        }
    } else if rr.resource_type.is_filesystem() {
        return resolve_filesystem_path(rr, root, relative_to_directory);
    } else {
        return Ok(());
    };

    let disk = block_get_whole_disk(d).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to find whole disk device for partition backing file system"
        )
    })?;
    if disk == d {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "File system is not placed on a partition block device, cannot determine whole block device backing root file system."
        ));
    }
    let p = devname_from_devnum(libc::S_IFBLK, disk)?;
    match &rr.path {
        Some(path) => log_info!("Automatically discovered block device '{p}' from '{path}'."),
        None => log_info!("Automatically discovered root block device '{p}'."),
    }
    rr.path = Some(p);
    Ok(())
}

#[cfg(test)]
#[path = "tests/resource.rs"]
mod tests;
