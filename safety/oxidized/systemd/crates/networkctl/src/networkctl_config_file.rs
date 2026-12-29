use libsystemd_network::network_util::network_dirs;
use libsystemd_network::sd_network::*;
use nix::unistd::{AccessFlags, access, unlink};
use sd_basic::ansi_color::on_tty;
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_dropins};
use sd_basic::edit_util::{
    DROPIN_MARKER_END, DROPIN_MARKER_START, EditFileContext, do_edit_files_and_install,
    edit_files_add,
};
use sd_basic::errno::errno_of;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::XAT_FDROOT;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::path_util::{
    filename_is_valid, path_equal_filename, path_extract_filename, path_join, path_startswith,
};
use sd_basic::sd_daemon::sd_booted;
use sd_basic::selinux_util::mac_selinux_init;
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full};
use sd_basic::stat_util::null_or_empty_path;
use sd_basic::strv::strv_split_full;
use sd_basic::virt::running_in_chroot;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_error_errno_field, log_full_errno_field, log_info, log_warning, string_table,
};
use sd_device::Device;
use sd_netlink::Netlink;
use sd_netlink::netlink_util::rtnl_resolve_interface_or_warn;
use sd_shared::pretty_print::{CatFlags, cat_files, conf_files_cat};
use sd_shared::{log_error_synthetic, log_full_synthetic};

use crate::Context;
use crate::networkctl_util::{networkd_is_running, reload_networkd, reload_udevd};

bitflags::bitflags! {
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct ReloadFlags: u32 {
        const NETWORKD = 1 << 0;
        const UDEVD = 1 << 1;
    }
}

string_table! {
    enum LinkConfigType {
        Network = "network",
        Link = "link",
        NetDev = "netdev",
    }
}

/// A configuration file and its drop-ins.
struct ConfigFiles {
    path: String,
    dropins: Vec<String>,
}

/// Where a file with this name is read from. `ERFKILL` if it is masked, unless that is allowed.
fn get_config_path_by_name(name: &str, allow_masked: bool) -> Result<String> {
    for dir in network_dirs() {
        let p = path_join(&[&dir, name]);
        match access(p.as_str(), AccessFlags::F_OK) {
            Ok(()) => {
                if !allow_masked
                    && null_or_empty_path(&p).map_err(|e| {
                        log_debug_errno!(e, "Failed to check if network config '{name}' is masked")
                    })?
                {
                    return Err(Errno::ERFKILL);
                }
                return Ok(p);
            }
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to determine whether '{p}' exists, ignoring");
            }
        }
    }
    Err(Errno::ENOENT)
}

fn get_config_files_by_name(name: &str) -> Result<ConfigFiles> {
    let path = get_config_path_by_name(name, false)?;
    let dropins = conf_files_list_dropins(
        &format!("{name}.d"),
        None,
        XAT_FDROOT,
        ConfFilesFlags::WARN,
        &network_dirs(),
    )?;
    Ok(ConfigFiles { path, dropins })
}

type LinkGetter<T> = fn(i32) -> Result<T>;

/// `get_network_files_by_link()` and `get_netdev_files_by_link()`
fn get_files_by_link(
    what: &str,
    (get_file, get_dropins): (LinkGetter<String>, LinkGetter<Vec<String>>),
    link: &str,
    ifindex: i32,
    ignore_missing: bool,
) -> Result<ConfigFiles> {
    let path = match get_file(ifindex) {
        Err(Errno::ENODATA) => {
            let level = if ignore_missing { LOG_DEBUG } else { LOG_ERR };
            return Err(log_full_synthetic!(
                level,
                Errno::ENOENT,
                "Link '{link}' has no associated {what} file."
            ));
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to get {what} file for link '{link}'"))?,
    };
    let dropins = match get_dropins(ifindex) {
        Err(Errno::ENODATA) => Vec::new(),
        r => {
            r.map_err(|e| log_error_errno!(e, "Failed to get {what} drop-ins for link '{link}'"))?
        }
    };
    Ok(ConfigFiles { path, dropins })
}

fn get_link_files_by_link(link: &str, ignore_missing: bool) -> Result<ConfigFiles> {
    let device = Device::new_from_ifname(link)
        .map_err(|e| log_error_errno!(e, "Failed to create sd-device object for link '{link}'"))?;

    let path = match device.property_value("ID_NET_LINK_FILE") {
        Err(Errno::ENOENT) => {
            let level = if ignore_missing { LOG_DEBUG } else { LOG_ERR };
            return Err(log_full_errno_field!(
                level,
                Errno::ENOENT,
                "Link '{link}' has no associated link file."
            ));
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to get link file for link '{link}'"))?,
    };
    let dropins = match device.property_value("ID_NET_LINK_FILE_DROPINS") {
        Err(Errno::ENOENT) => Vec::new(),
        r => {
            let dropins = r.map_err(|e| {
                log_error_errno!(e, "Failed to get link drop-ins for link '{link}'")
            })?;
            strv_split_full(&dropins, Some(":"), ExtractFlags::CUNESCAPE).map_err(|e| {
                log_error_errno!(e, "Failed to parse link drop-ins for link '{link}'")
            })?
        }
    };
    Ok(ConfigFiles { path, dropins })
}

fn get_config_files_by_link_config(
    ifname: &str,
    config_type: LinkConfigType,
    ignore_missing: bool,
    rtnl: &mut Option<Netlink>,
) -> Result<ConfigFiles> {
    if config_type == LinkConfigType::Link {
        return get_link_files_by_link(ifname, ignore_missing);
    }

    if !networkd_is_running() {
        return Err(log_full_synthetic!(
            if ignore_missing { LOG_DEBUG } else { LOG_ERR },
            Errno::ESRCH,
            "Cannot get network/netdev file for link if systemd-networkd is not running."
        ));
    }

    let ifindex = rtnl_resolve_interface_or_warn(rtnl, ifname)?;
    let getters: (LinkGetter<String>, LinkGetter<Vec<String>>) = match config_type {
        LinkConfigType::NetDev => (
            sd_network_link_get_netdev_file,
            sd_network_link_get_netdev_file_dropins,
        ),
        _ => (
            sd_network_link_get_network_file,
            sd_network_link_get_network_file_dropins,
        ),
    };
    get_files_by_link(
        config_type.as_str(),
        getters,
        ifname,
        ifindex,
        ignore_missing,
    )
}

/// `IFNAME[:TYPE]`, where a type of None stands for "all".
fn parse_link_config(link_config: &str) -> Result<(String, Option<LinkConfigType>)> {
    let mut p = Some(link_config);
    let ifname = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
        .and_then(|w| w.ok_or(Errno::EINVAL))
        .map_err(|e| log_error_errno!(e, "Failed to extract link name from '{link_config}'"))?;
    if !ifname_valid_full(
        &ifname,
        IfnameValidFlags::ALTERNATIVE | IfnameValidFlags::NUMERIC,
    ) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid link name: {ifname}"
        ));
    }

    let config_type = match p.unwrap_or("") {
        "" => Some(LinkConfigType::Network),
        "all" => None,
        p => Some(LinkConfigType::from_string(p).ok_or_else(|| {
            log_error_errno_field!(
                Errno::EINVAL,
                "Invalid config type '{p}' for link '{ifname}'."
            )
        })?),
    };
    Ok((ifname, config_type))
}

/// The directory for the files of the user.
fn config_dir(c: &Context) -> &'static str {
    if c.runtime {
        "/run/systemd/network"
    } else {
        "/etc/systemd/network"
    }
}

fn starts_with(path: &str, prefix: &str) -> bool {
    path_startswith(path, prefix).is_some()
}

/// Whether what is there cannot be edited, but needs a copy in the directory for the files of the user.
fn is_out_of_scope(c: &Context, path: &str) -> bool {
    starts_with(path, "/usr") || c.runtime != starts_with(path, "/run")
}

/// The arguments of `edit_files_add()`.
#[derive(Debug, PartialEq, Eq)]
struct EditFile {
    path: String,
    original_path: Option<String>,
    comment_paths: Option<Vec<String>>,
}

fn get_file_to_edit(c: &Context, config: &ConfigFiles) -> Result<EditFile> {
    let ConfigFiles { path, dropins } = config;

    // Files in /etc/ always override those with the same name in /run/.
    let overridden = |path: &str| {
        log_error_synthetic!(
            Errno::EEXIST,
            "Cannot edit runtime config file: overridden by {path}"
        )
    };
    if c.runtime && c.drop_in.is_none() && starts_with(path, "/etc") {
        return Err(overridden(path));
    }

    let mut target = path.clone();
    if is_out_of_scope(c, path) {
        let name = path_extract_filename(path)
            .map_err(|e| log_error_errno!(e, "Failed to extract filename from '{path}'"))?;
        target = path_join(&[config_dir(c), &name]);
    }

    let Some(drop_in) = &c.drop_in else {
        return Ok(EditFile {
            path: target,
            original_path: Some(path.clone()),
            comment_paths: None,
        });
    };

    let old_dropin = dropins.iter().find(|d| path_equal_filename(d, drop_in));
    if let Some(old) = old_dropin
        && c.runtime
        && starts_with(old, "/etc")
    {
        return Err(overridden(old));
    }

    let comment_paths = [std::slice::from_ref(path), dropins].concat();
    let (path, original_path) = match old_dropin {
        Some(old) if !is_out_of_scope(c, old) => (old.clone(), None),
        old => (format!("{target}.d/{drop_in}"), old.cloned()),
    };
    Ok(EditFile {
        path,
        original_path,
        comment_paths: Some(comment_paths),
    })
}

fn add_config_to_edit(c: &Context, context: &mut EditFileContext, config: &ConfigFiles) -> Result {
    let f = get_file_to_edit(c, config)?;
    edit_files_add(
        context,
        &f.path,
        f.original_path.as_deref(),
        f.comment_paths.as_deref(),
    );
    Ok(())
}

fn reload_daemons(c: &Context, flags: ReloadFlags) -> Result<i32> {
    if c.no_reload || flags.is_empty() {
        return Ok(0);
    }
    if sd_booted() == Ok(false) || running_in_chroot() == Ok(true) {
        log_debug!("System is not booted with systemd or is running in chroot, skipping reload.");
        return Ok(0);
    }

    let mut ret = Ok(());
    if flags.contains(ReloadFlags::UDEVD) {
        ret = ret.and(reload_udevd());
    }
    if flags.contains(ReloadFlags::NETWORKD) {
        if networkd_is_running() {
            ret = ret.and(reload_networkd(c, true));
        } else {
            log_debug!("systemd-networkd is not running, skipping reload.");
        }
    }
    ret.map(|()| 0)
}

/// Who reads such a file, None if nobody does.
fn reload_flags_from_name(name: &str) -> Option<ReloadFlags> {
    if name.ends_with(".network") || name.ends_with(".netdev") {
        Some(ReloadFlags::NETWORKD)
    } else if name.ends_with(".link") {
        Some(ReloadFlags::UDEVD)
    } else {
        None
    }
}

fn check_config_name(name: &str) -> Result<ReloadFlags> {
    if !filename_is_valid(name) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid config filename: {name}"
        ));
    }
    reload_flags_from_name(name).ok_or_else(|| {
        log_error_synthetic!(Errno::EINVAL, "Network config of unknown type: {name}")
    })
}

pub fn verb_edit(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let args = &args[1..];
    let mut context = EditFileContext::default();
    context.markers = Some((DROPIN_MARKER_START, DROPIN_MARKER_END));
    context.remove_parent = c.drop_in.is_some();
    context.read_from_stdin = c.stdin;

    if !on_tty() && !c.stdin {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot edit network config files interactively if not on a tty."
        ));
    }

    // Duplicating main configs makes no sense. This also mimics the behavior of systemctl.
    if c.stdin && c.drop_in.is_none() && args.len() != 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "When 'edit --stdin' without '--drop-in=', exactly one config file for editing must be specified."
        ));
    }

    mac_selinux_init()?;

    let mut rtnl = None;
    let mut reload = ReloadFlags::empty();
    for name in args {
        if let Some(link_config) = name.strip_prefix('@') {
            let (ifname, Some(config_type)) = parse_link_config(link_config)? else {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Config type 'all' cannot be used with 'edit'."
                ));
            };
            let config = get_config_files_by_link_config(&ifname, config_type, false, &mut rtnl)?;
            add_config_to_edit(c, &mut context, &config)?;
            reload |= if config_type == LinkConfigType::Link {
                ReloadFlags::UDEVD
            } else {
                ReloadFlags::NETWORKD
            };
            continue;
        }

        reload |= check_config_name(name)?;

        match get_config_files_by_name(name) {
            Ok(config) => add_config_to_edit(c, &mut context, &config)?,
            Err(Errno::ERFKILL) => {
                return Err(log_error_errno_field!(
                    Errno::ERFKILL,
                    "Network config '{name}' is masked."
                ));
            }
            Err(Errno::ENOENT) => {
                if c.drop_in.is_some() {
                    return Err(log_error_errno_field!(
                        Errno::ENOENT,
                        "Cannot find network config '{name}'."
                    ));
                }
                log_debug!("No existing network config '{name}' found, creating a new file.");
                edit_files_add(&mut context, &path_join(&[config_dir(c), name]), None, None);
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to get the path of network config '{name}'"
                ));
            }
        }
    }

    do_edit_files_and_install(&mut context)?;
    reload_daemons(c, reload)
}

fn print_files(config: &ConfigFiles, first: &mut bool) -> Result {
    if !*first {
        println!();
    }
    cat_files(
        Some(&config.path),
        &config.dropins,
        CatFlags::FORMAT_HAS_SECTIONS,
    )?;
    *first = false;
    Ok(())
}

fn cat_files_by_link_one(
    ifname: &str,
    config_type: LinkConfigType,
    rtnl: &mut Option<Netlink>,
    ignore_missing: bool,
    first: &mut bool,
) -> Result {
    match get_config_files_by_link_config(ifname, config_type, ignore_missing, rtnl) {
        Err(Errno::ENOENT | Errno::ESRCH) if ignore_missing => Ok(()),
        r => print_files(&r?, first),
    }
}

fn cat_files_by_link_config(
    link_config: &str,
    rtnl: &mut Option<Netlink>,
    first: &mut bool,
) -> Result {
    match parse_link_config(link_config)? {
        (ifname, Some(config_type)) => {
            cat_files_by_link_one(&ifname, config_type, rtnl, false, first)
        }
        (ifname, None) => LinkConfigType::ALL
            .iter()
            .try_for_each(|t| cat_files_by_link_one(&ifname, *t, rtnl, true, first)),
    }
}

pub fn verb_cat(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.pager_open();

    let args = &args[1..];
    if args.is_empty() {
        return conf_files_cat(None, "systemd/networkd.conf", CatFlags::FORMAT_HAS_SECTIONS)
            .map(|()| 0);
    }

    let mut rtnl = None;
    let mut first = true;
    let mut ret = Ok(0);
    for name in args {
        if let Some(link_config) = name.strip_prefix('@') {
            cat_files_by_link_config(link_config, &mut rtnl, &mut first)?;
            continue;
        }
        if !filename_is_valid(name) || reload_flags_from_name(name).is_none() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Invalid network config name: {name}"
            ));
        }
        match get_config_files_by_name(name) {
            Ok(config) => print_files(&config, &mut first)?,
            Err(Errno::ENOENT) => {
                let e = log_error_errno_field!(
                    Errno::ENOENT,
                    "Cannot find network config file '{name}'."
                );
                ret = ret.and(Err(e));
            }
            Err(Errno::ERFKILL) => {
                log_debug_errno_field!(
                    Errno::ERFKILL,
                    "Network config '{name}' is masked, ignoring."
                );
                ret = ret.and(Err(Errno::ERFKILL));
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to get the path of network config '{name}'"
                ));
            }
        }
    }
    ret
}

pub fn verb_mask(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    mac_selinux_init()?;

    let mut flags = ReloadFlags::empty();
    for name in &args[1..] {
        let reload = check_config_name(name)?;

        match get_config_path_by_name(name, true) {
            Err(Errno::ENOENT) => {
                log_warning!("No existing network config '{name}' found, proceeding anyway.")
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to get the path of network config '{name}'"
                ));
            }
            Ok(path) if starts_with(&path, "/usr") => {}
            Ok(path) => {
                if null_or_empty_path(&path)
                    .map_err(|e| log_error_errno!(e, "Failed to check if '{path}' is masked"))?
                {
                    log_debug!("{path} is already masked, skipping.");
                    continue;
                }
                // A file below /run/ or /etc/ cannot be masked through /run/, and one below /etc/ not at all.
                if c.runtime || starts_with(&path, "/etc") {
                    return Err(log_error_synthetic!(
                        Errno::EEXIST,
                        "Cannot mask network config {name}: {path} exists"
                    ));
                }
            }
        }

        let symlink_path = path_join(&[config_dir(c), name]);
        let _ = mkdir_parents_label(&symlink_path, 0o755);
        std::os::unix::fs::symlink("/dev/null", &symlink_path).map_err(|e| {
            log_error_errno!(
                errno_of(&e),
                "Failed to create symlink '{symlink_path}' to /dev/null"
            )
        })?;

        flags |= reload;
        log_info!("Successfully created symlink '{symlink_path}' to /dev/null.");
    }
    reload_daemons(c, flags)
}

pub fn verb_unmask(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let mut flags = ReloadFlags::empty();
    for name in &args[1..] {
        let reload = check_config_name(name)?;

        let path = match get_config_path_by_name(name, true) {
            Err(Errno::ENOENT) => {
                log_debug_errno_field!(
                    Errno::ENOENT,
                    "Network configuration '{name}' doesn't exist, skipping."
                );
                continue;
            }
            r => r.map_err(|e| {
                log_error_errno!(e, "Failed to get the path of network config '{name}'")
            })?,
        };
        if !null_or_empty_path(&path)
            .map_err(|e| log_error_errno!(e, "Failed to check if '{path}' is masked"))?
        {
            continue;
        }
        if starts_with(&path, "/usr") {
            return Err(log_error_errno_field!(
                Errno::EPERM,
                "Cannot unmask network config under /usr/: {path}"
            ));
        }

        match unlink(path.as_str()) {
            Err(Errno::ENOENT) => continue,
            r => r.map_err(|e| log_error_errno!(e, "Failed to remove '{path}'"))?,
        }

        flags |= reload;
        log_info!("Successfully removed masked network config '{path}'.");
    }
    reload_daemons(c, flags)
}

#[cfg(test)]
#[path = "tests/networkctl_config_file.rs"]
mod tests;
