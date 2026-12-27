//! `io.systemd.Network.Link`: the methods for one link, given by index or name.

use sd_daemon_shared::VarlinkLink;
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async;
use sd_varlink::json::{self, Builder, DispatchField, RELAX, Value, VariantType};
use sd_varlink::{MethodFlags, dispatch_table};

use crate::forward::*;
use crate::networkd_dhcp4::dhcp4_renew;
use crate::networkd_json::link_build_json;
use crate::networkd_link::{
    LinkReconfigurationFlag, link_get_by_index, link_get_by_name, link_reconfigure_full,
    link_stop_engines,
};
use crate::networkd_link_bus::link_force_renew;
use crate::networkd_setlink::link_up_or_down_now_by_varlink;
use crate::prelude::*;

/// The connection to a client, as opposed to a [`Link`].
pub type VLink = VarlinkLink<Manager>;

const INTERFACE_UNMANAGED: &str = "io.systemd.Network.Link.InterfaceUnmanaged";

/// Replies to a call that something is done which took a while.
pub fn varlink_reload_reply(vlink: &VLink) -> ReloadReply {
    let vlink = vlink.clone();
    Rc::new(move |_, r| match r {
        Ok(()) => {
            if let Err(e) = vlink.reply(()) {
                log_warning_errno!(e, "Failed to reply to Varlink request, ignoring");
            }
        }
        Err(e) => {
            // This fails with the error that it sends.
            let _ = vlink.error_errno(e);
        }
    })
}

/// `polkit` allows for the parameter that all methods have which ask polkit. The result is `None` if the call is about no link in
/// particular.
pub fn dispatch_link(
    vlink: &VLink,
    parameters: &Value,
    m: &Manager,
    polkit: bool,
) -> Result<Option<Rc<Link>>> {
    #[derive(Default)]
    struct Info {
        ifindex: i32,
        ifname: Option<String>,
    }
    const TABLE: &[DispatchField<Info>] = dispatch_table! { Info;
        "allowInteractiveAuthentication", VariantType::Boolean;
        "InterfaceIndex", _, json::dispatch_ifindex, ifindex, RELAX;
        "InterfaceName", VariantType::String, json::dispatch_string, ifname, 0;
    };
    let mut info = Info::default();
    vlink.dispatch(
        parameters,
        if polkit { TABLE } else { &TABLE[1..] },
        &mut info,
    )?;

    let mut link = None;
    if info.ifindex != 0 {
        match link_get_by_index(m, info.ifindex) {
            Ok(l) => link = Some(l),
            Err(_) => {
                return vlink
                    .error_invalid_parameter_name("InterfaceIndex")
                    .map(|()| None);
            }
        }
    }
    if let Some(ifname) = &info.ifname {
        match link_get_by_name(m, ifname) {
            // If there are both, they have to agree.
            Ok(l) if link.as_ref().is_none_or(|other| Rc::ptr_eq(other, &l)) => link = Some(l),
            _ => {
                return vlink
                    .error_invalid_parameter_name("InterfaceName")
                    .map(|()| None);
            }
        }
    }
    Ok(link)
}

fn dispatch_link_mandatory(
    vlink: &VLink,
    parameters: &Value,
    m: &Manager,
    polkit: bool,
) -> Result<Rc<Link>> {
    match dispatch_link(vlink, parameters, m, polkit)? {
        Some(link) => Ok(link),
        None => Err(vlink
            .error_invalid_parameter_name("InterfaceIndex")
            .err()
            .unwrap_or(Errno::EINVAL)),
    }
}

/// False if polkit is being asked. The method is called again once that has answered.
pub fn verify_polkit(
    m: &mut Manager,
    vlink: &VLink,
    action: &str,
    details: &[(&str, &str)],
) -> Result<bool> {
    let bus = m.daemon.bus();
    varlink_verify_polkit_async(m, vlink, bus.as_ref(), action, details)
}

pub fn vl_method_link_describe(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let link = dispatch_link_mandatory(vlink, parameters, m, false)?;
    let v = link_build_json(m, &link)
        .map_err(|e| log_link_error_errno!(link, e, "Failed to format JSON data"))?;
    vlink.reply(Builder::new().pair("Interface", v))
}

fn vl_method_link_up_or_down(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    up: bool,
) -> Result {
    let link = dispatch_link_mandatory(vlink, parameters, m, true)?;
    let details = [
        ("interface", &*link.ifname()),
        ("verb", if up { "up" } else { "down" }),
    ];
    if !verify_polkit(m, vlink, "org.freedesktop.network1.manage-links", &details)? {
        return Ok(());
    }
    if !up {
        // As long as it is up they can still send what they have to, such as the last router advertisement. Failures were logged.
        let _ = link_stop_engines(m, &link, false);
    }
    link_up_or_down_now_by_varlink(m, &link, up, varlink_reload_reply(vlink))
}

pub fn vl_method_link_up(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_method_link_up_or_down(m, vlink, parameters, true)
}

pub fn vl_method_link_down(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_method_link_up_or_down(m, vlink, parameters, false)
}

pub fn vl_method_link_renew(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let link = dispatch_link_mandatory(vlink, parameters, m, true)?;
    if link.network().is_none() {
        return vlink.error(INTERFACE_UNMANAGED, ());
    }
    if !verify_polkit(
        m,
        vlink,
        "org.freedesktop.network1.renew",
        &[("interface", &link.ifname())],
    )? {
        return Ok(());
    }
    dhcp4_renew(m, &link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to renew DHCPv4 lease"))?;
    vlink.reply(())
}

pub fn vl_method_link_force_renew(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let link = dispatch_link_mandatory(vlink, parameters, m, true)?;
    if link.network().is_none() {
        return vlink.error(INTERFACE_UNMANAGED, ());
    }
    if !verify_polkit(
        m,
        vlink,
        "org.freedesktop.network1.forcerenew",
        &[("interface", &link.ifname())],
    )? {
        return Ok(());
    }
    link_force_renew(m, &link).map_err(|e| {
        log_link_warning_errno!(link, e, "Failed to force-renew DHCP server leases")
    })?;
    vlink.reply(())
}

pub fn vl_method_link_reconfigure(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let link = dispatch_link_mandatory(vlink, parameters, m, true)?;
    if !verify_polkit(
        m,
        vlink,
        "org.freedesktop.network1.reconfigure",
        &[("interface", &link.ifname())],
    )? {
        return Ok(());
    }
    let flags = LinkReconfigurationFlag::UNCONDITIONALLY | LinkReconfigurationFlag::CLEANLY;
    let later = link_reconfigure_full(m, &link, flags, Some(varlink_reload_reply(vlink)), None)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to reconfigure link"))?;
    if later { Ok(()) } else { vlink.reply(()) }
}
