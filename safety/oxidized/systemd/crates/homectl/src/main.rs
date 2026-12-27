//! homectl: `src/home/homectl.c`. Under the name systemd-home-fallback-shell it is the shell of users
//! whose home directory is not there yet.

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcrypt.so.2", "libcrypto.so.4";
    suggested: "libfido2.so.1", "libp11-kit.so.0", "libpwquality.so.1";
}

mod fallback_shell;
mod firstboot;
mod homectl_fido2;
mod homectl_pkcs11;
mod homectl_prompts;
mod homectl_recovery_key;
mod options;
mod record;
mod secrets;
mod signing_keys;
mod verbs;

#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::process::ExitCode;

use indexmap::IndexMap;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::{Errno, Result, string_table};
use sd_bus::{Bus, BusResult, Error, Message, RuntimeScope};
use sd_bus_shared::bus_locator::{BUS_HOME_MGR, BusLocator, bus_message_new_method_call};
use sd_bus_shared::bus_util::{
    BusTransport, bus_connect_transport, bus_log_connect_error, bus_log_create_error,
};
use sd_cryptsetup::libfido2_util::Fido2EnrollFlags;
use sd_home_shared::HOME_SLOW_BUS_CALL_TIMEOUT_USEC;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::pager::PagerFlags;
use sd_varlink::json::{FormatFlags, Value};

use crate::fallback_shell::{fallback_shell, is_fallback_shell};
use crate::options::{CLI, parse_argv};

string_table! {
    pub enum ExportFormat {
        /// The full record.
        Full = "full",
        /// Without "status" and "binding", but with the signature.
        Stripped = "stripped",
        /// Without the signature, too.
        Minimal = "minimal",
    }
}

pub struct Context {
    pager_flags: PagerFlags,
    legend: bool,
    ask_password: bool,
    transport: BusTransport,
    host: Option<String>,
    destination: String,
    offline: bool,
    identity: Option<String>,
    identity_extra: Value,
    identity_extra_privileged: Value,
    identity_extra_this_machine: Value,
    identity_extra_other_machines: Value,
    identity_extra_rlimits: Value,
    /// Also applied to the objects "privileged" and "thisMachine".
    identity_filter: Vec<String>,
    identity_filter_rlimits: Vec<String>,
    disk_size: u64,
    disk_size_relative: u64,
    pkcs11_token_uri: Vec<String>,
    fido2_device: Vec<String>,
    fido2_lock_with: Fido2EnrollFlags,
    fido2_cred_alg: i32,
    recovery_key: bool,
    recovery_key_file: Option<String>,
    json_format_flags: FormatFlags,
    export_format: ExportFormat,
    capability_bounding_set: u64,
    capability_ambient_set: u64,
    blob_dir: Option<String>,
    blob_clear: bool,
    /// `None` for a file to delete.
    blob_files: IndexMap<String, Option<OwnedFd>>,
    key_name: Option<String>,
    dry_run: bool,
    seize: bool,
    prompt_new_user: bool,
    prompt_shell: bool,
    prompt_groups: bool,
    chrome: bool,
    mute_console: bool,
}

impl Context {
    fn identity_properties_specified(&self) -> bool {
        self.identity.is_some()
            || [
                &self.identity_extra,
                &self.identity_extra_privileged,
                &self.identity_extra_this_machine,
                &self.identity_extra_other_machines,
                &self.identity_extra_rlimits,
            ]
            .into_iter()
            .any(|v| !is_blank_object(v))
            || !self.identity_filter.is_empty()
            || !self.identity_filter_rlimits.is_empty()
            || !self.pkcs11_token_uri.is_empty()
            || !self.fido2_device.is_empty()
            || self.recovery_key
            || self.blob_dir.is_some()
            || self.blob_clear
            || !self.blob_files.is_empty()
    }

    fn acquire_bus(&self) -> Result<Bus> {
        let bus = bus_connect_transport(self.transport, self.host.as_deref(), RuntimeScope::System)
            .map_err(|e| bus_log_connect_error(e, self.transport, RuntimeScope::System))?;
        bus.set_allow_interactive_authorization(self.ask_password);
        Ok(bus)
    }

    fn open_agent(&self) {
        let _ =
            polkit_agent_open_if_enabled(self.transport == BusTransport::Local, self.ask_password);
    }

    fn bus_mgr(&self) -> BusLocator<'_> {
        BusLocator {
            destination: &self.destination,
            ..BUS_HOME_MGR
        }
    }

    /// Calls a method with the long timeout. The outer error is about the message, and logged already.
    fn slow_call(
        &self,
        bus: &Bus,
        member: &str,
        fill: impl FnOnce(&mut Message) -> Result,
    ) -> Result<BusResult<Message>> {
        let mut m = bus_message_new_method_call(bus, &self.bus_mgr(), member)
            .map_err(bus_log_create_error)?;
        fill(&mut m).map_err(bus_log_create_error)?;
        Ok(bus.call(m, HOME_SLOW_BUS_CALL_TIMEOUT_USEC))
    }
}

/// Logs "WHAT: ERROR".
fn failed(e: &Error, what: impl std::fmt::Display) -> Errno {
    log_error_synthetic!(e.errno(), "{what}: {}", e.bus_error_message())
}

fn is_blank_object(v: &Value) -> bool {
    v.is_null() || v.as_object().is_some_and(|o| o.is_empty())
}

/// `RET_GATHER()`: keeps the first error.
fn gather(ret: &mut Result<i32>, r: Result<i32>) {
    if ret.is_ok() && r.is_err() {
        *ret = r;
    }
}

/// Homed listens to the same variable, so that a second instance can run for debugging without
/// colliding with the one of the system.
fn bus_destination() -> String {
    match std::env::var("SYSTEMD_HOME_DEBUG_SUFFIX") {
        Ok(suffix) => format!("org.freedesktop.home1.{suffix}"),
        Err(_) => BUS_HOME_MGR.destination.into(),
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let destination = bus_destination();

    let argv0 = argv.first().map(|a| a.to_string_lossy().into_owned());
    if argv0.as_deref().is_some_and(is_fallback_shell) {
        return fallback_shell(&argv, destination);
    }
    let Some((mut c, args)) = parse_argv(argv, destination)? else {
        return Ok(0);
    };
    CLI.dispatch_verb(&args, &mut c)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
