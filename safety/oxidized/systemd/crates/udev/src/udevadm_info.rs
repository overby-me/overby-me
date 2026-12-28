//! `src/udev/udevadm-info.c`

use std::fmt::Write;

use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, fstatat, stat};
use nix::unistd::{AccessFlags, UnlinkatFlags, faccessat, unlinkat};
use sd_basic::devnum_util::format_devnum;
use sd_basic::dirent_util::read_entries_all;
use sd_basic::errno::errno_is_privilege;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::path_util::{path_join, path_startswith};
use sd_basic::string_util::strna;
use sd_basic::strv::strv_split_and_extend;
use sd_basic::time::{USEC_INFINITY, Usec, parse_sec};
use sd_basic::{
    Errno, Result, log_debug_errno, log_error_errno, log_info, log_warning, string_table,
};
use sd_device::{Device, DeviceEnumerator, MatchInitializedType};
use sd_shared::ansi_color::{
    ansi_highlight, ansi_highlight_cyan, ansi_highlight_green, ansi_highlight_magenta,
    ansi_highlight_yellow4, ansi_normal,
};
use sd_shared::build::version_only;
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_PAGER, Opt, VERSION_WITH_V, option, option_help_verbatim,
    option_long, option_namespace,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::parse_json_argument;
use sd_varlink::json::{self, FormatFlags, Map, Value};
use systemd_udev::udev_util::device_wait_for_initialization;

use crate::udevadm_util::{Matches, find_device, setup_matches};
use crate::{CLI, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-info"),
    HELP,
    VERSION_WITH_V,
    option("q", "query", "TYPE", "Query device information:"),
    option_help_verbatim("        name", "- name of device node"),
    option_help_verbatim("        symlink", "- pointing to node"),
    option_help_verbatim("        path", "- sysfs device path"),
    option_help_verbatim("        property", "- the device properties"),
    option_help_verbatim("        all", "- all values"),
    option_long("property", "NAME", "Show only properties by this name"),
    option_long("value", "", "Print only values"),
    option(
        "p",
        "path",
        "SYSPATH",
        "sysfs device path used for query or attribute walk",
    ),
    option(
        "n",
        "name",
        "NAME",
        "Node or symlink name used for query or attribute walk",
    ),
    option("r", "root", "", "Prepend dev directory to path names"),
    option(
        "a",
        "attribute-walk",
        "",
        "Print all key matches walking along the chain of parent devices",
    ),
    option("t", "tree", "", "Show tree of devices"),
    option(
        "d",
        "device-id-of-file",
        "FILE",
        "Print major:minor of device containing this file",
    ),
    option("x", "export", "", "Export key/value pairs"),
    option(
        "P",
        "export-prefix",
        "NAME",
        "Export the key name with a prefix",
    ),
    option(
        "e",
        "export-db",
        "",
        "Export the content of the udev database",
    ),
    option("c", "cleanup-db", "", "Clean up the udev database"),
    option(
        "w",
        "wait-for-initialization",
        "SECS",
        "Wait for device to be initialized",
    )
    .optional_arg(),
    NO_PAGER,
    JSON,
    option_long(
        "subsystem-match",
        "SUBSYSTEM",
        "Query devices matching a subsystem",
    ),
    option_long(
        "subsystem-nomatch",
        "SUBSYSTEM",
        "Query devices not matching a subsystem",
    ),
    option_long(
        "attr-match",
        "FILE[=VALUE]",
        "Query devices that match an attribute",
    ),
    option_long(
        "attr-nomatch",
        "FILE[=VALUE]",
        "Query devices that do not match an attribute",
    ),
    option_long(
        "property-match",
        "KEY=VALUE",
        "Query devices with matching properties",
    ),
    option_long("tag-match", "TAG", "Query devices with a matching tag"),
    option_long("sysname-match", "NAME", "Query devices with this /sys path"),
    option_long("name-match", "NAME", "Query devices with this /dev name"),
    option_long(
        "parent-match",
        "NAME",
        "Query devices with this parent device",
    ),
    option_long(
        "initialized-match",
        "",
        "Query devices that are already initialized",
    ),
    option_long(
        "initialized-nomatch",
        "",
        "Query devices that are not initialized yet",
    ),
    INTROSPECT_CLI,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionType {
    Query,
    AttributeWalk,
    DeviceIdFile,
    Tree,
    Export,
    CleanupDb,
}

string_table! {
    enum QueryType {
        Name = "name",
        Path = "path",
        Symlink = "symlink",
        Property = "property",
        All = "all",
    }
}

struct Args {
    /// None for all of them.
    properties: Option<Vec<String>>,
    root: bool,
    export: bool,
    value: bool,
    export_prefix: Option<String>,
    wait_for_initialization_timeout: Usec,
    json_format_flags: FormatFlags,
    pager_flags: PagerFlags,
    action_type: ActionType,
    query: QueryType,
    devices: Vec<String>,
    name: String,
    matches: Matches,
}

/// A limit on how far --tree descends, so that the stack does not run out.
const TREE_DEPTH_MAX: u32 = 64;

/// Those are either displayed separately or should not be shown at all.
fn skip_attribute(name: &str) -> bool {
    matches!(
        name,
        "uevent" | "dev" | "modalias" | "resource" | "driver" | "subsystem" | "module"
    )
}

/// The attributes rules can look at, sorted by name.
fn all_attributes(device: &Device) -> Vec<(String, String)> {
    let mut sysattrs = Vec::new();
    for name in device.sysattrs() {
        if skip_attribute(&name) {
            continue;
        }
        let value = match device.sysattr_safe_string(&name) {
            Ok(value) => {
                let is_print = |b: u8| (b' '..=b'~').contains(&b);
                if value.starts_with('/') || !value.bytes().all(is_print) {
                    continue;
                }
                value
            }
            Err(e) if errno_is_privilege(e) => "(not readable)".to_owned(),
            Err(_) => continue,
        };
        sysattrs.push((name, value));
    }
    sysattrs.sort();
    sysattrs
}

fn print_all_attributes(device: &Device, is_parent: bool) {
    let s = if is_parent { "S" } else { "" };
    let mut out = if is_parent {
        "\n".to_owned()
    } else {
        String::new()
    };
    let mut line = |text: std::fmt::Arguments| {
        let _ = writeln!(out, "{text}");
    };

    let parent = if is_parent { "parent " } else { "" };
    line(format_args!(
        "  looking at {parent}device '{}':",
        device.devpath()
    ));
    line(format_args!(
        "    KERNEL{s}==\"{}\"",
        device.sysname().unwrap_or_default()
    ));
    line(format_args!(
        "    SUBSYSTEM{s}==\"{}\"",
        device.subsystem().unwrap_or_default()
    ));
    line(format_args!(
        "    DRIVER{s}==\"{}\"",
        device.driver().unwrap_or_default()
    ));
    for (name, value) in all_attributes(device) {
        line(format_args!("    ATTR{s}{{{name}}}==\"{value}\""));
    }
    print!("{out}");
}

/// The device and all its parents, from the inside to the outside.
fn device_chain(device: &Device) -> impl Iterator<Item = Device> {
    std::iter::successors(Some(device.clone()), |d| d.parent().ok())
}

fn print_device_chain(device: &Device) {
    println!(
        "\nUdevadm info starts with the device specified by the devpath and then\n\
         walks up the chain of parent devices. It prints for every device\n\
         found, all possible attributes in the udev rules key format.\n\
         A rule to match, can be composed by the attributes of the device\n\
         and the attributes from one single parent device.\n"
    );
    for (i, d) in device_chain(device).enumerate() {
        print_all_attributes(&d, i > 0);
    }
}

fn print_all_attributes_in_json(device: &Device, is_parent: bool, flags: FormatFlags) -> Result {
    let key = |name: &str| format!("{name}{}", if is_parent { "S" } else { "" });
    let mut v = Map::new();
    v.insert("DEVPATH".to_owned(), device.devpath().into());
    v.insert(key("KERNEL"), device.sysname().ok().into());
    v.insert(key("SUBSYSTEM"), device.subsystem().ok().into());
    v.insert(key("DRIVER"), device.driver().ok().into());

    let attributes: Map<_, _> = all_attributes(device)
        .into_iter()
        .map(|(name, value)| (name, value.into()))
        .collect();
    v.insert(
        key("ATTR"),
        if attributes.is_empty() {
            Value::Null
        } else {
            attributes.into()
        },
    );
    let _ = json::dump(Some(&v.into()), flags, &mut sd_basic::stdio::stdout());
    Ok(())
}

fn print_device_chain_in_json(device: &Device, flags: FormatFlags) -> Result {
    device_chain(device)
        .enumerate()
        .try_for_each(|(i, d)| print_all_attributes_in_json(&d, i > 0, flags | FormatFlags::SEQ))
}

fn below_dev(path: &str) -> &str {
    path_startswith(path, "/dev/").unwrap_or(path)
}

/// Shows no attributes, since reading them can be expensive, and no action or sequence number, since only uevents have
/// those. Colors group what names the device, what categorizes it (green), what is there for it in /dev/ and as network
/// interface (cyan), the diskseq (magenta) and the driver (yellow).
fn print_record(device: &Device, prefix: &str) {
    let mut out = String::new();
    let mut field = |key: char, color: &str, value: Result<String>| {
        if let Ok(value) = value {
            let _ = writeln!(out, "{prefix}{key}: {color}{value}{}", ansi_normal());
        }
    };

    let subsystem = device.subsystem();
    let node_type = if subsystem.as_deref() == Ok("block") {
        'b'
    } else {
        'c'
    };

    field('P', ansi_highlight(), Ok(device.devpath()));
    field('M', ansi_highlight(), device.sysname());
    field('R', ansi_highlight(), device.sysnum());
    field('J', ansi_highlight(), device.device_id());
    field('U', ansi_highlight_green(), subsystem);
    field('B', ansi_highlight_green(), device.driver_subsystem());
    field('T', ansi_highlight_green(), device.devtype());
    field(
        'D',
        ansi_highlight_cyan(),
        device
            .devnum()
            .map(|n| format!("{node_type} {}", format_devnum(n))),
    );
    field(
        'I',
        ansi_highlight_cyan(),
        device.ifindex().map(|i| i.to_string()),
    );
    if let Ok(name) = device.devname() {
        field('N', ansi_highlight_cyan(), Ok(below_dev(&name).to_owned()));
        field(
            'L',
            ansi_highlight_cyan(),
            device.devlink_priority().map(|i| i.to_string()),
        );
        for link in device.devlinks() {
            field('S', ansi_highlight_cyan(), Ok(below_dev(&link).to_owned()));
        }
    }
    field(
        'Q',
        ansi_highlight_magenta(),
        device.diskseq().map(|q| q.to_string()),
    );
    field('V', ansi_highlight_yellow4(), device.driver());

    for (key, value) in device.properties() {
        let _ = writeln!(out, "{prefix}E: {key}={value}");
    }
    if prefix.is_empty() {
        out.push('\n');
    }
    print!("{out}");
}

/// Of the fields that [`print_record`] shows only those that do not have a property as well.
fn record_to_json(device: &Device) -> Result<Value> {
    let fields = [
        ("SYSNAME", device.sysname()),
        ("SYSNUM", device.sysnum()),
        ("DRIVER_SUBSYSTEM", device.driver_subsystem()),
        ("DEVICE_ID", device.device_id()),
    ];
    let fields = fields
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value.ok()?)));

    let mut v = Map::new();
    for (key, value) in fields.chain(device.properties()) {
        // A field that is set again moves to the end.
        v.shift_remove(&key);
        v.insert(key, value.into());
    }
    let v = v.into();
    json::check_strings(&v)?;
    Ok(v)
}

fn print_record_in_json(device: &Device, flags: FormatFlags) -> Result {
    let _ = json::dump(
        Some(&record_to_json(device)?),
        flags,
        &mut sd_basic::stdio::stdout(),
    );
    Ok(())
}

fn stat_device(args: &Args) -> Result {
    let dev = stat(args.name.as_str())?.st_dev;
    if args.export {
        let prefix = args.export_prefix.as_deref().unwrap_or("INFO_");
        println!(
            "{prefix}MAJOR={}\n{prefix}MINOR={}",
            libc::major(dev),
            libc::minor(dev)
        );
    } else {
        println!("{}", format_devnum(dev));
    }
    Ok(())
}

fn export_devices(args: &Args) -> Result {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    setup_matches(&mut e, &args.matches)?;
    e.scan_devices()
        .map_err(|e| log_error_errno!(e, "Failed to scan devices"))?;

    for d in e.found().unwrap_or_default() {
        if args.json_format_flags.enabled() {
            print_record_in_json(&d, args.json_format_flags)?;
        } else {
            print_record(&d, "");
        }
    }
    Ok(())
}

fn opendir(path: &str) -> Option<Dir> {
    Dir::open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .ok()
}

/// Deletes everything in `dir` that has none of the bits in `mask`. Directories only go if `subdir` leaves them empty.
fn cleanup_entries(dir: &mut Dir, mask: libc::mode_t, subdir: impl Fn(&mut Dir)) {
    let Ok(entries) = read_entries_all(dir) else {
        return;
    };
    for dent in entries.iter().filter(|e| !e.is_dot_or_dot_dot()) {
        let name = dent.name.as_c_str();
        let Ok(st) = fstatat(&*dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) else {
            continue;
        };
        if st.st_mode & mask != 0 {
            continue;
        }
        if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            let _ = unlinkat(&*dir, name, UnlinkatFlags::NoRemoveDir);
            continue;
        }
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        match openat(&*dir, name, flags, Mode::empty()).and_then(Dir::from_fd) {
            Ok(mut d) => subdir(&mut d),
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to open subdirectory '{}', ignoring",
                    name.to_string_lossy()
                );
            }
        }
        let _ = unlinkat(&*dir, name, UnlinkatFlags::RemoveDir);
    }
}

fn cleanup_dir(dir: &mut Dir, mask: libc::mode_t, depth: u32) {
    if depth > 0 {
        cleanup_entries(dir, mask, |subdir| cleanup_dir(subdir, mask, depth - 1));
    }
}

/// Deletes the files that are named after a device without an entry in the database. Entries that are still there are
/// meant to persist. Without a database everything is stale.
fn cleanup_dir_after_db_cleanup(dir: &mut Dir, datadir: Option<&Dir>) {
    let Ok(entries) = read_entries_all(dir) else {
        return;
    };
    for dent in entries.iter().filter(|e| !e.is_dot_or_dot_dot()) {
        let name = dent.name.as_c_str();
        let has_entry = datadir.is_some_and(|d| {
            faccessat(d, name, AccessFlags::F_OK, AtFlags::AT_SYMLINK_NOFOLLOW).is_ok()
        });
        if !has_entry {
            let _ = unlinkat(&*dir, name, UnlinkatFlags::NoRemoveDir);
        }
    }
}

/// Leaves /run/udev/watch alone: udevd needs it when it is restarted, and nobody else may touch it while it runs.
fn cleanup_db() {
    let mut data = opendir("/run/udev/data");
    if let Some(data) = &mut data {
        cleanup_dir(data, libc::S_ISVTX, 1);
    }
    for path in ["/run/udev/links", "/run/udev/tags"] {
        if let Some(mut dir) = opendir(path) {
            cleanup_entries(&mut dir, 0, |subdir| {
                cleanup_dir_after_db_cleanup(subdir, data.as_ref())
            });
        }
    }
    if let Some(mut dir) = opendir("/run/udev/static_node-tags") {
        cleanup_dir(&mut dir, 0, 2);
    }
}

fn query_device(args: &Args, device: &Device) -> Result {
    let node = |path: &str| {
        if args.root {
            path.to_owned()
        } else {
            below_dev(path).to_owned()
        }
    };
    match args.query {
        QueryType::Name => {
            let name = device
                .devname()
                .map_err(|e| log_error_errno!(e, "No device node found"))?;
            println!("{}", node(&name));
        }
        QueryType::Symlink => {
            let links: Vec<String> = device.devlinks().iter().map(|l| node(l)).collect();
            if args.value {
                links.iter().for_each(|l| println!("{l}"));
                println!();
            } else {
                println!("{}", links.join(" "));
            }
        }
        QueryType::Path => println!("{}", device.devpath()),
        QueryType::Property => {
            for (key, value) in device.properties() {
                if args.properties.as_ref().is_some_and(|p| !p.contains(&key)) {
                    continue;
                }
                if args.export {
                    println!(
                        "{}{key}='{value}'",
                        args.export_prefix.as_deref().unwrap_or_default()
                    );
                } else if args.value {
                    println!("{value}");
                } else {
                    println!("{key}={value}");
                }
            }
        }
        QueryType::All if args.json_format_flags.enabled() => {
            print_record_in_json(device, args.json_format_flags)?
        }
        QueryType::All => print_record(device, ""),
    }
    Ok(())
}

/// Devices with their paths, sorted so that children follow their parents.
type TreeDevices = [(Device, String)];

fn draw_tree(parent_path: Option<&str>, array: &TreeDevices, prefix: &str, level: u32) {
    if array.is_empty() {
        return;
    }
    if level > TREE_DEPTH_MAX {
        log_warning!("Eliding tree below '{}', too deep.", strna(parent_path));
        return;
    }

    let mut i = 0;
    while let Some((device, path)) = array.get(i) {
        let is_below = |p: &str| path_startswith(p, path).is_some();
        let j = array[i + 1..]
            .iter()
            .position(|(_, p)| !is_below(p))
            .map_or(array.len(), |n| i + 1 + n);
        let more = array.get(j).is_some_and(|(_, next)| {
            parent_path.is_none_or(|parent| path_startswith(next, parent).is_some())
        });
        // At the top of the tree the whole path, below that what follows the one of the parent.
        let s = parent_path
            .and_then(|parent| path_startswith(path, parent))
            .unwrap_or(path);

        println!(
            "{prefix}{}{s}",
            glyph(if more {
                Glyph::TreeBranch
            } else {
                Glyph::TreeRight
            })
        );
        let subprefix = format!(
            "{prefix}{}",
            glyph(if more {
                Glyph::TreeVertical
            } else {
                Glyph::TreeSpace
            })
        );
        print_record(
            device,
            &format!("{subprefix}{} ", glyph(Glyph::VerticalDotted)),
        );
        draw_tree(Some(path), &array[i + 1..j], &subprefix, level + 1);
        i = j;
    }
}

fn print_tree(below: Option<&Device>) -> Result {
    let mut e = DeviceEnumerator::new();
    if let Some(below) = below {
        e.add_match_parent(below);
    }
    e.allow_uninitialized();
    e.scan_devices_and_subsystems()
        .map_err(|e| log_error_errno!(e, "Failed to scan for devices and subsystems"))?;
    if let Some(below) = below {
        // Not before the scan, which would forget about them.
        e.add_parent_devices(below)
            .map_err(|e| log_error_errno!(e, "Failed to add parent devices"))?;
    }

    let found = e.found().unwrap_or_default();
    let devices: Vec<_> = found.iter().map(|d| (d.clone(), d.devpath())).collect();
    if devices.is_empty() {
        log_info!("No items.");
        return Ok(());
    }
    draw_tree(None, &devices, "", 0);
    println!("\n{} items shown.", devices.len());
    Ok(())
}

/// None if there is nothing left to do.
#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args {
        properties: None,
        root: false,
        export: false,
        value: false,
        export_prefix: None,
        wait_for_initialization_timeout: 0,
        json_format_flags: FormatFlags::OFF,
        pager_flags: PagerFlags::empty(),
        action_type: ActionType::Query,
        query: QueryType::All,
        devices: Vec::new(),
        name: String::new(),
        matches: Matches {
            property_required: true,
            ..Matches::default()
        },
    };
    let mut opts = verb_option_parser(argv, "udevadm-info");
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => {
                return CLI
                    .command_print_verb_help("info", Some(args.pager_flags))
                    .map(|_| None);
            }
            "version" => {
                version_only();
                return Ok(None);
            }
            "query" => {
                args.query = match opts.arg() {
                    // Deprecated.
                    "env" => QueryType::Property,
                    q => QueryType::from_string(q).ok_or_else(|| {
                        log_error_synthetic!(Errno::EINVAL, "Unknown query type '{q}'")
                    })?,
                }
            }
            "property" => {
                let is_new = args.properties.is_none();
                let properties = args.properties.get_or_insert_default();
                strv_split_and_extend(properties, opts.arg(), Some(","), true)
                    .ok()
                    .ok_or_else(|| log_error_synthetic!(Errno::ENOMEM, "Out of memory."))?;
                // Only the empty string asks for nothing at all.
                if is_new && properties.is_empty() && !opts.arg().is_empty() {
                    args.properties = None;
                }
            }
            "value" => args.value = true,
            "path" | "name" => {
                let prefix = if c == "name" { "/dev/" } else { "/sys/" };
                let arg = opts.arg();
                args.devices.push(match path_startswith(arg, prefix) {
                    Some(_) => arg.to_owned(),
                    None => path_join(&[prefix, arg]),
                });
            }
            "root" => args.root = true,
            "attribute-walk" => args.action_type = ActionType::AttributeWalk,
            "tree" => args.action_type = ActionType::Tree,
            "device-id-of-file" => {
                args.action_type = ActionType::DeviceIdFile;
                args.name = opts.arg().to_owned();
            }
            "export" => args.export = true,
            "export-prefix" => {
                args.export = true;
                args.export_prefix = Some(opts.arg().to_owned());
            }
            "export-db" => args.action_type = ActionType::Export,
            "cleanup-db" => args.action_type = ActionType::CleanupDb,
            "wait-for-initialization" => {
                args.wait_for_initialization_timeout = match opts.optional_arg() {
                    Some(s) => parse_sec(s)
                        .map_err(|e| log_error_errno!(e, "Failed to parse timeout value"))?,
                    None => USEC_INFINITY,
                }
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "subsystem-match" => args.matches.subsystem.push(opts.arg().to_owned()),
            "subsystem-nomatch" => args.matches.subsystem_nomatch.push(opts.arg().to_owned()),
            "attr-match" => args.matches.attr.push(opts.arg().to_owned()),
            "attr-nomatch" => args.matches.attr_nomatch.push(opts.arg().to_owned()),
            "property-match" => {
                let arg = opts.arg();
                if !arg.contains('=') {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Expected <PROPERTY>=<value> instead of '{arg}'"
                    ));
                }
                args.matches.property.push(arg.to_owned());
            }
            "tag-match" => args.matches.tag.push(opts.arg().to_owned()),
            "sysname-match" => args.matches.sysname.push(opts.arg().to_owned()),
            "name-match" => args.matches.name.push(opts.arg().to_owned()),
            "parent-match" => args.matches.parent.push(opts.arg().to_owned()),
            "initialized-match" => args.matches.initialized = Some(MatchInitializedType::Yes),
            "initialized-nomatch" => args.matches.initialized = Some(MatchInitializedType::No),
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            _ => unreachable!(),
        }
    }
    args.devices.extend(opts.args());

    use ActionType::*;
    let refuse = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
    if matches!(args.action_type, DeviceIdFile | CleanupDb) && !args.devices.is_empty() {
        return refuse("Devices are not allowed with -d/--device-id-of-file and -c/--cleanup-db.");
    }
    if matches!(args.action_type, Query | AttributeWalk) && args.devices.is_empty() {
        return refuse("A device name or path is required");
    }
    if matches!(args.action_type, AttributeWalk | Tree) && args.devices.len() > 1 {
        return refuse("Only one device may be specified with -a/--attribute-walk and -t/--tree");
    }
    if args.export && args.value {
        return refuse("-x/--export or -P/--export-prefix cannot be used with --value");
    }
    Ok(Some(args))
}

fn open_device(p: &str) -> Result<Device> {
    find_device(p, None).map_err(|e| match e {
        Errno::EINVAL => log_error_errno!(
            e,
            "Bad argument \"{p}\", expected an absolute path in /dev/ or /sys/, device ID, or a unit name"
        ),
        e => log_error_errno!(e, "Unknown device \"{p}\""),
    })
}

fn show_device(args: &Args, mut device: Device) -> Result {
    if args.wait_for_initialization_timeout > 0 {
        device =
            device_wait_for_initialization(&device, None, args.wait_for_initialization_timeout)?;
    }
    match args.action_type {
        ActionType::AttributeWalk if args.json_format_flags.enabled() => {
            print_device_chain_in_json(&device, args.json_format_flags)
        }
        ActionType::AttributeWalk => {
            print_device_chain(&device);
            Ok(())
        }
        ActionType::Tree => print_tree(Some(&device)),
        _ => query_device(args, &device),
    }
}

pub fn verb_info_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    match args.action_type {
        ActionType::CleanupDb => {
            cleanup_db();
            return Ok(0);
        }
        ActionType::DeviceIdFile => return stat_device(&args).map(|()| 0),
        _ => {}
    }

    let mut pager_flags = args.pager_flags;
    if args.action_type == ActionType::Query && args.query == QueryType::Symlink && !args.value {
        pager_flags |= PagerFlags::DISABLE;
    }
    pager_open(pager_flags);

    if args.action_type == ActionType::Export {
        return export_devices(&args).map(|()| 0);
    }
    if args.devices.is_empty() {
        return print_tree(None).map(|()| 0);
    }

    // Go on after an unknown device, but not after any other error.
    let mut ret = Ok(0);
    for p in &args.devices {
        match open_device(p) {
            Ok(device) => show_device(&args, device)?,
            Err(e) => ret = ret.and(Err(e)),
        }
    }
    ret
}
