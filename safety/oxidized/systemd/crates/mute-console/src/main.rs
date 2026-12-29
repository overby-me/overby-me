//! systemd-mute-console: `src/mute-console/mute-console.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::daemon_util::notify_start;
use sd_basic::printk_util::{sysctl_printk_read, sysctl_printk_write};
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_info};
use sd_bus::bus_util::bus_connect_system_systemd;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_event::{EventLoop, HasEventLoop};
use sd_shared::event_util::{HasExit, event_loop, event_set_signal_exit, event_set_watchdog};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::parse_argument::parse_boolean_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::interfaces::varlink_io_systemd_mute_console::VL_INTERFACE_IO_SYSTEMD_MUTE_CONSOLE;
use sd_varlink::json::{self, DispatchField, FormatFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{
    InvocationFlags, Link, MethodFlags, Server, ServerFlags, dispatch_table, invocation,
};

struct Args {
    mute_pid1: bool,
    mute_kernel: bool,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-mute-console"],
    abstract_: "Mute status output to the console.",
    man_pages: &["systemd-mute-console(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("kernel", "BOOL", "Mute kernel log output"),
    option_long("pid1", "BOOL", "Mute PID 1 status output"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        mute_pid1: true,
        mute_kernel: true,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "kernel" => args.mute_kernel = parse_boolean_argument("--kernel=", Some(opts.arg()))?,
            "pid1" => args.mute_pid1 = parse_boolean_argument("--pid1=", Some(opts.arg()))?,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    Ok(Some(args))
}

/// An empty value is for what PID 1 would do on its own.
fn set_show_status(value: &str) -> Result {
    let bus = bus_connect_system_systemd()
        .map_err(|e| log_error_errno!(e, "Failed to connect to systemd"))?;
    let r = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "SetShowStatus", &(value,));
    bus.flush_close();
    r.map(drop).map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Failed to issue SetShowStatus() method call: {}",
            e.bus_error_message()
        )
    })
}

/// What to mute, and what there is to be undone.
struct Mute {
    mute_pid1: bool,
    mute_kernel: bool,
    muted_pid1: bool,
    saved_kernel: Option<i32>,
}

impl Mute {
    fn new(mute_pid1: bool, mute_kernel: bool) -> Self {
        Self {
            mute_pid1,
            mute_kernel,
            muted_pid1: false,
            saved_kernel: None,
        }
    }

    fn mute_pid1(&mut self) -> Result {
        if !self.mute_pid1 {
            log_debug!("Muting of PID 1 status console output disabled.");
            return Ok(());
        }
        set_show_status("no")?;
        log_debug!("Successfully muted PID 1 status console output.");
        self.muted_pid1 = true;
        Ok(())
    }

    fn unmute_pid1(&mut self) -> Result {
        if !self.muted_pid1 {
            if self.mute_pid1 {
                log_debug!("Not restoring PID 1 status console output level.");
            }
            return Ok(());
        }
        set_show_status("")?;
        log_debug!("Successfully unmuted PID 1 status console output.");
        self.muted_pid1 = false;
        Ok(())
    }

    fn mute_kernel(&mut self) -> Result {
        if !self.mute_kernel {
            log_debug!("Muting of kernel printk() console output disabled.");
            return Ok(());
        }
        if detect_container().is_ok_and(|v| v != Virtualization::None) {
            log_debug!(
                "Skipping muting of printk() console output, because running in a container."
            );
            self.mute_kernel = false;
            return Ok(());
        }

        let level = printk_level()?;
        if level == 0 {
            log_info!("Not muting kernel printk() console output, since it is already disabled.");
            return Ok(());
        }
        sysctl_printk_write(0).map_err(|e| {
            log_error_errno!(e, "Failed to change kernel printk() console output level")
        })?;
        log_debug!("Successfully muted kernel printk() console output.");
        self.saved_kernel = Some(level);
        Ok(())
    }

    fn unmute_kernel(&mut self) -> Result {
        let Some(saved) = self.saved_kernel else {
            if self.mute_kernel {
                log_debug!("Not restoring kernel printk() console output level.");
            }
            return Ok(());
        };
        if printk_level()? != 0 {
            log_info!(
                "Not unmuting kernel printk() console output, since it has been changed externally in the meantime."
            );
            return Ok(());
        }
        sysctl_printk_write(saved).map_err(|e| {
            log_error_errno!(e, "Failed to unmute kernel printk() console output level")
        })?;
        log_debug!("Successfully unmuted kernel printk() console output.");
        self.saved_kernel = None;
        Ok(())
    }
}

fn printk_level() -> Result<i32> {
    sysctl_printk_read()
        .map_err(|e| log_error_errno!(e, "Failed to read kernel printk() console output level"))
}

/// The console is muted for as long as the client keeps the connection.
fn vl_method_mute(
    _: &mut (),
    link: &Link<Option<Mute>>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<Mute>] = dispatch_table! { Mute;
        "kernel", VariantType::Boolean, json::dispatch_bool, mute_kernel, 0;
        "pid1", VariantType::Boolean, json::dispatch_bool, mute_pid1, 0;
    };

    // One request per connection.
    if link.userdata().is_some() {
        return Err(Errno::EBUSY);
    }
    let mut c = Mute::new(true, true);
    link.dispatch(parameters, TABLE, &mut c)?;

    let r = c.mute_pid1();
    let r = r.and(c.mute_kernel());
    *link.userdata() = Some(c);
    r?;
    // The call stays open until the client disconnects.
    link.defer();
    link.notify(Value::NULL)
}

fn vl_server() -> Result {
    let flags = ServerFlags::ROOT_ONLY
        | ServerFlags::MYSELF_ONLY
        | ServerFlags::HANDLE_SIGINT
        | ServerFlags::HANDLE_SIGTERM;
    let server: Server<(), Option<Mute>> = varlink_server_new(flags);
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_MUTE_CONSOLE)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[("io.systemd.MuteConsole.Mute", vl_method_mute)])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    server.bind_disconnect(|(), link| {
        if let Some(mut c) = link.userdata().take() {
            let _ = c.unmute_pid1();
            let _ = c.unmute_kernel();
        }
    });
    server
        .loop_auto(&mut ())
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}

/// Nothing but the wait for a signal.
struct Wait {
    event: EventLoop<Self>,
    exit_code: Option<i32>,
}

impl HasEventLoop for Wait {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for Wait {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    if invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?
    {
        return vl_server().map(|()| 0);
    }
    if !args.mute_pid1 && !args.mute_kernel {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Not asked to mute anything, refusing."
        ));
    }

    let mut wait = Wait {
        event: EventLoop::new()
            .map_err(|e| log_error_errno!(e, "Failed to get default event source"))?,
        exit_code: None,
    };
    let _ = event_set_watchdog(&mut wait.event);
    let _ = event_set_signal_exit(&mut wait);

    let mut c = Mute::new(args.mute_pid1, args.mute_kernel);
    let mut ret = c.mute_pid1();
    ret = ret.and(c.mute_kernel());

    let _notify = notify_start(
        "READY=1\nSTATUS=Console status output muted temporarily.",
        "STOPPING=1\nSTATUS=Console status output unmuted.",
    );
    ret = ret.and(
        event_loop(&mut wait)
            .map(drop)
            .map_err(|e| log_error_errno!(e, "Failed to run event loop")),
    );
    ret = ret.and(c.unmute_pid1());
    ret = ret.and(c.unmute_kernel());
    ret.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
