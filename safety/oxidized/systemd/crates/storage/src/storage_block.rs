//! systemd-storage-block, block devices as volumes: `src/storage/storage-block.c`

sd_basic::link_shared_library!();

use std::cmp::Ordering;
use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::process::ExitCode;

use nix::fcntl::OFlag;
use sd_basic::errno::{errno_is_device_absent, errno_is_fs_write_refused};
use sd_basic::glob_util::fnmatch;
use sd_basic::path_util::{path_compare, path_is_normalized, path_startswith};
use sd_basic::{Errno, Result, log_error_errno};
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async;
use sd_daemon_shared::varlink_event::varlink_server_loop_auto;
use sd_daemon_shared::{Daemon, VarlinkLink, VarlinkServer, application};
use sd_device::{Device, log_device_debug_errno};
use sd_dissect::blockdev_list::{BlockDevListFlags, BlockDevice, blockdev_list};
use sd_machine_shared::storage_util::{
    CreateMode, VolumeType, storage_template_name_is_valid, storage_volume_name_is_valid,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::interfaces::varlink_io_systemd_storage_provider::VL_INTERFACE_IO_SYSTEMD_STORAGE_PROVIDER;
use sd_varlink::json::{Builder, FormatFlags, Value};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, ServerFlags};

mod parameters;
use parameters::{AcquireParameters, dispatch_match_name};

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-storage-block"],
        abstract_: "Expose local block devices as storage volumes.",
        man_pages: &["systemd-storage-block(8)"],
        ..CommandDescription::EMPTY
    })],
    options: OPTIONS,
};

struct Service {
    daemon: Daemon<Self>,
}

application!(Service, daemon);

type Link = VarlinkLink<Service>;

/// The name, and the other names in order.
fn block_device_pick_name(d: &BlockDevice) -> (String, Vec<String>) {
    // The most preferred first. For security only those that do not depend on the contents of the device: they are chosen
    // by whoever made the kernel device, or are properties of the hardware.
    const PREFIXES: [&str; 4] = [
        "/dev/mapper",
        "/dev/disk/by-loop-ref",
        "/dev/disk/by-id",
        "/dev/disk/by-path",
    ];
    let mut found = [None::<&str>; PREFIXES.len()];
    let mut aliases: Vec<&str> = Vec::new();
    for sl in &d.symlinks {
        let Some(i) = PREFIXES
            .iter()
            .position(|p| path_startswith(sl, p).is_some())
        else {
            aliases.push(sl);
            continue;
        };
        match found[i] {
            // Of several with the same prefix the lowest is taken.
            Some(other) if path_compare(sl, other) == Ordering::Greater => aliases.push(sl),
            other => {
                aliases.extend(other);
                found[i] = Some(sl);
            }
        }
    }
    let mut found = found.into_iter().flatten();
    let name = match found.next() {
        Some(name) => {
            aliases.push(&d.node);
            aliases.extend(found);
            name
        }
        None => &d.node,
    };
    aliases.sort_unstable();
    (
        name.to_owned(),
        aliases.into_iter().map(str::to_owned).collect(),
    )
}

fn block_device_match(d: &BlockDevice, pattern: Option<&str>) -> bool {
    let Some(pattern) = pattern else {
        return true;
    };
    std::iter::once(&d.node)
        .chain(&d.symlinks)
        .any(|name| fnmatch(pattern, name, libc::FNM_NOESCAPE))
}

fn vl_method_list_volumes(
    _: &mut Service,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let match_name = dispatch_match_name(link, parameters)?;
    let l = blockdev_list(
        BlockDevListFlags::SHOW_SYMLINKS
            | BlockDevListFlags::IGNORE_ROOT
            | BlockDevListFlags::IGNORE_EMPTY
            | BlockDevListFlags::METADATA,
    );
    link.set_sentinel(Some("io.systemd.StorageProvider.NoSuchVolume"))?;
    for d in &l {
        if !block_device_match(d, match_name.as_deref()) {
            continue;
        }
        let (name, aliases) = block_device_pick_name(d);
        link.reply(
            Builder::new()
                .string("name", name.as_str())
                .strv_non_empty("aliases", &aliases)
                .string("type", "blk")
                .tristate_non_null("readOnly", d.read_only)
                .non_null("sizeBytes", d.size),
        )?;
    }
    Ok(())
}

/// There are none here.
fn vl_method_list_templates(_: &mut Service, link: &Link, _: &Value, _: MethodFlags) -> Result {
    link.error("io.systemd.StorageProvider.NoSuchTemplate", Value::NULL)
}

/// The descriptor, and whether it is only for reading, which is found out if `read_only` does not say.
fn device_open_disk_auto_rw(d: &Device, read_only: Option<bool>) -> Result<(OwnedFd, bool)> {
    let wanted = read_only == Some(true);
    let (flags, mode) = if wanted {
        (OFlag::O_RDONLY, "read-only")
    } else {
        (OFlag::O_RDWR, "read-write")
    };
    match d.open(flags) {
        Ok(fd) => Ok((fd, wanted)),
        Err(e) if !errno_is_fs_write_refused(e) || read_only.is_some() => Err(
            log_device_debug_errno!(d, e, "Failed to open device in {mode} mode"),
        ),
        Err(_) => d.open(OFlag::O_RDONLY).map(|fd| (fd, true)).map_err(|e| {
            log_device_debug_errno!(d, e, "Failed to open device in read-only mode, too")
        }),
    }
}

fn vl_method_acquire(m: &mut Service, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    let mut p = AcquireParameters::dispatch(link, parameters)?;
    if !storage_volume_name_is_valid(&p.name) {
        return link.error_invalid_parameter_name("name");
    }
    let no_such_volume = || link.error("io.systemd.StorageProvider.NoSuchVolume", Value::NULL);
    if path_startswith(&p.name, "/dev").is_none() || !path_is_normalized(&p.name) {
        return no_such_volume();
    }
    if !matches!(p.create_mode, Some(CreateMode::Any | CreateMode::Open)) {
        return link.error("io.systemd.StorageProvider.CreateNotSupported", Value::NULL);
    }
    if !p.create_size_is_valid() {
        return link.error_invalid_parameter_name("createSizeBytes");
    }
    if let Some(template) = p.template.as_deref().filter(|t| !t.is_empty()) {
        if !storage_template_name_is_valid(template) {
            return link.error_invalid_parameter_name("template");
        }
        return link.error("io.systemd.StorageProvider.NoSuchTemplate", Value::NULL);
    }
    if p.request_as.is_some_and(|t| t != VolumeType::Blk) {
        return link.error("io.systemd.StorageProvider.TypeNotSupported", Value::NULL);
    }

    let action = "io.systemd.storage.block.acquire";
    if !varlink_verify_polkit_async(m, link, None, action, &[("name", &p.name)])? {
        return Ok(());
    }

    let d = match Device::new_from_devname(&p.name) {
        Err(e) if errno_is_device_absent(e) => return no_such_volume(),
        r => r?,
    };
    if !d.subsystem().is_ok_and(|s| s == "block") {
        return no_such_volume();
    }

    let read_only_volume = || link.error("io.systemd.StorageProvider.ReadOnlyVolume", Value::NULL);
    // What opening it says is not always conclusive, a medium that is read-only may look like a lack of permissions.
    if p.read_only != Some(true) {
        match d.sysattr_bool("ro") {
            Err(e) => {
                log_device_debug_errno!(
                    &d,
                    e,
                    "Failed to acquire read-only flag of device '{}', ignoring",
                    p.name
                );
            }
            Ok(true) if p.read_only == Some(false) => return read_only_volume(),
            Ok(true) => p.read_only = Some(true),
            Ok(false) => {}
        }
    }

    let (fd, read_only) = match device_open_disk_auto_rw(&d, p.read_only) {
        Err(e) if errno_is_fs_write_refused(e) => return read_only_volume(),
        r => r?,
    };
    let idx = link.push_fd(fd)?;
    link.reply(
        Builder::new()
            .unsigned("fileDescriptorIndex", idx as u64)
            .string("type", "blk")
            .boolean("readOnly", read_only),
    )
}

fn vl_server() -> Result {
    let server: VarlinkServer<Service> = varlink_server_new(
        ServerFlags::HANDLE_SIGINT
            | ServerFlags::HANDLE_SIGTERM
            | ServerFlags::ALLOW_FD_PASSING_OUTPUT
            | ServerFlags::INHERIT_USERDATA,
    );
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_STORAGE_PROVIDER)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[
            ("io.systemd.StorageProvider.Acquire", vl_method_acquire),
            (
                "io.systemd.StorageProvider.ListVolumes",
                vl_method_list_volumes,
            ),
            (
                "io.systemd.StorageProvider.ListTemplates",
                vl_method_list_templates,
            ),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    Daemon::new()
        .and_then(|daemon| varlink_server_loop_auto(&mut Service { daemon }, server))
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}

/// Whether to go on.
fn parse_argv(argv: Vec<OsString>) -> Result<bool> {
    let mut opts = CLI.option_parser(argv);
    if let Some(option) = opts.option_parse()? {
        match option {
            "help" => {
                CLI.command_print_help(None)?;
            }
            "version" => sd_shared::build::version(),
            _ => {
                CLI.introspect_cli(FormatFlags::OFF)?;
            }
        }
        return Ok(false);
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program takes no arguments."
        ));
    }
    Ok(true)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if parse_argv(argv)? {
        vl_server()?;
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let pick = |symlinks: &[&str]| {
            block_device_pick_name(&BlockDevice {
                node: "/dev/sda".into(),
                symlinks: symlinks.iter().map(|s| (*s).to_owned()).collect(),
                ..Default::default()
            })
        };
        assert_eq!(pick(&[]), ("/dev/sda".into(), Vec::new()));
        let (name, aliases) = pick(&["/dev/disk/by-uuid/x", "/dev/foo"]);
        assert_eq!(name, "/dev/sda");
        assert_eq!(aliases, ["/dev/disk/by-uuid/x", "/dev/foo"]);
        let (name, aliases) = pick(&[
            "/dev/disk/by-path/p",
            "/dev/disk/by-id/b",
            "/dev/disk/by-id/a",
            "/dev/disk/by-id/c",
        ]);
        assert_eq!(name, "/dev/disk/by-id/a");
        assert_eq!(
            aliases,
            [
                "/dev/disk/by-id/b",
                "/dev/disk/by-id/c",
                "/dev/disk/by-path/p",
                "/dev/sda"
            ]
        );
        assert_eq!(
            pick(&["/dev/disk/by-id/a", "/dev/mapper/m"]).0,
            "/dev/mapper/m"
        );
    }
}
