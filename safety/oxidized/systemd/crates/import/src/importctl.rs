//! importctl: `src/import/importctl.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::ansi_color::{ansi_highlight_green, ansi_highlight_red};
use sd_basic::log::{LOG_INFO, program_name};
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::parse_util::{parse_boolean, safe_atou};
use sd_basic::path_util::path_split_prefix_filename;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::string_util::empty_or_dash;
use sd_basic::web_util::{file_url_is_valid, http_url_is_valid};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_full, log_info};
use sd_bus::bus_util::{
    BusTransport, bus_connect_transport, bus_log_connect_error, bus_log_parse_error,
};
use sd_bus::names::SD_BUS_ERROR_UNKNOWN_METHOD;
use sd_bus::{Bus, EncodeArgs, Message, ObjectPath};
use sd_bus_shared::bus_event::bus_attach_event;
use sd_bus_shared::bus_locator::{
    BUS_IMPORT_MGR, bus_call_method, bus_match_signal_async, bus_message_new_method_call,
};
use sd_bus_shared::bus_util::{bus_log_create_error, is_disconnected};
use sd_bus_shared::parse_argument::parse_machine_argument;
use sd_event::{EventLoop, HasEventLoop, PRIORITY_NORMAL};
use sd_machine_shared::discover_image::image_root_pick;
use sd_shared::event_util::{HasExit, event_add_signal, event_exit, event_loop};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::import_util::{
    ImportVerify, import_url_last_component, raw_strip_suffixes, tar_strip_suffixes,
};
use sd_shared::libarchive_util::setlocale_from_environment;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, JSON, LOWERCASE_J, MACHINE, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER,
    Opt, VERSION, option, option_long, option_short,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::parse_json_argument;
use sd_shared::pretty_print::{clear_progress_bar, draw_progress_bar};
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb, verb_default_noarg,
    verb_noarg,
};
use sd_varlink::json::FormatFlags;
use systemd_import::import_common::ImportFlags;
use systemd_import::oci_util::oci_ref_parse;

const PROGRESS_PREFIX: Option<&str> = Some("Total:");

struct Args {
    pager_flags: PagerFlags,
    legend: bool,
    transport: BusTransport,
    host: Option<String>,
    import_flags: ImportFlags,
    /// Which flags were set explicitly, on or off.
    import_flags_mask: ImportFlags,
    quiet: bool,
    ask_password: bool,
    verify: ImportVerify,
    format: Option<String>,
    json_format_flags: FormatFlags,
    image_class: Option<ImageClass>,
    runtime_scope: RuntimeScope,
    bus: Option<Bus>,
}

impl Args {
    fn bus(&self) -> Result<&Bus> {
        self.bus.as_ref().ok_or(Errno::ENOTCONN)
    }

    fn open_polkit_agent(&self) {
        let _ =
            polkit_agent_open_if_enabled(self.transport == BusTransport::Local, self.ask_password);
    }

    fn settle_image_class(&mut self) -> Result<ImageClass> {
        let Some(class) = self.image_class else {
            let mut j = Vec::new();
            for class in ImageClass::ALL {
                let root = image_root_pick(self.runtime_scope, *class, false)
                    .map_err(|e| log_error_errno!(e, "Failed to pick image root"))?;
                j.push(format!("{class} (downloads to {root}/)"));
            }
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "No image class specified, retry with --class= set to one of: {}.",
                j.join(", ")
            ));
        };

        // Other than sysext, confext and portable, machine images are typically modified, so the original is kept.
        if !self
            .import_flags_mask
            .contains(ImportFlags::PULL_KEEP_DOWNLOAD)
        {
            self.import_flags.set(
                ImportFlags::PULL_KEEP_DOWNLOAD,
                class == ImageClass::Machine,
            );
        }
        Ok(class)
    }

    fn new_call<T: EncodeArgs>(&self, member: &str, args: &T) -> Result<Message> {
        let mut m = bus_message_new_method_call(self.bus()?, &BUS_IMPORT_MGR, member)
            .map_err(bus_log_create_error)?;
        m.append_args(args).map_err(bus_log_create_error)?;
        Ok(m)
    }
}

/// While a transfer is running.
struct Context {
    event: EventLoop<Self>,
    exit_code: Option<i32>,
    quiet: bool,
    object_path: Option<String>,
    progress: f64,
}

impl HasEventLoop for Context {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for Context {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }
}

impl Context {
    fn clear_progress(&self) {
        if !self.quiet {
            clear_progress_bar(PROGRESS_PREFIX);
        }
    }

    fn draw_progress(&self) {
        if !self.quiet {
            draw_progress_bar(PROGRESS_PREFIX, self.progress * 100.0);
        }
    }

    fn match_log_message(&self, m: &Message) -> Result {
        if self.object_path.as_deref() != m.path() {
            return Ok(());
        }
        let (priority, line): (u32, &str) = m.read_args()?;
        let priority = priority as i32;
        if self.quiet && priority & libc::LOG_PRIMASK >= LOG_INFO {
            return Ok(());
        }
        self.clear_progress();
        log_full!(priority, "{line}");
        self.draw_progress();
        Ok(())
    }

    fn match_progress_update(&mut self, m: &Message) -> Result {
        if self.object_path.as_deref() == m.path() {
            self.progress = m.read()?;
            self.draw_progress();
        }
        Ok(())
    }

    fn match_transfer_removed(&mut self, m: &Message) -> Result {
        self.clear_progress();
        let (_, path, result): (u32, ObjectPath, &str) = m.read_args()?;
        if self.object_path.as_deref() == Some(&*path) {
            event_exit(self, i32::from(result != "done"));
        }
        Ok(())
    }

    fn on_message(&mut self, m: &Message) {
        let transfer = |member| m.is_signal(Some("org.freedesktop.import1.Transfer"), Some(member));
        let r = if m.is_signal(Some(BUS_IMPORT_MGR.interface), Some("TransferRemoved")) {
            self.match_transfer_removed(m)
        } else if transfer("LogMessage") {
            self.match_log_message(m)
        } else if transfer("ProgressUpdate") {
            self.match_progress_update(m)
        } else {
            if is_disconnected(m) {
                event_exit(self, libc::EXIT_FAILURE);
            }
            Ok(())
        };
        if let Err(e) = r {
            bus_log_parse_error(e);
        }
    }
}

/// Starts the transfer and follows it to its end.
fn transfer_image_common(args: &Args, m: Message) -> Result<i32> {
    args.open_polkit_agent();

    let event = EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to get event loop"))?;
    let mut c = Context {
        event,
        exit_code: None,
        quiet: args.quiet,
        object_path: None,
        progress: 0.0,
    };
    let bus = args.bus()?;
    let handler = Rc::new(|c: &mut Context, _: &Bus, m: &Message| c.on_message(m));
    let _attached = bus_attach_event(&mut c, bus, PRIORITY_NORMAL, handler)
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;

    let no_match = |e| log_error_errno!(e, "Failed to request match");
    bus_match_signal_async(bus, &BUS_IMPORT_MGR, "TransferRemoved").map_err(no_match)?;
    for member in ["LogMessage", "ProgressUpdate"] {
        let rule = format!(
            "type='signal',sender='org.freedesktop.import1',\
             interface='org.freedesktop.import1.Transfer',member='{member}'"
        );
        bus.add_match_async(&rule).map_err(no_match)?;
    }

    let reply = bus.call(m, 0).map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Failed to transfer image: {}",
            e.bus_error_message()
        )
    })?;
    let (id, path): (u32, ObjectPath) = reply.read_args().map_err(bus_log_parse_error)?;
    c.object_path = Some(path.to_string());

    if !args.quiet {
        clear_progress_bar(PROGRESS_PREFIX);
        log_info!("Enqueued transfer job {id}. Press C-c to continue download in background.");
        draw_progress_bar(PROGRESS_PREFIX, c.progress);
    }

    let _ = event_add_signal(
        &mut c.event,
        &[libc::SIGINT, libc::SIGTERM],
        move |c: &mut Context, _| {
            c.clear_progress();
            if !c.quiet {
                log_info!(
                    "Continuing download in the background. Use \"{} cancel-transfer {id}\" to abort transfer.",
                    program_name()
                );
            }
            event_exit(c, libc::EINTR);
            Ok(())
        },
    );

    let r = event_loop(&mut c).map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    if r == 0 {
        Ok(0)
    } else {
        Err(Errno::from_raw(r))
    }
}

fn not_a_suitable_name(local: &str) -> Errno {
    log_error_synthetic!(
        Errno::EINVAL,
        "Local name {local} is not a suitable image name."
    )
}

/// What upstream says if there is nothing left without the suffixes.
fn out_of_memory() -> Errno {
    sd_basic::log_oom!()
}

/// What to download, and the name to give it, if there is to be one.
fn parse_pull_arguments(
    argv: &[String],
    strip_suffixes: fn(&str) -> Result<String>,
) -> Result<(&str, Option<String>)> {
    let remote = argv[1].as_str();
    if !http_url_is_valid(remote) && !file_url_is_valid(remote) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "URL '{remote}' is not valid."
        ));
    }
    let local = match argv.get(2) {
        Some(local) => local.clone(),
        None => import_url_last_component(remote)
            .map_err(|e| log_error_errno!(e, "Failed to get final component of URL"))?,
    };
    if empty_or_dash(&local) {
        return Ok((remote, None));
    }
    let local = strip_suffixes(&local).map_err(|_e| out_of_memory())?;
    if !image_name_is_valid(&local) {
        return Err(not_a_suitable_name(&local));
    }
    Ok((remote, Some(local)))
}

fn pull(
    argv: &[String],
    args: &mut Args,
    method: &str,
    strip_suffixes: fn(&str) -> Result<String>,
) -> Result<i32> {
    let class = args.settle_image_class()?;
    let (remote, local) = parse_pull_arguments(argv, strip_suffixes)?;
    let (local, verify) = (local.as_deref(), args.verify.as_str());
    let m = if class == ImageClass::Machine && (args.import_flags - ImportFlags::FORCE).is_empty() {
        let force = args.import_flags.contains(ImportFlags::FORCE);
        args.new_call(method, &(remote, local, verify, force))?
    } else {
        let flags = args.import_flags
            & (ImportFlags::FORCE | ImportFlags::READ_ONLY | ImportFlags::PULL_KEEP_DOWNLOAD);
        args.new_call(
            &format!("{method}Ex"),
            &(remote, local, class.as_str(), verify, flags.bits()),
        )?
    };
    transfer_image_common(args, m)
}

fn verb_pull_tar(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    pull(argv, args, "PullTar", tar_strip_suffixes)
}

fn verb_pull_raw(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    pull(argv, args, "PullRaw", |l| Ok(raw_strip_suffixes(l)))
}

fn verb_pull_oci(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let class = args.settle_image_class()?;
    let remote = argv[1].as_str();
    let image = match oci_ref_parse(remote) {
        Ok(r) => r.image,
        Err(e) => {
            return Err(log_error_synthetic!(e, "Ref '{remote}' is not valid."));
        }
    };
    let local = match argv.get(2) {
        Some(local) => local.clone(),
        None => sd_basic::path_util::path_extract_filename(&image)
            .map_err(|e| log_error_errno!(e, "Failed to get final component of reference"))?,
    };
    let local = Some(local.as_str()).filter(|l| !empty_or_dash(l));
    if let Some(local) = local
        && !image_name_is_valid(local)
    {
        return Err(not_a_suitable_name(local));
    }
    let flags = args.import_flags & (ImportFlags::FORCE | ImportFlags::READ_ONLY);
    let m = args.new_call("PullOci", &(remote, local, class.as_str(), flags.bits()))?;
    transfer_image_common(args, m)
}

/// Where the image comes from, unless it is standard input, and the name to give it.
fn parse_import_arguments(argv: &[String], directory: bool) -> Result<(Option<&str>, String)> {
    let given = |i: usize| {
        argv.get(i)
            .map(String::as_str)
            .filter(|s| !empty_or_dash(s))
    };
    let path = given(1);
    let local = if argv.len() >= 3 {
        given(2).map(str::to_owned)
    } else if let Some(path) = path {
        let (_, name, is_directory) = path_split_prefix_filename(path)
            .map_err(|e| log_error_errno!(e, "Cannot extract container name from filename"))?;
        if is_directory && !directory {
            return Err(log_error_synthetic!(
                Errno::EISDIR,
                "Path '{path}' refers to directory, but we need a regular file."
            ));
        }
        Some(name)
    } else {
        None
    };
    let local = local
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Need either path or local name."))?;
    Ok((path, local))
}

fn import(
    args: &Args,
    method: &str,
    class: ImageClass,
    fd: BorrowedFd,
    local: &str,
) -> Result<i32> {
    let flags = args.import_flags & (ImportFlags::FORCE | ImportFlags::READ_ONLY);
    let m = if class == ImageClass::Machine && flags == args.import_flags {
        let force = flags.contains(ImportFlags::FORCE);
        let read_only = flags.contains(ImportFlags::READ_ONLY);
        args.new_call(method, &(fd, local, force, read_only))?
    } else {
        args.new_call(
            &format!("{method}Ex"),
            &(fd, local, class.as_str(), flags.bits()),
        )?
    };
    transfer_image_common(args, m)
}

fn import_file(
    argv: &[String],
    args: &mut Args,
    method: &str,
    strip_suffixes: fn(&str) -> Result<String>,
) -> Result<i32> {
    let class = args.settle_image_class()?;
    let (path, local) = parse_import_arguments(argv, false)?;
    let local = strip_suffixes(&local).map_err(|_e| out_of_memory())?;
    if !image_name_is_valid(&local) {
        return Err(not_a_suitable_name(&local));
    }
    let fd = open_or_stdin(path, OFlag::O_NOCTTY, |path| {
        format!("Failed to open {path}")
    })?;
    let stdin = std::io::stdin();
    let fd = fd.as_ref().map_or_else(|| stdin.as_fd(), AsFd::as_fd);
    import(args, method, class, fd, &local)
}

fn open_or_stdin(
    path: Option<&str>,
    flags: OFlag,
    failed: fn(&str) -> String,
) -> Result<Option<OwnedFd>> {
    path.map(|path| {
        open(
            path,
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | flags,
            Mode::empty(),
        )
        .map_err(|e| log_error_errno!(e, "{}", failed(path)))
    })
    .transpose()
}

fn verb_import_tar(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    import_file(argv, args, "ImportTar", tar_strip_suffixes)
}

fn verb_import_raw(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    import_file(argv, args, "ImportRaw", |l| Ok(raw_strip_suffixes(l)))
}

fn verb_import_fs(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let class = args.settle_image_class()?;
    let (path, local) = parse_import_arguments(argv, true)?;
    if !image_name_is_valid(&local) {
        return Err(not_a_suitable_name(&local));
    }
    let fd = open_or_stdin(path, OFlag::O_DIRECTORY, |path| {
        format!("Failed to open directory '{path}'")
    })?;
    let stdin = std::io::stdin();
    let fd = fd.as_ref().map_or_else(|| stdin.as_fd(), AsFd::as_fd);
    import(args, "ImportFileSystem", class, fd, &local)
}

fn determine_compression_from_filename(p: &str) -> Option<&'static str> {
    [
        (".xz", "xz"),
        (".gz", "gzip"),
        (".bz2", "bzip2"),
        (".zst", "zstd"),
    ]
    .into_iter()
    .find_map(|(suffix, format)| p.ends_with(suffix).then_some(format))
}

fn export(argv: &[String], args: &mut Args, method: &str) -> Result<i32> {
    let class = args.settle_image_class()?;
    let local = argv[1].as_str();
    if !image_name_is_valid(local) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Image name {local} is not valid."
        ));
    }

    let path = argv.get(2).filter(|p| !empty_or_dash(p));
    let mut format = args.format.as_deref();
    let mut fd = None;
    if let Some(path) = path {
        format = format.or_else(|| determine_compression_from_filename(path));
        let flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
        fd = Some(
            open(path.as_str(), flags, Mode::from_bits_truncate(0o666))
                .map_err(|e| log_error_errno!(e, "Failed to open {path}"))?,
        );
    }
    let stdout = sd_basic::stdio::stdout();
    let fd = fd.as_ref().map_or_else(|| stdout.as_fd(), AsFd::as_fd);

    let m = if class == ImageClass::Machine && args.import_flags.is_empty() {
        args.new_call(method, &(local, fd, format))?
    } else {
        args.new_call(
            &format!("{method}Ex"),
            &(local, class.as_str(), fd, format, 0u64),
        )?
    };
    transfer_image_common(args, m)
}

fn verb_export_tar(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    export(argv, args, "ExportTar")
}

fn verb_export_raw(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    export(argv, args, "ExportRaw")
}

fn show_table(args: &Args, mut t: Table, word: &str) -> Result {
    if !t.is_empty() {
        t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    }
    if args.legend {
        if t.is_empty() {
            println!("No {word}.");
        } else {
            println!("\n{} {word} listed.", t.rows() - 1);
        }
    }
    Ok(())
}

type TransferEntry<'a> = (u32, &'a str, &'a str, &'a str, &'a str, f64, ObjectPath<'a>);
type OldTransferEntry<'a> = (u32, &'a str, &'a str, &'a str, f64, ObjectPath<'a>);

fn verb_list_transfers(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    pager_open(args.pager_flags);

    let class = args.image_class.map(ImageClass::as_str);
    let bus = args.bus()?;
    let mut ex = true;
    let reply = bus_call_method(bus, &BUS_IMPORT_MGR, "ListTransfersEx", &(class, 0u64))
        .or_else(|e| {
            if e.name != SD_BUS_ERROR_UNKNOWN_METHOD {
                return Err(e);
            }
            ex = false;
            bus_call_method(bus, &BUS_IMPORT_MGR, "ListTransfers", &())
        })
        .map_err(|e| {
            log_error_errno_field!(
                e.errno(),
                "Could not get transfers: {}",
                e.bus_error_message()
            )
        })?;
    let transfers: Vec<TransferEntry> = if ex {
        reply.read().map_err(bus_log_parse_error)?
    } else {
        reply
            .read::<Vec<OldTransferEntry>>()
            .map_err(bus_log_parse_error)?
            .into_iter()
            .map(|(id, type_, remote, local, progress, path)| {
                (id, type_, remote, local, "machine", progress, path)
            })
            .collect()
    };

    let mut t = Table::new(&["id", "progress", "type", "class", "local", "remote"]);
    t.set_sort(&[4, 0]);
    t.set_ersatz_string(TableErsatz::Dash);
    for (id, type_, remote, local, class, progress, _) in transfers {
        // Older services do not filter.
        if args.image_class.is_some() && ImageClass::from_string(class) != args.image_class {
            continue;
        }
        let progress = if progress < 0.0 {
            Cell::empty()
        } else {
            Cell::new(CellData::Percent((progress * 100.0) as i32))
        };
        t.add_many([
            Cell::uint(id).align_percent(100),
            progress.align_percent(100),
            Cell::string(type_),
            Cell::string(class),
            Cell::string(local),
            Cell::string(remote).url(remote),
        ]);
    }
    show_table(args, t, "transfers")?;
    Ok(0)
}

fn verb_cancel_transfer(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    args.open_polkit_agent();
    for id in &argv[1..] {
        let id = safe_atou(id).inspect_err(|r| {
            log_error_errno_field!(r, "Failed to parse transfer id: {id}");
        })?;
        bus_call_method(args.bus()?, &BUS_IMPORT_MGR, "CancelTransfer", &(id,)).map_err(|e| {
            log_error_errno_field!(
                e.errno(),
                "Could not cancel transfer: {}",
                e.bus_error_message()
            )
        })?;
    }
    Ok(0)
}

type ImageEntry<'a> = (
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    bool,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
);

fn verb_list_images(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    pager_open(args.pager_flags);

    let class = args.image_class.map(ImageClass::as_str);
    let reply = bus_call_method(args.bus()?, &BUS_IMPORT_MGR, "ListImages", &(class, 0u64))
        .map_err(|e| {
            log_error_errno_field!(
                e.errno(),
                "Could not list images: {}",
                e.bus_error_message()
            )
        })?;

    let mut t = Table::new(&[
        "class",
        "name",
        "type",
        "path",
        "ro",
        "crtime",
        "mtime",
        "usage",
        "usage-exclusive",
        "limit",
        "limit-exclusive",
    ]);
    t.set_sort(&[0, 1]);
    t.set_ersatz_string(TableErsatz::Dash);
    t.hide_column_from_display(&[8, 10]);
    // They would have underscores, but had dashes before that was introduced.
    t.set_json_field_name(8, "usage-exclusive");
    t.set_json_field_name(10, "limit-exclusive");

    for (class, name, type_, path, read_only, crtime, mtime, usage, usage_ex, limit, limit_ex) in
        reply
            .read::<Vec<ImageEntry>>()
            .map_err(bus_log_parse_error)?
    {
        let ro = if args.json_format_flags.enabled() {
            Cell::boolean(read_only)
        } else if read_only {
            Cell::string("ro").color(ansi_highlight_red())
        } else {
            Cell::string("rw").color(ansi_highlight_green())
        };
        t.add_many([
            Cell::string(class),
            Cell::string(name),
            Cell::string(type_),
            Cell::path(path),
            ro,
            Cell::new(CellData::Timestamp(crtime)),
            Cell::new(CellData::Timestamp(mtime)),
            Cell::new(CellData::Size(usage)),
            Cell::new(CellData::Size(usage_ex)),
            Cell::new(CellData::Size(limit)),
            Cell::new(CellData::Size(limit_ex)),
        ]);
    }
    show_table(args, t, "images")?;
    Ok(0)
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    NO_ASK_PASSWORD,
    HOST,
    MACHINE,
    option_long("system", "", "Connect to system machine manager"),
    option_long("user", "", "Connect to user machine manager"),
    option_long("read-only", "", "Create read-only image"),
    option("q", "quiet", "", "Suppress output"),
    JSON,
    LOWERCASE_J,
    option_long(
        "verify",
        "MODE",
        "Verification mode for downloaded images (no, checksum, signature)",
    ),
    option_long(
        "format",
        "FORMAT",
        "Desired output format for export (zstd, xz, gzip, bzip2)",
    ),
    option_long("force", "", "Install image even if already exists"),
    option_long("class", "TYPE", "Install as the specified TYPE"),
    option_short("m", "", "Install as --class=machine, machine image"),
    option_short(
        "P",
        "",
        "Install as --class=portable, portable service image",
    ),
    option_short("S", "", "Install as --class=sysext, system extension image"),
    option_short(
        "C",
        "",
        "Install as --class=confext, configuration extension image",
    ),
    option_long(
        "keep-download",
        "BOOL",
        "Control whether to keep pristine copy of download",
    ),
    option_short("N", "", "Same as --keep-download=no"),
    INTROSPECT_CLI,
];

const fn transfer(
    dispatch: sd_shared::verbs::VerbFunc<Args>,
    name: &'static str,
    argspec: &'static [&'static str],
    help: &'static str,
) -> Item<Args> {
    verb(dispatch, name, argspec, 2, 3, VerbFlags::empty(), help)
}

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["importctl"],
            abstract_: "Download, import or export disk images.",
            man_pages: &["importctl(1)"],
            ..CommandDescription::EMPTY
        }),
        transfer(
            verb_pull_tar,
            "pull-tar",
            &["URL [NAME]"],
            "Download a TAR container image",
        ),
        transfer(
            verb_pull_raw,
            "pull-raw",
            &["URL [NAME]"],
            "Download a RAW container or VM image",
        ),
        transfer(
            verb_pull_oci,
            "pull-oci",
            &["REF [NAME]"],
            "Download an OCI container image",
        ),
        transfer(
            verb_import_tar,
            "import-tar",
            &["FILE [NAME]"],
            "Import a local TAR container image",
        ),
        transfer(
            verb_import_raw,
            "import-raw",
            &["FILE [NAME]"],
            "Import a local RAW container or VM image",
        ),
        transfer(
            verb_import_fs,
            "import-fs",
            &["DIRECTORY [NAME]"],
            "Import a local directory container image",
        ),
        transfer(
            verb_export_tar,
            "export-tar",
            &["NAME [FILE]"],
            "Export a TAR container image locally",
        ),
        transfer(
            verb_export_raw,
            "export-raw",
            &["NAME [FILE]"],
            "Export a RAW container or VM image locally",
        ),
        verb_default_noarg(
            verb_list_transfers,
            "list-transfers",
            "Show list of transfers in progress",
        ),
        verb(
            verb_cancel_transfer,
            "cancel-transfer",
            &["[ID...]"],
            2,
            VERB_ANY,
            VerbFlags::empty(),
            "Cancel a transfer",
        ),
        verb_noarg(
            verb_list_images,
            "list-images",
            "Show list of installed images",
        ),
        verb(
            verb_help,
            "help",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::empty(),
            "Show this help",
        ),
    ],
    options: OPTIONS,
};

/// `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        match option {
            "help" => {
                return CLI.command_print_help(Some(args.pager_flags)).map(|_| None);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "no-ask-password" => args.ask_password = false,
            "host" => {
                args.transport = BusTransport::Remote;
                args.host = Some(arg.into());
            }
            "machine" => {
                args.host = Some(parse_machine_argument(arg)?);
                args.transport = BusTransport::Machine;
            }
            "system" => args.runtime_scope = RuntimeScope::System,
            "user" => args.runtime_scope = RuntimeScope::User,
            "read-only" => {
                args.import_flags |= ImportFlags::READ_ONLY;
                args.import_flags_mask |= ImportFlags::READ_ONLY;
            }
            "quiet" => args.quiet = true,
            "json" => match parse_json_argument(arg)? {
                Some(flags) => {
                    args.json_format_flags = flags;
                    args.legend = false;
                }
                None => return Ok(None),
            },
            "j" => {
                args.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO;
                args.legend = false;
            }
            "verify" => {
                if arg == "help" {
                    for v in ImportVerify::ALL {
                        println!("{v}");
                    }
                    return Ok(None);
                }
                args.verify = ImportVerify::from_string(arg).ok_or_else(|| {
                    log_error_errno_field!(
                        Errno::EINVAL,
                        "Failed to parse --verify= setting: {arg}"
                    )
                })?;
            }
            "format" => {
                if !matches!(arg, "uncompressed" | "xz" | "gzip" | "bzip2" | "zstd") {
                    return Err(log_error_synthetic!(Errno::EINVAL, "Unknown format: {arg}"));
                }
                args.format = Some(arg.into());
            }
            "force" => {
                args.import_flags |= ImportFlags::FORCE;
                args.import_flags_mask |= ImportFlags::FORCE;
            }
            "class" => {
                args.image_class = Some(ImageClass::from_string(arg).ok_or_else(|| {
                    log_error_errno_field!(
                        Errno::EINVAL,
                        "Failed to parse --class= parameter: {arg}"
                    )
                })?);
            }
            "m" => args.image_class = Some(ImageClass::Machine),
            "P" => args.image_class = Some(ImageClass::Portable),
            "S" => args.image_class = Some(ImageClass::Sysext),
            "C" => args.image_class = Some(ImageClass::Confext),
            "keep-download" => {
                let keep = parse_boolean(arg).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --keep-download= value: {arg}")
                })?;
                args.import_flags.set(ImportFlags::PULL_KEEP_DOWNLOAD, keep);
                args.import_flags_mask |= ImportFlags::PULL_KEEP_DOWNLOAD;
            }
            "N" => {
                args.import_flags -= ImportFlags::PULL_KEEP_DOWNLOAD;
                args.import_flags_mask |= ImportFlags::PULL_KEEP_DOWNLOAD;
            }
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    Ok(Some(opts.args()))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    setlocale_from_environment();
    log_setup();

    let mut args = Args {
        pager_flags: PagerFlags::empty(),
        legend: true,
        transport: BusTransport::Local,
        host: None,
        import_flags: ImportFlags::empty(),
        import_flags_mask: ImportFlags::empty(),
        quiet: false,
        ask_password: true,
        verify: ImportVerify::Signature,
        format: None,
        json_format_flags: FormatFlags::OFF,
        image_class: None,
        runtime_scope: RuntimeScope::System,
        bus: None,
    };
    let Some(argv) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };

    let bus = bus_connect_transport(args.transport, args.host.as_deref(), args.runtime_scope)
        .map_err(|e| bus_log_connect_error(e, args.transport, args.runtime_scope))?;
    bus.set_allow_interactive_authorization(args.ask_password);
    args.bus = Some(bus);

    let r = CLI.dispatch_verb(&argv, &mut args);
    if let Some(bus) = &args.bus {
        bus.flush_close();
    }
    r
}

fn main() -> ExitCode {
    main_function(run)
}
