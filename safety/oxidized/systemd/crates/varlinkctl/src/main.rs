//! varlinkctl: `src/varlinkctl/varlinkctl.c`

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

mod sock_diag;
mod socket_forward;

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::stat::{Mode, SFlag, fstat, major, minor};
use sd_basic::ansi_color::{ansi_highlight_green_red, on_tty};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::env_util::set_unset_env;
use sd_basic::errno::errno_to_name;
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::fd_util::{
    close_all_fds, fd_cloexec_many, fd_dup, fd_dup_or_reopen_stdio_nonblock, fd_nonblock, move_fd,
    pack_fds,
};
use sd_basic::fs_util::access_fd;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, log_close, log_set_open_when_needed};
use sd_basic::memfd_util::memfd_new_and_seal_string;
use sd_basic::parse_util::parse_fd;
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::pidfd_util::pidfd_get_inode_id_self_cached;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::{self, SD_LISTEN_FDS_START, sd_listen_fds};
use sd_basic::socket_util::socket_xattr_supported;
use sd_basic::strv::strv_sort_uniq;
use sd_basic::terminal_util::{STDIN, STDOUT, columns, getenv_columns, isatty_safe};
use sd_basic::time::{USEC_INFINITY, Usec, parse_sec};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_full,
    log_notice, log_warning_errno,
};
use sd_shared::format_table::{Cell, Table};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, LOWERCASE_J, NO_ASK_PASSWORD, NO_PAGER, Opt, VERSION, option,
    option_long, option_short,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::pretty_print::print_separator;
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb, verb_noarg,
};
use sd_varlink::idl::{self, Interface, SymbolType};
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, FormatFlags, ParseFlags, Value, VariantType,
    parse_json_argument,
};
use sd_varlink::varlink_util::varlink_call_and_log;
use sd_varlink::{
    ERROR_EXPECTED_MORE, ERROR_EXPECTED_UPGRADE, Link, MethodFlags, Reply, Server, ServerFlags,
    Step, Varlink, error_to_errno,
};
use std::ffi::{CString, OsString};
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;

struct Args {
    json_format_flags: FormatFlags,
    pager_flags: PagerFlags,
    method_flags: MethodFlags,
    collect: bool,
    quiet: bool,
    graceful: Vec<String>,
    /// 0 if not specified.
    timeout: Usec,
    exec: bool,
    upgrade: bool,
    push_fds: Vec<OwnedFd>,
    ask_password: bool,
    runtime_scope: RuntimeScope,
}

const ITEMS: &[Item<Args>] = &[
    command(CommandDescription {
        names: &["varlinkctl"],
        abstract_: "Introspect Varlink Services.",
        man_pages: &["varlinkctl(1)"],
        footer: "With --exec, specify the command to invoke:\n  varlinkctl --exec call ADDRESS METHOD PARAMS -- CMDLINE…",
        ..CommandDescription::EMPTY
    }),
    verb(
        verb_info,
        "info",
        &["ADDRESS"],
        2,
        2,
        VerbFlags::empty(),
        "Show service information",
    ),
    verb(
        verb_info,
        "list-interfaces",
        &["ADDRESS"],
        2,
        2,
        VerbFlags::empty(),
        "List interfaces implemented by service",
    ),
    verb(
        verb_introspect,
        "introspect",
        &["ADDRESS [INTERFACE…]"],
        2,
        VERB_ANY,
        VerbFlags::empty(),
        "Show interface definition",
    ),
    verb(
        verb_introspect,
        "list-methods",
        &["ADDRESS [INTERFACE…]"],
        2,
        VERB_ANY,
        VerbFlags::empty(),
        "List methods implemented by services or specific interfaces",
    ),
    verb(
        verb_call,
        "call",
        &["ADDRESS METHOD [PARAMS]"],
        3,
        VERB_ANY,
        VerbFlags::empty(),
        "Invoke method",
    ),
    verb(
        verb_validate_idl,
        "validate-idl",
        &["[FILE]"],
        1,
        2,
        VerbFlags::empty(),
        "Validate interface description",
    ),
    verb_noarg(
        verb_list_registry,
        "list-registry",
        "Show list of services in the service registry",
    ),
    verb_noarg(
        verb_list_sockets,
        "list-sockets",
        "List listening Varlink entrypoint sockets",
    ),
    verb(
        verb_serve,
        "serve",
        &["METHOD CMDLINE…"],
        3,
        VERB_ANY,
        VerbFlags::empty(),
        "Serve a command via varlink protocol upgrade",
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
];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_ASK_PASSWORD,
    NO_PAGER,
    option_long("system", "", "Enumerate system registry"),
    option_long("user", "", "Enumerate user registry"),
    option_long("more", "", "Request multiple responses"),
    option_long("collect", "", "Collect multiple responses in a JSON array"),
    option_long("oneway", "", "Do not request response"),
    JSON,
    LOWERCASE_J,
    option("q", "quiet", "", "Do not output method reply"),
    option_long(
        "graceful",
        "ERROR",
        "Treat specified Varlink error as success",
    ),
    option_long(
        "timeout",
        "SECS",
        "Maximum time to wait for method call completion",
    ),
    option_short("E", "", "Short for --more --timeout=infinity"),
    option_long(
        "upgrade",
        "",
        "Request protocol upgrade (connection becomes raw bidirectional pipe on stdin/stdout after reply)",
    ),
    option_long(
        "exec",
        "",
        "Invoke method and pass response and fds to command",
    ),
    option_long(
        "push-fd",
        "FD",
        "Pass the specified fd along with method call",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// Nobody has to be interested, so errors do not matter.
fn sd_notify(state: &str) {
    let _ = sd_daemon::sd_notify(false, state);
}

/// A path to open or the number of a descriptor to copy.
fn parse_push_fd(arg: &str) -> Result<OwnedFd> {
    if arg.starts_with('/') || arg.starts_with("./") {
        return nix::fcntl::open(
            arg,
            OFlag::O_CLOEXEC | OFlag::O_RDONLY | OFlag::O_NOCTTY,
            Mode::empty(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to open '{arg}'"));
    }
    let fd = parse_fd(arg).inspect_err(|r| {
        log_error_errno_field!(r, "Failed to parse --push-fd= parameter: {arg}");
    })?;
    // A copy, so that the same one can be used several times. This also finds out if it is open.
    // SAFETY: fcntl() fails if it is not.
    let copy = fcntl(
        unsafe { BorrowedFd::borrow_raw(fd) },
        FcntlArg::F_DUPFD_CLOEXEC(3),
    )
    .map_err(|e| log_error_errno!(e, "Failed to duplicate file descriptor {fd}"))?;
    // SAFETY: the descriptor is new.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Args, Vec<String>)>> {
    let mut args = Args {
        json_format_flags: FormatFlags::OFF,
        pager_flags: PagerFlags::empty(),
        method_flags: MethodFlags::empty(),
        collect: false,
        quiet: false,
        graceful: Vec::new(),
        timeout: 0,
        exec: false,
        upgrade: false,
        push_fds: Vec::new(),
        ask_password: true,
        runtime_scope: RuntimeScope::System,
    };

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => {
                return CLI.command_print_help(Some(args.pager_flags)).map(|_| None);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-ask-password" => args.ask_password = false,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "system" => args.runtime_scope = RuntimeScope::System,
            "user" => args.runtime_scope = RuntimeScope::User,
            "more" => args.method_flags = MethodFlags::MORE,
            "collect" => args.collect = true,
            "oneway" => args.method_flags = MethodFlags::ONEWAY,
            "json" => match parse_json_argument(opts.arg()) {
                Ok(Some(flags)) => args.json_format_flags = flags,
                Ok(None) => {
                    println!("pretty\nshort\noff");
                    return Ok(None);
                }
                Err(e) => {
                    return Err(log_error_synthetic!(
                        e,
                        "Unknown argument to --json= switch: {}",
                        opts.arg()
                    ));
                }
            },
            "j" => args.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO,
            "quiet" => args.quiet = true,
            "graceful" => {
                if !idl::varlink_idl_qualified_symbol_name_is_valid(opts.arg()) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Not a valid Varlink error name: {}",
                        opts.arg()
                    ));
                }
                args.graceful.push(opts.arg().to_owned());
            }
            "timeout" if opts.arg().is_empty() => args.timeout = USEC_INFINITY,
            "timeout" => {
                args.timeout = parse_sec(opts.arg()).map_err(|e| {
                    log_error_errno!(e, "Failed to parse --timeout= parameter '{}'", opts.arg())
                })?;
                if args.timeout == 0 {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Timeout cannot be zero."
                    ));
                }
            }
            "E" => {
                args.timeout = USEC_INFINITY;
                args.method_flags = MethodFlags::MORE;
            }
            "upgrade" => args.upgrade = true,
            "exec" => args.exec = true,
            "push-fd" => args.push_fds.push(parse_push_fd(opts.arg())?),
            "introspect-cli" => {
                return CLI.introspect_cli(args.json_format_flags).map(|_| None);
            }
            #[expect(
                clippy::unreachable,
                reason = "the parser returns nothing but what is in OPTIONS"
            )]
            _ => unreachable!("option {c}"),
        }
    }

    // Several replies make a sequence, of which each has to be out when it arrives.
    if args.method_flags.contains(MethodFlags::MORE) {
        args.json_format_flags |= FormatFlags::SEQ | FormatFlags::FLUSH;
    }
    Ok(Some((args, opts.args())))
}

fn varlink_connect_auto(args: &Args, address: &str) -> Result<Varlink> {
    let mut vl = if address.starts_with('/') || address.starts_with("./") {
        let fd = nix::fcntl::open(address, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open '{address}'"))?;
        let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat '{address}'"))?;
        let kind = SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT;

        if kind == SFlag::S_IFSOCK {
            Varlink::connect_address(&format!("/proc/self/fd/{}", fd.as_raw_fd()))
                .map_err(|e| log_error_errno!(e, "Failed to connect to '{address}'"))?
        } else if kind == SFlag::S_IFREG && st.st_mode & 0o111 != 0 {
            // By its path, because "#!" does not work with a path in /proc.
            Varlink::connect_exec(address, &[address])
                .map_err(|e| log_error_errno!(e, "Failed to spawn '{address}' process"))?
        } else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unrecognized path '{address}' is neither an AF_UNIX socket, nor an executable binary."
            ));
        }
    } else {
        Varlink::connect_url(address)
            .map_err(|e| log_error_errno!(e, "Failed to connect to URL '{address}'"))?
    };
    if args.timeout != 0 {
        vl.set_relative_timeout(args.timeout);
    }
    Ok(vl)
}

fn dispatch<T>(reply: &Value, table: &[DispatchField<T>], target: &mut T) -> Result {
    let flags = DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS;
    json::dispatch(reply, table, flags, target)?;
    Ok(())
}

#[derive(Default)]
struct GetInfoData {
    vendor: Option<String>,
    product: Option<String>,
    version: Option<String>,
    url: Option<String>,
    interfaces: Vec<String>,
}

fn verb_info(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    static TABLE: &[DispatchField<GetInfoData>] = sd_varlink::dispatch_table! { GetInfoData;
        "vendor",     VariantType::String, json::dispatch_string, vendor,     json::MANDATORY;
        "product",    VariantType::String, json::dispatch_string, product,    json::MANDATORY;
        "version",    VariantType::String, json::dispatch_string, version,    json::MANDATORY;
        "url",        VariantType::String, json::dispatch_string, url,        json::MANDATORY;
        "interfaces", VariantType::Array,  json::dispatch_strv,   interfaces, json::MANDATORY;
    };

    let mut vl = varlink_connect_auto(args, &argv[1])?;
    let reply = varlink_call_and_log(&mut vl, "org.varlink.service.GetInfo", ())?;
    let list_interfaces = argv[0] == "list-interfaces";

    pager_open(args.pager_flags);

    if args.json_format_flags.enabled() {
        let v = if list_interfaces {
            reply.get("interfaces")
        } else {
            Some(&reply)
        };
        json::dump_stdout(v, args.json_format_flags)?;
        return Ok(0);
    }

    let mut data = GetInfoData::default();
    dispatch(&reply, TABLE, &mut data)?;
    data.interfaces.sort();
    if list_interfaces {
        for i in &data.interfaces {
            println!("{i}");
        }
        return Ok(0);
    }

    let string = |s: Option<String>| Cell::string(s.unwrap_or_default());
    let mut t = Table::new_vertical();
    t.add_many([
        Cell::field("Vendor"),
        string(data.vendor),
        Cell::field("Product"),
        string(data.product),
        Cell::field("Version"),
        string(data.version),
        Cell::field("URL"),
        string(data.url.clone()).url(data.url.unwrap_or_default()),
        Cell::field("Interfaces"),
        Cell::strv(data.interfaces),
    ]);
    t.print_or_warn()?;
    Ok(0)
}

/// How wide to make interface descriptions. Without a terminal that is still up to the user, by
/// way of `$COLUMNS`.
fn break_columns() -> usize {
    if on_tty() {
        columns() as usize
    } else {
        getenv_columns().map_or(usize::MAX, |c| c as usize)
    }
}

fn print_interface(interface: &'static Interface) {
    let text = idl::format_full(interface, idl::FormatFlags::COLOR_AUTO, break_columns());
    print!("{text}");
}

fn verb_introspect(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    #[derive(Default)]
    struct Data {
        interfaces: Vec<String>,
        description: Option<String>,
    }
    static INFO_TABLE: &[DispatchField<Data>] = sd_varlink::dispatch_table! { Data;
        "interfaces", VariantType::Array, json::dispatch_strv, interfaces, json::MANDATORY;
    };
    static DESCRIPTION_TABLE: &[DispatchField<Data>] = sd_varlink::dispatch_table! { Data;
        "description", VariantType::String, json::dispatch_string, description, json::MANDATORY;
    };

    let list_methods = argv[0] == "list-methods";
    let mut interfaces = argv[2..].to_vec();
    if let Some(i) = interfaces
        .iter()
        .find(|i| !idl::varlink_idl_interface_name_is_valid(i))
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Not a valid Varlink interface name: '{i}'"
        ));
    }

    let mut vl = varlink_connect_auto(args, &argv[1])?;
    if interfaces.is_empty() {
        let reply = varlink_call_and_log(&mut vl, "org.varlink.service.GetInfo", ())?;
        let mut data = Data::default();
        dispatch(&reply, INFO_TABLE, &mut data)?;
        interfaces = data.interfaces;
        if interfaces.is_empty() {
            return Err(log_error_synthetic!(
                Errno::ENXIO,
                "Service doesn't report any implemented interfaces."
            ));
        }
        strv_sort_uniq(&mut interfaces);
    }

    if !list_methods && interfaces.len() > 1 {
        args.json_format_flags |= FormatFlags::SEQ;
    }

    let mut methods = Vec::new();
    for (n, name) in interfaces.iter().enumerate() {
        let reply = varlink_call_and_log(
            &mut vl,
            "org.varlink.service.GetInterfaceDescription",
            Builder::new().string("interface", name.as_str()),
        )?;
        if args.json_format_flags.enabled() && !list_methods {
            pager_open(args.pager_flags);
            let _ = json::dump_stdout(Some(&reply), args.json_format_flags);
            continue;
        }

        let mut data = Data::default();
        dispatch(&reply, DESCRIPTION_TABLE, &mut data)?;
        let description = data.description.unwrap_or_default();
        if !list_methods && n > 0 {
            print_separator();
        }

        // Parsed and formatted again, for the colours.
        match idl::parse_from(description.as_bytes(), 0, 0) {
            Err(e) if list_methods => {
                return Err(log_error_errno!(
                    e.errno,
                    "Failed to parse returned interface description at {}:{}",
                    e.line,
                    e.column
                ));
            }
            Err(e) => {
                log_warning_errno!(
                    e.errno,
                    "Failed to parse returned interface description at {}:{}, showing raw interface description",
                    e.line,
                    e.column
                );
                pager_open(args.pager_flags);
                print!("{description}");
                if !description.ends_with('\n') {
                    println!();
                }
            }
            Ok(vi) if list_methods => methods.extend(
                vi.symbols
                    .iter()
                    .filter(|s| s.symbol_type == SymbolType::Method)
                    .map(|s| format!("{}.{}", vi.name, s.name.unwrap_or_default())),
            ),
            Ok(vi) => {
                pager_open(args.pager_flags);
                print_interface(vi);
            }
        }
    }

    if list_methods {
        pager_open(args.pager_flags);
        strv_sort_uniq(&mut methods);
        if args.json_format_flags.enabled() {
            let _ = json::dump_stdout(Some(&json::strv(&methods)), args.json_format_flags);
        } else {
            for m in methods {
                println!("{m}");
            }
        }
    }
    Ok(0)
}

/// Replaces us with a program that gets the descriptors by way of `$LISTEN_FDS`, and nothing
/// else but the standard streams. Returns only if that did not work.
fn exec_with_listen_fds(cmdline: &[String], fds: Vec<OwnedFd>) -> Errno {
    fn run(cmdline: &[String], j: &str, fds: &mut [RawFd]) -> Result<std::convert::Infallible> {
        // SAFETY: we execute the program, or exit right away.
        unsafe { close_all_fds(fds) }
            .map_err(|e| log_error_errno!(e, "Failed to close all remaining file descriptors"))?;
        // SAFETY: they are ours, and nothing else is open.
        unsafe { pack_fds(fds) }
            .map_err(|e| log_error_errno!(e, "Failed to rearrange file descriptors"))?;
        fd_cloexec_many(fds, false)
            .map_err(|e| log_error_errno!(e, "Failed to disable O_CLOEXEC for file descriptors"))?;

        for name in [
            "LISTEN_FDS",
            "LISTEN_PID",
            "LISTEN_PIDFDID",
            "LISTEN_FDNAMES",
        ] {
            let _ = set_unset_env(name, None, true);
        }
        if !fds.is_empty() {
            let set = |name: &str, value: String| {
                set_unset_env(name, Some(&value), true)
                    .map_err(|e| log_error_errno!(e, "Failed to set ${name} environment variable"))
            };
            set("LISTEN_FDS", fds.len().to_string())?;
            set("LISTEN_PID", std::process::id().to_string())?;
            if let Ok(id) = pidfd_get_inode_id_self_cached() {
                set("LISTEN_PIDFDID", id.to_string())?;
            }
        }

        log_debug!("Executing: {j}");
        let argv: Vec<CString> = cmdline
            .iter()
            .map(|a| CString::new(a.as_str()).ok().ok_or(Errno::EINVAL))
            .collect::<Result<_>>()?;
        nix::unistd::execvp(&argv[0], &argv)
            .map_err(|e| log_error_errno!(e, "Failed to execute '{j}'"))
    }

    let j = quote_command_line(cmdline, ShellEscapeFlags::empty());
    log_close();
    log_set_open_when_needed(true);
    let mut fds: Vec<RawFd> = fds.into_iter().map(IntoRawFd::into_raw_fd).collect();
    match run(cmdline, &j, &mut fds) {
        Err(e) => e,
        Ok(never) => match never {},
    }
}

/// For when our descriptors are gone, and nothing that has some may run anymore.
fn exit_now() -> ! {
    // SAFETY: never returns.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

/// Switches a descriptor back to blocking mode, which it has in common with others who use it.
struct NonblockReset(Option<BorrowedFd<'static>>);

impl Drop for NonblockReset {
    fn drop(&mut self) {
        if let Some(fd) = self.0 {
            let _ = fd_nonblock(fd, false);
        }
    }
}

/// A non-blocking version of a standard stream, preferably one that leaves the mode of the
/// original alone.
fn dup_stdio_fd(fd: BorrowedFd<'static>, flags: OFlag) -> Result<(OwnedFd, NonblockReset)> {
    match fd_dup_or_reopen_stdio_nonblock(fd, flags) {
        Ok(copy) => return Ok((copy, NonblockReset(None))),
        // Sockets, for example, cannot be opened again.
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to reopen fd {}, using a dup instead",
                fd.as_raw_fd()
            );
        }
    }
    let copy = fd_dup(fd)?;
    let changed = fd_nonblock(copy.as_fd(), true)?;
    Ok((copy, NonblockReset(changed.then_some(fd))))
}

fn call_and_upgrade(
    args: &Args,
    address: &str,
    method: &str,
    parameters: Value,
    cmdline: &[String],
) -> Result<i32> {
    let mut vl = varlink_connect_auto(args, address)?;
    let failed = |e| log_error_errno!(e, "Failed to upgrade connection via {method}()");
    let (reply, fds) = vl.call_and_upgrade(method, parameters).map_err(failed)?;
    if let Some(error_id) = reply.error_id {
        return Err(log_error_synthetic!(
            Errno::EBADE,
            "Upgrade via {method}() failed with error: {error_id}"
        ));
    }
    let (input, output) = fds.ok_or(Errno::EPROTO).map_err(failed)?;

    if !cmdline.is_empty() {
        // The program finds the connection where it would find a terminal.
        sd_notify("READY=1");
        log_close();
        log_set_open_when_needed(true);

        let (input, output) = (input.into_raw_fd(), output.into_raw_fd());
        // SAFETY: we execute the program, or exit right away.
        let r = unsafe { close_all_fds(&[input, output]) }
            .map_err(|e| log_error_errno!(e, "Failed to close remaining file descriptors"))
            .and_then(|()| {
                // SAFETY: it is ours.
                unsafe { move_fd(input, libc::STDIN_FILENO, Some(false)) }
                    .map_err(|e| log_error_errno!(e, "Failed to move upgraded connection to stdin"))
            })
            .and_then(|_| {
                // SAFETY: it is ours.
                unsafe { move_fd(output, libc::STDOUT_FILENO, Some(false)) }.map_err(|e| {
                    log_error_errno!(e, "Failed to move upgraded connection to stdout")
                })
            });
        if r.is_ok() {
            exec_with_listen_fds(cmdline, Vec::new());
        }
        exit_now();
    }

    // splice() looks at the mode of the socket, not at its own flag for this.
    fd_nonblock(input.as_fd(), true)
        .map_err(|e| log_error_errno!(e, "Failed to set upgraded input fd to non-blocking mode"))?;
    fd_nonblock(output.as_fd(), true).map_err(|e| {
        log_error_errno!(e, "Failed to set upgraded output fd to non-blocking mode")
    })?;
    let (stdin, _reset_stdin) = dup_stdio_fd(STDIN, OFlag::O_RDONLY)
        .map_err(|e| log_error_errno!(e, "Failed to dup stdin"))?;
    let (stdout, _reset_stdout) = dup_stdio_fd(STDOUT, OFlag::O_WRONLY)
        .map_err(|e| log_error_errno!(e, "Failed to dup stdout"))?;

    socket_forward::socket_forward((stdin, stdout), (input, output))
        .map_err(|e| log_error_errno!(e, "Failed to run socket forward for varlink"))?;
    Ok(0)
}

/// Tells the service manager and the user about an error, unless it is one that is expected.
/// `what` is how to call the call.
fn handle_error(args: &Args, what: &str, error_id: &str, parameters: &Value) -> Result {
    sd_notify(&format!("VARLINKERROR={error_id}"));
    if args.graceful.iter().any(|g| g == error_id) {
        log_full!(
            if args.quiet { LOG_DEBUG } else { LOG_INFO },
            "{what} returned expected error: {error_id}"
        );
        return Ok(());
    }
    match error_to_errno(error_id, parameters) {
        Errno::EBADR => Err(log_error_synthetic!(
            Errno::EBADE,
            "{what} failed: {error_id}"
        )),
        e => Err(log_error_errno!(e, "{what} failed")),
    }
}

fn call_more(args: &Args, vl: &mut Varlink, method: &str, parameters: Value) -> Result<i32> {
    vl.observe(method, parameters)
        .map_err(|e| log_error_errno!(e, "Failed to issue {method}() call"))?;

    let mut result = Ok(0);
    while !vl.is_idle() {
        let step = vl
            .process()
            .map_err(|e| log_error_errno!(e, "Failed to process varlink connection"))?;
        match step {
            Step::Progress => {}
            Step::Idle => {
                vl.wait(USEC_INFINITY).map_err(|e| {
                    log_error_errno!(e, "Failed to wait for varlink connection events")
                })?;
            }
            Step::Reply(reply) => {
                match &reply.error_id {
                    Some(id) => {
                        if let Err(e) = handle_error(args, "Method call", id, &reply.parameters) {
                            result = Err(e);
                        }
                    }
                    // For subscriptions the first reply says that they are in place.
                    None => sd_notify("READY=1"),
                }
                if !args.quiet {
                    let _ = json::dump_stdout(Some(&reply.parameters), args.json_format_flags);
                }
            }
        }
    }
    result
}

/// Runs the command with the reply as its input, and the descriptors that came with it.
fn exec_reply(args: &Args, reply: Reply, cmdline: &[String]) -> Result<i32> {
    sd_notify("READY=1");
    let formatted = json::format(&reply.parameters, args.json_format_flags)
        .map_err(|e| log_error_errno!(e, "Failed to format reply"))?;
    let mfd = memfd_new_and_seal_string(Some("varlink-reply"), &formatted)
        .map_err(|e| log_error_errno!(e, "Failed to allocate memfd for reply"))?;
    let fds = reply.fds.into_iter().flatten().collect();

    // SAFETY: it is ours, and nobody reads from the old one here.
    if let Err(e) = unsafe { move_fd(mfd.into_raw_fd(), libc::STDIN_FILENO, Some(false)) } {
        log_error_errno!(e, "Failed to move reply to STDIN_FILENO");
        exit_now();
    }
    exec_with_listen_fds(cmdline, fds);
    exit_now();
}

fn verb_call(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    if argv.len() > 4 && !args.exec {
        return Err(log_error_synthetic!(Errno::EINVAL, "Too many arguments."));
    }
    if args.exec && argv.len() < 5 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Expected command line to execute."
        ));
    }
    if args.exec && (args.collect || !args.method_flags.is_empty()) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--exec and --collect/--more/--oneway may not be combined."
        ));
    }
    if args.upgrade
        && (args.collect
            || !args.method_flags.is_empty()
            || !args.push_fds.is_empty()
            || !args.graceful.is_empty())
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--upgrade may not be combined with --collect/--more/--oneway/--push-fd=/--graceful."
        ));
    }

    let _ = polkit_agent_open_if_enabled(true, args.ask_password);

    let (address, method) = (argv[1].as_str(), argv[2].as_str());
    let parameter = argv.get(3).filter(|p| *p != "-");
    let cmdline = argv.get(4..).unwrap_or_default();

    if !idl::varlink_idl_qualified_symbol_name_is_valid(method) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Not a valid qualified method name: '{method}' (Expected valid Varlink interface name, followed by a dot, followed by a valid Varlink symbol name.)"
        ));
    }

    if args.upgrade {
        // Never from standard input, which is what the connection is for.
        let jp = match parameter {
            Some(p) => json::parse(p, ParseFlags::MUST_BE_OBJECT)
                .map_err(|e| log_error_errno!(e.errno, "Failed to parse parameters"))?,
            None => Value::NULL,
        };
        return call_and_upgrade(args, address, method, jp, cmdline);
    }

    if !args.json_format_flags.enabled() {
        args.json_format_flags -= FormatFlags::OFF;
        // As short as possible for a program, and for users the same as -j.
        if !args.exec {
            args.json_format_flags |= FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO;
        }
    }
    args.json_format_flags |= FormatFlags::NEWLINE;

    let (source, parsed) = match parameter {
        // Counted from the program name, as the user does.
        Some(p) => {
            let source = "<argv[4]>";
            let v = json::parse_with_source(p, source, ParseFlags::MUST_BE_OBJECT);
            (source, v)
        }
        None => {
            if isatty_safe(STDIN) && !args.quiet {
                log_notice!(
                    "Expecting method call parameter JSON object on standard input. (Provide empty string or {{}} for no parameters.)"
                );
            }
            let source = "<stdin>";
            let stdin = &mut std::io::stdin();
            let v = json::parse_file(stdin, Some(source), ParseFlags::MUST_BE_OBJECT);
            (source, v)
        }
    };
    let jp = match parsed {
        Ok(v) => v,
        // Nothing at all is as good as an empty object.
        Err(e) if e.errno == Errno::ENODATA => Value::NULL,
        Err(e) => {
            return Err(log_error_errno!(
                e.errno,
                "Failed to parse parameters at {source}:{}:{}",
                e.line,
                e.column
            ));
        }
    };

    let mut vl = varlink_connect_auto(args, address)?;
    if !args.push_fds.is_empty() {
        vl.set_allow_fd_passing_output(true)
            .map_err(|e| log_error_errno!(e, "Failed to enable fd passing"))?;
        for fd in args.push_fds.drain(..) {
            vl.push_fd(fd)
                .map_err(|e| log_error_errno!(e, "Failed to push file descriptor"))?;
        }
    }

    let failed = |e| log_error_errno!(e, "Failed to issue {method}() call");
    let what = format!("Method call {method}()");

    if args.method_flags.contains(MethodFlags::ONEWAY) && !args.collect {
        vl.send(method, jp).map_err(failed)?;
        vl.flush()
            .map_err(|e| log_error_errno!(e, "Failed to flush Varlink connection"))?;
        return Ok(0);
    }
    if args.method_flags.contains(MethodFlags::MORE) && !args.collect {
        return call_more(args, &mut vl, method, jp);
    }

    let reply = if args.collect {
        vl.collect_full(method, jp)
    } else {
        if args.exec
            && let Err(e) = vl.set_allow_fd_passing_input(true)
        {
            log_debug_errno!(e, "Unable to enable file descriptor receiving, ignoring");
        }
        vl.call_full(method, jp)
    }
    .map_err(failed)?;

    let r = match reply.error_id.as_deref() {
        None => Ok(()),
        Some(ERROR_EXPECTED_MORE)
            if !args.collect && !args.graceful.iter().any(|g| g == ERROR_EXPECTED_MORE) =>
        {
            sd_notify(&format!("VARLINKERROR={ERROR_EXPECTED_MORE}"));
            Err(log_error_synthetic!(
                Errno::EBADE,
                "{what} failed: called without 'more' flag, but flag needs to be set."
            ))
        }
        Some(id) => handle_error(args, &what, id, &reply.parameters),
    };
    if args.exec && r.is_ok() {
        return exec_reply(args, reply, cmdline);
    }
    if !args.quiet {
        pager_open(args.pager_flags);
        let _ = json::dump_stdout(Some(&reply.parameters), args.json_format_flags);
    }
    r.map(|()| 0)
}

fn verb_validate_idl(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let (name, text) = match argv.get(1) {
        Some(name) => (
            name.as_str(),
            std::fs::read(name).map_err(|e| {
                log_error_errno!(e, "Failed to read interface description file '{name}'")
            })?,
        ),
        None => {
            let mut text = Vec::new();
            std::io::stdin().read_to_end(&mut text).map_err(|e| {
                log_error_errno!(e, "Failed to read interface description from stdin")
            })?;
            ("<stdin>", text)
        }
    };

    let vi = idl::parse(text).map_err(|e| {
        let at = format!("{name}:{}:{}", e.line, e.column);
        match e.errno {
            Errno::EBADMSG => log_error_synthetic!(e.errno, "{at}: Bad syntax."),
            Errno::ENETUNREACH => log_error_synthetic!(
                e.errno,
                "{at}: Failed to parse interface description due an unresolved type."
            ),
            _ => log_error_errno!(e.errno, "{at}: Failed to parse interface description"),
        }
    })?;
    idl::varlink_idl_consistent(vi, LOG_ERR).map_err(|e| match e {
        Errno::EUCLEAN => log_error_errno_field!(e, "Interface is inconsistent."),
        Errno::ENOTUNIQ => {
            log_error_errno_field!(e, "Field or symbol not unique in interface.")
        }
        _ => log_error_errno!(e, "Failed to check interface for consistency"),
    })?;

    if !args.quiet {
        pager_open(args.pager_flags);
        print_interface(vi);
    }
    Ok(0)
}

/// Prints a table, with a line below that says how many of `what` there are.
fn print_table(
    args: &Args,
    mut table: Table,
    empty: &str,
    listed: impl Fn(usize) -> String,
) -> Result<i32> {
    let json = args.json_format_flags.enabled();
    if !table.is_empty() || json {
        table
            .print_with_pager(args.json_format_flags, args.pager_flags, true)
            .map_err(|e| log_error_errno!(e, "Failed to output table"))?;
    }
    if !json {
        if table.is_empty() {
            println!("{empty}");
        } else {
            println!("\n{}", listed(table.rows() - 1));
        }
    }
    Ok(0)
}

fn verb_list_registry(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let path = runtime_directory_generic(args.runtime_scope, "varlink/registry")
        .map_err(|e| log_error_errno!(e, "Failed to determine registry path"))?;

    let mut table = Table::new(&["interface", "entrypoint"]);
    table.set_sort(&[0]);

    let entries = match std::fs::read_dir(&path) {
        Ok(dir) => dir
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|e| log_error_errno!(e, "Failed to enumerate '{path}'"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(log_error_errno!(e, "Failed to open '{path}'")),
    };
    for entry in entries {
        use std::os::unix::fs::FileTypeExt;

        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if !idl::varlink_idl_interface_name_is_valid(&name) {
            log_debug!(
                "Found file '{name}' whose names does not qualify as valid Varlink interface name, skipping."
            );
            continue;
        }
        let j = format!("{path}/{name}");
        let kind = entry
            .file_type()
            .map_err(|e| log_error_errno!(e, "Failed to enumerate '{path}'"))?;
        let socket = if kind.is_symlink() {
            match chase(&j, None, ChaseFlags::MUST_BE_SOCKET) {
                Ok(c) => c.path,
                Err(e) => {
                    log_warning_errno!(e, "Failed to resolve '{j}', skipping");
                    continue;
                }
            }
        } else if kind.is_socket() {
            j
        } else {
            log_debug!("Ignoring inode '{name}' of unexpected type.");
            continue;
        };
        table.add_many([Cell::string(name), Cell::string(format!("unix:{socket}"))]);
    }

    print_table(args, table, "No services registered.", |n| {
        format!("{n} registered services listed.")
    })
}

/// Checks that the path a socket was bound to still leads to that socket, and that it is one of
/// Varlink's. Returns whether we may connect to it.
fn check_entrypoint(path: &str, s: &sock_diag::UnixSocket) -> Option<Result> {
    let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let fd = match nix::fcntl::open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to open reported AF_UNIX socket path '{path}', skipping"
            );
            return None;
        }
    };
    let st = fstat(&fd)
        .inspect_err(|e| {
            log_debug_errno!(
                *e,
                "Failed to stat reported AF_UNIX socket path '{path}', skipping"
            );
        })
        .ok()?;
    if SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT != SFlag::S_IFSOCK {
        log_debug!("Reported AF_UNIX socket path '{path}' is not a socket, skipping.");
        return None;
    }
    if st.st_ino as u32 != s.ino {
        log_debug!(
            "Inode of reported AF_UNIX socket path '{path}' does not match netlink data, skipping."
        );
        return None;
    }
    if (major(st.st_dev) as u32) << 20 | minor(st.st_dev) as u32 != s.dev {
        log_debug!(
            "Backing device of reported AF_UNIX socket path '{path}' does not match netlink data, skipping."
        );
        return None;
    }

    match sd_basic::xattr_util::fgetxattr_malloc(fd.as_fd(), "user.varlink") {
        Ok(role) if role == b"entrypoint" => Some(access_fd(fd.as_fd(), libc::W_OK)),
        Ok(_) => None,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to read 'user.varlink' xattr of '{path}', skipping"
            );
            None
        }
    }
}

fn verb_list_sockets(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    match socket_xattr_supported() {
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if S_IFSOCK inodes support xattrs"
            ));
        }
        Ok(false) => {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "This kernel does not support extended attributes on socket inodes, cannot enumerate Varlink sockets."
            ));
        }
        Ok(true) => {}
    }

    let sockets = sock_diag::listening_unix_sockets()
        .map_err(|e| log_error_errno!(e, "Failed to issue AF_UNIX socket dump"))?;

    let mut table = Table::new(&["path", "access"]);
    table.set_sort(&[0]);
    for s in &sockets {
        let name = s.name.strip_suffix(&[0]).unwrap_or(&s.name);
        if name.contains(&0) {
            continue;
        }
        let Some(path) = std::ffi::OsStr::from_bytes(name).to_str() else {
            log_debug!("Failed to convert AF_UNIX socket name to string, skipping.");
            continue;
        };
        if !path.starts_with('/') {
            log_debug!("Got non-absolute AF_UNIX socket path '{path}', skipping.");
            continue;
        }
        let Some(access) = check_entrypoint(path, s) else {
            continue;
        };
        let text = match access {
            Ok(()) => "yes".to_owned(),
            Err(e) => match errno_to_name(e as i32) {
                Some(name) => format!("no ({name})"),
                None => format!("no ({})", e as i32),
            },
        };
        table.add_many([
            Cell::path(path),
            Cell::string(text).color(ansi_highlight_green_red(access.is_ok())),
        ]);
    }

    print_table(args, table, "No sockets found.", |n| {
        format!("{n} entrypoint sockets listed.")
    })
}

/// Hands the connection to a new process that runs the command.
#[expect(
    clippy::ptr_arg,
    reason = "methods get the state of the server as it is"
)]
fn method_serve_upgrade(
    cmdline: &mut Vec<String>,
    link: &Link<()>,
    _: &Value,
    flags: MethodFlags,
) -> Result {
    if !flags.contains(MethodFlags::UPGRADE) {
        return link.error(ERROR_EXPECTED_UPGRADE, ());
    }
    let (input, output) = link
        .reply_and_upgrade(())
        .map_err(|e| log_error_errno!(e, "Failed to upgrade connection"))?;

    let r = pidref_safe_fork_full(
        "(serve)",
        Some([input.as_raw_fd(), output.as_raw_fd(), libc::STDERR_FILENO]),
        &mut [],
        ForkFlags::RESET_SIGNALS
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::REARRANGE_STDIO
            | ForkFlags::DETACH
            | ForkFlags::LOG,
    )?;
    if matches!(r, ForkResult::Child(_)) {
        let argv: Vec<CString> = cmdline
            .iter()
            .filter_map(|a| CString::new(a.as_str()).ok())
            .collect();
        let Err(e) = nix::unistd::execvp(&argv[0], &argv);
        log_error_errno!(e, "Failed to execute '{}'", cmdline[0]);
        exit_now();
    }
    Ok(())
}

fn verb_serve(argv: &[String], _: usize, _: &mut Args) -> Result<i32> {
    let method = argv[1].as_str();
    let mut cmdline = argv[2..].to_vec();

    let Some((interface, name)) = method
        .rsplit_once('.')
        .filter(|_| idl::varlink_idl_qualified_symbol_name_is_valid(method))
    else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Not a valid qualified method name: '{method}'"
        ));
    };

    match sd_listen_fds(true) {
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to determine passed file descriptors"
            ));
        }
        Ok(0) => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "No file descriptors passed via socket activation."
            ));
        }
        Ok(1) => {}
        Ok(n) => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Expected exactly one socket activation fd, got {n}."
            ));
        }
    }

    let s = Server::<Vec<String>>::new(ServerFlags::UPGRADABLE);
    s.set_description(format!("serve:{method}"));
    s.bind_method(method, method_serve_upgrade)
        .map_err(|e| log_error_errno!(e, "Failed to bind method '{method}'"))?;

    // As much of a definition as the name allows, so that the service can be introspected.
    let symbols = vec![idl::method_full(
        name.to_owned().leak(),
        idl::REQUIRES_UPGRADE,
        &[],
    )];
    let definition = idl::interface(interface.to_owned().leak(), symbols.leak());
    s.add_interface(Box::leak(Box::new(definition)))
        .map_err(|e| log_error_errno!(e, "Failed to add interface for method '{method}'"))?;

    // SAFETY: socket activation passed the descriptor for us to have.
    let fd = unsafe { OwnedFd::from_raw_fd(SD_LISTEN_FDS_START) };
    s.listen_fd(fd)
        .map_err(|e| log_error_errno!(e, "Failed to listen on socket activation fd"))?;
    sd_notify("READY=1");

    s.run(&mut cmdline)
        .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    Ok(0)
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some((mut args, verb_args)) = parse_argv(argv)? else {
        return Ok(0);
    };
    CLI.dispatch_verb(&verb_args, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
