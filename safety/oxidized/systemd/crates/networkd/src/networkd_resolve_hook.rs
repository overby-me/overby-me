//! `io.systemd.Resolve.Hook`: systemd-resolved asks us for the addresses that our DHCP servers have given to clients by name.

use std::os::fd::OwnedFd;

use libsystemd_network::dns_domain::{dns_name_change_suffix, dns_name_equal};
use sd_basic::argv_util::invoked_by_systemd;
use sd_basic::errno::errno_is_privilege;
use sd_daemon_shared::AttachedServer;
use sd_varlink::interfaces::varlink_io_systemd_resolve_hook::VL_INTERFACE_IO_SYSTEMD_RESOLVE_HOOK;
use sd_varlink::json::{self, Builder, Value};
use sd_varlink::varlink_util::{varlink_many_notify, varlink_server_new};
use sd_varlink::{MethodFlags, SERVER_MODE_MKDIR_0755, ServerFlags};

use crate::networkd_link::link_has_local_lease_domain;
use crate::networkd_link_varlink::VLink;
use crate::prelude::*;
use crate::resolve_hook_util::*;

/// The links with a domain for the names of their clients.
fn local_lease_domains(m: &Manager) -> impl Iterator<Item = (&Rc<Link>, String)> {
    m.links_by_index
        .values()
        .filter(|link| link_has_local_lease_domain(link))
        .filter_map(|link| {
            Some((
                link,
                link.network()?.dhcp_server_local_lease_domain.clone()?,
            ))
        })
}

fn manager_make_domain_array(m: &Manager) -> Value {
    let mut domains: Vec<String> = Vec::new();
    for (_, domain) in local_lease_domains(m) {
        if !domains
            .iter()
            .any(|other| dns_name_equal(other, &domain) == Ok(true))
        {
            domains.push(domain);
        }
    }
    json::strv(domains)
}

/// To be called whenever a domain is added or dropped.
pub fn manager_notify_hook_filters(m: &mut Manager) -> Result {
    if m.query_filter_subscriptions.is_empty() {
        return Ok(());
    }
    let filter = Builder::new().pair("filterDomains", manager_make_domain_array(m));
    varlink_many_notify(&m.query_filter_subscriptions, filter)
        .map_err(|e| log_error_errno!(e, "Failed to notify filter subscribers"))
}

fn vl_method_query_filter(m: &mut Manager, vlink: &VLink, _: &Value, flags: MethodFlags) -> Result {
    let filter = Builder::new().pair("filterDomains", manager_make_domain_array(m));
    if !flags.contains(MethodFlags::MORE) {
        return vlink
            .reply(filter)
            .map_err(|e| log_error_errno!(e, "Failed to notify filter subscribers"));
    }
    vlink
        .notify(filter)
        .map_err(|e| log_error_errno!(e, "Failed to notify filter subscribers"))?;
    m.query_filter_subscriptions.push(vlink.clone());
    Ok(())
}

fn vl_method_resolve_record(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = ResolveRecordParameters::default();
    vlink.dispatch(parameters, RESOLVE_RECORD_PARAMETERS_DISPATCH_TABLE, &mut p)?;
    if p.question.is_empty() {
        return vlink.error_invalid_parameter_name("question");
    }

    let mut answer: Vec<AddressRecord> = Vec::new();
    let mut found_domain = false;
    for key in &p.question {
        for (link, domain) in local_lease_domains(m) {
            // What is left without the domain is the name of the client.
            let Ok(Some(hostname)) = dns_name_change_suffix(key.name(), Some(&domain), None) else {
                continue;
            };
            found_domain = true;

            let server = link.dhcp_server.borrow().clone();
            let Some(Ok(address)) = server.map(|s| s.get_lease_address_by_name(&hostname)) else {
                continue;
            };
            // There is something with this name, but we only have IPv4 addresses.
            if key.type_ != DNS_TYPE_A {
                continue;
            }
            let rr = AddressRecord {
                name: key.name().into(),
                address,
                ifindex: link.ifindex,
            };
            if !answer.contains(&rr) {
                answer.push(rr);
            }
        }
    }

    if answer.is_empty() {
        return if found_domain {
            // Nobody else knows about our domains.
            vlink.reply(Builder::new().integer("rcode", DNS_RCODE_NXDOMAIN))
        } else {
            // To be looked up as usual.
            vlink.reply(())
        };
    }
    let answer = answer
        .iter()
        .map(AddressRecord::to_json)
        .collect::<Result<Vec<_>>>()?;
    vlink.reply(
        Builder::new()
            .integer("rcode", DNS_RCODE_SUCCESS)
            .pair("answer", answer),
    )
}

fn on_resolve_hook_disconnect(m: &mut Manager, vlink: &VLink) {
    m.query_filter_subscriptions
        .retain(|other| !other.is_same(vlink));
}

/// `fd` is the socket that the service manager passed, if it did.
pub fn manager_varlink_init_resolve_hook(m: &mut Manager, fd: Option<OwnedFd>) -> Result {
    if m.varlink_resolve_hook_server.is_some() {
        return Ok(());
    }
    if fd.is_none() && invoked_by_systemd() {
        log_debug!(
            "systemd-networkd-resolve-hook.socket seems to be disabled, not installing varlink server."
        );
        return Ok(());
    }

    let s = varlink_server_new(ServerFlags::ACCOUNT_UID | ServerFlags::INHERIT_USERDATA);
    s.set_description("varlink-resolve-hook");
    s.add_interface(&VL_INTERFACE_IO_SYSTEMD_RESOLVE_HOOK)
        .map_err(|e| {
            log_error_errno!(e, "Failed to add Resolve.Hook interface to varlink server")
        })?;
    s.bind_method_many(&[
        (
            "io.systemd.Resolve.Hook.QueryFilter",
            vl_method_query_filter,
        ),
        (
            "io.systemd.Resolve.Hook.ResolveRecord",
            vl_method_resolve_record,
        ),
    ])
    .map_err(|e| log_error_errno!(e, "Failed to register varlink methods"))?;

    let r = match fd {
        Some(fd) => s.listen_fd(fd),
        None => {
            match s.listen_address(
                "/run/systemd/resolve.hook/io.systemd.Network",
                0o666 | SERVER_MODE_MKDIR_0755,
            ) {
                Err(e) if errno_is_privilege(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to bind to systemd-resolved hook varlink socket, ignoring"
                    );
                    return Ok(());
                }
                r => r,
            }
        }
    };
    r.map_err(|e| log_error_errno!(e, "Failed to bind to systemd-resolved hook varlink socket"))?;

    let mut attached = AttachedServer::new(
        s,
        sd_event::PRIORITY_NORMAL,
        Some(on_resolve_hook_disconnect),
    );
    attached
        .watch_sockets(&mut m.daemon.event)
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    m.varlink_resolve_hook_server = Some(attached);
    Ok(())
}
