use std::path::Path;
use std::sync::OnceLock;

use sd_basic::ansi_color::{
    ansi_highlight_green, ansi_highlight_red, ansi_highlight_yellow, ansi_normal,
};
use sd_basic::errno::errno_of;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, MANDATORY, Value, VariantType,
};
use sd_varlink::varlink_util::varlink_call_and_log;
use sd_varlink::{ERROR_METHOD_NOT_FOUND, Varlink, dispatch_table, error_to_errno};

use crate::Context;

pub fn varlink_connect_networkd() -> Result<Varlink> {
    const ADDRESS: &str = "/run/systemd/netif/io.systemd.Network";
    let mut vl = Varlink::connect_address(ADDRESS)
        .map_err(|e| log_error_errno!(e, "Failed to connect to network service {ADDRESS}"))?;
    vl.set_description("varlink-network");
    vl.set_allow_fd_passing_output(true).map_err(|e| {
        log_error_errno!(e, "Failed to allow passing file descriptor through varlink")
    })?;

    let reply = varlink_call_and_log(&mut vl, "io.systemd.Network.GetNamespaceId", Value::NULL)?;

    #[derive(Default)]
    struct Parameters {
        id: u64,
    }
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "NamespaceId", VariantType::Unsigned, json::dispatch_uint64, id, MANDATORY;
    };
    let mut p = Parameters::default();
    json::dispatch(
        &reply,
        TABLE,
        DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS,
        &mut p,
    )?;

    if p.id == 0 {
        log_debug!(
            "systemd-networkd.service not running in a network namespace (?), skipping netns check."
        );
    } else {
        let st = nix::sys::stat::stat("/proc/self/ns/net")
            .map_err(|e| log_error_errno!(e, "Failed to determine our own network namespace ID"))?;
        if p.id != st.st_ino {
            return Err(log_error_synthetic!(
                Errno::EREMOTE,
                "networkctl must be invoked in same network namespace as systemd-networkd.service."
            ));
        }
    }
    Ok(vl)
}

pub fn reload_networkd(c: &Context, reconfigure_links: bool) -> Result {
    let mut vl = varlink_connect_networkd()?;
    let _ = polkit_agent_open_if_enabled(true, c.ask_password);

    const METHOD: &str = "io.systemd.Network.Reload";
    let parameters = Builder::new()
        .boolean("reconfigureLinks", reconfigure_links)
        .boolean("allowInteractiveAuthentication", c.ask_password);
    let reply = vl
        .call_full(METHOD, parameters)
        .map_err(|e| log_error_errno!(e, "Failed to call {METHOD} varlink method"))?;
    let Some(error_id) = &reply.error_id else {
        return Ok(());
    };

    if error_id == ERROR_METHOD_NOT_FOUND {
        if !reconfigure_links {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Installed version of systemd-networkd does not support --no-reconfigure."
            ));
        }
        // An older networkd.
        let parameters = Builder::new().boolean("allowInteractiveAuthentication", c.ask_password);
        return varlink_call_and_log(&mut vl, "io.systemd.service.Reload", parameters).map(drop);
    }

    let e = error_to_errno(error_id, &reply.parameters);
    if e != Errno::EBADR {
        return Err(log_error_errno!(
            e,
            "Failed to call {METHOD} varlink method"
        ));
    }
    Err(log_error_errno_field!(
        e,
        "Failed to call {METHOD} varlink method: {error_id}"
    ))
}

pub fn reload_udevd() -> Result {
    let mut vl = match Varlink::connect_address("/run/udev/io.systemd.Udev") {
        Err(Errno::ENOENT) => {
            log_debug!("systemd-udevd is not running, skipping reload.");
            return Ok(());
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to connect to udev"))?,
    };
    vl.set_description("udev");
    varlink_call_and_log(&mut vl, "io.systemd.service.Reload", Value::NULL).map(drop)
}

pub fn networkd_is_running() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(
        || match Path::new("/run/systemd/netif/state").try_exists() {
            Ok(b) => b,
            Err(e) => {
                log_debug_errno!(
                    errno_of(&e),
                    "Failed to determine whether networkd is running, assuming it's not"
                );
                false
            }
        },
    )
}

/// How to begin and how to end to show something in color.
#[derive(Clone, Copy)]
pub struct Color {
    pub on: &'static str,
    pub off: &'static str,
}

impl Color {
    const NONE: Self = Self { on: "", off: "" };

    fn new(on: &'static str) -> Self {
        Self {
            on,
            off: ansi_normal(),
        }
    }
}

pub fn operational_state_to_color(name: Option<&str>, state: Option<&str>) -> Color {
    match (name, state) {
        (_, Some("routable" | "enslaved")) | (Some("lo"), Some("carrier")) => {
            Color::new(ansi_highlight_green())
        }
        (_, Some("degraded")) => Color::new(ansi_highlight_yellow()),
        _ => Color::NONE,
    }
}

pub fn setup_state_to_color(state: Option<&str>) -> Color {
    match state {
        Some("configured") => Color::new(ansi_highlight_green()),
        Some("configuring") => Color::new(ansi_highlight_yellow()),
        Some("failed" | "linger") => Color::new(ansi_highlight_red()),
        _ => Color::NONE,
    }
}

pub fn online_state_to_color(state: Option<&str>) -> Color {
    match state {
        Some("online") => Color::new(ansi_highlight_green()),
        Some("partial") => Color::new(ansi_highlight_yellow()),
        _ => Color::NONE,
    }
}

pub fn acquire_link_description(vl: &mut Varlink, ifindex: i32) -> Result<Value> {
    varlink_call_and_log(
        vl,
        "io.systemd.Network.Link.Describe",
        Builder::new().integer("InterfaceIndex", ifindex),
    )
}

/// ENODATA if there is none.
pub fn json_variant_find_object<'a>(v: &'a Value, object_names: &[&str]) -> Result<&'a Value> {
    object_names
        .iter()
        .try_fold(v, |v, name| v.get(name))
        .filter(|v| !v.is_null())
        .ok_or(Errno::ENODATA)
}

pub fn dump_json(v: &Value, c: &Context) -> Result {
    json::dump_stdout(Some(v), c.json_format_flags)
}
