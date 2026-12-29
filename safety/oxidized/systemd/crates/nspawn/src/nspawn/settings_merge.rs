//! What to run: the paths and names, and settings from .nspawn files and OCI bundles.

use std::mem::take;

use sd_basic::capability_util::CAP_NET_ADMIN;
use sd_basic::hostname_setup::gethostname_malloc;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_cleanup, hostname_is_valid};
use sd_basic::os_util::ImageClass;
use sd_basic::path_util::{file_in_same_dir, path_equal, path_extract_filename, path_join};
use sd_basic::process_util::PERSONALITY_INVALID;
use sd_basic::random_util::random_u64;
use sd_basic::rlimit_util::rlimit_to_string;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_path::{SdPath, sd_path_lookup};
use sd_basic::user_util::{gid_is_valid, uid_is_valid};
use sd_basic::vpick::{
    PICK_FILTER_IMAGE_DIR, PICK_FILTER_IMAGE_MSTACK, PICK_FILTER_IMAGE_RAW, PickFilter, PickFlags,
    path_pick_update_warn,
};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_warning,
    log_warning_errno,
};
use sd_machine_shared::discover_image::{ImageType, image_find, image_is_read_only};
use sd_shared::log_error_synthetic;

use super::options::Args;
use crate::nspawn_mount::custom_mount_free_all;
use crate::nspawn_oci::oci_load;
use crate::nspawn_settings::{
    Settings, SettingsMask, settings_load, settings_network_configured, settings_network_veth,
    settings_open, settings_private_network,
};

fn pick(
    path: &mut Option<String>,
    filter: PickFilter,
    flags: PickFlags,
    architecture: &mut Option<sd_basic::architecture::Architecture>,
) -> Result {
    let Some(path) = path else { return Ok(()) };
    let filter = PickFilter {
        architecture: *architecture,
        ..filter
    };
    *architecture =
        path_pick_update_warn(path, &[filter], flags)?.and_then(|result| result.architecture);
    Ok(())
}

/// Resolves versioned directories.
pub fn pick_paths(args: &mut Args) -> Result {
    let flags = PickFlags::ARCHITECTURE | PickFlags::TRIES;
    let a = &mut args.architecture;
    // A missing directory may be created from the template.
    match pick(&mut args.directory, PICK_FILTER_IMAGE_DIR, flags, a) {
        Ok(()) | Err(Errno::ENOENT) => {}
        Err(e) => return Err(e),
    }
    pick(&mut args.image, PICK_FILTER_IMAGE_RAW, flags, a)?;
    pick(&mut args.mstack, PICK_FILTER_IMAGE_MSTACK, flags, a)?;
    pick(
        &mut args.template,
        PICK_FILTER_IMAGE_DIR,
        PickFlags::ARCHITECTURE,
        a,
    )?;
    Ok(())
}

pub fn determine_names(args: &mut Args) -> Result {
    if args.template.is_some()
        && args.directory.is_none()
        && let Some(machine) = &args.machine
    {
        // Not to be searched for, but to be created.
        args.directory = Some(path_join(&["/var/lib/machines", machine]));
    }

    if args.image.is_none() && args.directory.is_none() && args.mstack.is_none() {
        if let Some(machine) = &args.machine {
            let i = image_find(Some(args.runtime_scope), ImageClass::Machine, machine, None)
                .map_err(|e| {
                    if e == Errno::ENOENT {
                        log_error_errno_field!(e, "No image for machine '{machine}'.")
                    } else {
                        log_error_errno!(e, "Failed to find image for machine '{machine}'")
                    }
                })?;
            match i.image_type {
                ImageType::Raw | ImageType::Block => args.image = Some(i.path.clone()),
                ImageType::Directory | ImageType::Subvolume => {
                    args.directory = Some(i.path.clone())
                }
                ImageType::Mstack => args.mstack = Some(i.path.clone()),
            }
            if !args.ephemeral {
                args.read_only = args.read_only || image_is_read_only(&i);
            }
        } else {
            let cwd = std::env::current_dir()
                .map_err(|e| log_error_errno!(e, "Failed to determine current directory"))?;
            args.directory = Some(cwd.to_string_lossy().into_owned());
        }
    }

    if let Some(machine) = &args.machine {
        args.settings_filename = Some(format!("{machine}.nspawn"));
        return Ok(());
    }

    let extract = |path: &str| {
        path_extract_filename(path)
            .map_err(|e| log_error_errno!(e, "Failed to extract file name from '{path}'"))
    };
    let without = |name: String, suffix| {
        name.strip_suffix(suffix)
            .map(str::to_string)
            .unwrap_or(name)
    };
    let machine = if let Some(directory) = &args.directory {
        if path_equal(directory, "/") {
            gethostname_malloc()
        } else {
            extract(directory)?
        }
    } else if let Some(image) = &args.image {
        without(extract(image)?, ".raw")
    } else {
        without(
            extract(args.mstack.as_deref().unwrap_or_default())?,
            ".mstack",
        )
    };
    let machine = hostname_cleanup(&machine);
    if !hostname_is_valid(&machine, ValidHostnameFlags::empty()) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Failed to determine machine name automatically, please use -M."
        ));
    }

    // Without the random suffix, which could not match a file with a fixed name.
    args.settings_filename = Some(format!("{machine}.nspawn"));

    // So that many of them can run at once.
    args.machine = Some(if args.ephemeral {
        format!("{machine}-{:016x}", random_u64())
    } else {
        machine
    });
    Ok(())
}

/// Moves what is set over unless `mask` says that the command line has precedence.
#[expect(
    clippy::too_many_lines,
    reason = "one step per setting, as in nspawn.c"
)]
fn merge_settings(args: &mut Args, mut s: Settings, path: &str) -> Result {
    use SettingsMask as M;

    let mask = args.settings_mask;
    let open = |m| !mask.contains(m);
    let trusted = args.settings_trusted != Some(false);
    let distrust = |what: &str| log_warning!("Ignoring {what}, file {path} is not trusted.");
    let distrust_quoted =
        |what: &str| log_warning!("Ignoring {what}, file '{path}' is not trusted.");

    if open(M::START_MODE)
        && let Some(start_mode) = s.start_mode
    {
        args.start_mode = start_mode;
        args.parameters = take(&mut s.parameters);
    }

    if open(M::EPHEMERAL)
        && let Some(ephemeral) = s.ephemeral
    {
        if trusted {
            args.ephemeral = ephemeral;
        } else {
            distrust("ephemeral setting");
        }
    }

    if open(M::DIRECTORY) && s.root.is_some() {
        if trusted {
            args.directory = s.root.take();
        } else {
            distrust("root directory setting");
        }
    }

    if open(M::PIVOT_ROOT) && s.pivot_root_new.is_some() {
        args.pivot_root_new = s.pivot_root_new.take();
        args.pivot_root_old = s.pivot_root_old.take();
    }

    if open(M::WORKING_DIRECTORY) && s.working_directory.is_some() {
        args.chdir = s.working_directory.take();
    }

    if open(M::ENVIRONMENT) && !s.environment.is_empty() {
        args.setenv = take(&mut s.environment);
    }

    if open(M::USER) {
        if s.user.is_some() {
            args.user = s.user.take();
        }
        if uid_is_valid(s.uid) {
            args.uid = s.uid;
        }
        if gid_is_valid(s.gid) {
            args.gid = s.gid;
        }
        if !s.supplementary_gids.is_empty() {
            args.supplementary_gids = take(&mut s.supplementary_gids);
        }
    }

    if open(M::CAPABILITY) {
        let mut plus = s.capability;
        let mut network_minus = 0;
        if open(M::NETWORK) && settings_network_configured(&s) {
            if settings_private_network(&s) {
                plus |= 1 << CAP_NET_ADMIN;
            } else {
                network_minus |= 1 << CAP_NET_ADMIN;
            }
        }

        if !trusted && plus != 0 {
            if s.capability != 0 {
                distrust("Capability= setting");
            }
        } else {
            args.caps_retain &= !network_minus;
            args.caps_retain |= plus;
        }
        args.caps_retain &= !s.drop_capability;

        if s.full_capabilities.is_set() {
            if trusted {
                args.full_capabilities = s.full_capabilities;
            } else {
                distrust("capability settings");
            }
        }

        if !trusted && s.ambient_capability != 0 {
            distrust("AmbientCapability= setting");
        } else {
            args.caps_ambient |= s.ambient_capability;
        }
    }

    if open(M::KILL_SIGNAL) && s.kill_signal > 0 {
        args.kill_signal = s.kill_signal;
    }

    if open(M::PERSONALITY) && s.personality != PERSONALITY_INVALID {
        args.personality = s.personality;
    }

    if open(M::MACHINE_ID) && !s.machine_id.is_null() {
        if trusted {
            args.uuid = s.machine_id;
        } else {
            distrust("MachineID= setting");
        }
    }

    if open(M::READ_ONLY)
        && let Some(read_only) = s.read_only
    {
        args.read_only = read_only;
    }

    if open(M::VOLATILE_MODE)
        && let Some(volatile_mode) = s.volatile_mode
    {
        args.volatile_mode = volatile_mode;
    }

    if open(M::CUSTOM_MOUNTS) && !s.custom_mounts.is_empty() {
        if trusted {
            custom_mount_free_all(std::mem::replace(
                &mut args.custom_mounts,
                take(&mut s.custom_mounts),
            ));
        } else {
            distrust("TemporaryFileSystem=, Bind= and BindReadOnly= settings");
        }
    }

    if open(M::NETWORK) && settings_network_configured(&s) {
        if trusted {
            args.network_veth = settings_network_veth(&s);
            args.private_network = settings_private_network(&s);
            args.network_interfaces = take(&mut s.network_interfaces);
            args.network_macvlan = take(&mut s.network_macvlan);
            args.network_ipvlan = take(&mut s.network_ipvlan);
            args.network_veth_extra = take(&mut s.network_veth_extra);
            args.network_bridge = s.network_bridge.take();
            args.network_zone = s.network_zone.take();
            args.network_namespace_path = s.network_namespace_path.take();
        } else {
            distrust("network settings");
        }
    }

    if open(M::EXPOSE_PORTS) && !s.expose_ports.is_empty() {
        if trusted {
            args.expose_ports = take(&mut s.expose_ports);
        } else {
            distrust("Port= setting");
        }
    }

    if open(M::USERNS)
        && let Some(userns_mode) = s.userns_mode
    {
        if trusted {
            args.userns_mode = userns_mode;
            args.uid_shift = s.uid_shift;
            args.uid_range = s.uid_range;
            args.userns_ownership = s.userns_ownership;
            args.delegate_container_ranges = s.delegate_container_ranges;
        } else {
            distrust("PrivateUsers= and PrivateUsersChown= settings");
        }
    }

    if open(M::BIND_USER) && !s.bind_user.is_empty() {
        if trusted {
            args.bind_user = take(&mut s.bind_user);
        } else {
            distrust("bind user setting");
        }
    }

    if open(M::BIND_USER_SHELL) && s.bind_user_shell_set {
        if trusted {
            args.bind_user_shell = s.bind_user_shell.take();
            args.bind_user_shell_copy = s.bind_user_shell_copy;
        } else {
            distrust("bind user shell setting");
        }
    }

    if open(M::NOTIFY_READY)
        && let Some(notify_ready) = s.notify_ready
    {
        args.notify_ready = notify_ready;
    }

    if open(M::SYSCALL_FILTER) {
        if !trusted && !s.syscall_allow_list.is_empty() {
            distrust("SystemCallFilter= settings");
        } else if !s.syscall_allow_list.is_empty() || !s.syscall_deny_list.is_empty() {
            args.syscall_allow_list = take(&mut s.syscall_allow_list);
            args.syscall_deny_list = take(&mut s.syscall_deny_list);
        }

        if s.seccomp.is_some() {
            if trusted {
                args.seccomp = s.seccomp.take();
            } else {
                distrust("SECCOMP filter");
            }
        }
    }

    for (rl, limit) in s.rlimit.iter().enumerate() {
        if limit.is_none() || !open(M::rlimit(rl)) {
            continue;
        }
        if trusted {
            args.rlimit[rl] = *limit;
        } else {
            let name = rlimit_to_string(rl as u32).unwrap_or_default();
            distrust_quoted(&format!("Limit{name}= setting"));
        }
    }

    if open(M::HOSTNAME) && s.hostname.is_some() {
        args.hostname = s.hostname.take();
    }

    if open(M::NO_NEW_PRIVILEGES)
        && let Some(no_new_privileges) = s.no_new_privileges
    {
        args.no_new_privileges = no_new_privileges;
    }

    if open(M::OOM_SCORE_ADJUST) && s.oom_score_adjust.is_some() {
        if trusted {
            args.oom_score_adjust = s.oom_score_adjust;
        } else {
            distrust_quoted("OOMScoreAdjust= setting");
        }
    }

    if open(M::CPU_AFFINITY) && s.cpu_set.is_set() {
        if trusted {
            args.cpu_set = take(&mut s.cpu_set);
        } else {
            distrust_quoted("CPUAffinity= setting");
        }
    }

    if open(M::RESOLV_CONF)
        && let Some(resolv_conf) = s.resolv_conf
    {
        args.resolv_conf = resolv_conf;
    }

    if open(M::LINK_JOURNAL)
        && let Some(link_journal) = s.link_journal
    {
        if trusted {
            args.link_journal = link_journal;
            args.link_journal_try = s.link_journal_try;
        } else {
            distrust_quoted("journal link setting");
        }
    }

    if open(M::TIMEZONE)
        && let Some(timezone) = s.timezone
    {
        args.timezone = timezone;
    }

    if open(M::SLICE) && s.slice.is_some() {
        if trusted {
            args.slice = s.slice.take();
        } else {
            distrust_quoted("slice setting");
        }
    }

    if open(M::USE_CGNS)
        && let Some(use_cgns) = s.use_cgns
    {
        if trusted {
            args.use_cgns = use_cgns;
        } else {
            distrust_quoted("cgroup namespace setting");
        }
    }

    if open(M::CLONE_NS_FLAGS)
        && let Some(flags) = s.clone_ns_flags
    {
        if trusted {
            args.clone_ns_flags = flags;
        } else {
            distrust_quoted("namespace setting");
        }
    }

    if open(M::CONSOLE_MODE) && s.console_mode.is_some() {
        if trusted {
            args.console_mode = s.console_mode;
        } else {
            distrust_quoted("console mode setting");
        }
    }

    if open(M::SUPPRESS_SYNC)
        && let Some(suppress_sync) = s.suppress_sync
    {
        args.suppress_sync = suppress_sync;
    }

    if open(M::RESTRICT_ADDRESS_FAMILIES)
        && (s.restrict_address_families.is_some() || s.restrict_address_families_is_allowlist)
    {
        args.restrict_address_families = s.restrict_address_families.take();
        args.restrict_address_families_is_allowlist = s.restrict_address_families_is_allowlist;
    }

    // These only come from OCI bundles, there is no option for them.
    args.property_message = s.properties.take();
    args.console_width = s.console_width;
    args.console_height = s.console_height;
    args.extra_nodes = take(&mut s.extra_nodes);

    Ok(())
}

pub fn load_settings(args: &mut Args) -> Result {
    // If the command line sets everything there is no need to look for the file.
    if args.oci_bundle.is_some() || args.settings_mask.contains(SettingsMask::all()) {
        return Ok(());
    }
    let filename = args.settings_filename.clone().unwrap_or_default();
    let open = |p: &str| match settings_open(p) {
        Ok(f) => {
            log_debug!("Found settings file: {p}");
            Ok(Some(f))
        }
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(log_error_errno!(e, "Failed to open {p}")),
    };

    // First the directories of the administrator, which are trusted by default.
    let lookup_dirs = if args.runtime_scope == RuntimeScope::System {
        [SdPath::SystemConfiguration, SdPath::SystemRuntime]
    } else {
        [SdPath::UserConfiguration, SdPath::UserRuntime]
    };
    let mut found = None;
    for q in lookup_dirs {
        let cd = match sd_path_lookup(q, Some("systemd/nspawn")) {
            Ok(cd) => cd,
            Err(e) => {
                log_warning_errno!(e, "Failed to determine settings directory, ignoring");
                continue;
            }
        };
        let j = path_join(&[&cd, &filename]);
        if let Some(f) = open(&j)? {
            args.settings_trusted.get_or_insert(true);
            found = Some((f, j));
            break;
        }
    }

    // Then next to the image, where it is not trusted by default.
    if found.is_none() {
        let p = if let Some(image) = &args.image {
            Some(file_in_same_dir(image, &filename).map_err(|e| {
                log_error_errno!(e, "Failed to generate settings path from image path")
            })?)
        } else if let Some(directory) = &args.directory {
            match file_in_same_dir(directory, &filename) {
                Ok(p) => Some(p),
                // There is nothing next to the root directory.
                Err(Errno::EADDRNOTAVAIL) => None,
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to generate settings path from directory path"
                    ));
                }
            }
        } else if let Some(mstack) = &args.mstack {
            Some(file_in_same_dir(mstack, &filename).map_err(|e| {
                log_error_errno!(e, "Failed to generate settings path from mstack path")
            })?)
        } else {
            None
        };
        if let Some(p) = p {
            found = open(&p)?.map(|f| (f, p));
            args.settings_trusted.get_or_insert(false);
        }
    }

    let Some((f, p)) = found else { return Ok(()) };
    log_debug!(
        "Settings are trusted: {}",
        if args.settings_trusted == Some(false) {
            "no"
        } else {
            "yes"
        }
    );
    let settings = settings_load(f, &p)?;
    merge_settings(args, settings, &p)
}

pub fn load_oci_bundle(args: &mut Args) -> Result {
    let Some(oci_bundle) = args.oci_bundle.clone() else {
        return Ok(());
    };
    args.settings_trusted.get_or_insert(true);
    let settings = oci_load(None, &oci_bundle)?;
    merge_settings(args, settings, &oci_bundle)
}
