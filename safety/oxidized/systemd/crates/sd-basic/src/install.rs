//! Enabling and disabling of units, and everything else that is about the symlinks to them.

use crate::chase::{ChaseFlags, chase, chase_and_access, chase_and_open};
use crate::conf_files::{ConfFilesFlags, conf_files_list_strv};
use crate::conf_parser::{
    ConfigParseFlags, ParseContext, config_item_perf_lookup, config_parse, config_parse_strv,
};
use crate::config::SYSTEM_DATA_UNIT_DIR;
use crate::constants::conf_paths;
use crate::dirent_util::{Dirent, read_entries};
use crate::errno::{Errno, Result, errno_of};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fd_util::AT_FDCWD;
use crate::fileio::{LONG_LINE_MAX, read_stripped_line};
use crate::fs_util::{
    get_files_in_directory, readlink_malloc, readlinkat_malloc, rmdir_parents, symlink_atomic,
};
use crate::glob_util::fnmatch;
use crate::glyph_util::{Glyph, glyph};
use crate::install_printf::install_name_printf;
use crate::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING, SyntaxLocation};
use crate::path_lookup::{
    LookupPaths, LookupPathsFlags, lookup_paths_init, path_is_user_config_dir,
};
use crate::path_util::{
    is_path, path_equal, path_equal_filename, path_equal_opt, path_equal_or_inode_same,
    path_extract_directory, path_extract_filename, path_extract_filename_full, path_in_set,
    path_is_absolute, path_join, path_make_absolute, path_simplify, path_startswith,
    path_startswith_set,
};
use crate::rm_rf::{RemoveFlags, rm_rf};
use crate::runtime_scope::RuntimeScope;
use crate::special::SPECIAL_DEFAULT_TARGET;
use crate::stat_util::{
    null_or_empty, null_or_empty_path, null_or_empty_path_with_root, stat_verify_regular,
    verify_regular_at,
};
use crate::string_util::{endswith_set, first_word};
use crate::strv::{strv_contains, strv_fnmatch_or_empty, strv_join, strv_split, strv_uniq};
use crate::unit_def::{UnitDependency, UnitType};
use crate::unit_file::{
    unit_file_resolve_symlink, unit_symlink_name_compatible, unit_type_may_alias,
    unit_type_may_template, unit_validate_alias_symlink_or_warn,
};
use crate::unit_name::{
    UnitNameFlags, unit_instance_is_valid, unit_name_classify, unit_name_is_valid,
    unit_name_replace_instance, unit_name_template, unit_name_to_instance, unit_name_to_type,
};
use crate::{conf_log, conf_log_errno, conf_log_errno_field};
use indexmap::IndexMap;
use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fstat, lstat};
use nix::unistd::{UnlinkatFlags, symlinkat, unlinkat};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::BufReader;
use std::os::fd::{AsFd, OwnedFd};

pub use crate::unit_file::UnitFileState;

string_table! {
    pub enum UnitFilePresetMode {
        Full = "full",
        EnableOnly = "enable-only",
        DisableOnly = "disable-only",
    }
}

string_table! {
    pub enum PresetAction {
        Unknown = "unknown",
        Enable = "enabled",
        Disable = "disabled",
        Ignore = "ignored",
    }
}

string_table! {
    pub enum InstallChangeType {
        Symlink = "symlink",
        Unlink = "unlink",
        IsMasked = "masked",
        IsMaskedGenerator = "masked by generator",
        IsDangling = "dangling",
        DestinationNotPresent = "destination not present",
        AuxiliaryFailed = "auxiliary unit failed",
    }
}

string_table! {
    pub enum InstallMode {
        Regular = "regular",
        Linked = "linked",
        Alias = "alias",
        Masked = "masked",
    }
}

bitflags::bitflags! {
    /// The lower three are part of the D-Bus API.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct UnitFileFlags: u32 {
        const RUNTIME = 1 << 0;
        const FORCE = 1 << 1;
        const PORTABLE = 1 << 2;
        const DRY_RUN = 1 << 3;
        const IGNORE_AUXILIARY_FAILURE = 1 << 4;
        const MASK_PUBLIC = Self::RUNTIME.bits() | Self::PORTABLE.bits() | Self::FORCE.bits();
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct SearchFlags: u32 {
        const LOAD = 1 << 0;
        const FOLLOW_CONFIG_SYMLINKS = 1 << 1;
        const DROPIN = 1 << 2;
        /// Do not look up the template if the instance does not exist.
        const IGNORE_TEMPLATE = 1 << 3;
    }
}

/// Something that was done, noticed or failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallChange {
    pub result: Result<InstallChangeType>,
    /// Or the name of a unit.
    pub path: String,
    /// What the symlink points to; after an error, what the existing one points to.
    pub source: Option<String>,
}

pub fn install_changes_have_modification(changes: &[InstallChange]) -> bool {
    changes.iter().any(|c| {
        matches!(
            c.result,
            Ok(InstallChangeType::Symlink | InstallChangeType::Unlink)
        )
    })
}

/// Remembers the change and returns what it says.
pub fn install_changes_add(
    changes: &mut Vec<InstallChange>,
    result: Result<InstallChangeType>,
    path: &str,
    source: Option<&str>,
) -> Result<InstallChangeType> {
    changes.push(InstallChange {
        result,
        path: path_simplify(path),
        source: source.map(path_simplify),
    });
    result
}

fn install_change_dump_success(change: &InstallChange, t: InstallChangeType) {
    let path = &change.path;
    let source = change.source.as_deref().unwrap_or("(null)");
    match t {
        InstallChangeType::Symlink => {
            crate::log_info!(
                "Created symlink '{path}' {} '{source}'.",
                glyph(Glyph::ArrowRight)
            );
        }
        InstallChangeType::Unlink => crate::log_info!("Removed '{path}'."),
        InstallChangeType::IsMasked => crate::log_info!("Unit {path} is masked, ignoring."),
        InstallChangeType::IsMaskedGenerator => {
            crate::log_info!(
                "Unit {path} is masked via a generator and cannot be unmasked, skipping."
            );
        }
        InstallChangeType::IsDangling => {
            crate::log_info!("Unit {path} is an alias to a non-existent unit, ignoring.");
        }
        InstallChangeType::DestinationNotPresent => {
            crate::log_warning!(
                "Unit {source} is added as a dependency to a non-existent unit {path}."
            );
        }
        InstallChangeType::AuxiliaryFailed => {
            crate::log_warning!("Failed to enable auxiliary unit {path}, ignoring.");
        }
    }
}

/// The message for a failed change and the name of the D-Bus error, or the error itself if it is
/// none of the well-known ones.
pub fn install_change_dump_error(change: &InstallChange) -> Result<(String, &'static str)> {
    let path = &change.path;
    let source = change.source.as_deref();
    let Err(e) = change.result else {
        return Err(Errno::EINVAL);
    };
    Ok(match e {
        Errno::EEXIST => {
            let target = source
                .map(|s| format!(" and is a symlink to {s}"))
                .unwrap_or_default();
            (
                format!("File '{path}' already exists{target}"),
                "org.freedesktop.systemd1.UnitExists",
            )
        }
        Errno::ERFKILL => (
            format!("Unit {path} is masked"),
            "org.freedesktop.systemd1.UnitMasked",
        ),
        Errno::EADDRNOTAVAIL => (
            format!("Unit {path} is transient or generated"),
            "org.freedesktop.systemd1.UnitGenerated",
        ),
        Errno::ETXTBSY => (
            format!("File '{path}' is under the systemd unit hierarchy already"),
            "org.freedesktop.systemd1.UnitBadPath",
        ),
        Errno::EBADSLT => (
            format!("Invalid specifier in unit {path}"),
            "org.freedesktop.systemd1.BadUnitSetting",
        ),
        Errno::EIDRM => (
            format!(
                "Refusing to operate on template unit {} when destination unit {path} is a non-template unit",
                source.unwrap_or_default()
            ),
            "org.freedesktop.systemd1.BadUnitSetting",
        ),
        Errno::EUCLEAN => (
            format!("Invalid unit name {path}"),
            "org.freedesktop.systemd1.BadUnitSetting",
        ),
        Errno::ELOOP => (
            format!("Refusing to operate on linked unit file {path}"),
            "org.freedesktop.systemd1.UnitLinked",
        ),
        Errno::EXDEV => (
            match source {
                Some(source) => format!("Cannot alias {source} as {path}"),
                None => format!("Invalid unit reference {path}"),
            },
            "org.freedesktop.systemd1.BadUnitSetting",
        ),
        Errno::ENOENT => (
            format!("Unit {path} does not exist"),
            "org.freedesktop.systemd1.NoSuchUnit",
        ),
        Errno::ENOLINK => (
            format!("Unit {path} is an unresolvable alias"),
            "org.freedesktop.systemd1.NoSuchUnit",
        ),
        Errno::EUNATCH => (
            format!("Cannot resolve specifiers in unit {path}"),
            "org.freedesktop.systemd1.BadUnitSetting",
        ),
        e => return Err(e),
    })
}

/// Logs all changes, the successful ones unless `quiet`. Returns `error`, or if that is a success
/// the first error among the changes. `verb` is for the messages about errors.
pub fn install_changes_dump(
    error: Result,
    verb: &str,
    changes: &[InstallChange],
    quiet: bool,
) -> Result {
    let mut error = error;
    let mut err_logged = false;
    for i in changes {
        let e = match i.result {
            Ok(t) => {
                if !quiet {
                    install_change_dump_success(i, t);
                }
                continue;
            }
            Err(e) => e,
        };
        match install_change_dump_error(i) {
            Ok((message, _)) => {
                crate::log_full_errno_field!(LOG_ERR, e, "Failed to {verb} unit: {message}");
            }
            Err(e) => {
                crate::log_error_errno!(e, "Failed to {verb} unit {}", i.path);
            }
        }
        error = error.and(Err(e));
        err_logged = true;
    }
    if let Err(e) = error
        && !err_logged
    {
        let text = crate::errno::strerror(e);
        crate::log_full_errno_field!(LOG_ERR, e, "Failed to {verb} units: {text}.");
    }
    error
}

pub struct UnitFileList {
    pub path: String,
    pub state: UnitFileState,
}

/// What the [Install] section of a unit file says, and what kind of file it is.
#[derive(Clone, Debug)]
pub struct InstallInfo {
    pub name: String,
    pub path: Option<String>,
    pub root: Option<String>,
    pub aliases: Vec<String>,
    pub wanted_by: Vec<String>,
    pub required_by: Vec<String>,
    pub upheld_by: Vec<String>,
    pub also: Vec<String>,

    pub default_instance: Option<String>,
    pub symlink_target: Option<String>,
    /// `None` until the unit file was looked for.
    pub install_mode: Option<InstallMode>,
    /// Added by Also= of another unit.
    pub auxiliary: bool,
}

const UNIT_FILE_FOLLOW_SYMLINK_MAX: usize = 64;

impl InstallInfo {
    pub fn new(name: &str, path: Option<&str>, root: Option<&str>, auxiliary: bool) -> Self {
        Self {
            name: name.into(),
            path: path.map(Into::into),
            root: root.map(Into::into),
            aliases: Vec::new(),
            wanted_by: Vec::new(),
            required_by: Vec::new(),
            upheld_by: Vec::new(),
            also: Vec::new(),
            default_instance: None,
            symlink_target: None,
            install_mode: None,
            auxiliary,
        }
    }

    fn has_rules(&self) -> bool {
        !self.aliases.is_empty()
            || !self.wanted_by.is_empty()
            || !self.required_by.is_empty()
            || !self.upheld_by.is_empty()
    }

    fn has_also(&self) -> bool {
        !self.also.is_empty()
    }

    fn path(&self) -> &str {
        self.path.as_deref().unwrap_or_default()
    }

    fn path_or_name(&self) -> &str {
        self.path.as_deref().unwrap_or(&self.name)
    }
}

/// The units an operation is about, including those they refer to.
struct InstallContext {
    scope: RuntimeScope,
    infos: Vec<InstallInfo>,
    by_name: HashMap<String, usize>,
    will_process: VecDeque<usize>,
}

impl InstallContext {
    fn new(scope: RuntimeScope) -> Self {
        Self {
            scope,
            infos: Vec::new(),
            by_name: HashMap::new(),
            will_process: VecDeque::new(),
        }
    }
}

/// Keeps the first error, `RET_GATHER()`.
fn gather<T, U>(ret: &mut Result<T>, r: Result<U>) {
    if ret.is_ok()
        && let Some(e) = r.err()
    {
        *ret = Err(e);
    }
}

/// Like [`gather`], but successes that count replace earlier ones.
fn gather_count(ret: &mut Result<u32>, r: Result<u32>) {
    if ret.is_ok() && r != Ok(0) {
        *ret = r;
    }
}

fn in_search_path(lp: &LookupPaths, path: &str) -> Result<bool> {
    Ok(path_in_set(&path_extract_directory(path)?, &lp.search_path))
}

fn underneath_search_path(lp: &LookupPaths, path: &str) -> bool {
    path_startswith_set(path, &lp.search_path).is_some()
}

/// The path as seen from inside of the root directory, `None` if it is outside.
fn skip_root<'a>(root_dir: Option<&str>, path: &'a str) -> Option<&'a str> {
    let Some(root_dir) = root_dir else {
        return Some(path);
    };
    let rest = path_startswith(path, root_dir)?;
    if rest.starts_with('/') {
        return Some(rest);
    }
    let at = (path.len() - rest.len()).checked_sub(1)?;
    path[at..].starts_with('/').then(|| &path[at..])
}

fn is_one_of(path: &str, paths: &[&Option<String>]) -> bool {
    paths
        .iter()
        .any(|p| path_equal_opt(Some(path), p.as_deref()))
}

fn path_is_generator(lp: &LookupPaths, path: &str) -> Result<bool> {
    Ok(is_one_of(
        &path_extract_directory(path)?,
        &[&lp.generator, &lp.generator_early, &lp.generator_late],
    ))
}

fn path_is_transient(lp: &LookupPaths, path: &str) -> Result<bool> {
    Ok(is_one_of(&path_extract_directory(path)?, &[&lp.transient]))
}

fn path_is_control(lp: &LookupPaths, path: &str) -> Result<bool> {
    Ok(is_one_of(
        &path_extract_directory(path)?,
        &[&lp.persistent_control, &lp.runtime_control],
    ))
}

/// Whether the file is directly in one of the directories for configuration. There are no checks
/// for /etc or /run, which could not tell that from transient and generated units.
fn path_is_config(lp: &LookupPaths, path: &str) -> Result<bool> {
    Ok(is_one_of(
        &path_extract_directory(path)?,
        &[&lp.persistent_config, &lp.runtime_config],
    ))
}

fn path_is_runtime(lp: &LookupPaths, path: &str, check_parent: bool) -> Result<bool> {
    if skip_root(lp.root_dir.as_deref(), path).is_some_and(|p| path_startswith(p, "/run").is_some())
    {
        return Ok(true);
    }
    let parent;
    let path = if check_parent {
        parent = path_extract_directory(path)?;
        &parent
    } else {
        path
    };
    let runtime = [
        &lp.runtime_config,
        &lp.generator,
        &lp.generator_early,
        &lp.generator_late,
        &lp.transient,
        &lp.runtime_control,
    ];
    Ok(is_one_of(path, &runtime))
}

fn path_is_vendor_or_generator(lp: &LookupPaths, path: &str) -> Result<bool> {
    let Some(rpath) = skip_root(lp.root_dir.as_deref(), path) else {
        return Ok(false);
    };
    Ok(path_startswith(rpath, "/usr").is_some()
        || path_is_generator(lp, path)?
        || path_equal(rpath, SYSTEM_DATA_UNIT_DIR))
}

/// `ENXIO` if there is no such directory.
fn config_path_from_flags(lp: &LookupPaths, flags: UnitFileFlags) -> Result<&str> {
    match (
        flags.contains(UnitFileFlags::PORTABLE),
        flags.contains(UnitFileFlags::RUNTIME),
    ) {
        (true, true) => &lp.runtime_attached,
        (true, false) => &lp.persistent_attached,
        (false, true) => &lp.runtime_config,
        (false, false) => &lp.persistent_config,
    }
    .as_deref()
    .ok_or(Errno::ENXIO)
}

/// Where PORTABLE is of no significance.
fn config_path_from_runtime(lp: &LookupPaths, flags: UnitFileFlags) -> Result<&str> {
    config_path_from_flags(lp, flags - UnitFileFlags::PORTABLE)
}

/// Generated, transient, missing or invalid units, which do not matter when applying presets.
fn errno_is_unit_issue(e: Errno) -> bool {
    use Errno as E;
    matches!(
        e,
        E::EEXIST
            | E::ERFKILL
            | E::EADDRNOTAVAIL
            | E::ETXTBSY
            | E::EBADSLT
            | E::EIDRM
            | E::EUCLEAN
            | E::ELOOP
            | E::EXDEV
            | E::ENOENT
            | E::ENOLINK
            | E::EUNATCH
    )
}

/// Whether two targets of the symlink `src` mean the same unit. In the search path it is the name
/// that counts, outside the paths have to be identical.
fn chroot_unit_symlinks_equivalent(
    lp: &LookupPaths,
    src: &str,
    target_a: &str,
    target_b: &str,
) -> Result<bool> {
    // Relative paths that leave the root directory can be mistaken for different ones.
    let root = lp.root_dir.as_deref().unwrap_or("/");
    let resolve = |target: &str| -> Result<String> {
        if path_is_absolute(target) {
            Ok(path_join(&[root, target]))
        } else {
            Ok(path_join(&[&path_extract_directory(src)?, target]))
        }
    };
    let (a, b) = (resolve(target_a)?, resolve(target_b)?);
    if path_equal_or_inode_same(&a, &b, 0) {
        return Ok(true);
    }
    Ok(path_extract_filename(&a)? == path_extract_filename(&b)?
        && underneath_search_path(lp, &a)
        && underneath_search_path(lp, &b))
}

/// Succeeds if there is an equivalent symlink already.
fn create_symlink(
    lp: &LookupPaths,
    old_path: &str,
    new_path: &str,
    force: bool,
    changes: &mut Vec<InstallChange>,
) -> Result {
    let old_path = skip_root(lp.root_dir.as_deref(), old_path).unwrap_or(old_path);

    let _ = crate::mkdir::mkdir_parents_label(new_path, 0o755);

    match symlinkat(old_path, AT_FDCWD, new_path) {
        Ok(()) => {
            return install_changes_add(
                changes,
                Ok(InstallChangeType::Symlink),
                new_path,
                Some(old_path),
            )
            .map(drop);
        }
        Err(Errno::EEXIST) => {}
        Err(e) => return install_changes_add(changes, Err(e), new_path, None).map(drop),
    }

    let dest = match readlink_malloc(new_path) {
        Ok(dest) => dest,
        Err(e) => {
            // It is no symlink.
            let e = if e == Errno::EINVAL { Errno::EEXIST } else { e };
            return install_changes_add(changes, Err(e), new_path, None).map(drop);
        }
    };
    if chroot_unit_symlinks_equivalent(lp, new_path, &dest, old_path).unwrap_or(true) {
        crate::log_debug!(
            "Symlink {new_path} {} {dest} already exists",
            glyph(Glyph::ArrowRight)
        );
        return Ok(());
    }
    if !force {
        return install_changes_add(changes, Err(Errno::EEXIST), new_path, Some(&dest)).map(drop);
    }

    if let Err(e) = symlink_atomic(old_path, new_path) {
        return install_changes_add(changes, Err(e), new_path, None).map(drop);
    }
    install_changes_add(changes, Ok(InstallChangeType::Unlink), new_path, None)?;
    install_changes_add(
        changes,
        Ok(InstallChangeType::Symlink),
        new_path,
        Some(old_path),
    )
    .map(drop)
}

struct SymlinkRemover<'a> {
    /// Names of units and paths inside of the root directory.
    remove_symlinks_to: HashSet<String>,
    config_path: &'a str,
    lp: &'a LookupPaths,
    dry_run: bool,
}

impl SymlinkRemover<'_> {
    fn mark(&mut self, p: &str) -> bool {
        self.remove_symlinks_to.insert(path_simplify(p))
    }

    /// Whether the symlink is or points to a path or name that is marked, or does after its instance
    /// is removed.
    fn is_marked(&self, name: &str, p: &str) -> Result<bool> {
        let marked = &self.remove_symlinks_to;
        if marked.contains(name) {
            return Ok(true);
        }
        match unit_name_template(name) {
            Ok(template) if marked.contains(&template) => return Ok(true),
            Ok(_) | Err(Errno::EINVAL) => {}
            Err(e) => return Err(e),
        }
        let dest = chase(p, self.lp.root_dir.as_deref(), ChaseFlags::NONEXISTENT)?.path;
        Ok(marked.contains(&dest) || marked.contains(&path_extract_filename(&dest)?))
    }

    /// Sets `restart` if a symlink to what was removed may have been passed over before.
    fn remove_in(
        &mut self,
        fd: OwnedFd,
        path: &str,
        restart: &mut bool,
        changes: &mut Vec<InstallChange>,
    ) -> Result {
        let mut ret = Ok(());
        let mut d = Dir::from_fd(fd)?;
        for de in read_entries(&mut d)? {
            // A name that is not UTF-8 is not the one of a unit.
            let Some(name) = de.name() else { continue };
            let p = path_simplify(&path_make_absolute(name, path));

            if de.kind == libc::DT_DIR {
                let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
                match nix::fcntl::openat(&d, name, flags, Mode::empty()) {
                    Ok(nfd) => gather(&mut ret, self.remove_in(nfd, &p, restart, changes)),
                    Err(Errno::ENOENT) => {}
                    Err(e) => gather(&mut ret, Err::<(), _>(e)),
                }
                continue;
            }
            if de.kind != libc::DT_LNK || !unit_name_is_valid(name, UnitNameFlags::ANY) {
                continue;
            }

            match self.is_marked(name, &p) {
                Ok(true) => {}
                Ok(false) | Err(Errno::ENOENT) => continue,
                Err(e) => {
                    crate::log_debug_errno!(e, "Failed to resolve symlink \"{p}\"");
                    gather(&mut ret, install_changes_add(changes, Err(e), &p, None));
                    continue;
                }
            }

            if !self.dry_run {
                match unlinkat(&d, name, UnlinkatFlags::NoRemoveDir) {
                    Ok(()) | Err(Errno::ENOENT) => {}
                    Err(e) => {
                        gather(&mut ret, install_changes_add(changes, Err(e), &p, None));
                        continue;
                    }
                }
                let _ = rmdir_parents(&p, self.config_path);
            }
            install_changes_add(changes, Ok(InstallChangeType::Unlink), &p, None)?;

            // Symlinks to this symlink have to go, too.
            let rp = skip_root(self.lp.root_dir.as_deref(), &p)
                .unwrap_or(&p)
                .to_owned();
            if self.mark(&rp) && !self.dry_run {
                *restart = true;
            }
        }
        ret
    }

    fn remove(&mut self, changes: &mut Vec<InstallChange>) -> Result {
        if self.remove_symlinks_to.is_empty() {
            return Ok(());
        }
        let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let open = || nix::fcntl::open(self.config_path, flags, Mode::empty());
        let mut fd = match open() {
            Err(Errno::ENOENT) => return Ok(()),
            r => r?,
        };
        let mut ret = Ok(());
        loop {
            let mut restart = false;
            gather(
                &mut ret,
                self.remove_in(fd, self.config_path, &mut restart, changes),
            );
            if !restart {
                return ret;
            }
            fd = nix::fcntl::open(self.config_path, flags, Mode::empty())?;
        }
    }
}

/// Removes the symlinks in the directory to everything that is marked.
fn remove_marked_symlinks(
    remove_symlinks_to: &mut HashSet<String>,
    config_path: &str,
    lp: &LookupPaths,
    dry_run: bool,
    changes: &mut Vec<InstallChange>,
) -> Result {
    let mut remover = SymlinkRemover {
        remove_symlinks_to: std::mem::take(remove_symlinks_to),
        config_path,
        lp,
        dry_run,
    };
    let r = remover.remove(changes);
    *remove_symlinks_to = remover.remove_symlinks_to;
    r
}

fn is_symlink_with_known_name(i: &InstallInfo, name: &str) -> Result<bool> {
    if name == i.name || strv_contains(&i.aliases, name) {
        return Ok(true);
    }
    // The symlink a template with DefaultInstance= has.
    if let Some(instance) = &i.default_instance
        && unit_name_is_valid(&i.name, UnitNameFlags::TEMPLATE)
    {
        return match unit_name_replace_instance(&i.name, instance) {
            Ok(s) => Ok(name == s),
            Err(Errno::EINVAL) => Ok(false),
            Err(e) => Err(e),
        };
    }
    Ok(false)
}

/// What to look for in the search path, and in which way.
struct SymlinkFinder<'a> {
    info: &'a InstallInfo,
    /// Only symlinks that enabling the unit would create.
    match_name: bool,
    /// The unit file is in a directory of higher priority, hence a symlink with its name has no
    /// effect.
    ignore_same_name: bool,
    config_path: &'a str,
    /// There is a symlink to the unit file in the directory itself.
    same_name_link: bool,
}

impl SymlinkFinder<'_> {
    fn find_in_directory(
        &mut self,
        dir: &mut Dir,
        dir_path: &str,
        ignore_destination: bool,
    ) -> Result<bool> {
        let info = self.info;
        let mut ret = Ok(false);
        for de in read_entries(dir)? {
            if de.kind != libc::DT_LNK {
                continue;
            }
            let Some(name) = de.name() else { continue };

            let mut found_dest = false;
            if !ignore_destination {
                match readlinkat_malloc(dir.as_fd(), name) {
                    Ok(dest) => found_dest = path_equal_filename(&dest, &info.name),
                    Err(e) => {
                        if e != Errno::ENOENT {
                            gather(&mut ret, Err::<(), _>(e));
                        }
                        continue;
                    }
                }
            }

            let found_path = (ignore_destination || !self.ignore_same_name) && name == info.name;
            if !found_path && ignore_destination {
                match unit_name_template(name) {
                    Ok(template) => found_dest = template == info.name,
                    Err(Errno::EINVAL) => {}
                    Err(e) => return Err(e),
                }
            }

            if found_path
                && found_dest
                && path_equal(
                    &path_make_absolute(name, dir_path),
                    &path_make_absolute(&info.name, self.config_path),
                )
            {
                self.same_name_link = true;
            } else if (found_path || found_dest)
                && (!self.match_name || is_symlink_with_known_name(info, name)?)
            {
                return Ok(true);
            }
        }
        ret
    }

    fn find(&mut self) -> Result<bool> {
        let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let mut config_dir = match Dir::open(self.config_path, flags, Mode::empty()) {
            Err(Errno::ENOENT | Errno::ENOTDIR | Errno::EACCES) => return Ok(false),
            r => r?,
        };
        for de in read_entries(&mut config_dir)? {
            let Some(name) = de.name() else { continue };
            if de.kind != libc::DT_DIR
                || endswith_set(name, &[".wants", ".requires", ".upholds"]).is_none()
            {
                continue;
            }
            let path = path_join(&[self.config_path, name]);
            let mut d = match Dir::open(path.as_str(), flags, Mode::empty()) {
                Ok(d) => d,
                Err(e) => {
                    crate::log_error_errno!(
                        e,
                        "Failed to open directory \"{path}\" while scanning for symlinks, ignoring"
                    );
                    continue;
                }
            };
            match self.find_in_directory(&mut d, &path, true) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(e) => {
                    crate::log_debug_errno!(e, "Failed to look up symlinks in \"{path}\"");
                }
            }
        }

        // Nothing depends on the unit, but it may be linked or have an alias.
        let mut config_dir = Dir::open(self.config_path, flags, Mode::empty())?;
        let config_path = self.config_path;
        self.find_in_directory(&mut config_dir, config_path, false)
    }
}

fn find_symlinks_in_scope(
    scope: RuntimeScope,
    lp: &LookupPaths,
    info: &InstallInfo,
    match_name: bool,
) -> Result<Option<UnitFileState>> {
    let (mut same_name_link_runtime, mut same_name_link_config) = (false, false);
    let (mut enabled_in_runtime, mut enabled_at_all) = (false, false);
    let mut ignore_same_name = false;

    for p in &lp.search_path {
        let mut finder = SymlinkFinder {
            info,
            match_name,
            ignore_same_name,
            config_path: p,
            same_name_link: false,
        };
        let is_persistent_config = path_equal_opt(Some(p), lp.persistent_config.as_deref());
        if finder.find()? {
            // Units of users can also be enabled for all of them.
            if is_persistent_config || (scope == RuntimeScope::User && path_is_user_config_dir(p)) {
                return Ok(Some(UnitFileState::Enabled));
            }
            if path_is_runtime(lp, p, false)? {
                enabled_in_runtime = true;
            } else {
                enabled_at_all = true;
            }
        } else if finder.same_name_link {
            if is_persistent_config {
                same_name_link_config = true;
            } else if path_is_runtime(lp, p, false)? {
                same_name_link_runtime = true;
            }
        }
        ignore_same_name = ignore_same_name || path_startswith(info.path(), p).is_some();
    }

    Ok(if enabled_in_runtime {
        Some(UnitFileState::EnabledRuntime)
    } else if enabled_at_all && unit_name_is_valid(&info.name, UnitNameFlags::INSTANCE) {
        // A symlink from somewhere else is a mere alias for other units, but to instantiate a
        // template is a much stronger concept.
        Some(UnitFileState::Static)
    } else if same_name_link_config {
        Some(UnitFileState::Linked)
    } else if same_name_link_runtime {
        Some(UnitFileState::LinkedRuntime)
    } else {
        None
    })
}

/// Refuses units that are masked, transient or generated and hence not subject to being enabled.
fn install_info_may_process(
    i: &InstallInfo,
    lp: &LookupPaths,
    changes: &mut Vec<InstallChange>,
) -> Result {
    let path = i.path();
    if i.install_mode == Some(InstallMode::Masked) {
        return install_changes_add(changes, Err(Errno::ERFKILL), path, None).map(drop);
    }
    if path_is_generator(lp, path).unwrap_or(true) || path_is_transient(lp, path).unwrap_or(true) {
        return install_changes_add(changes, Err(Errno::EADDRNOTAVAIL), path, None).map(drop);
    }
    Ok(())
}

/// Adds a unit to those to be processed, unless it is known. One of name and path is enough.
fn install_info_add(
    ctx: &mut InstallContext,
    name: Option<&str>,
    path: Option<&str>,
    root: Option<&str>,
    auxiliary: bool,
) -> Result<usize> {
    let name = match (name, path) {
        (Some(name), _) => name.to_owned(),
        (None, path) => path_extract_filename(path.ok_or(Errno::EINVAL)?)?,
    };
    if !unit_name_is_valid(&name, UnitNameFlags::ANY) {
        return Err(Errno::EINVAL);
    }
    if let Some(i) = ctx.by_name.get(&name) {
        if !auxiliary {
            ctx.infos[*i].auxiliary = false;
        }
        return Ok(*i);
    }
    let i = ctx.infos.len();
    ctx.infos
        .push(InstallInfo::new(&name, path, root, auxiliary));
    ctx.by_name.insert(name, i);
    ctx.will_process.push_back(i);
    Ok(i)
}

/// What the parsers of the [Install] section work on.
struct InstallSection<'a> {
    ctx: &'a mut InstallContext,
    info: &'a mut InstallInfo,
}

fn config_parse_alias(c: &ParseContext<'_>, s: &mut InstallSection<'_>) -> Result<bool> {
    match unit_name_to_type(&s.info.name) {
        Some(t) if !unit_type_may_alias(t) => {
            conf_log!(
                c,
                LOG_WARNING,
                "Alias= is not allowed for {t} units, ignoring."
            );
            Ok(false)
        }
        _ => config_parse_strv(c, &mut s.info.aliases),
    }
}

fn config_parse_also(c: &ParseContext<'_>, s: &mut InstallSection<'_>) -> Result<bool> {
    let mut p = Some(c.rvalue);
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        let printed = install_name_printf(s.ctx.scope, s.info, &word).map_err(|e| {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to resolve unit name in Also=\"{word}\""
            )
        })?;
        install_info_add(s.ctx, Some(&printed), None, s.info.root.as_deref(), true)?;
        s.info.also.push(printed);
    }
    Ok(true)
}

fn config_parse_default_instance(c: &ParseContext<'_>, s: &mut InstallSection<'_>) -> Result<bool> {
    if unit_name_is_valid(&s.info.name, UnitNameFlags::INSTANCE) {
        // The unit file is the one of the template, but the instance is given.
        return Ok(false);
    }
    if !unit_name_is_valid(&s.info.name, UnitNameFlags::TEMPLATE) {
        conf_log!(
            c,
            LOG_WARNING,
            "DefaultInstance= only makes sense for template units, ignoring."
        );
        return Ok(false);
    }
    let printed = install_name_printf(s.ctx.scope, s.info, c.rvalue).map_err(|e| {
        conf_log_errno!(
            c,
            LOG_WARNING,
            e,
            "Failed to resolve instance name in DefaultInstance=\"{}\"",
            c.rvalue
        )
    })?;
    if !printed.is_empty() && !unit_instance_is_valid(&printed) {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid DefaultInstance= value \"{printed}\"."
        );
        return Err(Errno::EINVAL);
    }
    s.info.default_instance = Some(printed).filter(|p| !p.is_empty());
    Ok(true)
}

crate::config_items! {
    fn install_lookup<'a>(s: &mut InstallSection<'a>) {
        "Install.Alias": config_parse_alias;
        "Install.WantedBy": config_parse_strv => s.info.wanted_by;
        "Install.RequiredBy": config_parse_strv => s.info.required_by;
        "Install.UpheldBy": config_parse_strv => s.info.upheld_by;
        "Install.DefaultInstance": config_parse_default_instance;
        "Install.Also": config_parse_also;
    }
}

const INSTALL_SECTIONS: [&str; 13] = [
    "Install",
    "-Unit",
    "-Automount",
    "-Device",
    "-Mount",
    "-Path",
    "-Scope",
    "-Service",
    "-Slice",
    "-Socket",
    "-Swap",
    "-Target",
    "-Timer",
];

/// `ctx` may be missing unless the file is loaded.
fn unit_file_load(
    ctx: Option<&mut InstallContext>,
    info: &mut InstallInfo,
    path: &str,
    root_dir: Option<&str>,
    flags: SearchFlags,
) -> Result {
    let is_dropin = flags.contains(SearchFlags::DROPIN);
    let open_flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let fd = if is_dropin {
        if !flags.contains(SearchFlags::LOAD) {
            return Ok(());
        }
        chase_and_open(path, root_dir, ChaseFlags::empty(), open_flags)?
    } else {
        let t = unit_name_to_type(&info.name).ok_or(Errno::EINVAL)?;
        if unit_name_is_valid(
            &info.name,
            UnitNameFlags::TEMPLATE | UnitNameFlags::INSTANCE,
        ) && !unit_type_may_template(t)
        {
            crate::log_error!("{path}: unit type {t} cannot be templated, ignoring.");
            return Err(Errno::EINVAL);
        }

        if !flags.contains(SearchFlags::LOAD) {
            let st = lstat(path)?;
            info.install_mode = Some(match st.st_mode & libc::S_IFMT {
                _ if null_or_empty(&st) => InstallMode::Masked,
                libc::S_IFREG => InstallMode::Regular,
                libc::S_IFLNK => return Err(Errno::ELOOP),
                libc::S_IFDIR => return Err(Errno::EISDIR),
                _ => return Err(Errno::ENOTTY),
            });
            return Ok(());
        }
        nix::fcntl::open(path, open_flags | OFlag::O_NOFOLLOW, Mode::empty())?
    };

    let st = fstat(&fd)?;
    if null_or_empty(&st) {
        if !is_dropin {
            info.install_mode = Some(InstallMode::Masked);
        }
        return Ok(());
    }
    stat_verify_regular(&st)?;

    let name = info.name.clone();
    config_parse(
        Some(&name),
        path,
        Some(fd.into()),
        Some(&INSTALL_SECTIONS),
        &config_item_perf_lookup(install_lookup),
        ConfigParseFlags::empty(),
        &mut InstallSection {
            ctx: ctx.ok_or(Errno::EINVAL)?,
            info,
        },
    )
    .map_err(|e| crate::log_debug_errno!(e, "Failed to parse \"{name}\""))?;

    if !is_dropin {
        info.install_mode = Some(InstallMode::Regular);
    }
    Ok(())
}

fn unit_file_load_or_readlink(
    ctx: Option<&mut InstallContext>,
    info: &mut InstallInfo,
    path: &str,
    lp: &LookupPaths,
    flags: SearchFlags,
) -> Result {
    let root_dir = lp.root_dir.as_deref();
    let r = unit_file_load(ctx, info, path, root_dir, flags);
    if r != Err(Errno::ELOOP) || flags.contains(SearchFlags::DROPIN) {
        return r;
    }

    // This is a symlink.
    let (target, outside_search_path) =
        unit_file_resolve_symlink(root_dir, &lp.search_path, None, AT_FDCWD, path, true)?;
    let masked = match null_or_empty_path_with_root(&target, root_dir) {
        Err(Errno::ENOENT) => false,
        r => r.map_err(|e| crate::log_debug_errno!(e, "Failed to stat {target}"))?,
    };
    info.symlink_target = Some(target);
    info.install_mode = Some(if masked {
        InstallMode::Masked
    } else if outside_search_path {
        InstallMode::Linked
    } else {
        InstallMode::Alias
    });
    Ok(())
}

fn unit_file_search(
    mut ctx: Option<&mut InstallContext>,
    info: &mut InstallInfo,
    lp: &LookupPaths,
    flags: SearchFlags,
) -> Result {
    if info.install_mode.is_some() {
        return Ok(());
    }
    if let Some(path) = info.path.clone() {
        return unit_file_load_or_readlink(ctx, info, &path, lp, flags);
    }

    let mut names = vec![info.name.clone()];
    if !flags.contains(SearchFlags::IGNORE_TEMPLATE)
        && unit_name_is_valid(&info.name, UnitNameFlags::INSTANCE)
    {
        // For lack of a unit file for the instance the one of the template will do.
        names.push(unit_name_template(&info.name)?);
    }

    let mut found_unit = false;
    'search: for name in &names {
        for p in &lp.search_path {
            let path = path_join(&[p, name]);
            match unit_file_load_or_readlink(ctx.as_deref_mut(), info, &path, lp, flags) {
                Ok(()) => {
                    info.path = Some(path);
                    found_unit = true;
                    break 'search;
                }
                Err(Errno::ENOENT | Errno::ENOTDIR | Errno::EACCES) => {}
                Err(e) => return Err(e),
            }
        }
    }
    if !found_unit {
        crate::log_debug!("Cannot find unit {}.", strv_join(&names, " or "));
        return Err(Errno::ENOENT);
    }
    if info.install_mode == Some(InstallMode::Masked) {
        return Ok(());
    }

    let dirs: Vec<String> = names
        .iter()
        .flat_map(|name| {
            lp.search_path
                .iter()
                .map(move |p| path_join(&[p, &format!("{name}.d")]))
        })
        .collect();
    let files = conf_files_list_strv(Some(".conf"), None, ConfFilesFlags::empty(), &dirs)
        .map_err(|e| crate::log_debug_errno!(e, "Failed to get list of conf files"))?;
    for p in &files {
        unit_file_load_or_readlink(ctx.as_deref_mut(), info, p, lp, flags | SearchFlags::DROPIN)
            .map_err(|e| crate::log_debug_errno!(e, "Failed to load conf file \"{p}\""))?;
    }
    Ok(())
}

/// Calls `f` with one of the units, which can add further ones meanwhile.
fn with_info<T>(
    ctx: &mut InstallContext,
    i: usize,
    f: impl FnOnce(&mut InstallContext, &mut InstallInfo) -> T,
) -> T {
    let mut info = std::mem::replace(&mut ctx.infos[i], InstallInfo::new("", None, None, true));
    let r = f(ctx, &mut info);
    ctx.infos[i] = info;
    r
}

/// `EXDEV` if the target has another name, which requires another [`InstallInfo`].
fn install_info_follow(
    ctx: &mut InstallContext,
    i: usize,
    lp: &LookupPaths,
    flags: SearchFlags,
    ignore_different_name: bool,
) -> Result {
    with_info(ctx, i, |ctx, info| {
        let target = info.symlink_target.as_deref().ok_or(Errno::EINVAL)?;
        if !ignore_different_name && !path_equal_filename(target, &info.name) {
            return Err(Errno::EXDEV);
        }
        let path = info.symlink_target.take().unwrap_or_default();
        info.install_mode = None;
        info.path = Some(path.clone());
        unit_file_load_or_readlink(Some(ctx), info, &path, lp, flags)
    })
}

/// Finds the unit file, following symlinks and keeping the instance. Returns the unit they lead to.
fn install_info_traverse(
    ctx: &mut InstallContext,
    lp: &LookupPaths,
    start: usize,
    flags: SearchFlags,
) -> Result<usize> {
    with_info(ctx, start, |ctx, info| {
        unit_file_search(Some(ctx), info, lp, flags)
    })?;

    let mut i = start;
    let mut k = 0;
    while let mode @ Some(InstallMode::Alias | InstallMode::Linked) = ctx.infos[i].install_mode {
        k += 1;
        if k > UNIT_FILE_FOLLOW_SYMLINK_MAX {
            return Err(Errno::ELOOP);
        }
        if !flags.contains(SearchFlags::FOLLOW_CONFIG_SYMLINKS)
            && path_is_config(lp, ctx.infos[i].path())?
        {
            return Err(Errno::ELOOP);
        }

        // The name of what is linked does not matter.
        let r = install_info_follow(ctx, i, lp, flags, mode == Some(InstallMode::Linked));
        let Some(target) = ctx.infos[i]
            .symlink_target
            .clone()
            .filter(|_| r == Err(Errno::EXDEV))
        else {
            r?;
            continue;
        };

        // The target is an alias, go on with that.
        let mut target_name = path_extract_filename(&target)?;
        let name = &ctx.infos[i].name;
        if let (UnitNameFlags::INSTANCE, Some(instance)) = unit_name_to_instance(name)?
            && unit_name_is_valid(&target_name, UnitNameFlags::TEMPLATE)
        {
            target_name = unit_name_replace_instance(&target_name, &instance)?;
            if target_name == *name {
                // The symlink is from the instance to its template.
                install_info_follow(ctx, i, lp, flags, true)?;
                continue;
            }
        }
        i = install_info_add(ctx, Some(&target_name), None, lp.root_dir.as_deref(), false)?;
        with_info(ctx, i, |ctx, info| {
            unit_file_search(Some(ctx), info, lp, flags)
        })
        .map_err(|e| {
            if e == Errno::ENOENT {
                Errno::ENOLINK
            } else {
                e
            }
        })?;
    }
    Ok(i)
}

/// An absolute path is relative to the root directory.
fn install_info_add_auto(
    ctx: &mut InstallContext,
    lp: &LookupPaths,
    name_or_path: &str,
) -> Result<usize> {
    let root = lp.root_dir.as_deref();
    if path_is_absolute(name_or_path) {
        let pp = path_join(&[root.unwrap_or_default(), name_or_path]);
        install_info_add(ctx, None, Some(&pp), root, false)
    } else {
        install_info_add(ctx, Some(name_or_path), None, root, false)
    }
}

fn install_info_discover(
    ctx: &mut InstallContext,
    lp: &LookupPaths,
    name_or_path: &str,
    flags: SearchFlags,
    changes: &mut Vec<InstallChange>,
) -> Result<usize> {
    install_info_add_auto(ctx, lp, name_or_path)
        .and_then(|i| install_info_traverse(ctx, lp, i, flags))
        .inspect_err(|e| {
            let _ = install_changes_add(changes, Err(*e), name_or_path, None);
        })
}

fn install_info_discover_and_check(
    ctx: &mut InstallContext,
    lp: &LookupPaths,
    name_or_path: &str,
    flags: SearchFlags,
    changes: &mut Vec<InstallChange>,
) -> Result<usize> {
    let i = install_info_discover(ctx, lp, name_or_path, flags, changes)?;
    install_info_may_process(&ctx.infos[i], lp, changes)?;
    Ok(i)
}

/// Checks a word of Alias=. If the unit is an instance and `dst` a template, returns the alias with
/// the instance filled in.
///
/// `EXDEV` if the alias does not match the unit, `EUCLEAN` if the name is invalid, `ELOOP` if both
/// are the same.
pub fn unit_file_verify_alias(
    info: &InstallInfo,
    dst: &str,
    changes: &mut Vec<InstallChange>,
) -> Result<Option<String>> {
    if let Some((_, path_alias)) = dst.rsplit_once('/') {
        // Formerly the way to make other units depend on this one.
        let dir = path_extract_directory(dst).map_err(|e| {
            crate::log_error_errno!(e, "Failed to extract parent directory from '{dst}'")
        })?;
        let Some(unit) = endswith_set(&dir, &[".wants", ".requires"]) else {
            install_changes_add(changes, Err(Errno::EXDEV), dst, None).ok();
            crate::log_debug!("Invalid path \"{dir}\" in alias.");
            return Err(Errno::EXDEV);
        };
        let Ok(t) = unit_name_classify(unit) else {
            install_changes_add(changes, Err(Errno::EXDEV), dst, None).ok();
            crate::log_debug!("Invalid unit name component \"{unit}\" in alias.");
            return Err(Errno::EXDEV);
        };
        if !unit_symlink_name_compatible(path_alias, &info.name, t == UnitNameFlags::TEMPLATE) {
            install_changes_add(changes, Err(Errno::EXDEV), dst, Some(&info.name)).ok();
            crate::log_debug!("Invalid unit \"{}\" symlink \"{dst}\".", info.name);
            return Err(Errno::EXDEV);
        }
        return Ok(None);
    }

    let mut dst_updated = None;
    if unit_name_is_valid(dst, UnitNameFlags::TEMPLATE) {
        let (t, inst) = unit_name_to_instance(&info.name).map_err(|e| {
            install_changes_add(changes, Err(Errno::EUCLEAN), &info.name, None).ok();
            crate::log_debug_errno!(e, "Failed to extract instance name from \"{}\"", info.name)
        })?;
        if t == UnitNameFlags::INSTANCE {
            let inst = inst.unwrap_or_default();
            let updated = unit_name_replace_instance(dst, &inst).map_err(|e| {
                crate::log_error_errno!(e, "Failed to build unit name from {dst}+{inst}")
            })?;
            dst_updated = Some(updated);
        }
    }

    let dst = dst_updated.as_deref().unwrap_or(dst);
    match unit_validate_alias_symlink_or_warn(LOG_DEBUG, dst, &info.name) {
        Ok(()) => Ok(dst_updated),
        Err(Errno::ELOOP) => Err(Errno::ELOOP),
        Err(e) => {
            let e = if e == Errno::EINVAL { Errno::EXDEV } else { e };
            install_changes_add(changes, Err(e), dst, Some(&info.name)).map(|_| None)
        }
    }
}

/// Where and how to create symlinks.
struct Installer<'a> {
    scope: RuntimeScope,
    file_flags: UnitFileFlags,
    lp: &'a LookupPaths,
    config_path: &'a str,
}

impl Installer<'_> {
    fn force(&self) -> bool {
        self.file_flags.contains(UnitFileFlags::FORCE)
    }

    fn symlink_alias(&self, info: &InstallInfo, changes: &mut Vec<InstallChange>) -> Result<u32> {
        let mut ret = Ok(0);
        for s in &info.aliases {
            let dst = match install_name_printf(self.scope, info, s) {
                Ok(dst) => dst,
                Err(e) => {
                    gather(&mut ret, install_changes_add(changes, Err(e), s, None));
                    continue;
                }
            };
            let dst = match unit_file_verify_alias(info, &dst, changes) {
                Ok(updated) => updated.unwrap_or(dst),
                Err(e) => {
                    if e != Errno::ELOOP {
                        gather(&mut ret, Err::<(), _>(e));
                    }
                    continue;
                }
            };
            let alias_path = path_make_absolute(&dst, self.config_path);

            // For a unit file outside of the search path the alias has to be one of the symlink to
            // it that was created there.
            let alias_target = if in_search_path(self.lp, info.path())? {
                None
            } else {
                Some(path_join(&[self.config_path, &info.name]))
            };

            let broken = match chase(
                &alias_path,
                self.lp.root_dir.as_deref(),
                ChaseFlags::NONEXISTENT,
            ) {
                Ok(c) => !c.exists,
                Err(Errno::ENOENT) => false,
                Err(e) => {
                    gather(&mut ret, Err::<(), _>(e));
                    continue;
                }
            };
            let target = alias_target.as_deref().unwrap_or(info.path());
            match create_symlink(
                self.lp,
                target,
                &alias_path,
                self.force() || broken,
                changes,
            ) {
                // A conflicting alias is no error for presets.
                Err(Errno::EEXIST)
                    if self
                        .file_flags
                        .contains(UnitFileFlags::IGNORE_AUXILIARY_FAILURE) => {}
                r => gather_count(&mut ret, r.map(|()| 1)),
            }
        }
        ret
    }

    /// `suffix` is the one of the directory for the kind of dependency.
    fn symlink_wants(
        &self,
        info: &InstallInfo,
        list: &[String],
        suffix: &str,
        changes: &mut Vec<InstallChange>,
    ) -> Result<u32> {
        if list.is_empty() {
            return Ok(0);
        }

        let mut valid_dst_type = UnitNameFlags::ANY;
        let mut n = info.name.clone();
        if unit_name_is_valid(&info.name, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE) {
        } else if let Some(default_instance) = &info.default_instance {
            n = unit_name_replace_instance(&info.name, default_instance)?;
            let mut instance = InstallInfo::new(&n, None, None, false);
            unit_file_search(
                None,
                &mut instance,
                self.lp,
                SearchFlags::FOLLOW_CONFIG_SYMLINKS,
            )?;
            if instance.install_mode == Some(InstallMode::Masked) {
                return install_changes_add(changes, Err(Errno::ERFKILL), instance.path(), None)
                    .map(|_| 0);
            }
        } else {
            // The instance will be the one of the unit that depends on this one.
            valid_dst_type = UnitNameFlags::INSTANCE | UnitNameFlags::TEMPLATE;
        }

        let mut ret = Ok(0);
        for s in list {
            let dst = match install_name_printf(self.scope, info, s) {
                Ok(dst) => dst,
                Err(e) => {
                    gather(&mut ret, install_changes_add(changes, Err(e), s, None));
                    continue;
                }
            };
            if !unit_name_is_valid(&dst, valid_dst_type) {
                // "systemctl preset serial-getty@.service" shall succeed, although there is nothing
                // to do without DefaultInstance=, but "systemctl enable" of the same shall not.
                if self
                    .file_flags
                    .contains(UnitFileFlags::IGNORE_AUXILIARY_FAILURE)
                {
                    continue;
                }
                let r = if unit_name_is_valid(&dst, UnitNameFlags::ANY) {
                    install_changes_add(changes, Err(Errno::EIDRM), &dst, Some(&n))
                } else {
                    install_changes_add(changes, Err(Errno::EUCLEAN), &dst, None)
                };
                gather(&mut ret, r);
                continue;
            }

            let path = format!("{}/{dst}{suffix}{n}", self.config_path);
            gather_count(
                &mut ret,
                create_symlink(self.lp, info.path(), &path, true, changes).map(|()| 1),
            );

            if unit_file_exists(self.scope, self.lp, &dst) == Ok(false) {
                install_changes_add(
                    changes,
                    Ok(InstallChangeType::DestinationNotPresent),
                    &dst,
                    Some(info.path()),
                )?;
            }
        }
        ret
    }

    fn symlink_link(&self, info: &InstallInfo, changes: &mut Vec<InstallChange>) -> Result {
        if in_search_path(self.lp, info.path())? {
            return Ok(());
        }
        let path = path_join(&[self.config_path, &info.name]);
        create_symlink(self.lp, info.path(), &path, self.force(), changes)
    }

    /// Returns whether there was anything to be done, disregarding symlinks to the unit file itself.
    fn apply(&self, info: &InstallInfo, changes: &mut Vec<InstallChange>) -> Result<u32> {
        if info.install_mode != Some(InstallMode::Regular) {
            return Ok(0);
        }
        // The other symlinks would point to nowhere if this fails.
        self.symlink_link(info, changes)?;

        let mut r = self.symlink_alias(info, changes);
        gather_count(
            &mut r,
            self.symlink_wants(info, &info.wanted_by, ".wants/", changes),
        );
        gather_count(
            &mut r,
            self.symlink_wants(info, &info.required_by, ".requires/", changes),
        );
        gather_count(
            &mut r,
            self.symlink_wants(info, &info.upheld_by, ".upholds/", changes),
        );
        r
    }
}

/// Returns the number of units that have something to install, whether or not it was there already.
fn install_context_apply(
    ctx: &mut InstallContext,
    lp: &LookupPaths,
    file_flags: UnitFileFlags,
    config_path: &str,
    flags: SearchFlags,
    changes: &mut Vec<InstallChange>,
) -> Result<u32> {
    let installer = Installer {
        scope: ctx.scope,
        file_flags,
        lp,
        config_path,
    };
    let mut ret = Ok(0);
    while let Some(i) = ctx.will_process.pop_front() {
        if let Err(e) = install_info_traverse(ctx, lp, i, flags) {
            let info = &ctx.infos[i];
            if info.auxiliary {
                install_changes_add(
                    changes,
                    Ok(InstallChangeType::AuxiliaryFailed),
                    &info.name,
                    None,
                )?;
                continue;
            }
            return install_changes_add(changes, Err(e), &info.name, None).map(|_| 0);
        }

        let info = &ctx.infos[i];
        let n = if info.install_mode == Some(InstallMode::Masked) {
            // Another unit has it in Also=. Something could have been enabled, so do not say that
            // there is nothing to install.
            install_changes_add(changes, Ok(InstallChangeType::IsMasked), info.path(), None)?;
            Ok(1)
        } else {
            installer.apply(info, changes)
        };
        ret = ret.and_then(|sum: u32| Ok(sum + n?));
    }
    ret
}

/// Adds the names of all units to be processed to the set.
fn install_context_mark_for_removal(
    ctx: &mut InstallContext,
    lp: &LookupPaths,
    remove_symlinks_to: &mut HashSet<String>,
    changes: &mut Vec<InstallChange>,
) -> Result {
    while let Some(i) = ctx.will_process.pop_front() {
        let r = install_info_traverse(
            ctx,
            lp,
            i,
            SearchFlags::LOAD | SearchFlags::FOLLOW_CONFIG_SYMLINKS,
        );
        let info = &ctx.infos[i];
        let name = &info.name;
        match r {
            Err(e @ Errno::ENOLINK) => {
                crate::log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "Name {name} leads to a dangling symlink, removing name."
                );
                install_changes_add(
                    changes,
                    Ok(InstallChangeType::IsDangling),
                    info.path_or_name(),
                    None,
                )?;
            }
            Err(e @ Errno::ENOENT) if info.auxiliary => {
                crate::log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "Auxiliary unit of {name} not found, removing name."
                );
            }
            // Left over symlinks shall be removed even if the unit is gone.
            Err(e @ Errno::ENOENT) => {
                crate::log_full_errno_field!(LOG_DEBUG, e, "Unit {name} not found, removing name.");
                install_changes_add(changes, Err(e), info.path_or_name(), None).ok();
            }
            Err(e) => {
                crate::log_debug_errno!(e, "Failed to find unit {name}, removing name");
                install_changes_add(changes, Err(e), info.path_or_name(), None).ok();
            }
            Ok(_) if info.install_mode == Some(InstallMode::Masked) => {
                crate::log_debug!("Unit file {name} is masked, ignoring.");
                install_changes_add(
                    changes,
                    Ok(InstallChangeType::IsMasked),
                    info.path_or_name(),
                    None,
                )?;
                continue;
            }
            Ok(_) if info.install_mode != Some(InstallMode::Regular) => {
                let mode = info.install_mode.map_or("invalid", InstallMode::as_str);
                crate::log_debug!("Unit {name} has install mode {mode}, ignoring.");
                continue;
            }
            Ok(_) => {}
        }
        remove_symlinks_to.insert(path_simplify(name));
    }
    Ok(())
}

pub fn unit_file_mask(
    scope: RuntimeScope,
    flags: UnitFileFlags,
    root_dir: Option<&str>,
    names: &[String],
    changes: &mut Vec<InstallChange>,
) -> Result {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let config_path = config_path_from_runtime(&lp, flags)?;
    let mut ret = Ok(());
    for name in names {
        if !unit_name_is_valid(name, UnitNameFlags::ANY) {
            gather(&mut ret, Err::<(), _>(Errno::EINVAL));
            continue;
        }
        let path = path_make_absolute(name, config_path);
        let force = flags.contains(UnitFileFlags::FORCE);
        gather(
            &mut ret,
            create_symlink(&lp, "/dev/null", &path, force, changes),
        );
    }
    ret
}

pub fn unit_file_unmask(
    scope: RuntimeScope,
    flags: UnitFileFlags,
    root_dir: Option<&str>,
    names: &[String],
    changes: &mut Vec<InstallChange>,
) -> Result {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let config_path = config_path_from_runtime(&lp, flags)?;
    let dry_run = flags.contains(UnitFileFlags::DRY_RUN);

    let mut todo = Vec::new();
    for name in names {
        if !unit_name_is_valid(name, UnitNameFlags::ANY) {
            return Err(Errno::EINVAL);
        }

        // Generators, which obey the kernel command line, do not concern other root directories.
        if root_dir.is_none() {
            let mut info = InstallInfo::new(name, None, None, false);
            match unit_file_search(None, &mut info, &lp, SearchFlags::empty()) {
                Ok(()) => {
                    if info.install_mode == Some(InstallMode::Masked)
                        && path_is_generator(&lp, info.path()).unwrap_or(true)
                    {
                        let masked = Ok(InstallChangeType::IsMaskedGenerator);
                        install_changes_add(changes, masked, name, Some(info.path()))?;
                    }
                }
                Err(Errno::ENOENT) => {}
                Err(e) => {
                    crate::log_debug_errno!(e, "Failed to look up unit {name}, ignoring");
                }
            }
        }

        match null_or_empty_path(&path_make_absolute(name, config_path)) {
            Ok(true) => todo.push(name.clone()),
            Ok(false) | Err(Errno::ENOENT) => {}
            Err(e) => return Err(e),
        }
    }
    strv_uniq(&mut todo);

    let mut remove_symlinks_to = HashSet::new();
    let mut ret = Ok(());
    for i in &todo {
        let path = path_make_absolute(i, config_path);
        if !dry_run && let Err(e) = unlinkat(AT_FDCWD, path.as_str(), UnlinkatFlags::NoRemoveDir) {
            if e != Errno::ENOENT {
                gather(&mut ret, install_changes_add(changes, Err(e), &path, None));
            }
            continue;
        }
        install_changes_add(changes, Ok(InstallChangeType::Unlink), &path, None)?;
        let rp = skip_root(lp.root_dir.as_deref(), &path).unwrap_or(&path);
        remove_symlinks_to.insert(path_simplify(rp));
    }
    gather(
        &mut ret,
        remove_marked_symlinks(&mut remove_symlinks_to, config_path, &lp, dry_run, changes),
    );
    ret
}

/// Makes unit files outside of the search path available. `files` are relative to the root
/// directory.
pub fn unit_file_link(
    scope: RuntimeScope,
    flags: UnitFileFlags,
    root_dir: Option<&str>,
    files: &[String],
    changes: &mut Vec<InstallChange>,
) -> Result {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let config_path = config_path_from_runtime(&lp, flags)?;

    let mut todo: Vec<(&str, String)> = Vec::new();
    for file in files {
        if todo.iter().any(|(path, _)| path_equal(path, file)) {
            continue;
        }
        let mut check = || {
            if !path_is_absolute(file) {
                return Err(Errno::EINVAL);
            }
            let name = path_extract_filename(file)?;
            if !unit_name_is_valid(&name, UnitNameFlags::ANY) {
                return Err(Errno::EUCLEAN);
            }
            let full = path_join(&[lp.root_dir.as_deref().unwrap_or_default(), file]);
            verify_regular_at(AT_FDCWD, &full, false)?;
            if in_search_path(&lp, file)? {
                return Ok(());
            }
            if underneath_search_path(&lp, file) {
                return Err(Errno::ETXTBSY);
            }
            todo.push((file, name));
            Ok(())
        };
        if let Err(e) = check() {
            return install_changes_add(changes, Err(e), file, None).map(drop);
        }
    }

    let mut ret = Ok(());
    for (path, name) in &todo {
        let new_path = path_make_absolute(name, config_path);
        let force = flags.contains(UnitFileFlags::FORCE);
        gather(
            &mut ret,
            create_symlink(&lp, path, &new_path, force, changes),
        );
    }
    ret
}

/// Whether a directory of drop-ins there is not the one of the vendor.
fn path_shall_revert(lp: &LookupPaths, path: &str) -> Result<bool> {
    Ok(path_is_config(lp, path)? || path_is_control(lp, path)? || path_is_transient(lp, path)?)
}

/// Puts units back into the state of the vendor. Removes all drop-ins that were not generated, and
/// if there is a unit file of the vendor all others that are configuration.
pub fn unit_file_revert(
    scope: RuntimeScope,
    root_dir: Option<&str>,
    names: &[String],
    changes: &mut Vec<InstallChange>,
) -> Result {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;

    /// The type of the file, 0 if there is none.
    fn file_type(path: &str) -> Result<libc::mode_t> {
        match lstat(path) {
            Ok(st) => Ok(st.st_mode & libc::S_IFMT),
            Err(Errno::ENOENT) => Ok(0),
            Err(e) => Err(e),
        }
    }

    let mut todo = Vec::new();
    for name in names {
        if !unit_name_is_valid(name, UnitNameFlags::ANY) {
            return Err(Errno::EINVAL);
        }
        let mut has_vendor = false;
        for p in &lp.search_path {
            let path = path_make_absolute(name, p);
            let r = file_type(&path)
                .and_then(|t| Ok(t == libc::S_IFREG && path_is_vendor_or_generator(&lp, &path)?));
            match r {
                Ok(vendor) => has_vendor |= vendor,
                Err(e) => return install_changes_add(changes, Err(e), &path, None).map(drop),
            }

            let dropin = format!("{path}.d");
            let r = file_type(&dropin)
                .and_then(|t| Ok(t == libc::S_IFDIR && path_shall_revert(&lp, &dropin)?));
            match r {
                Ok(true) => todo.push(dropin),
                Ok(false) => {}
                Err(e) => return install_changes_add(changes, Err(e), &dropin, None).map(drop),
            }
        }
        if !has_vendor {
            continue;
        }
        for p in &lp.search_path {
            let path = path_make_absolute(name, p);
            let r = file_type(&path).and_then(|t| {
                Ok(matches!(t, libc::S_IFREG | libc::S_IFLNK) && path_is_config(&lp, &path)?)
            });
            match r {
                Ok(true) => todo.push(path),
                Ok(false) => {}
                Err(e) => return install_changes_add(changes, Err(e), &path, None).map(drop),
            }
        }
    }
    strv_uniq(&mut todo);

    let mut remove_symlinks_to = HashSet::new();
    let mut ret = Ok(());
    for i in &todo {
        let files = get_files_in_directory(i).unwrap_or_default();
        match rm_rf(i, RemoveFlags::ROOT | RemoveFlags::PHYSICAL) {
            Err(e) if e != Errno::ENOENT && ret.is_ok() => {
                ret = Err(e);
                continue;
            }
            _ => {}
        }
        for j in &files {
            install_changes_add(
                changes,
                Ok(InstallChangeType::Unlink),
                &path_join(&[i, j]),
                None,
            )?;
        }
        install_changes_add(changes, Ok(InstallChangeType::Unlink), i, None)?;
        let rp = skip_root(lp.root_dir.as_deref(), i).unwrap_or(i);
        remove_symlinks_to.insert(path_simplify(rp));
    }

    for config_path in [&lp.runtime_config, &lp.persistent_config]
        .into_iter()
        .flatten()
    {
        gather(
            &mut ret,
            remove_marked_symlinks(&mut remove_symlinks_to, config_path, &lp, false, changes),
        );
    }
    ret
}

/// Makes `target` depend on the units, no matter what their [Install] sections say. `dep` is
/// `Wants`, `Requires` or `Upholds`.
pub fn unit_file_add_dependency(
    scope: RuntimeScope,
    file_flags: UnitFileFlags,
    root_dir: Option<&str>,
    names: &[String],
    target: &str,
    dep: UnitDependency,
    changes: &mut Vec<InstallChange>,
) -> Result<u32> {
    if !unit_name_is_valid(target, UnitNameFlags::ANY) {
        return install_changes_add(changes, Err(Errno::EUCLEAN), target, None).map(|_| 0);
    }
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let config_path = config_path_from_runtime(&lp, file_flags)?;
    let mut ctx = InstallContext::new(scope);
    let flags = SearchFlags::FOLLOW_CONFIG_SYMLINKS;

    let target_info = install_info_discover_and_check(&mut ctx, &lp, target, flags, changes)?;
    let target_name = ctx.infos[target_info].name.clone();
    for name in names {
        let i = install_info_discover_and_check(&mut ctx, &lp, name, flags, changes)?;
        let info = &mut ctx.infos[i];
        let l = match dep {
            UnitDependency::Wants => &mut info.wanted_by,
            UnitDependency::Requires => &mut info.required_by,
            _ => &mut info.upheld_by,
        };
        *l = vec![target_name.clone()];
    }
    install_context_apply(&mut ctx, &lp, file_flags, config_path, flags, changes)
}

fn do_unit_file_enable(
    lp: &LookupPaths,
    scope: RuntimeScope,
    flags: UnitFileFlags,
    config_path: &str,
    names_or_paths: &[String],
    changes: &mut Vec<InstallChange>,
) -> Result<u32> {
    let mut ctx = InstallContext::new(scope);
    for name in names_or_paths {
        let search_flags = SearchFlags::LOAD | SearchFlags::FOLLOW_CONFIG_SYMLINKS;
        install_info_discover_and_check(&mut ctx, lp, name, search_flags, changes)?;
    }
    install_context_apply(&mut ctx, lp, flags, config_path, SearchFlags::LOAD, changes)
}

/// Returns 0 if the units have nothing to install, no matter whether symlinks were created.
pub fn unit_file_enable(
    scope: RuntimeScope,
    flags: UnitFileFlags,
    root_dir: Option<&str>,
    names_or_paths: &[String],
    changes: &mut Vec<InstallChange>,
) -> Result<u32> {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let config_path = config_path_from_flags(&lp, flags)?;
    do_unit_file_enable(&lp, scope, flags, config_path, names_or_paths, changes)
}

fn do_unit_file_disable(
    lp: &LookupPaths,
    scope: RuntimeScope,
    flags: UnitFileFlags,
    config_path: &str,
    names: &[String],
    changes: &mut Vec<InstallChange>,
) -> Result<bool> {
    let mut ctx = InstallContext::new(scope);
    let mut has_install_info = false;
    for name in names {
        if !unit_name_is_valid(name, UnitNameFlags::ANY) {
            return install_changes_add(changes, Err(Errno::EUCLEAN), name, None).map(|_| false);
        }
        let i = install_info_add(&mut ctx, Some(name), None, lp.root_dir.as_deref(), false)?;
        let search_flags = SearchFlags::LOAD | SearchFlags::FOLLOW_CONFIG_SYMLINKS;
        if let Err(e) = install_info_traverse(&mut ctx, lp, i, search_flags) {
            install_changes_add(changes, Err(e), name, None).ok();
            // Left over symlinks shall be removed even if the unit is gone.
            if e != Errno::ENOENT {
                return Err(e);
            }
        }
        has_install_info |= ctx.infos[i].has_rules() || ctx.infos[i].has_also();
    }

    let mut remove_symlinks_to = HashSet::new();
    install_context_mark_for_removal(&mut ctx, lp, &mut remove_symlinks_to, changes)?;
    let dry_run = flags.contains(UnitFileFlags::DRY_RUN);
    remove_marked_symlinks(&mut remove_symlinks_to, config_path, lp, dry_run, changes)?;
    Ok(install_changes_have_modification(changes) || has_install_info)
}

/// Returns false if nothing was done and the units have nothing to install.
pub fn unit_file_disable(
    scope: RuntimeScope,
    flags: UnitFileFlags,
    root_dir: Option<&str>,
    files: &[String],
    changes: &mut Vec<InstallChange>,
) -> Result<bool> {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let config_path = config_path_from_flags(&lp, flags)?;
    do_unit_file_disable(&lp, scope, flags, config_path, files, changes)
}

/// The names, and the paths or else names, of units. The path of one that is linked is needed to
/// enable it again.
fn normalize_linked_files(
    scope: RuntimeScope,
    lp: &LookupPaths,
    names_or_paths: &[String],
) -> Result<(Vec<String>, Vec<String>)> {
    let (mut names, mut files) = (Vec::new(), Vec::new());
    for a in names_or_paths {
        let (n, is_directory) = path_extract_filename_full(a)?;
        if is_directory {
            crate::log_debug!("Unexpected path to a directory \"{a}\", refusing.");
            return Err(Errno::EISDIR);
        }
        let mut file = a.clone();
        if !is_path(a) && !unit_name_is_valid(a, UnitNameFlags::INSTANCE) {
            let mut ctx = InstallContext::new(scope);
            let flags = SearchFlags::LOAD | SearchFlags::FOLLOW_CONFIG_SYMLINKS;
            match install_info_discover(&mut ctx, lp, &n, flags, &mut Vec::new()) {
                Ok(i) => {
                    let info = &ctx.infos[i];
                    // Still absolute, but relative to the root directory.
                    if let (Some(path), Some(root)) = (&info.path, &info.root)
                        && let Some(p) = path.strip_prefix(root.as_str())
                    {
                        file = p.into();
                    }
                }
                Err(e) => {
                    crate::log_debug_errno!(
                        e,
                        "Failed to discover unit \"{n}\", operating on name"
                    );
                }
            }
        }
        names.push(n);
        files.push(file);
    }
    Ok((names, files))
}

/// See [`unit_file_enable`].
pub fn unit_file_reenable(
    scope: RuntimeScope,
    flags: UnitFileFlags,
    root_dir: Option<&str>,
    names_or_paths: &[String],
    changes: &mut Vec<InstallChange>,
) -> Result<u32> {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let config_path = config_path_from_flags(&lp, flags)?;
    let (names, files) = normalize_linked_files(scope, &lp, names_or_paths)?;
    do_unit_file_disable(&lp, scope, flags, config_path, &names, changes)?;
    do_unit_file_enable(&lp, scope, flags, config_path, &files, changes)
}

pub fn unit_file_set_default(
    scope: RuntimeScope,
    flags: UnitFileFlags,
    root_dir: Option<&str>,
    name: &str,
    changes: &mut Vec<InstallChange>,
) -> Result {
    if unit_name_to_type(name) != Some(UnitType::Target) || name == SPECIAL_DEFAULT_TARGET {
        return Err(Errno::EINVAL);
    }
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let mut ctx = InstallContext::new(scope);
    let i = install_info_discover_and_check(&mut ctx, &lp, name, SearchFlags::empty(), changes)?;
    let new_path = path_join(&[
        lp.persistent_config.as_deref().ok_or(Errno::ENXIO)?,
        SPECIAL_DEFAULT_TARGET,
    ]);
    create_symlink(
        &lp,
        ctx.infos[i].path(),
        &new_path,
        flags.contains(UnitFileFlags::FORCE),
        changes,
    )
}

pub fn unit_file_get_default(scope: RuntimeScope, root_dir: Option<&str>) -> Result<String> {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let mut ctx = InstallContext::new(scope);
    let flags = SearchFlags::FOLLOW_CONFIG_SYMLINKS;
    let i = install_info_discover(
        &mut ctx,
        &lp,
        SPECIAL_DEFAULT_TARGET,
        flags,
        &mut Vec::new(),
    )?;
    Ok(ctx.infos.swap_remove(i).name)
}

pub fn unit_file_lookup_state(
    scope: RuntimeScope,
    lp: &LookupPaths,
    name: &str,
) -> Result<UnitFileState> {
    if !unit_name_is_valid(name, UnitNameFlags::ANY) {
        return Err(Errno::EINVAL);
    }
    let mut ctx = InstallContext::new(scope);
    let flags = SearchFlags::LOAD | SearchFlags::FOLLOW_CONFIG_SYMLINKS;
    let i = install_info_discover(&mut ctx, lp, name, flags, &mut Vec::new())
        .map_err(|e| crate::log_debug_errno!(e, "Failed to discover unit {name}"))?;
    let info = &ctx.infos[i];
    let path = info.path();
    let is_regular = info.install_mode == Some(InstallMode::Regular);
    crate::log_debug!(
        "Found unit {name} at {path} ({})",
        if is_regular { "regular file" } else { "mask" }
    );

    if !is_regular {
        return Ok(if path_is_runtime(lp, path, true)? {
            UnitFileState::MaskedRuntime
        } else {
            UnitFileState::Masked
        });
    }
    if !path_equal_filename(name, path) && !unit_name_is_valid(&info.name, UnitNameFlags::INSTANCE)
    {
        return Ok(UnitFileState::Alias);
    }
    if path_is_generator(lp, path)? {
        return Ok(UnitFileState::Generated);
    }
    if path_is_transient(lp, path)? {
        return Ok(UnitFileState::Transient);
    }
    // Only the aliases that "systemctl enable" would create count.
    if let Some(state) = find_symlinks_in_scope(scope, lp, info, true)? {
        return Ok(state);
    }
    // But if there are others the unit might be in use.
    if find_symlinks_in_scope(scope, lp, info, false)?.is_some() {
        return Ok(UnitFileState::Indirect);
    }
    Ok(if info.has_rules() {
        UnitFileState::Disabled
    } else if info.has_also() {
        UnitFileState::Indirect
    } else {
        UnitFileState::Static
    })
}

pub fn unit_file_get_state(
    scope: RuntimeScope,
    root_dir: Option<&str>,
    name: &str,
) -> Result<UnitFileState> {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    unit_file_lookup_state(scope, &lp, name)
}

/// The path of the unit file, `None` if it does not exist.
pub fn unit_file_exists_full(
    scope: RuntimeScope,
    lp: &LookupPaths,
    flags: SearchFlags,
    name: &str,
) -> Result<Option<String>> {
    if !unit_name_is_valid(name, UnitNameFlags::ANY) {
        return Err(Errno::EINVAL);
    }
    let mut ctx = InstallContext::new(scope);
    match install_info_discover(&mut ctx, lp, name, flags, &mut Vec::new()) {
        Ok(i) => Ok(Some(ctx.infos.swap_remove(i).path.unwrap_or_default())),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn unit_file_exists(scope: RuntimeScope, lp: &LookupPaths, name: &str) -> Result<bool> {
    unit_file_exists_full(scope, lp, SearchFlags::empty(), name).map(|p| p.is_some())
}

#[derive(Clone, Debug)]
struct UnitFilePresetRule {
    pattern: String,
    action: PresetAction,
    /// For which instances of a template to apply the rule.
    instances: Option<Vec<String>>,
}

/// The preset files, read when they are needed for the first time.
#[derive(Clone, Debug, Default)]
pub struct UnitFilePresets {
    rules: Option<Vec<UnitFilePresetRule>>,
}

fn split_pattern_into_name_and_instances(pattern: &str) -> Result<(String, Option<Vec<String>>)> {
    let mut p = Some(pattern);
    let unit_name =
        extract_first_word(&mut p, None, ExtractFlags::RETAIN_ESCAPE)?.unwrap_or_default();
    let Some(rest) = p else {
        return Ok((unit_name, None));
    };
    if !unit_name_is_valid(&unit_name, UnitNameFlags::TEMPLATE) {
        return Err(Errno::EINVAL);
    }
    Ok((unit_name, Some(strv_split(rest, None))))
}

fn presets_find_config(scope: RuntimeScope, root_dir: Option<&str>) -> Result<Vec<String>> {
    let exists =
        |path: &str| match chase_and_access(path, root_dir, ChaseFlags::PREFIX_ROOT, libc::F_OK) {
            Ok(()) => Ok(true),
            Err(Errno::ENOENT) => Ok(false),
            Err(e) => Err(e),
        };
    let list = |dirs: &[String]| {
        conf_files_list_strv(Some(".preset"), root_dir, ConfFilesFlags::empty(), dirs)
    };

    if scope != RuntimeScope::System {
        return list(&conf_paths("systemd/user-preset"));
    }
    if exists("/etc/initrd-release")? {
        // The initrd may be one of an older version, which has system presets only.
        let initrd_dirs = conf_paths("systemd/initrd-preset");
        for d in &initrd_dirs {
            if exists(d)? {
                return list(&initrd_dirs);
            }
        }
    }
    list(&conf_paths("systemd/system-preset"))
}

fn read_presets(scope: RuntimeScope, root_dir: Option<&str>) -> Result<Vec<UnitFilePresetRule>> {
    let mut rules = Vec::new();
    for p in presets_find_config(scope, root_dir)? {
        let mut f = match File::open(&p) {
            Ok(f) => BufReader::new(f),
            Err(e) => match errno_of(&e) {
                Errno::ENOENT => continue,
                e => return Err(e),
            },
        };
        let mut n = 0;
        while let Some(line) = read_stripped_line(&mut f, LONG_LINE_MAX)? {
            n += 1;
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            let at = SyntaxLocation {
                unit: None,
                config_file: Some(&p),
                config_line: n,
            };
            if let Some(parameter) = first_word(&line, "enable") {
                match split_pattern_into_name_and_instances(parameter) {
                    Ok((pattern, instances)) => {
                        rules.push(UnitFilePresetRule {
                            pattern,
                            action: PresetAction::Enable,
                            instances,
                        });
                    }
                    Err(e) => {
                        conf_log_errno_field!(
                            at,
                            LOG_WARNING,
                            e,
                            "Couldn't parse line '{line}'. Ignoring."
                        );
                    }
                }
            } else if let Some((pattern, action)) = first_word(&line, "disable")
                .map(|p| (p, PresetAction::Disable))
                .or_else(|| first_word(&line, "ignore").map(|p| (p, PresetAction::Ignore)))
            {
                rules.push(UnitFilePresetRule {
                    pattern: pattern.into(),
                    action,
                    instances: None,
                });
            } else {
                conf_log!(at, LOG_WARNING, "Couldn't parse line '{line}'. Ignoring.");
            }
        }
    }
    Ok(rules)
}

/// Whether the rule lists instances and the unit is one of them, or it is their template, in which
/// case all instances are returned.
fn pattern_match_multiple_instances(
    rule: &UnitFilePresetRule,
    unit_name: &str,
) -> Result<Option<Vec<String>>> {
    let Some(instances) = &rule.instances else {
        return Ok(None);
    };
    if rule.pattern != unit_name_template(unit_name)? {
        return Ok(None);
    }
    if unit_name_is_valid(unit_name, UnitNameFlags::TEMPLATE) {
        let names: Result<Vec<_>> = instances
            .iter()
            .map(|i| unit_name_replace_instance(unit_name, i))
            .collect();
        return names.map(Some);
    }
    let (_, instance) = unit_name_to_instance(unit_name)?;
    Ok(instance
        .filter(|i| strv_contains(instances, i.as_str()))
        .map(|_| Vec::new()))
}

/// The first rule that matches counts, and without one the unit is enabled. If instances are asked
/// for, also returns those to enable instead of the template.
fn query_presets(
    name: &str,
    rules: &[UnitFilePresetRule],
    with_instances: bool,
) -> Result<(PresetAction, Vec<String>)> {
    if !unit_name_is_valid(name, UnitNameFlags::ANY) {
        return Err(Errno::EINVAL);
    }
    let mut instances = Vec::new();
    let mut action = PresetAction::Unknown;
    for rule in rules {
        let listed = if with_instances {
            pattern_match_multiple_instances(rule, name).ok().flatten()
        } else {
            None
        };
        if listed.is_some() || fnmatch(&rule.pattern, name, libc::FNM_NOESCAPE) {
            instances = listed.unwrap_or_default();
            action = rule.action;
            break;
        }
    }
    match action {
        PresetAction::Unknown => {
            crate::log_debug!("Preset files don't specify rule for {name}. Enabling.");
            action = PresetAction::Enable;
        }
        PresetAction::Enable if !instances.is_empty() => {
            for s in &instances {
                crate::log_debug!("Preset files say enable {s}.");
            }
        }
        PresetAction::Enable => crate::log_debug!("Preset files say enable {name}."),
        PresetAction::Disable => crate::log_debug!("Preset files say disable {name}."),
        PresetAction::Ignore => crate::log_debug!("Preset files say ignore {name}."),
    }
    Ok((action, instances))
}

/// `cached` saves reading the preset files for every unit.
pub fn unit_file_query_preset(
    scope: RuntimeScope,
    root_dir: Option<&str>,
    name: &str,
    cached: Option<&mut UnitFilePresets>,
) -> Result<PresetAction> {
    let mut tmp = UnitFilePresets::default();
    let presets = cached.unwrap_or(&mut tmp);
    let rules = match &mut presets.rules {
        Some(rules) => rules,
        rules => rules.insert(read_presets(scope, root_dir)?),
    };
    Ok(query_presets(name, rules, false)?.0)
}

struct PresetContext<'a> {
    lp: &'a LookupPaths,
    rules: Vec<UnitFilePresetRule>,
    plus: InstallContext,
    minus: InstallContext,
}

impl PresetContext<'_> {
    fn prepare_one(&mut self, name: &str, changes: &mut Vec<InstallChange>) -> Result {
        if self.plus.by_name.contains_key(name) || self.minus.by_name.contains_key(name) {
            return Ok(());
        }
        let follow = SearchFlags::FOLLOW_CONFIG_SYMLINKS;
        let mut tmp = InstallContext::new(self.plus.scope);
        let i = install_info_discover(&mut tmp, self.lp, name, follow, changes)?;
        let target = &tmp.infos[i].name;
        if name != target {
            crate::log_debug!("Skipping {name} because it is an alias for {target}.");
            return Ok(());
        }

        let (action, mut instances) = query_presets(name, &self.rules, true)?;
        match action {
            PresetAction::Enable => {
                if instances.is_empty() {
                    instances.push(name.into());
                }
                for s in &instances {
                    let flags = SearchFlags::LOAD | follow;
                    install_info_discover_and_check(&mut self.plus, self.lp, s, flags, changes)?;
                }
            }
            PresetAction::Disable => {
                install_info_discover(&mut self.minus, self.lp, name, follow, changes)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn execute(
        &mut self,
        file_flags: UnitFileFlags,
        config_path: &str,
        mode: UnitFilePresetMode,
        changes: &mut Vec<InstallChange>,
    ) -> Result<u32> {
        let mut ret = Ok(());
        if mode != UnitFilePresetMode::EnableOnly {
            let mut remove_symlinks_to = HashSet::new();
            install_context_mark_for_removal(
                &mut self.minus,
                self.lp,
                &mut remove_symlinks_to,
                changes,
            )?;
            ret = remove_marked_symlinks(
                &mut remove_symlinks_to,
                config_path,
                self.lp,
                false,
                changes,
            );
        }
        let mut n = Ok(0);
        if mode != UnitFilePresetMode::DisableOnly {
            let flags = file_flags | UnitFileFlags::IGNORE_AUXILIARY_FAILURE;
            n = install_context_apply(
                &mut self.plus,
                self.lp,
                flags,
                config_path,
                SearchFlags::LOAD,
                changes,
            );
        }
        ret.and(n)
    }
}

/// See [`unit_file_enable`].
pub fn unit_file_preset(
    scope: RuntimeScope,
    file_flags: UnitFileFlags,
    root_dir: Option<&str>,
    names: &[String],
    mode: UnitFilePresetMode,
    changes: &mut Vec<InstallChange>,
) -> Result<u32> {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let config_path = config_path_from_runtime(&lp, file_flags)?;
    let rules = read_presets(scope, root_dir)?;
    let (plus, minus) = (InstallContext::new(scope), InstallContext::new(scope));
    let mut ctx = PresetContext {
        lp: &lp,
        rules,
        plus,
        minus,
    };
    for name in names {
        match ctx.prepare_one(name, changes) {
            Err(e) if !errno_is_unit_issue(e) => return Err(e),
            _ => {}
        }
    }
    ctx.execute(file_flags, config_path, mode, changes)
}

/// See [`unit_file_enable`].
pub fn unit_file_preset_all(
    scope: RuntimeScope,
    file_flags: UnitFileFlags,
    root_dir: Option<&str>,
    mode: UnitFilePresetMode,
    changes: &mut Vec<InstallChange>,
) -> Result<u32> {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let config_path = config_path_from_runtime(&lp, file_flags)?;
    let rules = read_presets(scope, root_dir)?;
    let (plus, minus) = (InstallContext::new(scope), InstallContext::new(scope));
    let mut ctx = PresetContext {
        lp: &lp,
        rules,
        plus,
        minus,
    };
    for i in &lp.search_path {
        let entries = match open_directory(i) {
            Err(Errno::ENOENT) => continue,
            r => r
                .map_err(|e| crate::log_debug_errno!(e, "Failed to opendir {i}"))
                .and_then(|mut d| {
                    read_entries(&mut d)
                        .map_err(|e| crate::log_debug_errno!(e, "Failed to read directory {i}"))
                })?,
        };
        for name in unit_files(&entries) {
            match ctx.prepare_one(name, changes) {
                Err(e) if !errno_is_unit_issue(e) => return Err(e),
                _ => {}
            }
        }
    }
    ctx.execute(file_flags, config_path, mode, changes)
}

fn open_directory(path: &str) -> Result<Dir> {
    let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    Dir::open(path, flags, Mode::empty())
}

/// The names of files and symlinks that may be units.
fn unit_files(entries: &[Dirent]) -> impl Iterator<Item = &str> {
    entries
        .iter()
        .filter(|de| matches!(de.kind, libc::DT_LNK | libc::DT_REG))
        .filter_map(Dirent::name)
        .filter(|name| unit_name_is_valid(name, UnitNameFlags::ANY))
}

/// All unit files by name, only those in one of the states if any are given, and only those that
/// match one of the patterns if there are any.
pub fn unit_file_get_list(
    scope: RuntimeScope,
    root_dir: Option<&str>,
    states: &[String],
    patterns: &[String],
) -> Result<IndexMap<String, UnitFileList>> {
    let lp = lookup_paths_init(scope, LookupPathsFlags::empty(), root_dir)?;
    let mut h = IndexMap::new();
    for dirname in &lp.search_path {
        let mut d = match open_directory(dirname) {
            Err(Errno::ENOENT) => continue,
            Err(e @ (Errno::ENOTDIR | Errno::EACCES)) => {
                crate::log_debug_errno!(e, "Failed to open \"{dirname}\"");
                continue;
            }
            r => r?,
        };
        for name in unit_files(&read_entries(&mut d)?) {
            if h.contains_key(name) || !strv_fnmatch_or_empty(patterns, name, libc::FNM_NOESCAPE) {
                continue;
            }
            let state = unit_file_lookup_state(scope, &lp, name).unwrap_or(UnitFileState::Bad);
            if !states.is_empty() && !strv_contains(states, state.as_str()) {
                continue;
            }
            h.insert(
                name.to_owned(),
                UnitFileList {
                    path: path_make_absolute(name, dirname),
                    state,
                },
            );
        }
    }
    Ok(h)
}

#[cfg(test)]
#[path = "tests/install.rs"]
mod tests;
