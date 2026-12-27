//! `src/udev/udevadm-control.c`

use sd_basic::creds_util::{PickUpCredential, pick_up_credentials};
use sd_basic::parse_util::safe_atou;
use sd_basic::syslog_util::log_level_from_string;
use sd_basic::time::{USEC_PER_SEC, Usec, parse_sec};
use sd_basic::virt::running_in_chroot;
use sd_basic::{Errno, Result, log_error_errno, log_info};
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, VERSION_WITH_V, option, option_long, option_namespace,
};
use sd_shared::parse_argument::parse_boolean_argument;
use sd_varlink::json::{Builder, Value};
use sd_varlink::varlink_util::varlink_call_and_log;
use systemd_udev::udev_varlink::udev_varlink_connect;

use crate::{common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-control"),
    HELP,
    VERSION_WITH_V,
    option("e", "exit", "", "Instruct the daemon to cleanup and exit"),
    // An alias for compatibility.
    option_long("log-priority", "LEVEL", ""),
    option(
        "l",
        "log-level",
        "LEVEL",
        "Set the udev log level for the daemon",
    ),
    option(
        "s",
        "stop-exec-queue",
        "",
        "Do not execute events, queue only",
    ),
    option("S", "start-exec-queue", "", "Execute events, flush queue"),
    option_long("reload-rules", "", ""),
    option("R", "reload", "", "Reload rules and databases"),
    option_long("env", "KEY=VALUE", ""),
    option(
        "p",
        "property",
        "KEY=VALUE",
        "Set a global property for all events",
    ),
    option("m", "children-max", "N", "Maximum number of children"),
    option_long("ping", "", "Wait for udev to respond to a ping message"),
    option_long("trace", "BOOL", "Enable/disable trace logging"),
    option_long("revert", "", "Revert previously set configurations"),
    option(
        "t",
        "timeout",
        "SECONDS",
        "Maximum time to block for a reply",
    ),
    option_long("load-credentials", "", "Load udev rules from credentials"),
    INTROSPECT_CLI,
];

struct Args {
    env: Vec<String>,
    timeout: Usec,
    ping: bool,
    reload: bool,
    exit: bool,
    max_children: Option<u32>,
    log_level: Option<i32>,
    start_exec_queue: Option<bool>,
    trace: Option<bool>,
    revert: bool,
    load_credentials: bool,
}

impl Args {
    fn has_control_commands(&self) -> bool {
        self.exit
            || self.log_level.is_some()
            || self.start_exec_queue.is_some()
            || self.reload
            || !self.env.is_empty()
            || self.max_children.is_some()
            || self.ping
            || self.trace.is_some()
            || self.revert
    }
}

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args {
        env: Vec::new(),
        timeout: 60 * USEC_PER_SEC,
        ping: false,
        reload: false,
        exit: false,
        max_children: None,
        log_level: None,
        start_exec_queue: None,
        trace: None,
        revert: false,
        load_credentials: false,
    };
    let mut opts = verb_option_parser(argv, "udevadm-control");
    while let Some(c) = opts.option_parse()? {
        match c {
            "exit" => args.exit = true,
            "log-priority" | "log-level" => {
                let arg = opts.arg();
                args.log_level = Some(
                    log_level_from_string(arg)
                        .ok_or(Errno::EINVAL)
                        .map_err(|e| log_error_errno!(e, "Failed to parse log level '{arg}'"))?,
                );
            }
            "stop-exec-queue" => args.start_exec_queue = Some(false),
            "start-exec-queue" => args.start_exec_queue = Some(true),
            "reload-rules" | "reload" => args.reload = true,
            "env" | "property" => {
                let arg = opts.arg();
                if !arg.contains('=') {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "expect <KEY>=<value> instead of '{arg}'"
                    ));
                }
                args.env.push(arg.to_owned());
            }
            "children-max" => {
                let arg = opts.arg();
                let i = safe_atou(arg).map_err(|e| {
                    log_error_errno!(e, "Failed to parse maximum number of children '{arg}'")
                })?;
                if i > i32::MAX as u32 {
                    return Err(log_error_synthetic!(
                        Errno::ERANGE,
                        "Maximum number of children is too large: {arg}"
                    ));
                }
                args.max_children = Some(i);
            }
            "ping" => args.ping = true,
            "trace" => args.trace = Some(parse_boolean_argument("--trace=", opts.optional_arg())?),
            "revert" => args.revert = true,
            "timeout" => {
                let arg = opts.arg();
                args.timeout = parse_sec(arg)
                    .map_err(|e| log_error_errno!(e, "Failed to parse timeout value '{arg}'"))?;
            }
            "load-credentials" => args.load_credentials = true,
            _ => return common_option(c, "control"),
        }
    }

    if !args.has_control_commands() && !args.load_credentials {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "No control command option is specified."
        ));
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This subprogram takes no positional arguments."
        ));
    }
    Ok(Some(args))
}

fn send_control_commands(args: &Args) -> Result {
    let mut link = udev_varlink_connect(args.timeout)
        .map_err(|e| log_error_errno!(e, "Failed to connect to udev via varlink"))?;
    let mut call = |method: &str, parameters: Value| {
        varlink_call_and_log(&mut link, method, parameters).map(drop)
    };

    if args.exit {
        return call("io.systemd.Udev.Exit", Value::Null);
    }
    if args.revert {
        call("io.systemd.Udev.Revert", Value::Null)?;
    }
    if let Some(level) = args.log_level {
        call(
            "io.systemd.service.SetLogLevel",
            Builder::new().integer("level", level).build(),
        )?;
    }
    if let Some(start) = args.start_exec_queue {
        let method = if start {
            "io.systemd.Udev.StartExecQueue"
        } else {
            "io.systemd.Udev.StopExecQueue"
        };
        call(method, Value::Null)?;
    }
    if args.reload {
        call("io.systemd.service.Reload", Value::Null)?;
    }
    if !args.env.is_empty() {
        call(
            "io.systemd.Udev.SetEnvironment",
            Builder::new().strv("assignments", &args.env).build(),
        )?;
    }
    if let Some(n) = args.max_children {
        call(
            "io.systemd.Udev.SetChildrenMax",
            Builder::new().unsigned("number", n).build(),
        )?;
    }
    if args.ping {
        call("io.systemd.service.Ping", Value::Null)?;
    }
    if let Some(trace) = args.trace {
        call(
            "io.systemd.Udev.SetTrace",
            Builder::new().boolean("enable", trace).build(),
        )?;
    }
    Ok(())
}

pub fn verb_control_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    if running_in_chroot() == Ok(true) {
        log_info!("Running in chroot, ignoring request.");
        return Ok(0);
    }

    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if args.load_credentials {
        pick_up_credentials(&[
            PickUpCredential {
                credential_prefix: "udev.conf.",
                target_dir: "/run/udev/udev.conf.d/",
                filename_suffix: ".conf",
            },
            PickUpCredential {
                credential_prefix: "udev.rules.",
                target_dir: "/run/udev/rules.d/",
                filename_suffix: ".rules",
            },
        ])?;
    }
    if args.has_control_commands() {
        send_control_commands(&args)?;
    }
    Ok(0)
}
