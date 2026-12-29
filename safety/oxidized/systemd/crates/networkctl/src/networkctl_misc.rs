use indexmap::IndexSet;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::format_ifname::{FormatIfnameFlag, format_ifname_full};
use sd_basic::parse_util::parse_boolean;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::{Result, log_error_errno, log_error_errno_field};
use sd_netlink::netlink_types_rtnl::RTM_DELLINK;
use sd_netlink::netlink_util::{rtnl_log_create_error, rtnl_resolve_interface_or_warn};
use sd_netlink::{Message, Netlink};
use sd_varlink::json::Builder;
use sd_varlink::varlink_util::varlink_call_and_log;

use crate::Context;
use crate::networkctl_util::{reload_networkd, varlink_connect_networkd};

fn parse_interfaces(rtnl: &mut Option<Netlink>, args: &[String]) -> Result<IndexSet<i32>> {
    args[1..]
        .iter()
        .map(|s| rtnl_resolve_interface_or_warn(rtnl, s))
        .collect()
}

pub fn verb_link_delete(args: &[String], _: usize, _: &mut Context) -> Result<i32> {
    let mut rtnl = None;
    let indexes = parse_interfaces(&mut rtnl, args)?;
    let Some(rtnl) = rtnl else { return Ok(0) };

    let mut ret = Ok(0);
    for index in indexes {
        let mut req =
            Message::new_link(&rtnl, RTM_DELLINK, index).map_err(rtnl_log_create_error)?;
        if let Err(e) = rtnl.call(&mut req, 0) {
            let name = format_ifname_full(index, FormatIfnameFlag::Ifindex)?;
            ret = ret.and(Err(log_error_errno!(
                e,
                "Failed to delete interface {name}"
            )));
        }
    }
    ret
}

/// Common implementation for method calls that just take an ifindex, and nothing else.
#[expect(
    clippy::unreachable,
    reason = "only declared for these verbs, upstream asserts it as well"
)]
pub fn verb_link_varlink_simple_method(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let method = match args[0].as_str() {
        "up" => "io.systemd.Network.Link.Up",
        "down" => "io.systemd.Network.Link.Down",
        "renew" => "io.systemd.Network.Link.Renew",
        "forcerenew" => "io.systemd.Network.Link.ForceRenew",
        "reconfigure" => "io.systemd.Network.Link.Reconfigure",
        verb => unreachable!("not declared for {verb}"),
    };

    let indexes = parse_interfaces(&mut None, args)?;
    let mut vl = varlink_connect_networkd()?;
    let _ = polkit_agent_open_if_enabled(true, c.ask_password);

    let mut ret = Ok(0);
    for index in indexes {
        let parameters = Builder::new()
            .integer("InterfaceIndex", index)
            .boolean("allowInteractiveAuthentication", c.ask_password);
        ret = ret.and(varlink_call_and_log(&mut vl, method, parameters).map(|_| 0));
    }
    ret
}

pub fn verb_reload(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    reload_networkd(c, !c.no_reconfigure).map(|()| 0)
}

pub fn verb_persistent_storage(args: &[String], _: usize, _: &mut Context) -> Result<i32> {
    let ready = parse_boolean(&args[1]).inspect_err(|r| {
        log_error_errno_field!(r, "Failed to parse argument: {}", args[1]);
    })?;
    let mut vl = varlink_connect_networkd()?;

    if ready {
        const PATH: &str = "/var/lib/systemd/network/";
        let fd = open(PATH, OFlag::O_CLOEXEC | OFlag::O_DIRECTORY, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open {PATH}"))?;
        vl.push_fd(fd).map_err(|e| {
            log_error_errno!(e, "Failed to push file descriptor of {PATH} into varlink")
        })?;
    }

    let parameters = Builder::new().boolean("Ready", ready);
    varlink_call_and_log(
        &mut vl,
        "io.systemd.Network.SetPersistentStorage",
        parameters,
    )
    .map(|_| 0)
}
