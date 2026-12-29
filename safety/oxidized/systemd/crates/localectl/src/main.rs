//! localectl: `src/locale/localectl.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::io::BufReader;
use std::process::ExitCode;

use sd_basic::ansi_color::ansi_highlight_yellow;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_of;
use sd_basic::fileio::{LONG_LINE_MAX, read_stripped_line};
use sd_basic::kbd_util::get_keymaps;
use sd_basic::locale_setup::{
    LocaleContext, LocaleLoadFlags, locale_context_build_env, locale_context_load,
};
use sd_basic::locale_util::get_locales;
use sd_basic::path_util::path_join;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::strv::strv_sort_uniq;
use sd_basic::time::{USEC_PER_MINUTE, Usec};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_warning};
use sd_bus::{Bus, Error, RuntimeScope};
use sd_bus_shared::bus_locator::{BUS_LOCALE, bus_call_method, bus_message_new_method_call};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_util::{
    BusTransport, bus_connect_transport, bus_log_connect_error, bus_log_create_error,
};
use sd_bus_shared::parse_argument::parse_machine_argument;
use sd_shared::format_table::{Cell, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, MACHINE, NO_ASK_PASSWORD, NO_PAGER, Opt, VERSION, option,
    option_long,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::verbs::{
    Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb, verb_default_noarg, verb_noarg,
};
use sd_varlink::json::FormatFlags;

/// Enough time to generate a locale.
const LOCALE_SLOW_BUS_CALL_TIMEOUT_USEC: Usec = 2 * USEC_PER_MINUTE;

struct Context {
    bus: Option<Bus>,
    pager_flags: PagerFlags,
    ask_password: bool,
    transport: BusTransport,
    host: Option<String>,
    convert: bool,
    full: bool,
}

impl Context {
    #[expect(clippy::expect_used, reason = "an assertion in C, too")]
    fn bus(&self) -> &Bus {
        self.bus.as_ref().expect("connected before any verb runs")
    }

    fn open_agent(&self) {
        let _ =
            polkit_agent_open_if_enabled(self.transport == BusTransport::Local, self.ask_password);
    }
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<Context> = Cli {
    items: &[
        command(CommandDescription {
            names: &["localectl"],
            abstract_: "Query or change system locale and keyboard settings.",
            man_pages: &["localectl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb_default_noarg(verb_show_status, "status", "Show current locale settings"),
        verb(
            verb_set_locale,
            "set-locale",
            &["LOCALE..."],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Set system locale",
        ),
        verb_noarg(verb_list_locales, "list-locales", "Show known locales"),
        verb(
            verb_set_vconsole_keymap,
            "set-keymap",
            &["MAP [MAP]"],
            2,
            3,
            NO_FLAGS,
            "Set console and X11 keyboard mappings",
        ),
        verb_noarg(
            verb_list_vconsole_keymaps,
            "list-keymaps",
            "Show known virtual console keyboard mappings",
        ),
        verb(
            verb_set_x11_keymap,
            "set-x11-keymap",
            &["LAYOUT [MODEL [VARIANT [OPTIONS]]]"],
            2,
            5,
            NO_FLAGS,
            "Set X11 and console keyboard mappings",
        ),
        verb_noarg(
            verb_list_x11_keymaps,
            "list-x11-keymap-models",
            "Show known X11 keyboard mapping models",
        )
        .data(ListOf::Models as usize),
        verb_noarg(
            verb_list_x11_keymaps,
            "list-x11-keymap-layouts",
            "Show known X11 keyboard mapping layouts",
        )
        .data(ListOf::Layouts as usize),
        verb(
            verb_list_x11_keymaps,
            "list-x11-keymap-variants",
            &["[LAYOUT]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Show known X11 keyboard mapping variants",
        )
        .data(ListOf::Variants as usize),
        verb_noarg(
            verb_list_x11_keymaps,
            "list-x11-keymap-options",
            "Show known X11 keyboard mapping options",
        )
        .data(ListOf::Options as usize),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
    ],
    options: OPTIONS,
};

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("l", "full", "", "Do not ellipsize output"),
    NO_PAGER,
    NO_ASK_PASSWORD,
    HOST,
    MACHINE,
    option_long("no-convert", "", "Don't convert keyboard mappings"),
    INTROSPECT_CLI,
];

fn verb_help(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    CLI.command_print_help(Some(c.pager_flags))
}

#[derive(Default)]
struct StatusInfo {
    locale: Vec<String>,
    vconsole_keymap: Option<String>,
    vconsole_keymap_toggle: Option<String>,
    x11_layout: Option<String>,
    x11_model: Option<String>,
    x11_variant: Option<String>,
    x11_options: Option<String>,
}

static MAP: &[BusPropertiesMap<StatusInfo>] = &[
    bus_property!("VConsoleKeymap", "s", vconsole_keymap),
    bus_property!("VConsoleKeymapToggle", "s", vconsole_keymap_toggle),
    bus_property!("X11Layout", "s", x11_layout),
    bus_property!("X11Model", "s", x11_model),
    bus_property!("X11Variant", "s", x11_variant),
    bus_property!("X11Options", "s", x11_options),
    bus_property!("Locale", "as", locale),
];

/// The locale from the kernel command line, which the service manager prefers to the one of the system.
fn get_kernel_locale() -> Result<Vec<String>> {
    let mut c = LocaleContext::default();
    locale_context_load(&mut c, LocaleLoadFlags::PROC_CMDLINE)
        .map_err(|e| log_error_errno!(e, "Failed to read /proc/cmdline"))?;
    let (l, _) = locale_context_build_env(&c).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to build locale settings from kernel command line"
        )
    })?;
    Ok(l)
}

fn print_status_info(c: &Context, i: &StatusInfo) -> Result {
    let kernel_locale = if c.transport == BusTransport::Local {
        get_kernel_locale()?
    } else {
        Vec::new()
    };

    let mut table = Table::new_vertical();
    if c.full {
        table.set_width(0);
    }
    if let Some(cell) = table.cell(0, 0) {
        *cell = cell.clone().ellipsize_percent(100);
    }
    table.set_ersatz_string(TableErsatz::Unset);

    if !kernel_locale.is_empty() {
        log_warning!(
            "Warning: Settings on kernel command line override system locale settings in /etc/locale.conf."
        );
        table.add_many([
            Cell::field("Command Line").color(ansi_highlight_yellow()),
            Cell::strv(kernel_locale).color(ansi_highlight_yellow()),
        ]);
    }
    table.add_many([
        Cell::field("System Locale"),
        Cell::strv(i.locale.iter().map(String::as_str)),
        Cell::field("VC Keymap"),
        Cell::opt_string(i.vconsole_keymap.as_deref()),
    ]);
    if let Some(toggle) = &i.vconsole_keymap_toggle {
        table.add_many([Cell::field("VC Toggle Keymap"), Cell::string(toggle)]);
    }
    table.add_many([
        Cell::field("X11 Layout"),
        Cell::opt_string(i.x11_layout.as_deref()),
    ]);
    let others = [
        ("X11 Model", &i.x11_model),
        ("X11 Variant", &i.x11_variant),
        ("X11 Options", &i.x11_options),
    ];
    for (name, value) in others {
        if let Some(value) = value {
            table.add_many([Cell::field(name), Cell::string(value)]);
        }
    }
    table.print_or_warn()
}

/// The error of a call: "Failed to do something: ...".
fn failed(what: &str) -> impl Fn(Error) -> Errno {
    move |e| log_error_errno_field!(e.errno(), "{what}: {}", e.bus_error_message())
}

fn verb_show_status(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let mut info = StatusInfo::default();
    bus_map_all_properties(
        c.bus(),
        "org.freedesktop.locale1",
        "/org/freedesktop/locale1",
        MAP,
        &mut info,
    )
    .map_err(failed("Could not get properties"))?;
    print_status_info(c, &info)?;
    Ok(0)
}

fn verb_set_locale(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    let mut m = bus_message_new_method_call(c.bus(), &BUS_LOCALE, "SetLocale")
        .map_err(bus_log_create_error)?;
    m.append_args(&(args[1..].to_vec(), c.ask_password))
        .map_err(bus_log_create_error)?;
    c.bus()
        .call(m, LOCALE_SLOW_BUS_CALL_TIMEOUT_USEC)
        .map_err(failed("Failed to issue method call"))?;
    Ok(0)
}

fn print_list(c: &Context, l: &[String]) -> Result<i32> {
    pager_open(c.pager_flags);
    for s in l {
        println!("{s}");
    }
    Ok(0)
}

fn verb_list_locales(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let l = get_locales().map_err(|e| log_error_errno!(e, "Failed to read list of locales"))?;
    print_list(c, &l)
}

fn verb_set_vconsole_keymap(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    let toggle_map = args.get(2).map_or("", String::as_str);
    let args = (args[1].as_str(), toggle_map, c.convert, c.ask_password);
    bus_call_method(c.bus(), &BUS_LOCALE, "SetVConsoleKeyboard", &args)
        .map_err(failed("Failed to set keymap"))?;
    Ok(0)
}

fn verb_list_vconsole_keymaps(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let l = get_keymaps().map_err(|e| log_error_errno!(e, "Failed to read list of keymaps"))?;
    print_list(c, &l)
}

fn verb_set_x11_keymap(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    let arg = |i: usize| args.get(i).map_or("", String::as_str);
    let args = (arg(1), arg(2), arg(3), arg(4), c.convert, c.ask_password);
    bus_call_method(c.bus(), &BUS_LOCALE, "SetX11Keyboard", &args)
        .map_err(failed("Failed to set keymap"))?;
    Ok(0)
}

/// The sections of xkeyboard-config's list.
#[derive(Clone, Copy)]
enum ListOf {
    Models,
    Layouts,
    Variants,
    Options,
}

/// The names in a section of the list. Those of variants are only for `layout`, if given.
fn read_x11_keymaps(
    f: &mut dyn std::io::BufRead,
    section: &str,
    layout: Option<&str>,
) -> Result<Vec<String>> {
    let mut list = Vec::new();
    let mut in_section = false;
    while let Some(line) = read_stripped_line(f, LONG_LINE_MAX)? {
        if line.is_empty() {
            continue;
        }
        if line.starts_with('!') {
            in_section = line.starts_with(section);
            continue;
        }
        if !in_section {
            continue;
        }
        let (name, rest) = line.split_once([' ', '\t']).unwrap_or((&line, ""));
        // A variant is followed by its layout and a colon.
        if let Some(layout) = layout
            && rest
                .trim_start()
                .split_once(':')
                .is_none_or(|(l, _)| l != layout)
        {
            continue;
        }
        list.push(name.into());
    }
    strv_sort_uniq(&mut list);
    Ok(list)
}

fn verb_list_x11_keymaps(args: &[String], look_for: usize, c: &mut Context) -> Result<i32> {
    let xkb_directory =
        secure_getenv("SYSTEMD_XKB_DIRECTORY").unwrap_or_else(|| "/usr/share/X11/xkb".into());
    let xkb_base = path_join(&[&xkb_directory, "rules/base.lst"]);
    let f = std::fs::File::open(&xkb_base).map_err(|e| {
        log_error_errno!(
            errno_of(&e),
            "Failed to open keyboard mapping list {xkb_base}"
        )
    })?;

    let section = ["! model", "! layout", "! variant", "! option"][look_for];
    let list = read_x11_keymaps(
        &mut BufReader::new(f),
        section,
        args.get(1).map(String::as_str),
    )
    .map_err(|e| log_error_errno!(e, "Failed to read keyboard mapping list {xkb_base}"))?;
    if list.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "Couldn't find any entries in keyboard mapping list {xkb_base}."
        ));
    }
    print_list(c, &list)
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Context, Vec<String>)>> {
    let mut c = Context {
        bus: None,
        pager_flags: PagerFlags::empty(),
        ask_password: true,
        transport: BusTransport::Local,
        host: None,
        convert: true,
        full: false,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(Some(c.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "full" => c.full = true,
            "no-pager" => c.pager_flags |= PagerFlags::DISABLE,
            "no-ask-password" => c.ask_password = false,
            "host" => {
                c.transport = BusTransport::Remote;
                c.host = Some(opts.arg().into());
            }
            "machine" => {
                c.host = Some(parse_machine_argument(opts.arg())?);
                c.transport = BusTransport::Machine;
            }
            "no-convert" => c.convert = false,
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
    // SAFETY: we have a single thread.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
    log_setup();

    let Some((mut c, args)) = parse_argv(argv)? else {
        return Ok(0);
    };
    let bus = bus_connect_transport(c.transport, c.host.as_deref(), RuntimeScope::System)
        .map_err(|e| bus_log_connect_error(e, c.transport, RuntimeScope::System))?;
    c.bus = Some(bus);
    CLI.dispatch_verb(&args, &mut c)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_keymaps() {
        let text = "! model\n  pc104 Generic 104-key PC\n  pc86\tx\n\n! layout\n  us English\n! variant\n  \
                    dvorak us: English (Dvorak)\n  nodeadkeys de: German\n  dvorak de: German (Dvorak)\n  odd\n! option\n";
        let list =
            |section, layout| read_x11_keymaps(&mut text.as_bytes(), section, layout).unwrap();
        assert_eq!(list("! model", None), ["pc104", "pc86"]);
        assert_eq!(list("! layout", None), ["us"]);
        assert_eq!(list("! variant", None), ["dvorak", "nodeadkeys", "odd"]);
        assert_eq!(list("! variant", Some("de")), ["dvorak", "nodeadkeys"]);
        assert!(list("! option", None).is_empty());
    }
}
