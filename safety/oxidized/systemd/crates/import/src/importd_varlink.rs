//! `io.systemd.Import`: the Varlink interface of `src/import/importd.c`.

use sd_basic::log_error_errno;
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::runtime_scope::{RuntimeScope, runtime_scope_to_socket_mode};
use sd_basic::web_util::{file_url_is_valid, http_url_is_valid};
use sd_basic::{Errno, Result};
use sd_daemon_shared::AttachedServer;
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async;
use sd_shared::import_util::{ImportType, ImportVerify};
use sd_varlink::interfaces::varlink_io_systemd_import::VL_INTERFACE_IO_SYSTEMD_IMPORT;
use sd_varlink::interfaces::varlink_io_systemd_service::{
    VL_INTERFACE_IO_SYSTEMD_SERVICE, varlink_method_get_environment, varlink_method_get_log_level,
    varlink_method_ping, varlink_method_set_log_level,
};
use sd_varlink::json::{self, Builder, DispatchFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, SERVER_MODE_MKDIR_0755, ServerFlags};
use systemd_import::import_common::ImportFlags;
use systemd_import::oci_util::oci_ref_valid;

use crate::importd_transfer::{Transfer, TransferType, transfer_free, transfer_start};
use crate::{Link, Manager};

fn dispatch_class(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    class: &mut Option<ImageClass>,
) -> Result {
    json::dispatch_enum(name, v, flags, class, ImageClass::from_string)
}

fn dispatch_type(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    kind: &mut Option<ImportType>,
) -> Result {
    json::dispatch_enum(name, v, flags, kind, ImportType::from_string)
}

fn dispatch_verify(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    verify: &mut Option<ImportVerify>,
) -> Result {
    json::dispatch_enum(name, v, flags, verify, ImportVerify::from_string)
}

fn make_transfer_json(t: &Transfer) -> Builder {
    Builder::new()
        .unsigned("id", t.id)
        .enumeration("type", t.kind.as_str())
        .string("remote", t.remote.as_deref())
        .string("local", t.local.as_deref())
        .enumeration("class", t.class.as_str())
        .real("percent", t.percent_as_double())
}

fn vl_method_list_transfers(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        class: Option<ImageClass>,
    }
    let mut p = Parameters::default();
    link.dispatch(
        parameters,
        sd_varlink::dispatch_table! { Parameters;
            "class", VariantType::String, dispatch_class, class, 0;
        },
        &mut p,
    )?;

    link.set_sentinel(Some("io.systemd.Import.NoTransfers"))?;
    for t in m.transfers.values() {
        if p.class.is_none_or(|class| class == t.class) {
            link.reply(make_transfer_json(t))?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct PullParameters {
    remote: Option<String>,
    local: Option<String>,
    class: Option<ImageClass>,
    kind: Option<ImportType>,
    verify: Option<ImportVerify>,
    force: bool,
    read_only: bool,
    keep_download: bool,
    image_root: Option<String>,
}

fn vl_method_pull(m: &mut Manager, link: &Link, parameters: &Value, flags: MethodFlags) -> Result {
    let mut p = PullParameters {
        verify: Some(ImportVerify::Signature),
        ..PullParameters::default()
    };
    link.dispatch(
        parameters,
        sd_varlink::dispatch_table! { PullParameters;
            "remote",       VariantType::String,  json::dispatch_string, remote,        json::MANDATORY;
            "local",        VariantType::String,  json::dispatch_string, local,         0;
            "class",        VariantType::String,  dispatch_class,        class,         json::MANDATORY;
            "type",         VariantType::String,  dispatch_type,         kind,          json::MANDATORY;
            "verify",       VariantType::String,  dispatch_verify,       verify,        json::STRICT;
            "force",        VariantType::Boolean, json::dispatch_bool,   force,         0;
            "readOnly",     VariantType::Boolean, json::dispatch_bool,   read_only,     0;
            "keepDownload", VariantType::Boolean, json::dispatch_bool,   keep_download, 0;
            "imageRoot",    VariantType::String,  json::dispatch_path,   image_root,    json::STRICT;
            "allowInteractiveAuthentication", VariantType::Boolean;
        },
        &mut p,
    )?;
    let (Some(remote), Some(class), Some(kind)) = (&p.remote, p.class, p.kind) else {
        return Err(Errno::EINVAL);
    };

    let valid = match kind {
        ImportType::Oci => oci_ref_valid(remote),
        ImportType::Tar | ImportType::Raw => http_url_is_valid(remote) || file_url_is_valid(remote),
    };
    if !valid {
        return link.error_invalid_parameter_name("remote");
    }
    if p.local.as_deref().is_some_and(|l| !image_name_is_valid(l)) {
        return link.error_invalid_parameter_name("local");
    }

    let mut transfer_flags = ImportFlags::empty();
    transfer_flags.set(ImportFlags::FORCE, p.force);
    transfer_flags.set(ImportFlags::READ_ONLY, p.read_only);
    transfer_flags.set(ImportFlags::PULL_KEEP_DOWNLOAD, p.keep_download);

    let transfer_type = match kind {
        ImportType::Tar => TransferType::PullTar,
        ImportType::Raw => TransferType::PullRaw,
        ImportType::Oci => TransferType::PullOci,
    };
    if m.has_transfer(transfer_type, remote) {
        return link.error(
            "io.systemd.Import.AlreadyInProgress",
            Builder::new().string("remote", remote.as_str()),
        );
    }

    if m.runtime_scope != RuntimeScope::User {
        let mut details = vec![("remote", remote.as_str())];
        // Upstream's list ends at the first value that is not there.
        if let Some(local) = &p.local {
            details.extend([
                ("local", local.as_str()),
                ("class", class.as_str()),
                ("type", kind.as_str()),
            ]);
            details.extend(p.verify.map(|v| ("verify", v.as_str())));
        }
        let bus = m.system_bus.clone();
        let action = "org.freedesktop.import1.pull";
        if !varlink_verify_polkit_async(m, link, bus.as_ref(), action, &details)? {
            return Ok(());
        }
    }

    let mut t = Transfer::new(transfer_type, class, transfer_flags);
    t.verify = p.verify;
    t.remote = p.remote;
    t.local = p.local;
    t.image_root = p.image_root;
    let id = transfer_start(m, t)?;

    let reply = Builder::new().unsigned("id", id);
    let r = if flags.contains(MethodFlags::MORE) {
        // Whoever called is told how it goes on.
        m.transfers[&id].varlink_subscribed.push(link.clone());
        link.notify(reply)
    } else {
        link.reply(reply)
    };
    // Upstream also ends the transfer after the reply without "more", by accident.
    if r.is_err() || !flags.contains(MethodFlags::MORE) {
        transfer_free(m, id);
    }
    r
}

pub fn manager_connect_varlink(m: &mut Manager) -> Result<AttachedServer<Manager>> {
    let mut flags = ServerFlags::INHERIT_USERDATA;
    flags.set(
        ServerFlags::ACCOUNT_UID,
        m.runtime_scope != RuntimeScope::User,
    );
    let s = varlink_server_new(flags);

    s.add_interface_many(&[
        &VL_INTERFACE_IO_SYSTEMD_IMPORT,
        &VL_INTERFACE_IO_SYSTEMD_SERVICE,
    ])
    .map_err(|e| log_error_errno!(e, "Failed to add Import interface to varlink server"))?;

    s.bind_method_many(&[
        ("io.systemd.Import.ListTransfers", vl_method_list_transfers),
        ("io.systemd.Import.Pull", vl_method_pull),
        ("io.systemd.service.Ping", varlink_method_ping),
        (
            "io.systemd.service.SetLogLevel",
            varlink_method_set_log_level,
        ),
        (
            "io.systemd.service.GetLogLevel",
            varlink_method_get_log_level,
        ),
        (
            "io.systemd.service.GetEnvironment",
            varlink_method_get_environment,
        ),
    ])
    .map_err(|e| log_error_errno!(e, "Failed to bind Varlink method calls"))?;

    let n = s
        .listen_auto()
        .map_err(|e| log_error_errno!(e, "Failed to bind to passed Varlink sockets"))?;
    if n == 0 {
        let path = runtime_directory_generic(m.runtime_scope, "systemd/io.systemd.Import")
            .map_err(|e| log_error_errno!(e, "Failed to determine socket path"))?;
        let mode = runtime_scope_to_socket_mode(m.runtime_scope).ok_or(Errno::EINVAL)?;
        s.listen_address(&path, mode | SERVER_MODE_MKDIR_0755)
            .map_err(|e| log_error_errno!(e, "Failed to bind to Varlink socket"))?;
    }

    let mut attached = AttachedServer::new(s, 0, None);
    attached
        .watch_sockets(&mut m.daemon.event)
        .and_then(|()| attached.attach_connections(m))
        .map_err(|e| log_error_errno!(e, "Failed to attach Varlink server to event loop"))?;
    Ok(attached)
}
