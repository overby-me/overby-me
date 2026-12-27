//! `io.systemd.SysInstall`

use std::cell::RefCell;
use std::rc::Rc;

use sd_basic::machine_credential::{MachineCredentialContext, machine_credential_add};
use sd_basic::string_table;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_debug, log_error_errno};
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async;
use sd_daemon_shared::varlink_event::{AttachedClient, varlink_server_loop_auto_full};
use sd_daemon_shared::{Daemon, VarlinkLink, VarlinkServer, application};
use sd_varlink::interfaces::varlink_io_systemd_sys_install::VL_INTERFACE_IO_SYSTEMD_SYS_INSTALL;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, MANDATORY, NULLABLE, STRICT, Value, VariantType,
};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, Reply, ServerFlags, Varlink, dispatch_table};

use crate::context::{
    SysInstallContext, connect_to_repart, invoke_repart_dry_run, settle_definitions,
};

pub struct Service {
    daemon: Daemon<Self>,
}

application!(Service, daemon, Object = (), LinkData = Option<AttachedClient>);

pub type Link = VarlinkLink<Service>;

string_table! {
    enum DeviceFit {
        EnoughFreeSpace = "enough-free-space",
        InsufficientFreeSpace = "insufficient-free-space",
        DiskTooSmall = "disk-too-small",
        ConflictingDiskLabelPresent = "conflicting-disk-label-present",
    }
}

struct ListCandidateDevices {
    definitions: Vec<String>,
    subscribe: bool,
    link: Link,
    /// A second connection to systemd-repart, which tells what each of the devices is good for.
    dry_run_repart_link: Option<Varlink>,
}

#[derive(Default)]
struct DevicesResponse {
    node: Option<String>,
    symlinks: Vec<String>,
    diskseq: Option<u64>,
    size: Option<u64>,
    model: Option<String>,
    vendor: Option<String>,
    subsystem: Option<String>,
    action: Option<String>,
}

impl ListCandidateDevices {
    /// A device of systemd-repart, for our client with what we found out about it.
    fn fetch_candidate_devices_reply(&mut self, reply: &Reply) -> Result {
        const TABLE: &[DispatchField<DevicesResponse>] = dispatch_table! { DevicesResponse;
            "node", VariantType::String, json::dispatch_string, node, 0;
            "symlinks", VariantType::Array, json::dispatch_strv, symlinks, 0;
            "diskseq", _, json::dispatch_optional(json::dispatch_uint64), diskseq, 0;
            "sizeBytes", _, json::dispatch_optional(json::dispatch_uint64), size, 0;
            "model", VariantType::String, json::dispatch_string, model, 0;
            "vendor", VariantType::String, json::dispatch_string, vendor, 0;
            "subsystem", VariantType::String, json::dispatch_string, subsystem, 0;
            "action", VariantType::String, json::dispatch_string, action, 0;
        };
        match reply.error_id.as_deref() {
            None => {}
            Some("io.systemd.Repart.NoCandidateDevices") => {
                let id = "io.systemd.SysInstall.NoCandidateDevices";
                return self.link.error(id, Value::Null);
            }
            Some(id) => return self.link.error(id, Value::Null),
        }

        let mut p = DevicesResponse::default();
        json::dispatch(
            &reply.parameters,
            TABLE,
            DispatchFlags::ALLOW_EXTENSIONS,
            &mut p,
        )
        .map_err(|e| e.errno)?;

        if self.subscribe {
            match p.action.as_deref().unwrap_or_default() {
                "ready" => return self.link.notify(Builder::new().string("action", "ready")),
                "remove" => {
                    return self.link.notify(
                        Builder::new()
                            .string("action", "remove")
                            .string("node", p.node.as_deref()),
                    );
                }
                "add" => {}
                action => {
                    log_debug!(
                        "Skip unsupported action '{action}' while fetching candidate devices."
                    );
                    return Ok(());
                }
            }
        }

        let (r, metrics) = invoke_repart_dry_run(
            &mut self.dry_run_repart_link,
            p.node.as_deref(),
            false,
            &self.definitions,
        );
        let fit = match r {
            Ok(()) => DeviceFit::EnoughFreeSpace,
            Err(Errno::ENOSPC) => DeviceFit::InsufficientFreeSpace,
            Err(Errno::E2BIG) => DeviceFit::DiskTooSmall,
            Err(Errno::EHWPOISON) => DeviceFit::ConflictingDiskLabelPresent,
            Err(e) => return Err(e),
        };

        let v = Builder::new()
            .string("node", p.node.as_deref())
            .strv_non_empty("symlinks", &p.symlinks)
            .non_null("diskseq", p.diskseq)
            .non_null("sizeBytes", p.size)
            .string_non_empty("model", p.model.as_deref())
            .string_non_empty("vendor", p.vendor.as_deref())
            .string_non_empty("subsystem", p.subsystem.as_deref())
            .enumeration("fit", fit.as_str());
        let mut v = metrics.append_to(v);
        if self.subscribe {
            v = v.string("action", "add");
        }
        if reply.continues() {
            self.link.notify(v)
        } else {
            self.link.reply(v)
        }
    }
}

struct ListCandidateDevicesParameters {
    definitions: Vec<String>,
    subscribe: bool,
}

fn vl_method_list_candidate_devices(
    m: &mut Service,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<ListCandidateDevicesParameters>] = dispatch_table! { ListCandidateDevicesParameters;
        "definitions", VariantType::Array, json::dispatch_strv_path, definitions, STRICT;
        "subscribe", VariantType::Boolean, json::dispatch_bool, subscribe, 0;
    };
    // One at a time.
    if link.userdata().data.is_some() {
        return Err(Errno::EBUSY);
    }
    let action = "io.systemd.sysinstall.ListCandidateDevices";
    if !varlink_verify_polkit_async(m, link, None, action, &[])? {
        return Ok(());
    }
    let mut p = ListCandidateDevicesParameters {
        definitions: Vec::new(),
        subscribe: false,
    };
    link.dispatch(parameters, TABLE, &mut p)?;

    let context = Rc::new(RefCell::new(ListCandidateDevices {
        definitions: settle_definitions(&p.definitions)?,
        subscribe: p.subscribe,
        link: link.clone(),
        dry_run_repart_link: None,
    }));
    let mut repart_link = None;
    connect_to_repart(&mut repart_link)?;
    let repart_link = repart_link.ok_or(Errno::ENOTCONN)?;
    let on_reply = move |_: &mut Service, _: &AttachedClient, reply: Reply| {
        if let Err(e) = context.borrow_mut().fetch_candidate_devices_reply(&reply) {
            log_debug!("Reply callback returned error, ignoring: {e}");
        }
    };
    let client = AttachedClient::attach(m, repart_link, 0, Rc::new(on_reply)).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to attach io.systemd.Repart.ListCandidateDevices() varlink connection to event loop"
        )
    })?;
    client
        .varlink()
        .observe(
            "io.systemd.Repart.ListCandidateDevices",
            Builder::new()
                .boolean("subscribe", p.subscribe)
                .boolean("ignoreRoot", true),
        )
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to issue io.systemd.Repart.ListCandidateDevices() varlink call"
            )
        })?;
    // It shall last as long as our client wants to know.
    client.varlink().set_relative_timeout(USEC_INFINITY);
    link.userdata().data = Some(client);
    Ok(())
}

fn vl_on_disconnect(m: &mut Service, link: &Link) {
    let client = link.userdata().data.take();
    if let Some(client) = client {
        client.close(m);
    }
}

struct CredentialParameters {
    id: Option<String>,
    value: Vec<u8>,
}

fn credentials_from_json_array(v: &Value) -> Result<MachineCredentialContext> {
    const TABLE: &[DispatchField<CredentialParameters>] = dispatch_table! { CredentialParameters;
        "id", VariantType::String, json::dispatch_string, id, MANDATORY;
        "value", VariantType::String, json::dispatch_unbase64, value, MANDATORY;
    };
    let mut credentials = MachineCredentialContext::default();
    for credential in v.as_array().into_iter().flatten() {
        let mut p = CredentialParameters {
            id: None,
            value: Vec::new(),
        };
        json::dispatch(credential, TABLE, DispatchFlags::empty(), &mut p).map_err(|e| e.errno)?;
        machine_credential_add(
            &mut credentials,
            p.id.as_deref().unwrap_or_default(),
            p.value,
        )?;
    }
    Ok(credentials)
}

struct RunParameters {
    node: Option<String>,
    definitions: Vec<String>,
    erase: bool,
    variables: bool,
    kernel_image: Option<String>,
    copy_locale: bool,
    copy_keymap: bool,
    copy_timezone: bool,
    credentials: Value,
}

fn vl_method_run(m: &mut Service, link: &Link, parameters: &Value, flags: MethodFlags) -> Result {
    const TABLE: &[DispatchField<RunParameters>] = dispatch_table! { RunParameters;
        "node", VariantType::String, json::dispatch_path, node, MANDATORY | STRICT;
        "definitions", VariantType::Array, json::dispatch_strv_path, definitions, NULLABLE | STRICT;
        "erase", VariantType::Boolean, json::dispatch_bool, erase, MANDATORY;
        "variables", VariantType::Boolean, json::dispatch_bool, variables, NULLABLE;
        "kernelImagePath", VariantType::String, json::dispatch_path, kernel_image, NULLABLE | STRICT;
        "copyLocale", VariantType::Boolean, json::dispatch_bool, copy_locale, NULLABLE;
        "copyKeymap", VariantType::Boolean, json::dispatch_bool, copy_keymap, NULLABLE;
        "copyTimezone", VariantType::Boolean, json::dispatch_bool, copy_timezone, NULLABLE;
        "credentials", VariantType::Array, json::dispatch_variant, credentials, NULLABLE;
    };
    let action = "io.systemd.sysinstall.Run";
    if !varlink_verify_polkit_async(m, link, None, action, &[])? {
        return Ok(());
    }
    let mut p = RunParameters {
        node: None,
        definitions: Vec::new(),
        erase: false,
        variables: false,
        kernel_image: None,
        copy_locale: false,
        copy_keymap: false,
        copy_timezone: false,
        credentials: Value::Null,
    };
    link.dispatch(parameters, TABLE, &mut p)?;

    let mut context = SysInstallContext {
        copy_locale: p.copy_locale,
        copy_keymap: p.copy_keymap,
        copy_timezone: p.copy_timezone,
        definitions: settle_definitions(&p.definitions)?,
        erase: p.erase,
        node: p.node.unwrap_or_default(),
        touch_variables: p.variables,
        ..Default::default()
    };
    if flags.contains(MethodFlags::MORE) {
        context.link = Some(link.clone());
    }
    context.credentials = credentials_from_json_array(&p.credentials)?;
    context.read_credentials()?;
    context.settle_kernel_image(p.kernel_image.as_deref())?;
    context.run(&mut None)?;
    link.reply(Value::Null)
}

pub fn vl_server() -> Result {
    let server: VarlinkServer<Service> = varlink_server_new(ServerFlags::empty());
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_SYS_INSTALL)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[
            (
                "io.systemd.SysInstall.ListCandidateDevices",
                vl_method_list_candidate_devices,
            ),
            ("io.systemd.SysInstall.Run", vl_method_run),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    Daemon::new()
        .and_then(|daemon| {
            varlink_server_loop_auto_full(&mut Service { daemon }, server, Some(vl_on_disconnect))
        })
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials() {
        let v = Value::Array(vec![
            Builder::new()
                .string("id", "a.b")
                .base64("value", b"xyz")
                .build(),
        ]);
        let c = credentials_from_json_array(&v).unwrap();
        assert_eq!(c.credentials.len(), 1);
        assert_eq!(c.credentials[0].id, "a.b");
        assert_eq!(&*c.credentials[0].data, b"xyz");
        let bad = Value::Array(vec![Builder::new().string("id", "a.b").build()]);
        assert!(credentials_from_json_array(&bad).is_err());
        assert!(
            credentials_from_json_array(&Value::Null)
                .unwrap()
                .credentials
                .is_empty()
        );
    }
}
