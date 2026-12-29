//! systemd-ask-password: `src/ask-password/ask-password.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::io::Write;
use std::os::fd::BorrowedFd;
use std::process::ExitCode;

use sd_basic::ask_password_api::{AskPasswordFlags, AskPasswordRequest, ask_password_auto};
use sd_basic::constants::DEFAULT_TIMEOUT_USEC;
use sd_basic::time::{Usec, now, parse_sec, usec_add};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_bus::bus_polkit::PolkitFlags;
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async_full;
use sd_daemon_shared::varlink_event::varlink_server_loop_auto;
use sd_daemon_shared::{Daemon, VarlinkLink, VarlinkServer, application};

use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long, option_short};
use sd_shared::parse_argument::parse_boolean_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::interfaces::varlink_io_systemd_ask_password::VL_INTERFACE_IO_SYSTEMD_ASK_PASSWORD;
use sd_varlink::json::{self, DispatchField, FormatFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{InvocationFlags, MethodFlags, ServerFlags, dispatch_table, invocation};

struct Args {
    icon: Option<String>,
    id: Option<String>,
    key_name: Option<String>,
    credential_name: Option<String>,
    message: Option<String>,
    timeout: Usec,
    multiple: bool,
    no_output: bool,
    flags: AskPasswordFlags,
    newline: bool,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-ask-password"],
    abstract_: "Query the user for a passphrase, via the TTY or a UI agent.",
    argspec: &["MESSAGE"],
    man_pages: &["systemd-ask-password(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("icon", "NAME", "Icon name"),
    option_long("timeout", "SEC", "Timeout in seconds"),
    option_long(
        "echo",
        "yes|no|masked",
        "Control whether to show password while typing",
    )
    .optional_arg(),
    option_short("e", "", "Equivalent to --echo[=yes]"),
    option_long("emoji", "yes|no|auto", "Show a lock and key emoji"),
    option_long("no-tty", "", "Ask question via agent even on TTY"),
    option_long("accept-cached", "", "Accept cached passwords"),
    option_long("multiple", "", "List multiple passwords if available"),
    option_long(
        "id",
        "ID",
        "Query identifier (e.g. \"cryptsetup:/dev/sda5\")",
    ),
    option_long("keyname", "NAME", "Kernel key name for caching passwords"),
    option_long("no-output", "", "Do not print password to standard output"),
    option_long(
        "credential",
        "NAME",
        "Credential name for ImportCredential=, LoadCredential= or SetCredential= credentials",
    ),
    option_long("user", "", "Ask only our own user's agents"),
    option_long("system", "", "Ask agents of the system and of all users"),
    option_short(
        "n",
        "",
        "Do not suffix password written to standard output with newline",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        icon: None,
        id: None,
        key_name: None,
        credential_name: None,
        message: None,
        timeout: DEFAULT_TIMEOUT_USEC,
        multiple: false,
        no_output: false,
        flags: AskPasswordFlags::PUSH_CACHE,
        newline: true,
    };
    // Without privileges only our own agents can answer.
    args.flags
        .set(AskPasswordFlags::USER, !nix::unistd::geteuid().is_root());
    let mut emoji = String::new();

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "icon" => args.icon = Some(opts.arg().into()),
            "timeout" => {
                args.timeout = parse_sec(opts.arg()).map_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --timeout= parameter: {}",
                        opts.arg()
                    )
                })?;
            }
            "echo" | "e" => {
                let (echo, silent) = match opts.optional_arg() {
                    None => (true, false),
                    Some("" | "masked") => (false, false),
                    Some(s) => {
                        let b = parse_boolean_argument("--echo=", Some(s))?;
                        (b, !b)
                    }
                };
                args.flags.set(AskPasswordFlags::ECHO, echo);
                args.flags.set(AskPasswordFlags::SILENT, silent);
            }
            "emoji" => emoji = opts.arg().into(),
            "no-tty" => args.flags |= AskPasswordFlags::NO_TTY,
            "accept-cached" => args.flags |= AskPasswordFlags::ACCEPT_CACHED,
            "multiple" => args.multiple = true,
            "id" => args.id = Some(opts.arg().into()),
            "keyname" => args.key_name = Some(opts.arg().into()),
            "no-output" => args.no_output = true,
            "credential" => args.credential_name = Some(opts.arg().into()),
            "user" => args.flags |= AskPasswordFlags::USER,
            "system" => args.flags -= AskPasswordFlags::USER,
            "n" => args.newline = false,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    let echo = args.flags.contains(AskPasswordFlags::ECHO);
    let hide_emoji = match emoji.as_str() {
        "" | "auto" => echo,
        emoji => !parse_boolean_argument("--emoji=", Some(emoji))?,
    };
    args.flags.set(AskPasswordFlags::HIDE_EMOJI, hide_emoji);

    let message = opts.args().join(" ");
    if opts.n_args() > 0 {
        args.message = Some(message);
    } else if echo {
        // Otherwise it would say "Password:", which this most likely is not.
        args.message = Some("Input:".into());
    }
    Ok(Some(args))
}

sd_basic::string_table! {
    enum EchoMode {
        Off = "off",
        On = "on",
        Masked = "masked",
    }
}

struct MethodAskParameters {
    message: Option<String>,
    keyring: Option<String>,
    icon: Option<String>,
    id: Option<String>,
    timeout_usec: u64,
    until_usec: u64,
    accept_cached: Option<bool>,
    push_cache: Option<bool>,
    echo_mode: Option<EchoMode>,
}

/// The state of the Varlink service.
struct Service {
    daemon: Daemon<Self>,
    args: Args,
}

application!(Service, daemon);

fn vl_method_ask(
    s: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const STRICT: u32 = json::STRICT;
    const TABLE: &[DispatchField<MethodAskParameters>] = dispatch_table! { MethodAskParameters;
        "message", VariantType::String, json::dispatch_string, message, STRICT;
        "keyname", VariantType::String, json::dispatch_string, keyring, STRICT;
        "icon", VariantType::String, json::dispatch_string, icon, STRICT;
        "id", VariantType::String, json::dispatch_string, id, STRICT;
        "timeoutUSec", _, json::dispatch_uint64, timeout_usec, 0;
        "untilUSec", _, json::dispatch_uint64, until_usec, 0;
        "acceptCached", VariantType::Boolean, json::dispatch_tristate, accept_cached, 0;
        "pushCache", VariantType::Boolean, json::dispatch_tristate, push_cache, 0;
        "echo", VariantType::String, |n, v, f, t: &mut Option<EchoMode>| {
            json::dispatch_enum(n, v, f, t, |s| EchoMode::from_string_with_boolean(s, EchoMode::On))
        }, echo_mode, 0;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = MethodAskParameters {
        message: None,
        keyring: None,
        icon: None,
        id: None,
        timeout_usec: DEFAULT_TIMEOUT_USEC,
        until_usec: u64::MAX,
        accept_cached: None,
        push_cache: None,
        echo_mode: None,
    };
    link.dispatch(parameters, TABLE, &mut p)?;

    let good_user = s
        .args
        .flags
        .contains(AskPasswordFlags::USER)
        .then(|| nix::unistd::getuid().as_raw());
    let allowed = varlink_verify_polkit_async_full(
        s,
        link,
        None,
        "io.systemd.ask-password.ask",
        &[],
        good_user,
        PolkitFlags::empty(),
    )?;
    if allowed.is_none() {
        return Ok(());
    }

    let args = &s.args;
    let input = link.fds()?.0;
    let mut req = AskPasswordRequest {
        message: p.message.as_deref().or(args.message.as_deref()),
        icon: p.icon.as_deref().or(args.icon.as_deref()),
        id: p.id.as_deref().or(args.id.as_deref()),
        keyring: p.keyring.as_deref().or(args.key_name.as_deref()),
        credential: args.credential_name.as_deref(),
        // SAFETY: the connection stays open until we have replied.
        hup_fd: Some(unsafe { BorrowedFd::borrow_raw(input) }),
        ..Default::default()
    };
    // Zero in one of them means to only look at the cache.
    if p.timeout_usec != 0 && p.until_usec != 0 {
        req.until = usec_add(now(libc::CLOCK_MONOTONIC), p.timeout_usec).min(p.until_usec);
    }

    let mut flags = args.flags;
    flags.set(AskPasswordFlags::NO_AGENT, req.until == 0);
    if let Some(b) = p.accept_cached {
        flags.set(AskPasswordFlags::ACCEPT_CACHED, b);
    }
    if let Some(b) = p.push_cache {
        flags.set(AskPasswordFlags::PUSH_CACHE, b);
    }
    if let Some(mode) = p.echo_mode {
        flags.set(AskPasswordFlags::ECHO, mode == EchoMode::On);
        flags.set(AskPasswordFlags::SILENT, mode == EchoMode::Off);
    }

    match ask_password_auto(&req, flags) {
        Ok(l) => {
            link.set_output_sensitive();
            let mut o = json::Map::new();
            o.insert("passwords".into(), l.to_vec().into());
            link.reply(o)
        }
        Err(Errno::EUNATCH) => {
            link.error("io.systemd.AskPassword.NoPasswordAvailable", Value::NULL)
        }
        Err(Errno::ETIME) => link.error("io.systemd.AskPassword.TimeoutReached", Value::NULL),
        // The client is gone.
        Err(Errno::ECONNRESET) => {
            link.close();
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn vl_server(args: Args) -> Result {
    let server: VarlinkServer<Service> = varlink_server_new(ServerFlags::INHERIT_USERDATA);
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_ASK_PASSWORD)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[("io.systemd.AskPassword.Ask", vl_method_ask)])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink method"))?;
    Daemon::new()
        .and_then(|daemon| varlink_server_loop_auto(&mut Service { daemon, args }, server))
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    if invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?
    {
        return vl_server(args).map(|()| 0);
    }

    let req = AskPasswordRequest {
        message: args.message.as_deref(),
        icon: args.icon.as_deref(),
        id: args.id.as_deref(),
        keyring: args.key_name.as_deref(),
        credential: Some(args.credential_name.as_deref().unwrap_or("password")),
        until: if args.timeout > 0 {
            usec_add(now(libc::CLOCK_MONOTONIC), args.timeout)
        } else {
            0
        },
        ..Default::default()
    };
    let l = ask_password_auto(&req, args.flags)
        .map_err(|e| log_error_errno!(e, "Failed to query password"))?;

    let mut stdout = sd_basic::stdio::stdout();
    for p in &l[..if args.multiple {
        l.len()
    } else {
        l.len().min(1)
    }] {
        if !args.no_output {
            let _ = stdout.write_all(p.as_bytes());
            if args.newline {
                let _ = stdout.write_all(b"\n");
            }
        }
        let _ = stdout.flush();
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
