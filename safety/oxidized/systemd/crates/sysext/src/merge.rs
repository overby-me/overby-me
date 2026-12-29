//! The part of `src/sysext/sysext.c` that merges extensions into the hierarchies of the host and takes them out again.

use std::os::fd::{AsFd, BorrowedFd};

use indexmap::{IndexMap, IndexSet};
use nix::fcntl::{OFlag, open, openat};
use nix::mount::{MntFlags, MsFlags};
use nix::sys::stat::{
    FchmodatFlags, Mode, UtimensatFlags, fchmod, fchmodat, fstat, lstat, stat, utimensat,
};
use nix::sys::time::TimeSpec;
use sd_basic::chase::{ChaseFlags, chase, chase_and_access};
use sd_basic::devnum_util::{format_devnum, parse_devnum};
use sd_basic::escape::{UnescapeFlags, cescape, cunescape, shell_escape};
use sd_basic::fd_util::{AT_FDCWD, fd_reopen};
use sd_basic::fileio::{
    WriteStringFileFlags, read_full_file_string, read_one_line_file, write_string_file_full_label,
};
use sd_basic::fs_util::access_nofollow;
use sd_basic::image_policy::{
    IMAGE_POLICY_CONFEXT_STRICT, IMAGE_POLICY_DENY, IMAGE_POLICY_SYSEXT_STRICT, ImagePolicy,
};
use sd_basic::initrd_util::in_initrd;
use sd_basic::label_util::LabelFixFlags;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::missing_syscall::{MOVE_MOUNT_F_EMPTY_PATH, MOVE_MOUNT_T_EMPTY_PATH, move_mount};
use sd_basic::mkdir::mkdir_p;
use sd_basic::mount_util::{
    bind_remount_one, bind_remount_recursive, get_sub_mounts, make_mount_point_inode_from_mode,
    mount_nofollow_verbose, umount_verbose,
};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::os_util::{Extension, ImageClass, load_extension_release_pairs, parse_os_release};
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{
    empty_to_root, path_equal, path_extract_directory, path_extract_filename, path_is_absolute,
    path_is_normalized, path_join, path_startswith, skip_leading_slash,
};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::selinux_util::{mac_selinux_fix_full, mac_selinux_init};
use sd_basic::stat_util::{dir_is_empty, inode_same, path_is_read_only_fs};
use sd_basic::string_util::strverscmp_improved;
use sd_basic::strv::{strv_env_pairs_get, strv_split, strv_split_newlines};
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::user_util::UID_INVALID;
use sd_basic::{
    Errno, Result, blockdev_util::get_block_device, log_debug, log_debug_errno,
    log_debug_errno_field, log_error, log_error_errno, log_info, log_warning, log_warning_errno,
};
use sd_bus::names::{BUS_ERROR_LOAD_FAILED, BUS_ERROR_NO_SUCH_UNIT};
use sd_bus::{Bus, ObjectPath, bus_util::bus_connect_system_systemd};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_unit_util::bus_service_manager_reload;
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_bus_shared::bus_wait_for_jobs::{
    BusWaitForJobs, WaitJobsFlags, bus_wait_for_jobs_new, bus_wait_for_jobs_one,
};
use sd_dissect::dissect_image::{
    DissectImageFlags, VeritySettings, dissect_loop_device_and_warn, dissected_image_decrypt,
    dissected_image_guess_verity_roothash, dissected_image_load_verity_sig_partition,
    dissected_image_mount_and_warn, dissected_image_relinquish, verity_settings_load,
};
use sd_dissect::extension_util::{extension_has_forbidden_content, extension_release_validate};
use sd_dissect::loop_util::{LO_FLAGS_PARTSCAN, loop_device_make_by_path};
use sd_machine_shared::discover_image::{Image, ImageType, image_extension_release};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{self, Builder, FormatFlags, ParseFlags, Value};

use crate::context::{Context, MutableMode, image_class_info};

const MUTABLE_EXTENSIONS_BASE_DIR: &str = "/var/lib/extensions.mutable";
/// `redirect_dir=on` and `noatime` avoid copying up what need not be, `metacopy=off` that a file that was only copied
/// up partially is broken after unmounting, and `index=off` allows to use the directories again.
const MUTABLE_EXTENSIONS_MOUNT_OPTIONS: &str = "redirect_dir=on,noatime,metacopy=off,index=off";

/// Nobody else sees what is mounted there.
const WORKSPACE: &str = "/run/systemd/sysext";

const MERGE_EXIT_NOTHING_FOUND: i32 = 123;
const MERGE_EXIT_SKIP_REFRESH: i32 = 124;

enum Merged {
    NothingFound,
    Mounted,
    SkipRefresh,
}

pub type Images = IndexMap<String, Image>;

/// Whether the hierarchy is one that we merged. `/usr/` can be a mount point of its own.
pub fn is_our_mount_point(image_class: ImageClass, p: &str) -> Result<bool> {
    let dot = image_class_info(image_class).dot_directory_name;
    match path_is_mount_point(p) {
        Ok(true) => {}
        Ok(false) => {
            log_debug!("Hierarchy '{p}' is not a mount point, skipping.");
            return Ok(false);
        }
        Err(Errno::ENOENT) => {
            log_debug_errno_field!(Errno::ENOENT, "Hierarchy '{p}' doesn't exist.");
            return Ok(false);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to determine whether '{p}' is a mount point"
            ));
        }
    }

    // The metadata alone could come from an archive of a merged tree, but then it has another device number.
    let f = path_join(&[p, dot, "dev"]);
    let buf = match read_one_line_file(&f) {
        Err(Errno::ENOENT) => {
            log_debug!("Hierarchy '{p}' does not carry a {dot}/dev file, not a merged tree.");
            return Ok(false);
        }
        r => r.map_err(|e| {
            log_error_errno!(
                e,
                "Failed to determine whether hierarchy '{p}' contains '{dot}/dev'"
            )
        })?,
    };
    let dev = parse_devnum(&buf).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to parse device major/minor stored in '{dot}/dev' file on '{p}'"
        )
    })?;
    let st = lstat(p).map_err(|e| log_error_errno!(e, "Failed to stat {p}"))?;
    if st.st_dev != dev {
        log_debug!(
            "Hierarchy '{p}' reports a different device major/minor than what we are seeing, assuming offline copy."
        );
        return Ok(false);
    }
    Ok(true)
}

/// What the service manager has to do after a change.
#[derive(Default)]
struct UnitActions {
    need_reload: bool,
    restart: IndexSet<String>,
    reload_or_restart: IndexSet<String>,
}

fn split_unit_string(s: Option<&str>, field: &str, extension: &str, units: &mut IndexSet<String>) {
    for u in strv_split(s.unwrap_or_default(), None) {
        if unit_name_is_valid(&u, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE) {
            units.insert(u);
        } else {
            log_warning!("Invalid unit name '{u}' in {field}= of {extension}, ignoring.");
        }
    }
}

/// What the extensions that are merged now ask for.
fn get_extension_release_metadata(c: &Context) -> Result<UnitActions> {
    let mut a = UnitActions::default();
    // The service manager has nothing to do with another root directory.
    if c.no_reload || !c.root_prefix().is_empty() {
        return Ok(a);
    }

    for p in &c.hierarchies {
        let resolved = match chase(p, c.root.as_deref(), ChaseFlags::PREFIX_ROOT) {
            Ok(r) => r.path,
            Err(Errno::ENOENT) => {
                log_debug_errno_field!(
                    Errno::ENOENT,
                    "Hierarchy '{}{p}' does not exist, ignoring.",
                    c.root_prefix()
                );
                continue;
            }
            Err(e) => {
                log_warning!(
                    "Failed to resolve path to hierarchy '{}{p}': {}, ignoring.",
                    c.root_prefix(),
                    sd_basic::errno::strerror(e)
                );
                continue;
            }
        };
        if !is_our_mount_point(c.image_class, &resolved)? {
            continue;
        }

        for extension in read_extensions_file(c.image_class, &resolved)? {
            let release = match load_extension_release_pairs(
                c.root.as_deref(),
                Some(Extension {
                    image_class: c.image_class,
                    name: &extension,
                    relax_extension_release_check: true,
                }),
            ) {
                Ok(r) => r,
                Err(e) => {
                    log_debug_errno!(
                        e,
                        "Failed to parse extension-release metadata of {extension}, ignoring"
                    );
                    continue;
                }
            };
            let get = |name| strv_env_pairs_get(&release, name).filter(|v| !v.is_empty());

            if let Some(v) = get("EXTENSION_RELOAD_MANAGER") {
                match parse_boolean(v) {
                    Ok(b) => a.need_reload |= b,
                    Err(e) => {
                        log_warning_errno!(
                            e,
                            "Failed to parse EXTENSION_RELOAD_MANAGER= of {extension}, ignoring"
                        );
                    }
                }
            }
            // The manager does not know a unit that came with the extension, or went with it, before it reloads.
            for (field, units) in [
                ("EXTENSION_RESTART_UNITS", &mut a.restart),
                (
                    "EXTENSION_RELOAD_OR_RESTART_UNITS",
                    &mut a.reload_or_restart,
                ),
            ] {
                let v = get(field);
                split_unit_string(v, field, &extension, units);
                a.need_reload |= v.is_some();
            }
        }
    }
    a.reload_or_restart.retain(|u| !a.restart.contains(u));
    Ok(a)
}

/// The names of the extensions that are merged into a hierarchy.
pub fn read_extensions_file(image_class: ImageClass, resolved: &str) -> Result<Vec<String>> {
    let info = image_class_info(image_class);
    let f = path_join(&[
        resolved,
        info.dot_directory_name,
        info.short_identifier_plural,
    ]);
    let buf = read_full_file_string(&f).map_err(|e| log_error_errno!(e, "Failed to open '{f}'"))?;
    Ok(strv_split_newlines(&buf).unwrap_or_default())
}

fn move_submounts(src: &str, dst: &str) -> Result {
    let submounts = get_sub_mounts(src)
        .map_err(|e| log_error_errno!(e, "Failed to get submounts for {src}"))?;
    for m in submounts {
        let suffix = path_startswith(&m.path, src).unwrap_or_default();
        let st =
            fstat(&m.mount_fd).map_err(|e| log_error_errno!(e, "Failed to stat {}", m.path))?;
        let t = path_join(&[dst, suffix]);

        let flags = ChaseFlags::PARENT
            | ChaseFlags::EXTRACT_FILENAME
            | ChaseFlags::PROHIBIT_SYMLINKS
            | ChaseFlags::MKDIR_0755;
        let parent = chase(&t, None, flags)
            .and_then(|p| Ok((p.path.clone(), p.into_fd()?)))
            .map_err(|e| log_error_errno!(e, "Failed to create and pin parent directory of {t}"))?;
        let (name, fd) = parent;
        match make_mount_point_inode_from_mode(fd.as_fd(), &name, st.st_mode, 0o755) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to create mountpoint {t}")),
        }
        let child_fd = openat(
            &fd,
            name.as_str(),
            OFlag::O_PATH | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to pin mountpoint {t}"))?;

        // The clone gets none of the events of the original anymore, so that detaching that one does not detach what is
        // mounted in here, as it would with a bind mount.
        move_mount(
            m.mount_fd.as_fd(),
            "",
            child_fd.as_fd(),
            "",
            MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
        )
        .map_err(|e| log_error_errno!(e, "Failed to move mount '{}' to '{t}'", m.path))?;
        let _ = umount_verbose(LOG_WARNING, &m.path, MntFlags::MNT_DETACH);
    }
    Ok(())
}

fn connect_manager() -> Result<Bus> {
    bus_connect_system_systemd().map_err(|e| log_error_errno!(e, "Failed to get D-Bus connection"))
}

fn daemon_reload() -> Result {
    let bus = connect_manager()?;
    let r = bus_service_manager_reload(&bus);
    bus.flush_close();
    r
}

fn dispatch_unit_method(
    bus: &Bus,
    w: &mut BusWaitForJobs,
    units: &IndexSet<String>,
    method: &str,
) -> Result {
    for unit in units {
        let call = |m| bus_call_method(bus, &BUS_SYSTEMD_MGR, m, &(unit.as_str(), "replace"));
        let mut m = method;
        let mut r = call(m);
        // The unit came with an extension that is gone. Without this the service would be left behind.
        if r.as_ref()
            .is_err_and(|e| e.has_names(&[BUS_ERROR_NO_SUCH_UNIT, BUS_ERROR_LOAD_FAILED]))
        {
            m = "StopUnit";
            r = call(m);
            if r.as_ref()
                .is_err_and(|e| e.has_name(BUS_ERROR_NO_SUCH_UNIT))
            {
                log_debug!("Unit '{unit}' is already gone, nothing to stop.");
                continue;
            }
        }
        let reply = match r {
            Ok(reply) => reply,
            Err(e) => {
                log_warning!("Failed to {m} unit '{unit}': {e}");
                continue;
            }
        };
        let (job,) = reply
            .read_args::<(ObjectPath,)>()
            .map_err(bus_log_parse_error)?;
        if let Err(e) = bus_wait_for_jobs_one(w, job.as_str(), WaitJobsFlags::LOG_ERROR, &[]) {
            log_warning_errno!(e, "Failed to wait for {m} job of unit '{unit}', ignoring");
        }
    }
    Ok(())
}

fn restart_units(a: &UnitActions) -> Result {
    if a.restart.is_empty() && a.reload_or_restart.is_empty() {
        return Ok(());
    }
    let bus = connect_manager()?;
    let mut w = bus_wait_for_jobs_new(&bus)
        .map_err(|e| log_error_errno!(e, "Failed to set up job watcher"))?;
    let r = dispatch_unit_method(&bus, &mut w, &a.restart, "RestartUnit").and_then(|()| {
        dispatch_unit_method(&bus, &mut w, &a.reload_or_restart, "ReloadOrRestartUnit")
    });
    bus.flush_close();
    r
}

fn run_unit_actions(a: &UnitActions) -> Result {
    if a.need_reload {
        daemon_reload()?;
    }
    restart_units(a)
}

fn overlayfs_options(
    layers: &[String],
    upper_and_work_dir: Option<(&str, &str)>,
    mount_options: Option<&str>,
) -> String {
    let escape = |p: &str| shell_escape(p, ",:");
    let lower: Vec<String> = layers.iter().map(|l| escape(l)).collect();
    let mut options = format!("lowerdir={}", lower.join(":"));
    let mut mount_options = mount_options;
    if let Some((upper, work)) = upper_and_work_dir {
        options += &format!(",upperdir={},workdir={}", escape(upper), escape(work));
        mount_options = mount_options.or(Some(MUTABLE_EXTENSIONS_MOUNT_OPTIONS));
    }
    if let Some(o) = mount_options.filter(|o| !o.is_empty()) {
        options.push(',');
        options.push_str(o);
    }
    options
}

/// A name for the directory of a hierarchy. Those other than `/usr`, `/opt` and `/etc` are for debugging, so that it does
/// not matter that `/foo/bar` and `/foo.bar` have the same one.
fn hierarchy_as_single_path_component(hierarchy: &str) -> String {
    hierarchy.trim_matches('/').replace('/', ".")
}

fn work_dir_for_hierarchy(hierarchy: &str, resolved_upper_dir: &str) -> Result<String> {
    let parent = path_extract_directory(resolved_upper_dir).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to get parent directory of upperdir '{resolved_upper_dir}'"
        )
    })?;
    let dev = |p: &str| {
        stat(p)
            .map(|st| st.st_dev)
            .map_err(|e| log_error_errno!(e, "Failed to stat '{p}'"))
    };
    if dev(resolved_upper_dir)? != dev(&parent)? {
        return Err(log_error_synthetic!(
            Errno::EXDEV,
            "Unable to find a suitable workdir location for upperdir '{resolved_upper_dir}' for host hierarchy '{hierarchy}' - parent directory of the upperdir is in a different filesystem"
        ));
    }
    let name = hierarchy_as_single_path_component(hierarchy);
    Ok(path_join(&[&parent, &format!(".systemd-{name}-workdir")]))
}

struct OverlayFSPaths {
    hierarchy: String,
    hierarchy_mode: libc::mode_t,
    /// `None` if it does not exist
    resolved_hierarchy: Option<String>,
    resolved_mutable_directory: Option<String>,
    /// `None` if the result is read-only, as `work_dir`
    upper_dir: Option<String>,
    work_dir: Option<String>,
    /// From the top to the bottom
    lower_dirs: Vec<String>,
}

fn none_if_missing<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Err(Errno::ENOENT) => Ok(None),
        r => r.map(Some),
    }
}

/// The merged hierarchy gets the mode of the mutable directory, and that shall not come as a surprise.
fn mutable_directory_mode_matches_hierarchy(
    root: Option<&str>,
    path: &str,
    hierarchy_mode: libc::mode_t,
) -> Result {
    let p = path_join(&[root.unwrap_or_default(), path]);
    let Some(st) = none_if_missing(stat(p.as_str()))
        .map_err(|e| log_error_errno!(e, "Failed to stat mutable directory '{p}'"))?
    else {
        return Ok(());
    };
    let actual_mode = st.st_mode & 0o777;
    if actual_mode != hierarchy_mode {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Mutable directory '{p}' has mode {actual_mode:04o}, ought to have mode {hierarchy_mode:04o}"
        ));
    }
    Ok(())
}

fn resolve_mutable_directory(
    c: &Context,
    hierarchy: &str,
    hierarchy_mode: libc::mode_t,
    workspace: &str,
) -> Result<Option<String>> {
    if c.mutable == MutableMode::No {
        log_debug!(
            "Mutability for hierarchy '{hierarchy}' is disabled, not resolving mutable directory."
        );
        return Ok(None);
    }

    // What is ephemeral goes into the workspace, which has nothing to do with the root directory.
    let (root, base) = if c.mutable.is_ephemeral() {
        (None, workspace)
    } else {
        (c.root.as_deref(), MUTABLE_EXTENSIONS_BASE_DIR)
    };
    let path = path_join(&[base, &hierarchy_as_single_path_component(hierarchy)]);

    if matches!(c.mutable, MutableMode::Yes | MutableMode::Auto) {
        mutable_directory_mode_matches_hierarchy(root, &path, hierarchy_mode)?;
    }

    if c.mutable == MutableMode::Yes || c.mutable.is_ephemeral() {
        let full = format!("{}/{}", root.unwrap_or_default(), skip_leading_slash(&path));
        // The last component can be a symlink to the real /usr.
        let flags =
            ChaseFlags::MKDIR_0755 | ChaseFlags::MUST_BE_DIRECTORY | ChaseFlags::PREFIX_ROOT;
        let path_fd = chase(&path, root, flags)
            .and_then(|p| p.into_fd())
            .map_err(|e| log_error_errno!(e, "Failed to chase/create base directory '{full}'"))?;
        let chmod_fd = fd_reopen(path_fd.as_fd(), OFlag::O_CLOEXEC | OFlag::O_DIRECTORY)
            .map_err(|e| log_error_errno!(e, "Failed to reopen '{full}'"))?;
        fchmod(&chmod_fd, Mode::from_bits_truncate(hierarchy_mode))
            .map_err(|e| log_error_errno!(e, "Failed to chmod directory '{full}'"))?;
        fix_label(chmod_fd.as_fd(), hierarchy, &full)?;
    }

    none_if_missing(chase(&path, root, ChaseFlags::PREFIX_ROOT))
        .map(|p| p.map(|p| p.path))
        .map_err(|e| log_error_errno!(e, "Failed to resolve mutable directory '{path}'"))
}

fn overlayfs_paths_new(
    c: &Context,
    hierarchy: &str,
    workspace_path: &str,
) -> Result<OverlayFSPaths> {
    let resolved_hierarchy =
        none_if_missing(chase(hierarchy, c.root.as_deref(), ChaseFlags::PREFIX_ROOT))
            .map_err(|e| log_error_errno!(e, "Failed to resolve hierarchy '{hierarchy}'"))?
            .map(|p| p.path);
    let hierarchy_mode = match &resolved_hierarchy {
        Some(p) => {
            stat(p.as_str())
                .map_err(|e| log_error_errno!(e, "Failed to stat '{p}'"))?
                .st_mode
                & 0o777
        }
        None => 0o755,
    };
    Ok(OverlayFSPaths {
        hierarchy: hierarchy.to_owned(),
        hierarchy_mode,
        resolved_mutable_directory: resolve_mutable_directory(
            c,
            hierarchy,
            hierarchy_mode,
            workspace_path,
        )?,
        resolved_hierarchy,
        upper_dir: None,
        work_dir: None,
        lower_dirs: Vec::new(),
    })
}

/// The hierarchy in each of the extensions that has something in it.
fn determine_used_extensions(hierarchy: &str, paths: &[String]) -> Result<Vec<String>> {
    let mut used = Vec::new();
    for p in paths {
        let Some(resolved) = none_if_missing(chase(hierarchy, Some(p), ChaseFlags::PREFIX_ROOT))
            .map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to resolve hierarchy '{hierarchy}' in extension '{p}'"
                )
            })?
        else {
            log_debug_errno_field!(
                Errno::ENOENT,
                "Hierarchy '{hierarchy}' in extension '{p}' doesn't exist, not merging."
            );
            continue;
        };
        let resolved = resolved.path;
        if dir_is_empty(&resolved, false).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to check if hierarchy '{resolved}' in extension '{p}' is empty"
            )
        })? {
            log_debug!("Hierarchy '{hierarchy}' in extension '{p}' is empty, not merging.");
            continue;
        }
        used.push(resolved);
    }
    Ok(used)
}

impl OverlayFSPaths {
    /// Whether the directory is a link to the hierarchy itself.
    fn is_hierarchy(&self, mutable_directory: &str) -> Result<bool> {
        let Some(h) = &self.resolved_hierarchy else {
            return Ok(false);
        };
        if path_equal(h, mutable_directory) {
            return Ok(true);
        }
        inode_same(h, mutable_directory, 0).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to check equality of hierarchy {h} and its mutable directory {mutable_directory}"
            )
        })
    }

    fn import(&mut self, mutable_directory: String) -> Result {
        if self.is_hierarchy(&mutable_directory)? {
            return Err(log_error_synthetic!(
                Errno::ELOOP,
                "Not importing mutable directory for hierarchy {} as a lower dir, because it points to the hierarchy itself",
                self.hierarchy
            ));
        }
        self.lower_dirs.push(mutable_directory);
        Ok(())
    }

    fn determine_top_lower_dirs(&mut self, c: &Context, meta_path: &str) -> Result {
        self.lower_dirs.push(meta_path.to_owned());

        if c.mutable == MutableMode::Import
            && let Some(d) = self.resolved_mutable_directory.clone()
        {
            self.import(d)?;
        }
        if c.mutable == MutableMode::EphemeralImport {
            let name = hierarchy_as_single_path_component(&self.hierarchy);
            let path = path_join(&[MUTABLE_EXTENSIONS_BASE_DIR, &name]);
            match chase(&path, c.root.as_deref(), ChaseFlags::PREFIX_ROOT) {
                Ok(p) => self.import(p.path)?,
                Err(Errno::ENOENT) => log_debug!(
                    "Mutable directory for {} does not exist, not importing",
                    self.hierarchy
                ),
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to resolve mutable directory '{path}'"
                    ));
                }
            }
        }
        Ok(())
    }

    /// The hierarchy of the host, if it is to be a lower layer.
    fn hierarchy_as_lower_dir(&self, c: &Context) -> Result<Option<&str>> {
        let Some(h) = self.resolved_hierarchy.as_deref() else {
            log_debug!(
                "Host hierarchy '{}' does not exist, will not be used as lowerdir",
                self.hierarchy
            );
            return Ok(None);
        };
        if dir_is_empty(h, false)
            .map_err(|e| log_error_errno!(e, "Failed to check if host hierarchy '{h}' is empty"))?
        {
            log_debug!("Host hierarchy '{h}' is empty, will not be used as lower dir.");
            return Ok(None);
        }
        match (c.mutable, &self.resolved_mutable_directory) {
            (MutableMode::Import, _) => log_debug!(
                "Mutability for host hierarchy '{h}' is disabled, so host hierarchy will be a lowerdir"
            ),
            (MutableMode::EphemeralImport, _) => log_debug!(
                "Mutability for host hierarchy '{h}' is ephemeral, so host hierarchy will be a lowerdir"
            ),
            (_, None) => log_debug!(
                "No mutable directory found, so host hierarchy '{h}' will be used as lowerdir"
            ),
            (_, Some(d)) => {
                if self.is_hierarchy(d)? {
                    log_debug!("Host hierarchy '{h}' will serve as upperdir.");
                    return Ok(None);
                }
            }
        }
        Ok(Some(h))
    }

    /// Returns the block device below the hierarchy of the host if that is one of the layers, 0 if there is none.
    fn determine_lower_dirs(
        &mut self,
        c: &Context,
        paths: Vec<String>,
        meta_path: &str,
    ) -> Result<libc::dev_t> {
        self.determine_top_lower_dirs(c, meta_path)?;
        self.lower_dirs.extend(paths);
        let Some(h) = self.hierarchy_as_lower_dir(c)?.map(str::to_owned) else {
            return Ok(0);
        };
        let backing = get_block_device(&h)
            .map_err(|e| log_error_errno!(e, "Failed to get block device of '{h}'"))?;
        self.lower_dirs.push(h);
        Ok(backing.unwrap_or(0))
    }

    fn determine_upper_dir(&mut self, c: &Context) -> Result {
        if c.mutable == MutableMode::Import {
            log_debug!(
                "Mutability is disabled, there will be no upperdir for host hierarchy '{}'",
                self.hierarchy
            );
            return Ok(());
        }
        let Some(d) = &self.resolved_mutable_directory else {
            log_debug!(
                "No mutable directory found for host hierarchy '{}', there will be no upperdir",
                self.hierarchy
            );
            return Ok(());
        };
        if path_is_read_only_fs(d).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to determine if mutable directory '{d}' is on read-only filesystem"
            )
        })? {
            return Err(log_error_synthetic!(
                Errno::EROFS,
                "Can't use '{d}' as an upperdir as it is read-only."
            ));
        }
        self.work_dir = Some(work_dir_for_hierarchy(&self.hierarchy, d)?);
        self.upper_dir = Some(d.clone());
        Ok(())
    }

    fn upper_and_work_dir(&self) -> Option<(&str, &str)> {
        self.upper_dir.as_deref().zip(self.work_dir.as_deref())
    }

    fn mount(&self, c: &Context, overlay_path: &str, meta_path: &str) -> Result {
        let make = |p: &str| {
            mkdir_p(p, 0o700).map_err(|e| log_error_errno!(e, "Failed to make directory '{p}'"))
        };
        make(overlay_path)?;
        make(meta_path)?;
        fix_directory_label(meta_path, &self.hierarchy, meta_path)?;
        if let Some((_, work_dir)) = self.upper_and_work_dir() {
            make(work_dir)?;
            fix_directory_label(work_dir, &self.hierarchy, work_dir)?;
        }

        // The merged directory has the mode of the layer on top.
        let top_layer = self
            .upper_and_work_dir()
            .map_or(self.lower_dirs[0].as_str(), |(upper, _)| upper);
        fchmodat(
            AT_FDCWD,
            top_layer,
            Mode::from_bits_truncate(self.hierarchy_mode),
            FchmodatFlags::FollowSymlink,
        )
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to set permissions of '{top_layer}' to {:04o}",
                self.hierarchy_mode
            )
        })?;

        let mut flags = c.info().default_mount_flags;
        if let Some(noexec) = c.noexec {
            flags.set(MsFlags::MS_NOEXEC, noexec);
        }
        if self.upper_and_work_dir().is_some() {
            flags.remove(MsFlags::MS_RDONLY);
        }
        let options = overlayfs_options(
            &self.lower_dirs,
            self.upper_and_work_dir(),
            c.overlayfs_mount_options.as_deref(),
        );
        mount_nofollow_verbose(
            LOG_ERR,
            Some(c.info().short_identifier),
            overlay_path,
            Some("overlay"),
            flags,
            Some(&options),
        )
    }
}

/// Describes the merge inside of the merged hierarchy, for others to see what it is, and for ourselves to recognize it.
/// Strictly speaking the layers must not change while they are mounted, but that does no harm according to the
/// documentation of the kernel.
/// What is to be mounted over the hierarchy gets the label that it has there.
fn fix_label(fd: BorrowedFd, hierarchy: &str, what: &str) -> Result {
    mac_selinux_fix_full(fd, None, Some(hierarchy), LabelFixFlags::empty(), None)
        .map_err(|e| log_error_errno!(e, "Failed to fix SELinux label for '{what}'"))
}

fn fix_directory_label(path: &str, hierarchy: &str, what: &str) -> Result {
    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let fd = open(path, flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open directory '{path}'"))?;
    fix_label(fd.as_fd(), hierarchy, what)
}

fn store_info_in_meta(
    c: &Context,
    op: &OverlayFSPaths,
    extensions: &[String],
    origin_content: &str,
    meta_path: &str,
    overlay_path: &str,
    backing: libc::dev_t,
) -> Result {
    let info = c.info();
    let dir = path_join(&[meta_path, info.dot_directory_name]);
    mkdir_p(&dir, 0o755).map_err(|e| log_error_errno!(e, "Failed to create directory '{dir}'"))?;
    fix_directory_label(&dir, &op.hierarchy, &op.hierarchy)?;
    let write = |name: &str, what: &str, contents: &str, flags: WriteStringFileFlags| {
        let f = path_join(&[&dir, name]);
        let flags = flags | WriteStringFileFlags::CREATE | WriteStringFileFlags::LABEL;
        // Which of the files it is makes no difference to upstream, except for this one.
        let label_name = if name == "work_dir" {
            name
        } else {
            info.short_identifier_plural
        };
        let label_path = path_join(&[&op.hierarchy, info.dot_directory_name, label_name]);
        write_string_file_full_label(AT_FDCWD, &f, contents, flags, None, Some(&label_path), None)
            .map_err(|e| log_error_errno!(e, "Failed to write {what}'{f}'"))
    };
    let verbatim = WriteStringFileFlags::AVOID_NEWLINE;

    let list: String = extensions.iter().map(|e| format!("{e}\n")).collect();
    write(
        info.short_identifier_plural,
        "extension meta file ",
        &list,
        verbatim,
    )?;
    // A refresh compares this to find out whether there is anything to do.
    write("origin", "origin meta file ", origin_content, verbatim)?;

    let st = stat(overlay_path)
        .map_err(|e| log_error_errno!(e, "Failed to stat mount '{overlay_path}'"))?;
    write(
        "dev",
        "",
        &format_devnum(st.st_dev),
        WriteStringFileFlags::empty(),
    )?;

    // What is ephemeral is gone with this process.
    if let Some(work_dir) = op.work_dir.as_deref().filter(|_| !c.mutable.is_ephemeral()) {
        let root = empty_to_root(c.root.as_deref());
        let work_dir_in_root = path_startswith(work_dir, root).ok_or_else(|| {
            log_error_synthetic!(
                Errno::EINVAL,
                "Workdir '{work_dir}' must not be outside root '{root}'"
            )
        })?;
        // Escaped, so that it is a single line whatever is in the name.
        write(
            "work_dir",
            "",
            &cescape(work_dir_in_root),
            WriteStringFileFlags::empty(),
        )?;
    }
    if backing != 0 {
        write(
            "backing",
            "",
            &format_devnum(backing),
            WriteStringFileFlags::empty(),
        )?;
    }

    // The time of the merge
    let now = TimeSpec::UTIME_NOW;
    utimensat(
        AT_FDCWD,
        meta_path,
        &now,
        &now,
        UtimensatFlags::NoFollowSymlink,
    )
    .map_err(|e| log_error_errno!(e, "Failed to fix mtime of '{meta_path}'"))
}

fn make_mounts_read_only(image_class: ImageClass, overlay_path: &str, mutable: bool) -> Result {
    let read_only = MsFlags::MS_RDONLY;
    if mutable {
        // Without the metadata we would not recognize the hierarchy as ours, so nobody shall change it by accident.
        let f = path_join(&[
            overlay_path,
            image_class_info(image_class).dot_directory_name,
        ]);
        mount_nofollow_verbose(LOG_ERR, Some(&f), &f, None, MsFlags::MS_BIND, None)?;
        bind_remount_one(&f, read_only, read_only)
            .map_err(|e| log_error_errno!(e, "Failed to remount '{f}' as read-only"))
    } else {
        // The file system is read-only as well, but both is better.
        bind_remount_recursive::<&str>(overlay_path, read_only, read_only, &[]).map_err(|e| {
            log_error_errno!(e, "Failed to make bind mount '{overlay_path}' read-only")
        })
    }
}

/// Creates the merged hierarchy, not at its place yet.
fn merge_hierarchy(
    c: &Context,
    hierarchy: &str,
    extensions: &[String],
    paths: &[String],
    origin_content: &str,
    overlay_path: &str,
    workspace: &str,
) -> Result {
    let _ = mac_selinux_init();
    let used_paths = determine_used_extensions(hierarchy, paths)?;
    if used_paths.is_empty() && c.mutable == MutableMode::No {
        return Ok(());
    }
    let meta_path = path_join(&[workspace, "meta", hierarchy]);
    let workspace_path = path_join(&[workspace, "mh_workspace", hierarchy]);

    let mut op = overlayfs_paths_new(c, hierarchy, &workspace_path)?;
    let backing = op.determine_lower_dirs(c, used_paths, &meta_path)?;
    op.determine_upper_dir(c)?;
    op.mount(c, overlay_path, &meta_path)?;
    store_info_in_meta(
        c,
        &op,
        extensions,
        origin_content,
        &meta_path,
        overlay_path,
        backing,
    )?;
    make_mounts_read_only(
        c.image_class,
        overlay_path,
        op.upper_and_work_dir().is_some(),
    )
}

fn pick_image_policy<'a>(c: &'a Context, img: &Image) -> &'a ImagePolicy {
    static SYSEXT_STRICT: ImagePolicy = IMAGE_POLICY_SYSEXT_STRICT;
    static CONFEXT_STRICT: ImagePolicy = IMAGE_POLICY_CONFEXT_STRICT;
    static DENY: ImagePolicy = IMAGE_POLICY_DENY;

    if let Some(p) = &c.image_policy {
        return p;
    }
    // systemd-stub put these there, from an ESP that is not to be trusted. About other directories we assume that somebody
    // has decided how much they are.
    if in_initrd() && c.root.is_none() {
        let below = |d: &str| path_startswith(&img.path, d).is_some();
        if below("/.extra/sysext/") || below("/.extra/global_sysext/") {
            return &SYSEXT_STRICT;
        }
        if below("/.extra/confext/") || below("/.extra/global_confext/") {
            return &CONFEXT_STRICT;
        }
        if below("/.extra/") {
            return &DENY;
        }
    }
    &image_class_info(img.class.unwrap_or(c.image_class)).default_image_policy
}

/// Returns whether there was anything to unmerge.
fn unmerge_hierarchy(c: &Context, p: &str, submounts_path: &str) -> Result<bool> {
    let dot_dir = path_join(&[p, c.info().dot_directory_name]);
    let work_dir_info_file = path_join(&[&dot_dir, "work_dir"]);
    let mut unmerged = false;

    while is_our_mount_point(c.image_class, p)? {
        let escaped = none_if_missing(read_one_line_file(&work_dir_info_file))
            .map_err(|e| log_error_errno!(e, "Failed to read '{work_dir_info_file}'"))?;
        let work_dir = match escaped {
            None => None,
            Some(escaped) => {
                let in_root = cunescape(&escaped, UnescapeFlags::empty())
                    .map_err(|e| log_error_errno!(e, "Failed to unescape work directory path"))?;
                if path_is_absolute(&in_root) || !path_is_normalized(&in_root) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Invalid work directory path '{in_root}'."
                    ));
                }
                Some(path_join(&[empty_to_root(c.root.as_deref()), &in_root]))
            }
        };

        let flags = MntFlags::MNT_DETACH | MntFlags::UMOUNT_NOFOLLOW;
        match umount_verbose(LOG_DEBUG, &dot_dir, flags) {
            // Not a mount point, which it only is in mutable hierarchies.
            Ok(()) | Err(Errno::EINVAL) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to unmount '{dot_dir}'")),
        }
        // Everything else that is mounted in there comes back later.
        move_submounts(p, submounts_path)?;
        umount_verbose(LOG_ERR, p, flags)?;

        if let Some(work_dir) = work_dir {
            let flags = RemoveFlags::ROOT | RemoveFlags::MISSING_OK | RemoveFlags::PHYSICAL;
            rm_rf(&work_dir, flags)
                .map_err(|e| log_error_errno!(e, "Failed to remove '{work_dir}'"))?;
        }
        log_info!("Unmerged '{p}'.");
        unmerged = true;
    }
    Ok(unmerged)
}

/// So that what is mounted below /run is not seen by anybody else.
fn make_run_slave() -> Result {
    let flags = MsFlags::MS_SLAVE | MsFlags::MS_REC;
    mount_nofollow_verbose(LOG_ERR, None, "/run", None, flags, None)
}

fn make_workspace() -> Result {
    mkdir_p(WORKSPACE, 0o700).map_err(|e| log_error_errno!(e, "Failed to create '{WORKSPACE}'"))
}

fn unmerge_subprocess(c: &Context) -> Result {
    make_run_slave()?;
    make_workspace()?;

    let mut ret = Ok(());
    for h in &c.hierarchies {
        let submounts_path = path_join(&[WORKSPACE, "submounts", h]);
        let resolved = match chase(h, c.root.as_deref(), ChaseFlags::PREFIX_ROOT) {
            Ok(r) => r.path,
            Err(Errno::ENOENT) => {
                log_debug_errno_field!(
                    Errno::ENOENT,
                    "Hierarchy '{}{h}' does not exist, ignoring.",
                    c.root_prefix()
                );
                continue;
            }
            Err(e) => {
                ret = ret.and(Err(log_error_errno!(
                    e,
                    "Failed to resolve path to hierarchy '{}{h}'",
                    c.root_prefix()
                )));
                continue;
            }
        };
        match unmerge_hierarchy(c, &resolved, &submounts_path) {
            Ok(true) => move_submounts(&submounts_path, &resolved)?,
            Ok(false) => {}
            Err(e) => ret = ret.and(Err(e)),
        }
    }
    ret
}

fn exit_now(status: i32) -> ! {
    // SAFETY: always sound, and the buffers of standard output belong to the parent.
    unsafe { libc::_exit(status) }
}

pub fn unmerge(c: &Context) -> Result {
    let actions = get_extension_release_metadata(c)?;

    let flags =
        ForkFlags::WAIT | ForkFlags::DEATHSIG_SIGTERM | ForkFlags::LOG | ForkFlags::NEW_MOUNTNS;
    if let ForkResult::Child(_) = pidref_safe_fork("(sd-unmerge)", flags)? {
        // What is mounted in the workspace goes away with the namespace.
        exit_now(unmerge_subprocess(c).is_err() as i32);
    }
    run_unit_actions(&actions)
}

/// Mounts a disk image, and returns its root hash if it has one. `None` if it is not an extension.
fn mount_disk_image(c: &Context, img: &Image, p: &str) -> Result<Option<Vec<u8>>> {
    use DissectImageFlags as F;
    let mut flags = F::READ_ONLY
        | F::GENERIC_ROOT
        | F::REQUIRE_ROOT
        | F::MOUNT_ROOT_ONLY
        | F::USR_NO_ROOT
        | F::ADD_PARTITION_DEVICES
        | F::PIN_PARTITION_DEVICES
        | F::ALLOW_USERSPACE_VERITY;

    let mut verity = VeritySettings::default();
    verity_settings_load(&mut verity, &img.path, None, None)
        .map_err(|e| log_error_errno!(e, "Failed to read verity artifacts for {}", img.path))?;
    let mut loop_flags = LO_FLAGS_PARTSCAN;
    if verity.data_path.is_some() {
        flags |= F::NO_PARTITION_TABLE;
        loop_flags = 0;
    }
    if !c.force {
        flags |= F::VALIDATE_OS_EXT;
    }

    let d = loop_device_make_by_path(
        &img.path,
        Some(OFlag::O_RDONLY),
        u32::MAX,
        loop_flags,
        libc::LOCK_SH,
    )
    .map_err(|e| log_error_errno!(e, "Failed to set up loopback device for {}", img.path))?;

    let policy = Some(pick_image_policy(c, img));
    let mut m = dissect_loop_device_and_warn(&d, Some(&verity), None, policy, None, flags)?;
    // The name of the file has a version or a suffix, which is not what the release file is named after.
    m.image_name = Some(img.name.clone());
    dissected_image_load_verity_sig_partition(&mut m, d.fd(), &mut verity)?;
    dissected_image_guess_verity_roothash(&mut m, &mut verity)?;
    dissected_image_decrypt(
        &mut m,
        c.root.as_deref(),
        None,
        Some(&verity),
        policy,
        flags,
    )?;
    match dissected_image_mount_and_warn(&mut m, Some(p), UID_INVALID, UID_INVALID, None, flags) {
        Err(Errno::ENOMEDIUM) if !c.force => return Ok(None),
        Ok(()) | Err(Errno::ENOMEDIUM) => {}
        Err(e) => return Err(e),
    }
    dissected_image_relinquish(&mut m)
        .map_err(|e| log_error_errno!(e, "Failed to relinquish DM and loopback block devices"))?;
    Ok(Some(verity.root_hash))
}

/// The path as it is seen from inside of the root directory, or as it is if it is elsewhere.
fn path_without_root<'a>(path: &'a str, root_resolved: Option<&str>) -> &'a str {
    root_resolved
        .and_then(|root| path_startswith(path, root))
        .filter(|p| !p.is_empty())
        .map_or(path, |p| {
            // With the slash in front of it, which is part of the original.
            &path[path.len() - p.len() - 1..]
        })
}

/// What identifies the contents of an image, to find out later whether it is still the same one. We do not look at the
/// contents themselves. If there is a root hash that is all it takes, and as nothing else is mentioned then an image
/// on another file system does not count as changed.
fn image_origin(img: &Image, path: &str, root_hash: &[u8]) -> Value {
    let b = Builder::new().string("path", path);
    if !root_hash.is_empty() {
        return b.hex("verityHash", root_hash).build();
    }
    let b = b.unsigned("onMountId", img.on_mount_id);
    match &img.fh {
        Some(fh) => b.pair(
            "fileHandle",
            Builder::new()
                .integer("type", fh.handle_type)
                .hex("handle", &fh.bytes),
        ),
        None => b.unsigned("inode", img.inode),
    }
    .unsigned("crtime", img.crtime)
    .unsigned("mtime", img.mtime)
    .build()
}

/// The images that are extensions for this host, mounted in the workspace.
#[derive(Default)]
struct Found {
    extensions: Vec<String>,
    /// The names of their files, which have the version, for messages
    extensions_v: Vec<String>,
    n_ignored: u32,
    origin_entries: Builder,
}

fn mount_images(c: &Context, images: &Images, root_resolved: Option<&str>) -> Result<Found> {
    let info = c.info();
    let root = c.root.as_deref();
    let [id, id_like, version_id, api_level] =
        parse_os_release(root, ["ID", "ID_LIKE", "VERSION_ID", info.level_env]).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to acquire 'os-release' data of OS tree '{}'",
                empty_to_root(root)
            )
        })?;
    let id = id.filter(|id| !id.is_empty()).ok_or_else(|| {
        log_error_synthetic!(
            Errno::EINVAL,
            "'ID' field not found or empty in 'os-release' data of OS tree '{}'.",
            empty_to_root(root)
        )
    })?;

    let mut found = Found::default();
    for img in images.values() {
        let p = path_join(&[WORKSPACE, info.short_identifier_plural, &img.name]);
        mkdir_p(&p, 0o700).map_err(|e| log_error_errno!(e, "Failed to create {p}"))?;

        let mut root_hash = Vec::new();
        match img.image_type {
            ImageType::Directory | ImageType::Subvolume => {
                // WARNING: upstream looks at the mount point here, before anything is mounted.
                if !c.force && extension_has_forbidden_content(&p)? {
                    found.n_ignored += 1;
                    continue;
                }
                let bind = MsFlags::MS_BIND;
                mount_nofollow_verbose(LOG_ERR, Some(&img.path), &p, None, bind, None)?;
                let read_only = MsFlags::MS_RDONLY;
                bind_remount_recursive::<&str>(&p, read_only, read_only, &[]).map_err(|e| {
                    log_error_errno!(e, "Failed to make bind mount '{p}' read-only")
                })?;
            }
            ImageType::Raw | ImageType::Block => match mount_disk_image(c, img, &p)? {
                Some(h) => root_hash = h,
                None => {
                    found.n_ignored += 1;
                    continue;
                }
            },
            ImageType::Mstack => {
                return Err(log_error_errno!(
                    Errno::EOPNOTSUPP,
                    "Failed to mount '{}'",
                    img.path
                ));
            }
        }

        if c.force {
            log_debug!("Force mode enabled, skipping version validation.");
        } else {
            let is_initrd = none_if_missing(chase_and_access(
                "/etc/initrd-release",
                root,
                ChaseFlags::PREFIX_ROOT,
                libc::F_OK,
            ))
            .map_err(|e| log_error_errno!(e, "Failed to check for /etc/initrd-release"))?
            .is_some();
            if !extension_release_validate(
                &img.name,
                &id,
                id_like.as_deref(),
                version_id.as_deref(),
                api_level.as_deref(),
                Some(if is_initrd { "initrd" } else { "system" }),
                image_extension_release(img, c.image_class),
                c.image_class,
            )? {
                found.n_ignored += 1;
                continue;
            }
        }

        found.extensions.push(img.name.clone());
        found.extensions_v.push(
            path_extract_filename(&img.path).map_err(|e| {
                log_error_errno!(e, "Failed to extract filename from '{}'", img.path)
            })?,
        );
        let path = path_without_root(&img.path, root_resolved);
        found.origin_entries = found
            .origin_entries
            .pair(&img.name, image_origin(img, path, &root_hash));
    }
    // By version
    found.extensions.sort_by(|a, b| strverscmp_improved(a, b));
    found.extensions_v.sort_by(|a, b| strverscmp_improved(a, b));
    Ok(found)
}

/// What the result is made of, and what the present one, if there is one, was made of.
fn determine_origin(
    c: &Context,
    entries: Option<Builder>,
    root_resolved: Option<&str>,
) -> Result<(String, bool)> {
    let mut old_content = None;
    let mut mutable_dirs = Builder::new();
    let mut have_mutable_dirs = false;
    for h in &c.hierarchies {
        let op = overlayfs_paths_new(c, h, WORKSPACE)?;
        if let Some(d) = &op.resolved_mutable_directory {
            mutable_dirs = mutable_dirs.string(h, path_without_root(d, root_resolved));
            have_mutable_dirs = true;
        }

        let resolved = resolve_nonexistent(c, h)?;
        if !is_our_mount_point(c.image_class, &resolved)? || old_content.is_some() {
            continue;
        }
        let f = path_join(&[&resolved, c.info().dot_directory_name, "origin"]);
        match read_full_file_string(&f) {
            Ok(s) => old_content = Some(s),
            Err(e) => {
                log_debug_errno!(e, "Failed to open '{f}', continuing search");
            }
        }
    }

    let mode = Builder::new().string("mode", c.mutable.as_str());
    let options = c.overlayfs_mount_options.as_deref().unwrap_or_default();
    let mut origin = Builder::new()
        .pair(
            "mutable",
            mode.pair_condition(have_mutable_dirs, "mutableDirs", mutable_dirs),
        )
        .pair_condition(!options.is_empty(), "mountOptions", options);
    if let Some(entries) = entries {
        origin = origin.pair("extensions", entries);
    }
    let origin = origin.build();
    let content = json::format(&origin, FormatFlags::PRETTY | FormatFlags::NEWLINE)
        .map_err(|e| log_error_errno!(e, "Failed to format extension origin as JSON"))?;
    log_debug!("New extension origin entry (unordered):\n{content}\n");

    let Some(old_content) = old_content else {
        return Ok((content, true));
    };
    log_debug!("Old extension origin entry (unordered):\n{old_content}\n");
    let old = json::parse(&old_content, ParseFlags::empty()).map_err(|e| {
        log_error_errno!(e.errno, "Failed to parse existing extension origin content")
    })?;
    if !json::equal(&origin, &old) {
        log_debug!("Found changes based on origin entry, continuing with the refresh.");
        return Ok((content, true));
    }
    if c.always_refresh {
        log_debug!(
            "No change found based on origin entry but continuing as requested by --always-refresh=yes."
        );
        return Ok((content, true));
    }
    log_info!(
        "Skipping extension refresh because no change was found, use --always-refresh=yes to always do a refresh."
    );
    Ok((content, false))
}

fn resolve_nonexistent(c: &Context, h: &str) -> Result<String> {
    let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::NONEXISTENT;
    chase(h, c.root.as_deref(), flags)
        .map(|p| p.path)
        .map_err(|e| log_error_errno!(e, "Failed to resolve hierarchy '{}{h}'", c.root_prefix()))
}

fn merge_subprocess(c: &Context, images: &Images) -> Result<Merged> {
    let root_resolved = match c.root.as_deref().filter(|r| !r.is_empty()) {
        Some(root) => Some(
            chase(root, None, ChaseFlags::MUST_BE_DIRECTORY)
                .map_err(|e| log_error_errno!(e, "Failed to resolve --root='{root}'"))?
                .path,
        ),
        None => None,
    };
    let root_resolved = root_resolved.as_deref();

    make_run_slave().map_err(|e| log_error_errno!(e, "Failed to remount /run/ MS_SLAVE"))?;
    make_workspace()?;
    // A file system that only we see, so that there is nothing to clean up afterwards.
    mount_nofollow_verbose(
        LOG_ERR,
        Some(c.info().short_identifier),
        WORKSPACE,
        Some("tmpfs"),
        MsFlags::empty(),
        Some("mode=0700"),
    )?;

    let found = mount_images(c, images, root_resolved)?;
    if found.extensions.is_empty() && c.mutable == MutableMode::No {
        if found.n_ignored > 0 {
            log_info!(
                "No suitable extensions found ({} ignored due to incompatible image(s)).",
                found.n_ignored
            );
        } else {
            log_info!("No extensions found.");
        }
        return Ok(Merged::NothingFound);
    }

    let entries = (!found.extensions.is_empty()).then_some(found.origin_entries);
    let (origin_content, changed) = determine_origin(c, entries, root_resolved)?;
    if !changed {
        return Ok(Merged::SkipRefresh);
    }

    if found.extensions.is_empty() {
        log_info!("No extensions found, proceeding in mutable mode.");
    } else {
        log_info!("Using extensions '{}'.", found.extensions_v.join("', '"));
    }
    // The latest one goes on top.
    let paths: Vec<String> = found
        .extensions
        .iter()
        .rev()
        .map(|name| path_join(&[WORKSPACE, c.info().short_identifier_plural, name]))
        .collect();

    // The new hierarchies are built on top of the original ones, so the old ones have to go first.
    let submounts_path = |h: &str| path_join(&[WORKSPACE, "submounts", h]);
    for h in &c.hierarchies {
        let resolved = resolve_nonexistent(c, h)?;
        if !unmerge_hierarchy(c, &resolved, &submounts_path(h))? {
            move_submounts(&resolved, &submounts_path(h))?;
        }
    }
    let overlay_path = |h: &str| path_join(&[WORKSPACE, "overlay", h]);
    for h in &c.hierarchies {
        merge_hierarchy(
            c,
            h,
            &found.extensions,
            &paths,
            &origin_content,
            &overlay_path(h),
            WORKSPACE,
        )?;
        move_submounts(&submounts_path(h), &overlay_path(h))?;
    }

    // Everything is ready. From here on the host sees it.
    for h in &c.hierarchies {
        let p = overlay_path(h);
        match access_nofollow(&p, libc::F_OK) {
            Ok(()) => {}
            // None of the extensions has anything for this one.
            Err(Errno::ENOENT) => continue,
            Err(e) => return Err(log_error_errno!(e, "Failed to check if '{p}' exists")),
        }
        let resolved = resolve_nonexistent(c, h)?;
        mkdir_p(&resolved, 0o755).map_err(|e| {
            log_error_errno!(e, "Failed to create hierarchy mount point '{resolved}'")
        })?;
        let flags = MsFlags::MS_BIND | MsFlags::MS_REC;
        mount_nofollow_verbose(LOG_ERR, Some(&p), &resolved, None, flags, None)?;
        log_info!("Merged extensions into '{resolved}'.");
    }
    Ok(Merged::Mounted)
}

/// Returns false if there is no extension, and nothing was done.
pub fn merge(c: &Context, images: &Images) -> Result<bool> {
    let flags = ForkFlags::DEATHSIG_SIGTERM | ForkFlags::LOG | ForkFlags::NEW_MOUNTNS;
    let pidref = match pidref_safe_fork("(sd-merge)", flags)
        .map_err(|e| log_error_errno!(e, "Failed to fork off child"))?
    {
        ForkResult::Child(_) => exit_now(match merge_subprocess(c, images) {
            Ok(Merged::Mounted) => libc::EXIT_SUCCESS,
            Ok(Merged::NothingFound) => MERGE_EXIT_NOTHING_FOUND,
            Ok(Merged::SkipRefresh) => MERGE_EXIT_SKIP_REFRESH,
            Err(_) => libc::EXIT_FAILURE,
        }),
        ForkResult::Parent(p) => p,
    };
    match pidref_wait_for_terminate_and_check(Some("(sd-merge)"), &pidref, WaitFlags::LOG_ABNORMAL)?
    {
        libc::EXIT_SUCCESS => {}
        MERGE_EXIT_NOTHING_FOUND => return Ok(false),
        MERGE_EXIT_SKIP_REFRESH => return Ok(true),
        _ => {
            log_error!("Failed to merge hierarchies");
            return Err(Errno::EPROTO);
        }
    }
    run_unit_actions(&get_extension_release_metadata(c)?)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_for_hierarchies() {
        for (h, name) in [
            ("/usr", "usr"),
            ("/usr/", "usr"),
            ("//foo/bar/baz/", "foo.bar.baz"),
            ("/foo/bar.baz", "foo.bar.baz"),
        ] {
            assert_eq!(hierarchy_as_single_path_component(h), name);
        }
    }

    #[test]
    fn layers_are_escaped_in_mount_options() {
        let layers = ["/a".to_owned(), "/b:c,d\\e".to_owned()];
        let lower = "lowerdir=/a:/b\\:c\\,d\\\\e";
        assert_eq!(overlayfs_options(&layers, None, None), lower);
        assert_eq!(
            overlayfs_options(&layers, None, Some("x=y")),
            format!("{lower},x=y")
        );
        let dirs = Some(("/up,", "/work"));
        assert_eq!(
            overlayfs_options(&layers, dirs, None),
            format!("{lower},upperdir=/up\\,,workdir=/work,{MUTABLE_EXTENSIONS_MOUNT_OPTIONS}")
        );
        // An empty string turns the defaults off.
        assert_eq!(
            overlayfs_options(&layers, dirs, Some("")),
            format!("{lower},upperdir=/up\\,,workdir=/work")
        );
    }

    #[test]
    fn paths_are_relative_to_the_root() {
        assert_eq!(path_without_root("/r/a/b", Some("/r")), "/a/b");
        assert_eq!(path_without_root("/r/a/b", Some("/r/")), "/a/b");
        assert_eq!(path_without_root("/x/a", Some("/r")), "/x/a");
        assert_eq!(path_without_root("/r", Some("/r")), "/r");
        assert_eq!(path_without_root("/x/a", None), "/x/a");
    }

    #[test]
    fn units_have_to_be_startable() {
        let mut units = IndexSet::new();
        split_unit_string(
            Some("a.service b@.service b@c.service nonsense a.service"),
            "X",
            "ext",
            &mut units,
        );
        assert_eq!(
            units.into_iter().collect::<Vec<_>>(),
            ["a.service", "b@c.service"]
        );
    }
}
