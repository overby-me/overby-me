//! systemd-sysinstall: `src/sysinstall/sysinstall.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

mod context;
mod varlink;

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use sd_basic::ansi_color::{
    ANSI_HIGHLIGHT, ANSI_NORMAL, ansi_grey, ansi_highlight_red, ansi_normal, ansi_underline,
    colors_enabled,
};
use sd_basic::escape::cescape;
use sd_basic::fd_util::stdio_fds;
use sd_basic::format_util::format_bytes;
use sd_basic::glyph_util::Glyph;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::machine_credential::{
    MachineCredentialContext, machine_credential_find, machine_credential_load,
    machine_credential_set,
};
use sd_basic::os_util::{
    os_release_pretty_name, parse_os_release, unescape_fancy_name, use_fancy_name,
};
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{path_is_absolute, path_is_valid};
use sd_basic::prompt_util::{
    Prompt, PromptFlags, chrome_hide, chrome_show, prompt_loop, prompt_loop_yes_no,
};
use sd_basic::strv::strv_find_prefix;
use sd_basic::terminal_util::{
    TerminalResetFlags, any_key_to_proceed, terminal_reset_defensive_locked,
};
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_error_errno_field, log_full_errno,
    log_info, log_notice, log_warning,
};
use sd_shared::format_table::{Cell, Table};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::parse_argument::{
    parse_boolean_argument, parse_path_argument, parse_tristate_argument_with_auto,
};
use sd_shared::pretty_print::terminal_urlify;
use sd_shared::prompt_util::mute_console;
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, FormatFlags, MANDATORY, Value, VariantType,
};
use sd_varlink::varlink_util::varlink_call_and_log;
use sd_varlink::{InvocationFlags, Varlink, dispatch_table};

use context::{
    SysInstallContext, connect_to_repart, invoke_repart_dry_run, log_notice_with, log_repart_error,
    settle_definitions,
};

#[macro_use(println)]
extern crate sd_basic;

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("welcome", "no", "Disable the welcome text"),
    option_long("erase", "BOOL", "Whether to erase the target disk"),
    option_long("confirm", "no", "Disable query for confirmation"),
    option_long(
        "summary",
        "no",
        "Disable summary before beginning operation",
    ),
    option_long(
        "definitions",
        "DIR",
        "Find partition definitions in specified directory",
    ),
    option_long(
        "reboot",
        "BOOL",
        "Whether to reboot after installation is complete",
    ),
    option_long("variables", "BOOL", "Whether to modify EFI variables"),
    option_long("kernel", "IMAGE", "Explicitly pick kernel image to install"),
    option_long(
        "set-credential",
        "ID:VALUE",
        "Install a credential with literal value to target system",
    ),
    option_long(
        "load-credential",
        "ID:PATH",
        "Load a credential to install to new system from file or AF_UNIX stream socket",
    ),
    option_long(
        "copy-locale",
        "no",
        "Don't copy current locale to target system",
    ),
    option_long(
        "copy-keymap",
        "no",
        "Don't copy current keymap to target system",
    ),
    option_long(
        "copy-timezone",
        "no",
        "Don't copy current timezone to target system",
    ),
    option_long(
        "chrome",
        "no",
        "Whether to show a color bar at top and bottom of terminal",
    ),
    option_long(
        "mute-console",
        "BOOL",
        "Whether to disallow kernel/PID 1 writes to the console while running",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-sysinstall"],
        abstract_: "Install the OS to another block device.",
        argspec: &["[DEVICE]"],
        man_pages: &["systemd-sysinstall(8)"],
        ..CommandDescription::EMPTY
    })],
    options: OPTIONS,
};

#[expect(
    clippy::struct_excessive_bools,
    reason = "each is an option of its own, as in C"
)]
struct Args {
    node: Option<String>,
    welcome: bool,
    /// `None` asks.
    erase: Option<bool>,
    confirm: bool,
    summary: bool,
    definitions: Vec<String>,
    kernel_image: Option<String>,
    reboot: bool,
    /// `None` asks.
    touch_variables: Option<bool>,
    credentials: MachineCredentialContext,
    copy_locale: bool,
    copy_keymap: bool,
    copy_timezone: bool,
    chrome: bool,
    mute_console: bool,
    varlink: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            node: None,
            welcome: true,
            erase: None,
            confirm: true,
            summary: true,
            definitions: Vec::new(),
            kernel_image: None,
            reboot: false,
            touch_variables: None,
            credentials: MachineCredentialContext::default(),
            copy_locale: true,
            copy_keymap: true,
            copy_timezone: true,
            chrome: true,
            mute_console: false,
            varlink: false,
        }
    }
}

/// Whether to go on.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<bool> {
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        let boolean = || parse_boolean_argument(&format!("--{option}="), Some(arg));
        let tristate = || parse_tristate_argument_with_auto(&format!("--{option}="), arg);
        match option {
            "welcome" => args.welcome = boolean()?,
            "erase" => args.erase = tristate()?,
            "confirm" => args.confirm = boolean()?,
            "summary" => args.summary = boolean()?,
            "definitions" => args.definitions.extend(parse_path_argument(arg, false)?),
            "reboot" => args.reboot = boolean()?,
            "variables" => args.touch_variables = tristate()?,
            "kernel" => args.kernel_image = parse_path_argument(arg, false)?,
            "set-credential" => machine_credential_set(&mut args.credentials, arg)?,
            "load-credential" => machine_credential_load(&mut args.credentials, arg)?,
            "copy-locale" => args.copy_locale = boolean()?,
            "copy-keymap" => args.copy_keymap = boolean()?,
            "copy-timezone" => args.copy_timezone = boolean()?,
            "chrome" => args.chrome = boolean()?,
            "mute-console" => args.mute_console = boolean()?,
            "help" => {
                CLI.command_print_help(None)?;
                return Ok(false);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(false);
            }
            _ => {
                CLI.introspect_cli(FormatFlags::OFF)?;
                return Ok(false);
            }
        }
    }
    let mut positional = opts.args();
    if positional.len() > 1 {
        return Err(log_error_synthetic!(Errno::EINVAL, "Too many arguments."));
    }
    args.node = positional.pop();
    args.varlink = sd_varlink::invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    Ok(true)
}

fn print_welcome(args: &Args, mute_console_link: &mut Option<Varlink>) {
    if mute_console_link.is_none() && args.mute_console {
        *mute_console_link = mute_console().ok();
    }
    if !args.welcome {
        return;
    }
    let keys = ["PRETTY_NAME", "FANCY_NAME", "NAME", "ANSI_COLOR"];
    let [pretty_name, fancy_name, os_name, ansi_color] = parse_os_release(None, keys)
        .unwrap_or_else(|e| {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to read os-release file, ignoring");
            Default::default()
        });
    let pn = os_release_pretty_name(pretty_name.as_deref(), os_name.as_deref());
    let fancy_name = fancy_name.and_then(|name| unescape_fancy_name(&name));
    let name = match fancy_name {
        Some(name) if use_fancy_name(Some(&name)) => Some(name),
        _ if colors_enabled() => {
            let ac = ansi_color.filter(|c| !c.is_empty());
            Some(format!("\x1b[{}m{pn}", ac.as_deref().unwrap_or("0")))
        }
        _ => None,
    };
    match name {
        Some(name) => println!(
            "{ANSI_HIGHLIGHT}Welcome to the {ANSI_NORMAL}{name}{ANSI_HIGHLIGHT} Installer!{ANSI_NORMAL}"
        ),
        None => println!("Welcome to the {pn} Installer!"),
    }
    println!();
}

#[derive(Default)]
struct Device {
    node: Option<String>,
    symlinks: Vec<String>,
}

/// The devices to suggest, by names that people understand, and all names to accept.
fn acquire_device_list(link: &mut Option<Varlink>) -> Result<(Vec<String>, Vec<String>)> {
    const TABLE: &[DispatchField<Device>] = dispatch_table! { Device;
        "node", VariantType::String, json::dispatch_string, node, MANDATORY;
        "symlinks", VariantType::Array, json::dispatch_strv, symlinks, 0;
    };
    let reply = connect_to_repart(link)?
        .collect_full(
            "io.systemd.Repart.ListCandidateDevices",
            Builder::new().boolean("ignoreRoot", true),
        )
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to issue io.systemd.Repart.ListCandidateDevices() varlink call"
            )
        })?;
    let (mut menu, mut accepted) = (Vec::new(), Vec::<String>::new());
    match reply.error_id.as_deref() {
        None => {}
        Some("io.systemd.Repart.NoCandidateDevices") => {
            log_debug!("No candidate devices found.");
            return Ok((menu, accepted));
        }
        Some(error_id) => {
            let method = "ListCandidateDevices";
            return Err(log_repart_error(method, error_id, &reply.parameters));
        }
    }
    for i in reply.parameters.as_array().into_iter().flatten() {
        let mut bd = Device::default();
        let flags = DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS;
        json::dispatch(i, TABLE, flags, &mut bd).map_err(|e| e.errno)?;
        let node = bd.node.unwrap_or_default();
        let name = strv_find_prefix(&bd.symlinks, "/dev/disk/by-id/")
            .or_else(|| strv_find_prefix(&bd.symlinks, "/dev/disk/by-loop-ref/"))
            .unwrap_or(&node);
        menu.push(name.to_owned());
        accepted.push(node);
        for symlink in bd.symlinks {
            if !accepted.contains(&symlink) {
                accepted.push(symlink);
            }
        }
    }
    Ok((menu, accepted))
}

fn device_is_valid(node: &str) -> bool {
    if !path_is_valid(node) || !path_is_absolute(node) {
        log_error!("Not a valid absolute file system path, refusing: {node}");
        return false;
    }
    match nix::sys::stat::stat(node) {
        Err(e) => {
            log_error_errno!(
                e,
                "Failed to check if '{node}' is a valid block device node"
            );
            false
        }
        Ok(st) if st.st_mode & libc::S_IFMT != libc::S_IFBLK => {
            log_error!("Path '{node}' does not refer to a valid block device node, refusing.");
            false
        }
        Ok(_) => true,
    }
}

fn cancelled() -> Errno {
    log_error_synthetic!(Errno::ECANCELED, "Installation cancelled.")
}

fn prompt_block_device(repart_link: &mut Option<Varlink>) -> Result<String> {
    println!();
    let (menu, accepted) = acquire_device_list(repart_link).unwrap_or_default();
    prompt_loop(Prompt {
        text: "Please enter target disk device",
        emoji: Some(Glyph::ComputerDisk),
        menu: &menu,
        accepted: Some(&accepted).filter(|l| !l.is_empty()).map(Vec::as_slice),
        ellipsize_percentage: 20,
        n_columns: Some(1),
        column_width: Some(80),
        is_valid: Some(&mut |node| Ok(device_is_valid(node))),
        refresh: Some(&mut || {
            let (menu, accepted) = acquire_device_list(repart_link).unwrap_or_default();
            Ok((menu, Some(accepted).filter(|l| !l.is_empty())))
        }),
        flags: PromptFlags::SHOW_MENU
            | PromptFlags::SHOW_MENU_NOW
            | PromptFlags::MAY_SKIP
            | PromptFlags::HIDE_SKIP_HINT
            | PromptFlags::HIDE_MENU_HINT,
        ..Default::default()
    })?
    .ok_or_else(cancelled)
}

/// One of the given words.
fn prompt_choice(text: &str, emoji: Glyph, prefill: Option<&str>, l: &[&str]) -> Result<String> {
    println!();
    let l: Vec<String> = l.iter().map(|s| (*s).to_owned()).collect();
    prompt_loop(Prompt {
        text,
        emoji: Some(emoji),
        prefill,
        menu: &l,
        accepted: Some(&l),
        ellipsize_percentage: 20,
        n_columns: Some(2),
        column_width: Some(40),
        flags: PromptFlags::SHOW_MENU
            | PromptFlags::MAY_SKIP
            | PromptFlags::HIDE_MENU_HINT
            | PromptFlags::HIDE_SKIP_HINT,
        ..Default::default()
    })?
    .ok_or_else(cancelled)
}

fn prompt_erase(can_add: bool) -> Result<bool> {
    let (text, l): (_, &[&str]) = if can_add {
        (
            "Please type 'keep' to install the OS in addition to what the disk already contains, or 'erase' to erase all data on the disk",
            &["keep", "erase"],
        )
    } else {
        (
            "Please type 'erase' to confirm that all data on the disk shall be erased",
            &["erase"],
        )
    };
    Ok(prompt_choice(text, Glyph::Broom, None, l)? == "erase")
}

fn prompt_touch_variables(args: &mut Args) -> Result<bool> {
    if let Some(touch_variables) = args.touch_variables {
        return Ok(touch_variables);
    }
    let reply = prompt_choice(
        "Type 'yes' to register OS installation in firmware variables of the local system, 'no' otherwise",
        Glyph::Rocket,
        Some("yes"),
        &["yes", "no"],
    )?;
    let touch_variables = parse_boolean(&reply).inspect_err(|e| {
        log_error_errno_field!(e, "Failed to parse reply: {reply}");
    })?;
    args.touch_variables = Some(touch_variables);
    Ok(touch_variables)
}

fn prompt_confirm(args: &Args) -> Result {
    if !args.confirm {
        return Ok(());
    }
    println!();
    let text = if args.summary {
        "Please type 'yes' to confirm the choices above and begin the installation"
    } else {
        "Please type 'yes' to begin the installation"
    };
    if !prompt_loop_yes_no(text, None)?.unwrap_or(false) {
        return Err(log_error_synthetic!(
            Errno::ECANCELED,
            "Installation not confirmed, cancelling."
        ));
    }
    Ok(())
}

fn format_size(size: Option<u64>) -> String {
    size.map_or_else(|| "(null)".to_owned(), format_bytes)
}

/// Whether the system fits on the disk, and whether that has to be erased for it, which may be asked. `ENOSPC`, `E2BIG`
/// and `EHWPOISON` are about this disk, another one may do.
fn validate_run(args: &mut Args, repart_link: &mut Option<Varlink>, node: &str) -> Result<bool> {
    let mut try_erase = args.erase == Some(true);
    let mut conflicting_disk_label = false;
    let n_partitions = loop {
        let (r, metrics) =
            invoke_repart_dry_run(repart_link, Some(node), try_erase, &args.definitions);
        let may_erase = !try_erase && args.erase.is_none();
        match r {
            Err(Errno::ENOSPC) if may_erase => {
                log_notice!(
                    "The selected disk is big enough for the installation but does not have enough free space. Installation will require erasing."
                );
                if metrics.need_free.is_some() {
                    log_info!("Required free space is {}.", format_size(metrics.need_free));
                }
                try_erase = true;
            }
            Err(Errno::ENOSPC) => {
                return Err(log_error_errno_field!(
                    Errno::ENOSPC,
                    "The selected disk is big enough for the installation but does not have enough free space."
                ));
            }
            Err(Errno::E2BIG) => {
                log_error_errno_field!(
                    Errno::E2BIG,
                    "The selected disk is not large enough for an OS installation."
                );
                if metrics.current_size.is_some() {
                    log_info!(
                        "The size of the selected disk is {}, but a minimal size of {} is required.",
                        format_size(metrics.current_size),
                        format_size(metrics.min_size)
                    );
                }
                return Err(Errno::E2BIG);
            }
            Err(Errno::EHWPOISON) if may_erase => {
                log_debug!(
                    "Disk contains a conflicting disk label, checking if we could install the OS after erasing it."
                );
                try_erase = true;
                conflicting_disk_label = true;
                continue;
            }
            Err(Errno::EHWPOISON) => {
                return Err(log_error_errno_field!(
                    Errno::EHWPOISON,
                    "The selected disk contains a conflicting disk label, refusing."
                ));
            }
            Err(e) => return Err(e),
            Ok(()) => {
                log_info!("The selected disk has enough free space for an installation of the OS.");
            }
        }
        break metrics.n_partitions;
    };
    if conflicting_disk_label {
        log_warning!(
            "A conflicting disk label has been found, and must be erased for installation."
        );
    }
    let erase = match args.erase {
        Some(erase) => erase,
        // There is nothing worth to be kept, so no need to ask.
        None if n_partitions == Some(0) => {
            log_info!("The selected disk contains no partitions, proceeding.");
            false
        }
        None => prompt_erase(!try_erase)?,
    };
    args.erase = Some(erase);
    Ok(erase)
}

fn show_summary(context: &SysInstallContext) {
    const KNOWN: [(&str, &str); 4] = [
        ("firstboot.keymap", "Keyboard Map"),
        ("firstboot.locale", "Locale"),
        ("firstboot.locale-messages", "Locale (Messages)"),
        ("firstboot.timezone", "Timezone"),
    ];
    println!("\n{}Summary:{}", ansi_underline(), ansi_normal());

    let mut table = Table::new_vertical();
    let erase = Cell::boolean(context.erase);
    table.add_many([
        Cell::field("Selected Disk"),
        Cell::string(context.node.as_str()),
        Cell::field("Erase Disk"),
        if context.erase {
            erase.color(ansi_highlight_red())
        } else {
            erase
        },
        Cell::field("Register in Firmware"),
        Cell::boolean(context.touch_variables),
    ]);
    for (id, text) in KNOWN {
        if let Some(c) = machine_credential_find(&context.credentials, id) {
            table.add(Cell::field(text));
            table.add(Cell::string(cescape(&*c.data)));
        }
    }
    let n_extra_credentials = context
        .credentials
        .credentials
        .iter()
        .filter(|c| !KNOWN.iter().any(|(id, _)| *id == c.id))
        .count();
    if n_extra_credentials > 0 {
        table.add(Cell::field("Extra Credentials"));
        table.add(Cell::uint(n_extra_credentials as u64));
    }
    // As in C nobody looks whether it could be written.
    let _ = table.print();
}

fn maybe_reboot(args: &Args) -> Result {
    if !args.reboot {
        return Ok(());
    }
    log_notice_with(Glyph::CircleArrow, "System will reboot now.");
    if !any_key_to_proceed() {
        return Ok(());
    }
    log_notice_with(Glyph::CircleArrow, "Initiating reboot.");
    let mut link = Varlink::connect_address("/run/systemd/io.systemd.Shutdown")
        .map_err(|e| log_error_errno!(e, "Failed to connect to systemd-logind"))?;
    varlink_call_and_log(&mut link, "io.systemd.Shutdown.Reboot", Value::NULL).map(drop)
}

/// Leaves the terminal tidy, however the program ends.
struct EndMarker {
    welcome: bool,
}

impl Drop for EndMarker {
    fn drop(&mut self) {
        chrome_hide();
        if self.welcome {
            println!(
                "\n{}Exiting system installer tool.{}\n",
                ansi_grey(),
                ansi_normal()
            );
            let _ = sd_basic::stdio::stdout().flush();
        }
    }
}

/// The disk to install to, and whether to erase it.
fn choose_disk(
    args: &mut Args,
    repart_link: &mut Option<Varlink>,
    mute_console_link: &mut Option<Varlink>,
) -> Result<(String, bool)> {
    if let Some(node) = args.node.clone() {
        print_welcome(args, mute_console_link);
        let erase = validate_run(args, repart_link, &node)?;
        return Ok((node, erase));
    }

    let (r, metrics) = invoke_repart_dry_run(repart_link, None, true, &args.definitions);
    r?;
    print_welcome(args, mute_console_link);
    log_info!(
        "Required minimal installation disk size is {}.",
        format_size(metrics.min_size)
    );
    loop {
        let node = prompt_block_device(repart_link)?;
        match validate_run(args, repart_link, &node) {
            Err(Errno::ENOSPC | Errno::E2BIG | Errno::EHWPOISON) => {}
            r => return Ok((node, r?)),
        }
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    // The names of the locale are passed on to the new system.
    // SAFETY: the string is valid, and there are no other threads.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };

    let mut args = Args::default();
    if !parse_argv(argv, &mut args)? {
        return Ok(0);
    }
    log_setup();
    if args.varlink {
        varlink::vl_server()?;
        return Ok(0);
    }

    let mut context = SysInstallContext {
        copy_locale: args.copy_locale,
        copy_keymap: args.copy_keymap,
        copy_timezone: args.copy_timezone,
        credentials: std::mem::take(&mut args.credentials),
        definitions: settle_definitions(&args.definitions)?,
        ..Default::default()
    };

    let mut mute_console_link = None;
    if args.welcome {
        if args.mute_console {
            mute_console_link = mute_console().ok();
        }
        let _ = terminal_reset_defensive_locked(stdio_fds()[1], TerminalResetFlags::empty());
        if args.chrome {
            chrome_show("Operating System Installer", None, terminal_urlify);
        }
    }
    let _end_marker = EndMarker {
        welcome: args.welcome,
    };

    let mut repart_link = None;
    let (node, erase) = choose_disk(&mut args, &mut repart_link, &mut mute_console_link)?;
    context.touch_variables = prompt_touch_variables(&mut args)?;
    context.read_credentials()?;
    context.settle_kernel_image(args.kernel_image.as_deref())?;
    context.node = node;
    context.erase = erase;

    if args.summary {
        show_summary(&context);
    }
    prompt_confirm(&args)?;
    println!();

    context.run(&mut None)?;
    log_notice_with(Glyph::Sparkles, "Installation succeeded.");
    maybe_reboot(&args)?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
