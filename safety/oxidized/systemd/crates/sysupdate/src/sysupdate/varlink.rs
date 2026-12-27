//! `io.systemd.SysUpdate`

use sd_basic::env_util::getenv_bool;
use sd_basic::{Errno, Result, log_error_errno};
use sd_bus::Bus;
use sd_daemon_shared::bus_event::bus_attach_event;
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async;
use sd_daemon_shared::varlink_event::varlink_server_loop_auto;
use sd_daemon_shared::{Daemon, VarlinkLink, VarlinkServer, application};
use sd_event::PRIORITY_NORMAL;
use sd_varlink::interfaces::varlink_io_systemd_sys_update::VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE;
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, Value, VariantType, json_log};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, ServerFlags, dispatch_table};

use crate::sysupdate_target::{TargetClass, TargetIdentifier};
use crate::sysupdate_util::component_name_valid;

use super::context::{Context, ReadDefinitionsFlags, context_load_offline, context_load_online};
use super::features::feature_to_json;
use super::targets::{context_enumerate_targets, context_load_paths_from_target};

struct Server {
    daemon: Daemon<Self>,
    system_bus: Option<Bus>,
}

application!(Server, daemon);

type Link = VarlinkLink<Server>;

const NO_SUCH_TARGET: &str = "io.systemd.SysUpdate.NoSuchTarget";

#[derive(Default)]
struct TargetParameters {
    class: Option<TargetClass>,
    name: Option<String>,
}

#[derive(Default)]
struct Parameters {
    target: Option<TargetIdentifier>,
}

fn dispatch_target_class(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    class: &mut Option<TargetClass>,
) -> Result {
    json::dispatch_enum(name, v, flags, class, TargetClass::from_string)
}

fn dispatch_target_identifier(
    _: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<TargetIdentifier>,
) -> Result {
    const TABLE: &[DispatchField<TargetParameters>] = dispatch_table! { TargetParameters;
        "class", VariantType::String, dispatch_target_class, class, json::MANDATORY;
        "name", VariantType::String, json::dispatch_string, name, json::NULLABLE;
    };
    let mut p = TargetParameters::default();
    json::dispatch_nested(v, TABLE, flags, &mut p)?;
    let class = p.class.ok_or(Errno::EINVAL)?;

    if (class == TargetClass::Host) != p.name.is_none() {
        json_log(flags, format_args!("Target name does not match class."));
        return Err(Errno::ENXIO);
    }
    if let Some(name) = &p.name
        && class == TargetClass::Component
        && !component_name_valid(name)
    {
        json_log(flags, format_args!("Component name invalid: {name}"));
        return Err(Errno::EINVAL);
    }
    *target = Some(TargetIdentifier {
        class,
        name: p.name,
    });
    Ok(())
}

/// The context is always offline, unless the method says otherwise.
fn context_for_varlink() -> Context {
    Context {
        verify: (getenv_bool("SYSTEMD_SYSUPDATE_NO_VERIFY") == Ok(true)).then_some(false),
        ..Context::default()
    }
}

fn verify_polkit(
    s: &mut Server,
    link: &Link,
    action: &str,
    details: &[(&str, &str)],
) -> Result<bool> {
    let bus = match s.system_bus.clone() {
        Some(bus) => bus,
        None => {
            let bus = Bus::open_system_with_description(Some("sysupdate-system"))
                .map_err(|e| log_error_errno!(e, "Failed to get system bus connection"))?;
            bus_attach_event(s, &bus, PRIORITY_NORMAL)
                .map_err(|e| log_error_errno!(e, "Failed to attach system bus to event loop"))?;
            s.system_bus.insert(bus).clone()
        }
    };
    varlink_verify_polkit_async(s, link, Some(&bus), action, details)
}

fn vl_method_list_features(
    _: &mut Server,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "target", VariantType::Object, dispatch_target_identifier, target, json::MANDATORY;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let target = p.target.ok_or(Errno::EINVAL)?;

    // Everybody may see this list.
    let mut c = context_for_varlink();
    let r = context_load_paths_from_target(&mut c, &target).and_then(|()| {
        context_load_offline(&mut c, true, ReadDefinitionsFlags::REQUIRES_ANY_TRANSFERS)
    });
    match r {
        Err(Errno::ENOENT) => return link.error(NO_SUCH_TARGET, Value::Null),
        r => r?,
    }
    let features: Vec<Value> = c
        .features
        .values()
        .map(|f| feature_to_json(&c, f))
        .collect();
    link.reply(Builder::new().pair("features", features))
}

fn vl_method_check_new(s: &mut Server, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "target", VariantType::Object, dispatch_target_identifier, target, json::MANDATORY;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let target = p.target.ok_or(Errno::EINVAL)?;

    let mut details = vec![("class", target.class.as_str()), ("offline", "0")];
    if let Some(name) = &target.name {
        details.push(("name", name));
    }
    if !verify_polkit(s, link, "org.freedesktop.sysupdate1.check", &details)? {
        return Ok(());
    }

    let mut c = context_for_varlink();
    c.offline = false;
    let r = context_load_paths_from_target(&mut c, &target).and_then(|()| {
        context_load_online(
            &mut c,
            true,
            ReadDefinitionsFlags::REQUIRES_ENABLED_TRANSFERS
                | ReadDefinitionsFlags::REQUIRES_ANY_TRANSFERS,
        )
    });
    match r {
        Err(Errno::ENOENT) => return link.error(NO_SUCH_TARGET, Value::Null),
        r => r?,
    }
    match c.candidate {
        Some(n) => {
            link.reply(Builder::new().string("available", c.update_sets[n].version.as_str()))
        }
        None => link.error("io.systemd.SysUpdate.NoUpdateNeeded", Value::Null),
    }
}

fn vl_method_list_targets(
    _: &mut Server,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch::<()>(parameters, &[], &mut ())?;

    // Everybody may see this list.
    let mut c = context_for_varlink();
    context_load_offline(&mut c, true, ReadDefinitionsFlags::empty())?;
    let targets: Vec<Value> = context_enumerate_targets(&c)?
        .into_iter()
        .map(|t| {
            let id = Builder::new()
                .enumeration("class", t.class.as_str())
                .string("name", t.name.as_deref())
                .build();
            Builder::new().pair("id", id).build()
        })
        .collect();
    link.reply(Builder::new().pair("targets", targets))
}

/// Serves whoever started us.
pub fn vl_server() -> Result {
    let server: VarlinkServer<Server> =
        varlink_server_new(ServerFlags::ACCOUNT_UID | ServerFlags::INHERIT_USERDATA);
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[
            ("io.systemd.SysUpdate.CheckNew", vl_method_check_new),
            ("io.systemd.SysUpdate.ListFeatures", vl_method_list_features),
            ("io.systemd.SysUpdate.ListTargets", vl_method_list_targets),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink method"))?;

    let mut s = Server {
        daemon: Daemon::new()
            .map_err(|e| log_error_errno!(e, "Failed to allocate Varlink server"))?,
        system_bus: None,
    };
    varlink_server_loop_auto(&mut s, server)
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}
