//! portablectl: src/portable/portablectl.c

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use sd_basic::ansi_color::{ansi_highlight, ansi_highlight_green, ansi_highlight_red, ansi_normal};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::env_file::parse_env_data;
use sd_basic::fs_util::access_nofollow;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::install::UnitFileFlags;
use sd_basic::os_util::image_name_is_valid;
use sd_basic::parse_util::{parse_boolean, parse_size};
use sd_basic::path_util::{filename_is_valid, path_extract_filename};
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::string_util::{ALPHANUMERICAL, StringSafeFlags, in_charset, string_is_safe, strna};
use sd_basic::time::USEC_INFINITY;
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::{
    Errno, Result, log_debug_errno_field, log_error, log_error_errno, log_error_errno_field,
    log_info, log_warning,
};
use sd_bus::names::{
    BUS_ERROR_NO_MATCHING_UNIT_FILES, SD_BUS_ERROR_INVALID_ARGS, SD_BUS_ERROR_UNKNOWN_METHOD,
};
use sd_bus::{Bus, Error, Message, ObjectPath, RuntimeScope};
use sd_bus_shared::bus_locator::{
    BUS_PORTABLE_MGR, BUS_SYSTEMD_MGR, BusLocator, bus_call_method, bus_get_property_value,
    bus_message_new_method_call,
};
use sd_bus_shared::bus_unit_util::{
    bus_deserialize_and_dump_unit_file_changes, bus_service_manager_reload,
};
use sd_bus_shared::bus_util::{
    BusTransport, bus_connect_transport, bus_log_connect_error, bus_log_create_error,
    bus_log_parse_error,
};
use sd_bus_shared::bus_wait_for_jobs::{
    BusWaitForJobs, WaitJobsFlags, bus_wait_for_jobs, bus_wait_for_jobs_add, bus_wait_for_jobs_new,
};
use sd_bus_shared::parse_argument::parse_machine_argument;
use sd_shared::format_table::{Cell, CellData, Table};

use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, MACHINE, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER, Opt, VERSION,
    option, option_long,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::verbs::{
    Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb, verb_default_noarg,
};
use sd_varlink::json::FormatFlags;

/// The flags of the methods with extensions, `PortableFlags` of systemd-portabled.
const PORTABLE_RUNTIME: u64 = 1 << 0;
const PORTABLE_FORCE_ATTACH: u64 = 1 << 1;
const PORTABLE_FORCE_EXTENSION: u64 = 1 << 2;

struct Context {
    pager_flags: PagerFlags,
    legend: bool,
    ask_password: bool,
    quiet: bool,
    profile: String,
    /// Empty for whatever fits.
    copy_mode: String,
    runtime: bool,
    reload: bool,
    cat: bool,
    transport: BusTransport,
    host: Option<String>,
    enable: bool,
    now: bool,
    no_block: bool,
    extension_images: Vec<String>,
    force: bool,
    clean: bool,
    runtime_scope: RuntimeScope,
}

impl Context {
    fn open_agent(&self) {
        let _ =
            polkit_agent_open_if_enabled(self.transport == BusTransport::Local, self.ask_password);
    }

    /// Whether to use the methods that take extensions, and also flags.
    fn with_extensions(&self) -> bool {
        !self.extension_images.is_empty() || self.force
    }

    fn method(&self, name: &str) -> String {
        format!(
            "{name}{}",
            if self.with_extensions() {
                "WithExtensions"
            } else {
                ""
            }
        )
    }

    fn attach_flags(&self) -> u64 {
        let force = PORTABLE_FORCE_ATTACH | PORTABLE_FORCE_EXTENSION;
        (if self.runtime { PORTABLE_RUNTIME } else { 0 }) | if self.force { force } else { 0 }
    }
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<Context> = Cli {
    items: &[
        command(CommandDescription {
            names: &["portablectl"],
            abstract_: "Attach or detach portable services in the local system.",
            man_pages: &["portablectl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb_default_noarg(
            verb_list_images,
            "list",
            "List available portable service images",
        ),
        verb(
            verb_inspect_image,
            "inspect",
            &["NAME|PATH [PREFIX…]"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Show details of specified portable service image",
        ),
        verb(
            verb_attach_image,
            "attach",
            &["NAME|PATH [PREFIX…]"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Attach the specified portable service image",
        ),
        verb(
            verb_detach_image,
            "detach",
            &["NAME|PATH [PREFIX…]"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Detach the specified portable service image",
        ),
        verb(
            verb_reattach_image,
            "reattach",
            &["NAME|PATH [PREFIX…]"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Reattach the specified portable service image",
        ),
        verb(
            verb_is_image_attached,
            "is-attached",
            &["NAME|PATH"],
            2,
            2,
            NO_FLAGS,
            "Query if portable service image is attached",
        ),
        verb(
            verb_read_only_image,
            "read-only",
            &["NAME|PATH [BOOL]"],
            2,
            3,
            NO_FLAGS,
            "Mark or unmark portable service image read-only",
        ),
        verb(
            verb_remove_image,
            "remove",
            &["NAME|PATH…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Remove a portable service image",
        ),
        verb(
            verb_set_limit,
            "set-limit",
            &["[NAME|PATH] LIMIT"],
            2,
            3,
            NO_FLAGS,
            "Set image or pool size limit (disk quota)",
        ),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
    ],
    options: OPTIONS,
};

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    NO_ASK_PASSWORD,
    HOST,
    MACHINE,
    option("q", "quiet", "", "Suppress informational messages"),
    option(
        "p",
        "profile",
        "PROFILE",
        "Pick security profile for portable service",
    ),
    option_long(
        "copy",
        "MODE",
        "Pick copying or symlinking of resources (copy, auto, symlink, mixed)",
    ),
    option_long(
        "runtime",
        "",
        "Attach portable service until next reboot only",
    ),
    option_long(
        "no-reload",
        "",
        "Don't reload the system and service manager",
    ),
    option_long(
        "cat",
        "",
        "When inspecting include unit and os-release file contents",
    ),
    option_long(
        "enable",
        "",
        "Immediately enable/disable the portable service after attach/detach",
    ),
    option_long(
        "now",
        "",
        "Immediately start/stop the portable service after attach/before detach",
    ),
    option_long(
        "no-block",
        "",
        "Don't block waiting for attach --now to complete",
    ),
    option_long("extension", "PATH", "Extend the image with an overlay"),
    option_long(
        "force",
        "",
        "Skip 'already active' check when attaching or detaching an image (with extensions)",
    ),
    option_long(
        "clean",
        "",
        "When detaching, also remove configuration, state, cache, logs or runtime data of the portable service(s)",
    ),
    option_long("user", "", ""),
    option_long("system", "", ""),
    INTROSPECT_CLI,
];

fn verb_help(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    CLI.command_print_help(Some(c.pager_flags))
}

/// Like the functions of the C library, i.e. nothing happens if nobody reads it.
macro_rules! out {
    ($($arg:tt)*) => {{ let _ = write!(sd_basic::stdio::stdout(), $($arg)*); }};
}

fn call_failed(what: String) -> impl Fn(Error) -> Errno {
    move |e| log_error_errno_field!(e.errno(), "{what}: {}", e.bus_error_message())
}

fn is_portable_managed(unit: &str) -> bool {
    [".service", ".target", ".socket", ".path", ".timer"]
        .iter()
        .any(|s| unit.ends_with(s))
}

/// The name of an image is passed on, and systemd-portabled looks for it. Anything else is a path, which is made
/// independent of our working directory.
fn determine_image(c: &Context, image: &str, permit_non_existing: bool) -> Result<String> {
    if image_name_is_valid(image) {
        if !c.quiet && access_nofollow(image, libc::F_OK).is_ok() {
            log_warning!(
                "Ambiguous invocation: current working directory contains file matching non-path argument '{image}', ignoring. Prefix argument with './' to force reference to file in current working directory."
            );
        }
        return Ok(image.to_owned());
    }
    if c.transport != BusTransport::Local {
        log_error!("Operations on images by path not supported when connecting to remote systems.");
        return Err(Errno::EOPNOTSUPP);
    }
    let mut flags = ChaseFlags::TRAIL_SLASH;
    flags.set(ChaseFlags::NONEXISTENT, permit_non_existing);
    chase(image, None, flags)
        .map(|chased| chased.path)
        .map_err(|e| log_error_errno!(e, "Cannot normalize specified image path '{image}'"))
}

/// Only does something for the methods that have such an argument.
fn attach_extensions_to_message(c: &Context, m: &mut Message, method: &str) -> Result {
    if c.extension_images.is_empty() && !method.ends_with("WithExtensions") {
        return Ok(());
    }
    let permit_non_existing = method.starts_with("Get") || method.starts_with("Detach");
    let images = c
        .extension_images
        .iter()
        .map(|p| determine_image(c, p, permit_non_existing))
        .collect::<Result<Vec<_>>>()?;
    m.append(&images).map_err(bus_log_create_error)
}

/// What the units in an image are called, if nothing else is said.
fn extract_prefix(path: &str) -> Result<String> {
    let bn = path_extract_filename(path)?;
    let name = match bn.split_once('_') {
        Some((name, _)) => name,
        None => [".raw.v", ".raw", ".v"]
            .iter()
            .find_map(|s| bn.strip_suffix(s))
            .unwrap_or(&bn),
    };
    // Some of what unit names may have, without '_' which is for the second part of the name of the image, that we ignore.
    if !in_charset(name, &format!("{ALPHANUMERICAL}-.")) || !filename_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    Ok(name.to_owned())
}

fn log_unit_file_matches(c: &Context, matches: &[String]) {
    if c.quiet {
        return;
    }
    match matches {
        [] => log_info!("(Matching all unit files.)"),
        [one] => log_info!("(Matching unit files with prefix '{one}'.)"),
        l => log_info!("(Matching unit files with prefixes '{}'.)", l.join("', '")),
    }
}

/// The prefixes from the command line or from the name of the image. Empty for all units, if that is allowed.
fn determine_matches(
    c: &Context,
    image: &str,
    l: &[String],
    allow_any: bool,
) -> Result<Vec<String>> {
    let k = if l.is_empty() {
        let prefix = extract_prefix(image)
            .map_err(|e| log_error_errno!(e, "Failed to extract prefix of image name '{image}'"))?;
        vec![prefix]
    } else if l == ["-"] {
        if !allow_any {
            log_error!("Refusing all unit file match.");
            return Err(Errno::EINVAL);
        }
        Vec::new()
    } else {
        l.to_vec()
    };
    log_unit_file_matches(c, &k);
    Ok(k)
}

fn acquire_bus(c: &Context) -> Result<Bus> {
    let bus = bus_connect_transport(c.transport, c.host.as_deref(), c.runtime_scope)
        .map_err(|e| bus_log_connect_error(e, c.transport, c.runtime_scope))?;
    bus.set_allow_interactive_authorization(c.ask_password);
    Ok(bus)
}

fn new_call(bus: &Bus, locator: &BusLocator, method: &str) -> Result<Message> {
    bus_message_new_method_call(bus, locator, method).map_err(bus_log_create_error)
}

fn append<T: sd_bus::Encode + ?Sized>(m: &mut Message, value: &T) -> Result {
    m.append(value).map_err(bus_log_create_error)
}

fn maybe_reload(c: &Context, bus: &Bus) {
    if c.reload {
        let _ = bus_service_manager_reload(bus);
    }
}

fn verb_list_images(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    type Image<'a> = (
        &'a str,
        &'a str,
        bool,
        u64,
        u64,
        u64,
        &'a str,
        ObjectPath<'a>,
    );

    let bus = acquire_bus(c)?;
    let reply = bus_call_method(&bus, &BUS_PORTABLE_MGR, "ListImages", &())
        .map_err(call_failed("Failed to list images".into()))?;
    let images: Vec<Image> = reply.read().map_err(bus_log_parse_error)?;

    let mut table = Table::new(&["name", "type", "ro", "crtime", "mtime", "usage", "state"]);
    for (name, kind, ro, crtime, mtime, usage, state, _) in images {
        let mut ro_cell = Cell::boolean(ro);
        if ro {
            ro_cell = ro_cell.color(ansi_highlight_red());
        }
        let mut state_cell = Cell::string(state);
        if state != "detached" {
            state_cell = state_cell.color(ansi_highlight_green());
        }
        table.add_many([
            Cell::string(name),
            Cell::string(kind),
            ro_cell,
            Cell::new(CellData::Timestamp(crtime)),
            Cell::new(CellData::Timestamp(mtime)),
            Cell::new(CellData::Size(usage)),
            state_cell,
        ]);
    }

    if !table.is_empty() {
        table.set_sort(&[0]);
        table.set_header(c.legend);
        table.print_or_warn()?;
    }
    if c.legend {
        if table.is_empty() {
            out!("No images.\n");
        } else {
            out!("\n{} images listed.\n", table.rows() - 1);
        }
    }
    Ok(0)
}

/// `$PORTABLE_PREFIXES` of the image, empty if there are none or it cannot be read.
fn determine_matches_from_os_release(bus: &Bus, image: &str) -> Result<Vec<String>> {
    let reply = match bus_call_method(bus, &BUS_PORTABLE_MGR, "GetImageOSRelease", &(image,)) {
        Ok(reply) => reply,
        Err(e) => {
            log_debug_errno_field!(
                e,
                "Failed to inspect image os-release: {}",
                e.bus_error_message()
            );
            return Ok(Vec::new());
        }
    };
    let fields: Vec<sd_bus::DictEntry<&str, &str>> = reply.read().map_err(bus_log_parse_error)?;
    let mut matches = Vec::new();
    for sd_bus::DictEntry(key, value) in fields {
        if key != "PORTABLE_PREFIXES" {
            continue;
        }
        let split: Vec<String> = value.split_ascii_whitespace().map(str::to_owned).collect();
        if !split
            .iter()
            .all(|p| string_is_safe(p, StringSafeFlags::FILENAME_PART))
        {
            log_error!("Invalid PORTABLE_PREFIXES= entry in image os-release, refusing.");
            return Err(Errno::EINVAL);
        }
        matches = split;
    }
    Ok(matches)
}

fn make_get_image_metadata_message(
    c: &Context,
    bus: &Bus,
    image: &str,
    matches: &[String],
) -> Result<Message> {
    let method = c.method("GetImageMetadata");
    let mut m = new_call(bus, &BUS_PORTABLE_MGR, &method)?;
    append(&mut m, image)?;
    attach_extensions_to_message(c, &mut m, &method)?;
    append(&mut m, matches)?;
    if c.with_extensions() {
        append(&mut m, &if c.force { PORTABLE_FORCE_EXTENSION } else { 0 })?;
    }
    Ok(m)
}

fn log_image_metadata_error(e: Error) -> Errno {
    call_failed("Failed to inspect image metadata".into())(e)
}

fn get_image_metadata(c: &Context, bus: &Bus, image: &str, matches: &[String]) -> Result<Message> {
    let m = make_get_image_metadata_message(c, bus, image, matches)?;
    bus.call(m, 0).map_err(log_image_metadata_error)
}

fn print_file(title: &str, data: &[u8], nl: &mut bool) {
    if std::mem::replace(nl, true) {
        out!("\n");
    }
    out!("{}-- {title} --{}\n", ansi_highlight(), ansi_normal());
    let mut stdout = sd_basic::stdio::stdout();
    let _ = stdout.write_all(data);
    let _ = stdout.flush();
}

fn print_extension_release(name: &str, data: &[u8]) -> Result {
    let keys = [
        "SYSEXT_ID",
        "SYSEXT_VERSION_ID",
        "SYSEXT_BUILD_ID",
        "SYSEXT_IMAGE_ID",
        "SYSEXT_IMAGE_VERSION",
        "SYSEXT_SCOPE",
        "SYSEXT_LEVEL",
        "SYSEXT_PRETTY_NAME",
        "CONFEXT_ID",
        "CONFEXT_VERSION_ID",
        "CONFEXT_BUILD_ID",
        "CONFEXT_IMAGE_ID",
        "CONFEXT_IMAGE_VERSION",
        "CONFEXT_SCOPE",
        "CONFEXT_LEVEL",
        "CONFEXT_PRETTY_NAME",
        "ID",
        "VERSION_ID",
        "PORTABLE_PRETTY_NAME",
        "PORTABLE_PREFIXES",
    ];
    let values = parse_env_data(data, name, keys)
        .map_err(|e| log_error_errno!(e, "Failed to parse extension release from '{name}'"))?;
    // The first one of several that is set.
    let get = |wanted: &[&str]| {
        wanted
            .iter()
            .find_map(|w| values[keys.iter().position(|k| k == w)?].as_deref())
    };

    let pretty_os = get(&["SYSEXT_PRETTY_NAME", "CONFEXT_PRETTY_NAME"]);
    let id = strna(get(&[
        "SYSEXT_ID",
        "SYSEXT_IMAGE_ID",
        "CONFEXT_ID",
        "CONFEXT_IMAGE_ID",
    ]));
    let version = strna(get(&[
        "SYSEXT_VERSION_ID",
        "SYSEXT_IMAGE_VERSION",
        "SYSEXT_BUILD_ID",
        "CONFEXT_VERSION_ID",
        "CONFEXT_IMAGE_VERSION",
        "CONFEXT_BUILD_ID",
    ]));
    let image = match pretty_os {
        Some(pretty_os) => format!("{pretty_os} ({id} {version})"),
        None => format!("ID: {id} Version: {version}"),
    };
    out!("Extension:\n\t{name}\n");
    for (what, value) in [
        (
            "Extension Scope",
            strna(get(&["SYSEXT_SCOPE", "CONFEXT_SCOPE"])),
        ),
        (
            "Extension Compatibility Level",
            strna(get(&["SYSEXT_LEVEL", "CONFEXT_LEVEL"])),
        ),
        ("Extension Compatibility OS", strna(get(&["ID"]))),
        (
            "Extension Compatibility OS Version",
            strna(get(&["VERSION_ID"])),
        ),
        ("Portable Service", strna(get(&["PORTABLE_PRETTY_NAME"]))),
        ("Portable Prefixes", strna(get(&["PORTABLE_PREFIXES"]))),
        ("Extension Image", &image),
    ] {
        out!("\t{what}:\n\t\t{value}\n");
    }
    Ok(())
}

/// The next array of names with contents.
fn read_files(reply: &Message) -> Result<Vec<sd_bus::DictEntry<&str, &[u8]>>> {
    reply.read().map_err(bus_log_parse_error)
}

/// Falls back to the prefixes that the image itself names if there are no units with that of its name.
fn get_image_metadata_or_fallback(
    c: &Context,
    bus: &Bus,
    args: &[String],
    image: &str,
) -> Result<Message> {
    let matches = determine_matches(c, &args[1], &args[2..], true)?;
    let m = make_get_image_metadata_message(c, bus, image, &matches)?;
    let e = match bus.call(m, 0) {
        Ok(reply) => return Ok(reply),
        Err(e) => e,
    };
    if args.len() > 2 || !e.has_name(BUS_ERROR_NO_MATCHING_UNIT_FILES) {
        return Err(log_image_metadata_error(e));
    }
    let fallback_matches = determine_matches_from_os_release(bus, image)?;
    if fallback_matches.is_empty() {
        return Err(log_image_metadata_error(e));
    }
    if !c.quiet {
        log_info!(
            "(No matching unit files found with the image name prefix, retrying with PORTABLE_PREFIXES= from os-release.)"
        );
    }
    log_unit_file_matches(c, &fallback_matches);
    get_image_metadata(c, bus, image, &fallback_matches)
}

fn verb_inspect_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let image = determine_image(c, &args[1], false)?;
    let bus = acquire_bus(c)?;
    c.open_agent();
    let reply = get_image_metadata_or_fallback(c, &bus, args, &image)?;

    let path: &str = reply.read().map_err(bus_log_parse_error)?;
    let data: &[u8] = reply.read().map_err(bus_log_parse_error)?;
    pager_open(c.pager_flags);

    let mut nl = false;
    if c.cat {
        print_file("OS Release:", data, &mut nl);
    } else {
        let [pretty_portable, pretty_os] = parse_env_data(
            data,
            "/etc/os-release",
            ["PORTABLE_PRETTY_NAME", "PRETTY_NAME"],
        )
        .map_err(|e| log_error_errno!(e, "Failed to parse /etc/os-release"))?;
        out!(
            "Image:\n\t{path}\nPortable Service:\n\t{}\nOperating System:\n\t{}\n",
            strna(pretty_portable.as_deref()),
            strna(pretty_os.as_deref())
        );
    }

    if c.with_extensions() {
        // One for each of the extensions we named.
        for sd_bus::DictEntry(name, data) in read_files(&reply)? {
            if c.cat {
                print_file(&format!("Extension Release: {name}"), data, &mut nl);
            } else {
                print_extension_release(name, data)?;
            }
        }
    }

    let units = read_files(&reply)?;
    if !c.cat && !units.is_empty() {
        out!("Unit files:\n");
    }
    for sd_bus::DictEntry(name, data) in units {
        if c.cat {
            print_file(&format!("Unit file: {name}"), data, &mut nl);
        } else {
            out!("\t{name}\n");
        }
    }
    Ok(0)
}

/// Type, path and source, the latter being empty if there is none.
type Change<'a> = (&'a str, &'a str, &'a str);

fn read_changes(m: &Message) -> Result<Vec<Change<'_>>> {
    m.read().map_err(bus_log_parse_error)
}

/// Prints the next list, unless we are to be quiet, in which case it is not read either.
fn print_changes(c: &Context, m: &Message) -> Result {
    if c.quiet {
        return Ok(());
    }
    let arrow = glyph(Glyph::ArrowRight);
    for (kind, path, source) in read_changes(m)? {
        match kind {
            "symlink" => log_info!("Created symlink {path} {arrow} {source}."),
            "copy" if source.is_empty() => log_info!("Copied {path}."),
            "copy" => log_info!("Copied {source} {arrow} {path}."),
            "unlink" => log_info!("Removed {path}."),
            "write" => log_info!("Written {path}."),
            "mkdir" => log_info!("Created directory {path}."),
            _ => log_error!("Unexpected change: {kind}/{path}/{source}"),
        }
    }
    Ok(())
}

fn maybe_enable_disable(c: &Context, bus: &Bus, path: &str, enable: bool) -> Result {
    if !c.enable {
        return Ok(());
    }
    let mut flags = UnitFileFlags::PORTABLE;
    flags.set(UnitFileFlags::RUNTIME, c.runtime);
    let method = if enable {
        "EnableUnitFilesWithFlags"
    } else {
        "DisableUnitFilesWithFlags"
    };
    let what = if enable { "enable" } else { "disable" };
    let reply = bus_call_method(
        bus,
        &BUS_SYSTEMD_MGR,
        method,
        &([path], u64::from(flags.bits())),
    )
    .map_err(call_failed(format!(
        "Failed to {what} the portable service {path}"
    )))?;
    if enable {
        reply.skip(Some("b")).map_err(bus_log_parse_error)?;
    }
    let _ = bus_deserialize_and_dump_unit_file_changes(&reply, c.quiet);
    Ok(())
}

fn queued(c: &Context, job: &str, method: &str, unit: &str, wait: &mut Option<BusWaitForJobs>) {
    if !c.quiet {
        log_info!("Queued {job} to call {method} on portable service {unit}.");
    }
    if let Some(wait) = wait {
        bus_wait_for_jobs_add(wait, job);
    }
}

fn maybe_start_stop_restart(
    c: &Context,
    bus: &Bus,
    name: &str,
    method: &str,
    wait: &mut Option<BusWaitForJobs>,
) -> Result {
    let reply =
        bus_call_method(bus, &BUS_SYSTEMD_MGR, method, &(name, "replace")).map_err(call_failed(
            format!("Failed to call {method} on the portable service {name}"),
        ))?;
    let job: ObjectPath = reply.read().map_err(bus_log_parse_error)?;
    queued(c, &job.0, method, name, wait);
    Ok(())
}

fn maybe_start_stop_restart_units(
    c: &Context,
    bus: &Bus,
    names: &[String],
    job_type: &str,
    wait: &mut Option<BusWaitForJobs>,
) -> Result {
    if !c.now {
        return Ok(());
    }
    let method = match job_type {
        "start" => "StartUnit",
        "stop" => "StopUnit",
        _ => "RestartUnit",
    };
    // Templates cannot be started, which would only result in an error.
    let units: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| !unit_name_is_valid(n, UnitNameFlags::TEMPLATE))
        .collect();
    if units.is_empty() {
        return Ok(());
    }

    // One transaction for all of them. Managers that do not have that, or do not like something about it, are asked for
    // each unit.
    type Job<'a> = (u32, ObjectPath<'a>, &'a str, ObjectPath<'a>, &'a str);
    match bus_call_method(
        bus,
        &BUS_SYSTEMD_MGR,
        "EnqueueUnitJobMany",
        &(&units[..], job_type, "replace", 0u64),
    ) {
        Ok(reply) => {
            for (_, path, unit_id, _, _) in reply.read::<Vec<Job>>().map_err(bus_log_parse_error)? {
                queued(c, &path.0, method, unit_id, wait);
            }
            Ok(())
        }
        Err(e) if e.has_names(&[SD_BUS_ERROR_UNKNOWN_METHOD, SD_BUS_ERROR_INVALID_ARGS]) => {
            log_debug_errno_field!(
                e,
                "EnqueueUnitJobMany() not supported ({}), falling back to per-unit calls.",
                e.bus_error_message()
            );
            for unit in units {
                let _ = maybe_start_stop_restart(c, bus, unit, method, wait);
            }
            Ok(())
        }
        Err(e) => Err(call_failed(
            "Failed to enqueue jobs for portable services".into(),
        )(e)),
    }
}

fn watch_jobs(bus: &Bus) -> Result<BusWaitForJobs> {
    bus_wait_for_jobs_new(bus).map_err(|e| log_error_errno!(e, "Could not watch jobs"))
}

/// Upstream passes its --quiet as the flags, and thus only complains about failed jobs if it is set. Everybody else gets the
/// error without a message.
fn wait_for_jobs(c: &Context, wait: &mut BusWaitForJobs) -> Result {
    bus_wait_for_jobs(wait, WaitJobsFlags::from_bits_truncate(c.quiet.into()), &[])
}

fn file_name(path: &str) -> Result<String> {
    path_extract_filename(path)
        .map_err(|e| log_error_errno!(e, "Failed to extract file name from '{path}'"))
}

/// Enables the units of the next list that were attached, and returns their names.
fn enable_attached(c: &Context, bus: &Bus, reply: &Message) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for (kind, path, _) in read_changes(reply)? {
        if matches!(kind, "symlink" | "copy") && is_portable_managed(path) {
            let _ = maybe_enable_disable(c, bus, path, true);
            names.push(file_name(path)?);
        }
    }
    Ok(names)
}

fn maybe_enable_start(c: &Context, bus: &Bus, reply: &Message) -> Result {
    if !c.enable && !c.now {
        return Ok(());
    }
    let mut wait = if c.no_block {
        None
    } else {
        Some(watch_jobs(bus)?)
    };
    reply.rewind(true)?;
    let start_names = enable_attached(c, bus, reply)?;
    let _ = maybe_start_stop_restart_units(c, bus, &start_names, "start", &mut wait);
    wait.as_mut().map_or(Ok(()), |wait| wait_for_jobs(c, wait))
}

fn maybe_stop_enable_restart(c: &Context, bus: &Bus, reply: &Message) -> Result {
    if !c.enable && !c.now {
        return Ok(());
    }
    let mut wait = if c.no_block {
        None
    } else {
        Some(watch_jobs(bus)?)
    };
    reply.rewind(true)?;

    // The first list has what is gone, and not only attached again.
    let mut stop_names = Vec::new();
    for (kind, path, _) in read_changes(reply)? {
        if kind == "unlink" && is_portable_managed(path) && c.now {
            stop_names.push(file_name(path)?);
        }
    }
    let _ = maybe_start_stop_restart_units(c, bus, &stop_names, "stop", &mut wait);

    let restart_names = enable_attached(c, bus, reply)?;
    let _ = maybe_start_stop_restart_units(c, bus, &restart_names, "restart", &mut wait);
    wait.as_mut().map_or(Ok(()), |wait| wait_for_jobs(c, wait))
}

fn maybe_clean_units(c: &Context, bus: &Bus, units: &[String]) -> Result {
    if !c.clean {
        return Ok(());
    }
    for name in units {
        bus_call_method(
            bus,
            &BUS_SYSTEMD_MGR,
            "CleanUnit",
            &(name, ["all", "fdstore"]),
        )
        .map_err(call_failed(format!(
            "Failed to call CleanUnit on portable service {name}"
        )))?;
    }
    Ok(())
}

fn maybe_stop_disable_clean(c: &Context, bus: &Bus, image: &str, args: &[String]) -> Result {
    if !c.enable && !c.now && !c.clean {
        return Ok(());
    }
    let matches = determine_matches(c, &args[1], &args[2..], true)?;
    let mut wait = Some(watch_jobs(bus)?);
    let reply = get_image_metadata(c, bus, image, &matches)?;
    let skipped = if c.with_extensions() {
        "saya{say}"
    } else {
        "say"
    };
    reply.skip(Some(skipped)).map_err(bus_log_parse_error)?;
    let units: Vec<String> = read_files(&reply)?
        .into_iter()
        .map(|sd_bus::DictEntry(name, _)| name.to_owned())
        .collect();

    let _ = maybe_start_stop_restart_units(c, bus, &units, "stop", &mut wait);
    for name in &units {
        let _ = maybe_enable_disable(c, bus, name, false);
    }
    // What is still running cannot be detached, and its files are in use, so this blocks in any case.
    if let Some(wait) = &mut wait {
        wait_for_jobs(c, wait)?;
    }
    let _ = maybe_clean_units(c, bus, &units);
    Ok(())
}

fn attach_reattach_image(args: &[String], c: &Context, name: &str) -> Result<i32> {
    let image = determine_image(c, &args[1], false)?;
    let matches = determine_matches(c, &args[1], &args[2..], false)?;
    let bus = acquire_bus(c)?;
    c.open_agent();

    let method = c.method(name);
    let mut m = new_call(&bus, &BUS_PORTABLE_MGR, &method)?;
    append(&mut m, &image)?;
    attach_extensions_to_message(c, &mut m, &method)?;
    append(&mut m, &matches)?;
    append(&mut m, &c.profile)?;
    if c.with_extensions() {
        append(&mut m, &c.copy_mode)?;
        append(&mut m, &c.attach_flags())?;
    } else {
        append(&mut m, &c.runtime)?;
        append(&mut m, &c.copy_mode)?;
    }
    let reply = bus
        .call(m, 0)
        .map_err(call_failed(format!("{method} failed")))?;

    maybe_reload(c, &bus);
    let _ = print_changes(c, &reply);
    if name == "AttachImage" {
        let _ = maybe_enable_start(c, &bus, &reply);
    } else {
        // What was removed came first, now there is what was changed or added.
        let _ = print_changes(c, &reply);
        let _ = maybe_stop_enable_restart(c, &bus, &reply);
    }
    Ok(0)
}

fn verb_attach_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    attach_reattach_image(args, c, "AttachImage")
}

fn verb_reattach_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    attach_reattach_image(args, c, "ReattachImage")
}

fn verb_detach_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let image = determine_image(c, &args[1], true)?;
    let bus = acquire_bus(c)?;
    c.open_agent();
    let _ = maybe_stop_disable_clean(c, &bus, &image, args);

    let method = c.method("DetachImage");
    let mut m = new_call(&bus, &BUS_PORTABLE_MGR, &method)?;
    append(&mut m, &image)?;
    attach_extensions_to_message(c, &mut m, &method)?;
    if c.with_extensions() {
        append(&mut m, &c.attach_flags())?;
    } else {
        append(&mut m, &c.runtime)?;
    }
    let reply = bus
        .call(m, 0)
        .map_err(call_failed(format!("{method} failed")))?;

    maybe_reload(c, &bus);
    let _ = print_changes(c, &reply);
    Ok(0)
}

fn verb_is_image_attached(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let image = determine_image(c, &args[1], true)?;
    let bus = acquire_bus(c)?;

    // --force makes no difference here.
    let with_extensions = !c.extension_images.is_empty();
    let method = if with_extensions {
        "GetImageStateWithExtensions"
    } else {
        "GetImageState"
    };
    let mut m = new_call(&bus, &BUS_PORTABLE_MGR, method)?;
    append(&mut m, &image)?;
    attach_extensions_to_message(c, &mut m, method)?;
    if with_extensions {
        append(&mut m, &0u64)?;
    }
    let reply = bus
        .call(m, 0)
        .map_err(call_failed(format!("{method} failed")))?;
    let state: &str = reply.read()?;
    if !c.quiet {
        out!("{state}\n");
    }
    Ok((state == "detached").into())
}

fn verb_read_only_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let b = match args.get(2) {
        Some(s) => parse_boolean(s)
            .map_err(|e| log_error_errno_field!(e, "Failed to parse boolean argument: {s}"))?,
        None => true,
    };
    let image = determine_image(c, &args[1], false)?;
    let bus = acquire_bus(c)?;
    c.open_agent();
    bus_call_method(&bus, &BUS_PORTABLE_MGR, "MarkImageReadOnly", &(&image, b))
        .map_err(call_failed("Could not mark image read-only".into()))?;
    Ok(0)
}

fn verb_remove_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    c.open_agent();
    for arg in &args[1..] {
        let image = determine_image(c, arg, false)?;
        let mut m = new_call(&bus, &BUS_PORTABLE_MGR, "RemoveImage")?;
        append(&mut m, &image)?;
        // This can take a while.
        bus.call(m, USEC_INFINITY)
            .map_err(call_failed("Could not remove image".into()))?;
    }
    Ok(0)
}

fn verb_set_limit(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    c.open_agent();
    let last = args.last().map_or("", String::as_str);
    let limit = match last {
        "-" | "none" | "infinity" => u64::MAX,
        s => parse_size(s, 1024).inspect_err(|e| {
            log_error_errno_field!(e, "Failed to parse size: {s}");
        })?,
    };
    let r = if args.len() > 2 {
        let image = determine_image(c, &args[1], false)?;
        bus_call_method(&bus, &BUS_PORTABLE_MGR, "SetImageLimit", &(&image, limit))
    } else {
        // That of the pool, i.e. of all images together.
        bus_call_method(&bus, &BUS_PORTABLE_MGR, "SetPoolLimit", &(limit,))
    };
    r.map_err(call_failed("Could not set limit".into()))?;
    Ok(0)
}

fn dump_profiles(c: &Context) -> Result {
    let bus = acquire_bus(c)?;
    let l: Vec<String> = bus_get_property_value(&bus, &BUS_PORTABLE_MGR, "Profiles")
        .map_err(call_failed("Failed to acquire list of profiles".into()))?;
    if c.legend {
        log_info!("Available unit profiles:");
    }
    for i in l {
        out!("{i}\n");
    }
    Ok(())
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Context, Vec<String>)>> {
    let mut c = Context {
        pager_flags: PagerFlags::empty(),
        legend: true,
        ask_password: true,
        quiet: false,
        profile: "default".into(),
        copy_mode: String::new(),
        runtime: false,
        reload: true,
        cat: false,
        transport: BusTransport::Local,
        host: None,
        enable: false,
        now: false,
        no_block: false,
        extension_images: Vec::new(),
        force: false,
        clean: false,
        runtime_scope: RuntimeScope::System,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(Some(c.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => c.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => c.legend = false,
            "no-ask-password" => c.ask_password = false,
            "host" => {
                c.transport = BusTransport::Remote;
                c.host = Some(opts.arg().into());
            }
            "machine" => {
                c.host = Some(parse_machine_argument(opts.arg())?);
                c.transport = BusTransport::Machine;
            }
            "quiet" => c.quiet = true,
            "profile" => match opts.arg() {
                "help" => return dump_profiles(&c).map(|()| None),
                p if !filename_is_valid(p) => {
                    log_error!("Profile name '{p}' is not valid.");
                    return Err(Errno::EINVAL);
                }
                p => c.profile = p.into(),
            },
            "copy" => match opts.arg() {
                "auto" => c.copy_mode = String::new(),
                mode @ ("copy" | "symlink" | "mixed") => c.copy_mode = mode.into(),
                "help" => {
                    out!("auto\ncopy\nsymlink\nmixed\n\n");
                    return Ok(None);
                }
                mode => {
                    log_error!("Failed to parse --copy= argument: {mode}");
                    return Err(Errno::EINVAL);
                }
            },
            "runtime" => c.runtime = true,
            "no-reload" => c.reload = false,
            "cat" => c.cat = true,
            "enable" => c.enable = true,
            "now" => c.now = true,
            "no-block" => c.no_block = true,
            "extension" => c.extension_images.push(opts.arg().into()),
            "force" => c.force = true,
            "clean" => c.clean = true,
            "user" => c.runtime_scope = RuntimeScope::User,
            "system" => c.runtime_scope = RuntimeScope::System,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    Ok(Some((c, opts.args())))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some((mut c, args)) = parse_argv(argv)? else {
        return Ok(0);
    };
    CLI.dispatch_verb(&args, &mut c)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_of_image_name() {
        let t = |path: &str| extract_prefix(path);
        for path in [
            "/a/foobar",
            "foobar_47.11.raw",
            "/x/foobar.raw",
            "foobar.raw.v",
            "foobar.v",
            "/x/foobar_1",
        ] {
            assert_eq!(t(path).as_deref(), Ok("foobar"), "{path}");
        }
        assert_eq!(t("foo-bar.baz").as_deref(), Ok("foo-bar.baz"));
        for path in ["/a/foo:bar", "_1.raw", ".raw", "f\\oo"] {
            assert_eq!(t(path), Err(Errno::EINVAL), "{path}");
        }
    }

    #[test]
    fn managed_units() {
        assert!(is_portable_managed(
            "/run/systemd/system.attached/a@.socket"
        ));
        assert!(!is_portable_managed(
            "/run/systemd/system.attached/a.service.d/20-portable.conf"
        ));
        assert!(!is_portable_managed("a.mount"));
    }
}
