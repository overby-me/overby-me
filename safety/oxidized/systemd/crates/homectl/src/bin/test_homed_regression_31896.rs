//! `src/home/test-homed-regression-31896.c`, which TEST-46-HOMED runs: homed must not crash when the last
//! reference to a home goes away while an operation is queued,
//! <https://github.com/systemd/systemd/pull/31896>.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::log::{LOG_DEBUG, log_set_max_level};
use sd_basic::{Errno, Result, log_error};
use sd_bus::RuntimeScope;
use sd_bus::names::SD_BUS_ERROR_NO_REPLY;
use sd_bus_shared::bus_locator::{BUS_HOME_MGR, bus_call_method, bus_call_method_async};
use sd_bus_shared::bus_util::{BusTransport, bus_connect_transport};
use sd_shared::main_func::{log_setup, main_function};

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    log_set_max_level(LOG_DEBUG);
    let bus = bus_connect_transport(BusTransport::Local, None, RuntimeScope::System)?;

    let mut args = argv.into_iter().skip(1);
    let (Some(username), None) = (args.next(), args.next()) else {
        log_error!("One argument expected, the name of a user.");
        return Err(Errno::EINVAL);
    };
    let username = username.to_str().ok_or(Errno::EINVAL)?;

    // The descriptor in the reply is the reference.
    let _reference = bus_call_method(
        &bus,
        &BUS_HOME_MGR,
        "RefHomeUnrestricted",
        &(username, true),
    )?;
    bus_call_method_async(&bus, &BUS_HOME_MGR, "AuthenticateHome", &(username, "{}"))?;
    bus.flush()?;

    match bus_call_method(&bus, &BUS_HOME_MGR, "ReleaseHome", &(username,)) {
        // This is what a crash looks like from here. Any other error is fine.
        Err(e) if e.has_name(SD_BUS_ERROR_NO_REPLY) => {
            log_error!("homed is gone: {e}");
            Err(Errno::ENOTRECOVERABLE)
        }
        _ => Ok(0),
    }
}

fn main() -> ExitCode {
    main_function(run)
}
