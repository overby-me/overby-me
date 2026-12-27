use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;
use crate::json::{self, Value};
use crate::{ERROR_PERMISSION_DENIED, Link, MethodFlags};
use sd_basic::env_util::env_assignment_is_valid;
use sd_basic::{Result, log, log_debug};

pub const METHOD_PING: Symbol = method("Ping", &[]);

pub const METHOD_RELOAD: Symbol = method("Reload", &[POLKIT_INPUT_COMMENT, POLKIT_INPUT]);

pub const METHOD_SET_LOG_LEVEL: Symbol = method(
    "SetLogLevel",
    &[
        comment("The maximum log level, using BSD syslog log level integers."),
        input("level", INT, NULLABLE),
    ],
);

pub const METHOD_GET_LOG_LEVEL: Symbol = method(
    "GetLogLevel",
    &[
        comment("The current maximum log level, using BSD syslog level integers."),
        output("level", INT, 0),
    ],
);

pub const METHOD_GET_ENVIRONMENT: Symbol = method(
    "GetEnvironment",
    &[
        comment("Returns the current environment block, i.e. the contents of environ[]."),
        output("environment", STRING, NULLABLE | ARRAY),
    ],
);

pub const ERROR_INCONSISTENT_ENVIRONMENT: Symbol = error("InconsistentEnvironment", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_SERVICE: Interface = interface(
    "io.systemd.service",
    &[
        interface_comment("An interface to control basic properties of systemd services."),
        symbol_comment("Checks if the service is running."),
        METHOD_PING,
        symbol_comment("Reloads configuration files."),
        METHOD_RELOAD,
        symbol_comment("Sets the maximum log level."),
        METHOD_SET_LOG_LEVEL,
        symbol_comment("Gets the maximum log level."),
        METHOD_GET_LOG_LEVEL,
        symbol_comment("Get current environment block."),
        METHOD_GET_ENVIRONMENT,
        symbol_comment("Returned if the environment block is currently not in a valid state."),
        ERROR_INCONSISTENT_ENVIRONMENT,
    ],
);

// Implementations that do for any service, to pass to `Server::bind_method()`.

pub fn varlink_method_ping<M, U>(
    _: &mut M,
    link: &Link<U>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    log_debug!("Received io.systemd.service.Ping");
    link.reply(())
}

/// Lets only root and the user the service runs as in.
fn check_same_user<U>(link: &Link<U>, parameters: &Value) -> Result {
    let uid = link.peer_uid()?;
    if uid != 0 && uid != nix::unistd::getuid().as_raw() {
        return link.error(ERROR_PERMISSION_DENIED, parameters.clone());
    }
    Ok(())
}

pub fn varlink_method_set_log_level<M, U>(
    _: &mut M,
    link: &Link<U>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        level: i32,
    }
    static TABLE: &[json::DispatchField<Parameters>] = crate::dispatch_table! { Parameters;
        "level", _, json::dispatch_log_level, level, json::MANDATORY;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    check_same_user(link, parameters)?;

    log_debug!("Received io.systemd.service.SetLogLevel({})", p.level);
    log::log_set_max_level(p.level);
    link.reply(())
}

pub fn varlink_method_get_log_level<M, U>(
    _: &mut M,
    link: &Link<U>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    log_debug!("Received io.systemd.service.GetLogLevel()");
    link.reply(json::Builder::new().integer("level", log::log_get_max_level()))
}

/// Unlike `/proc/PID/environ`, this is the environment as the service sees it by now. Not for
/// other users, because some people pass secrets that way.
pub fn varlink_method_get_environment<M, U>(
    _: &mut M,
    link: &Link<U>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    check_same_user(link, parameters)?;
    log_debug!("Received io.systemd.service.GetEnvironment()");

    let environment: Option<Vec<String>> = std::env::vars_os()
        .map(|(k, v)| {
            let assignment = format!("{}={}", k.to_str()?, v.to_str()?);
            env_assignment_is_valid(&assignment).then_some(assignment)
        })
        .collect();
    match environment {
        Some(l) => link.reply(json::Builder::new().strv("environment", l)),
        None => link.error(
            "io.systemd.service.InconsistentEnvironment",
            parameters.clone(),
        ),
    }
}
