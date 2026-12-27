//! `src/shared/nsresource.c`: the client of systemd-nsresourced, which gives user namespaces UID
//! ranges and unprivileged processes what they may use in them.
//!
//! A link pins the credentials of the user that opened it. All functions open a connection of
//! their own if they get none, and use the namespaces of this process if they get no descriptor.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};

use sd_basic::namespace_util::{NamespaceType, namespace_open_by_type, userns_acquire_empty};
use sd_basic::process_util::pid_get_comm;
use sd_basic::{Errno, Result};
use sd_varlink::json::{self, Builder, DispatchFlags, Value, VariantType};
use sd_varlink::{Reply, Varlink, error_to_errno};

pub const NSRESOURCE_UIDS_64K: u64 = 0x10000;
pub const NSRESOURCE_UIDS_1: u64 = 1;

/// nsresourced puts something around the name to make a user name of it, which is limited to 31.
const NAMESPACE_NAME_MAX: usize = 16;

const NOT_SUPPORTED: &str = "io.systemd.NamespaceResource.UserNamespaceInterfaceNotSupported";
const NOT_REGISTERED: &str = "io.systemd.NamespaceResource.UserNamespaceNotRegistered";

fn strshorten(s: &mut String, max: usize) {
    if s.len() > max {
        s.truncate(s.floor_char_boundary(max));
    }
}

/// Unique across processes and across the calls of one process.
fn make_pid_name() -> Result<String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let mut comm = pid_get_comm(0)?;
    let pid = std::process::id().to_string();
    let counter = match COUNTER.fetch_add(1, Ordering::Relaxed) {
        0 => String::new(),
        n => format!("{n:x}"),
    };
    strshorten(
        &mut comm,
        NAMESPACE_NAME_MAX.saturating_sub(pid.len() + counter.len()),
    );
    let mut s = format!("{comm}{pid}{counter}");
    strshorten(&mut s, NAMESPACE_NAME_MAX);
    Ok(s)
}

pub fn nsresource_connect() -> Result<Varlink> {
    let mut vl = Varlink::connect_address("/run/systemd/io.systemd.NamespaceResource")
        .map_err(|e| log_debug_errno!(e, "Failed to connect to namespace resource manager"))?;
    vl.set_allow_fd_passing_output(true)
        .map_err(|e| log_debug_errno!(e, "Failed to enable varlink fd passing for write"))?;
    Ok(vl)
}

fn name_or_default(name: Option<&str>) -> Result<String> {
    name.map_or_else(make_pid_name, |n| Ok(n.to_owned()))
}

/// The given link, or a new connection that `own` keeps.
pub(crate) fn link<'a>(
    vl: Option<&'a mut Varlink>,
    own: &'a mut Option<Varlink>,
    connect: fn() -> Result<Varlink>,
) -> Result<&'a mut Varlink> {
    match vl {
        Some(vl) => Ok(vl),
        None => Ok(own.insert(connect()?)),
    }
}

/// The given namespace, or the one of this process, which `own` keeps.
fn namespace<'a>(
    fd: Option<BorrowedFd<'a>>,
    own: &'a mut Option<OwnedFd>,
    kind: NamespaceType,
) -> Result<BorrowedFd<'a>> {
    match fd {
        Some(fd) => Ok(fd),
        None => {
            let fd: &OwnedFd = own.insert(namespace_open_by_type(kind)?);
            Ok(fd.as_fd())
        }
    }
}

fn push(vl: &mut Varlink, fd: BorrowedFd, what: &str) -> Result<u64> {
    let idx = vl
        .push_dup_fd(fd)
        .map_err(|e| log_debug_errno!(e, "Failed to push {what} fd into varlink connection"))?;
    Ok(idx as u64)
}

fn call(vl: &mut Varlink, method: &str, parameters: Builder) -> Result<Reply> {
    vl.call_full(
        &format!("io.systemd.NamespaceResource.{method}"),
        parameters,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to call {method}() varlink call"))
}

fn not_supported() -> Errno {
    log_debug!("Unprivileged user namespace delegation is not supported on this system.");
    Errno::EOPNOTSUPP
}

fn failed(message: &str, error_id: &str, parameters: &Value) -> Errno {
    log_debug!("{message}: {error_id}");
    error_to_errno(error_id, parameters)
}

/// A new user namespace with `size` UIDs, which is 1 or 64K.
pub fn nsresource_allocate_userns_full(
    vl: Option<&mut Varlink>,
    name: Option<&str>,
    size: u64,
    delegate_container_ranges: u64,
) -> Result<OwnedFd> {
    let name = name_or_default(name)?;
    if size == 0 || size > 0x1_0000_0000 {
        return Err(Errno::EINVAL);
    }
    let mut own = None;
    let vl = link(vl, &mut own, nsresource_connect)?;

    let userns_fd = userns_acquire_empty()
        .map_err(|e| log_debug_errno!(e, "Failed to acquire empty user namespace"))?;
    let userns_fd_idx = push(vl, userns_fd.as_fd(), "userns")?;

    let parameters = Builder::new()
        .string("name", name.as_str())
        .boolean("mangleName", true)
        .unsigned("size", size)
        .unsigned("userNamespaceFileDescriptor", userns_fd_idx)
        .unsigned_non_zero("delegateContainerRanges", delegate_container_ranges);
    let reply = call(vl, "AllocateUserRange", parameters)?;
    match reply.error_id.as_deref() {
        None => Ok(userns_fd),
        Some(NOT_SUPPORTED) => Err(not_supported()),
        Some(e) => {
            let message = format!("Failed to allocate user namespace with {size} users");
            Err(failed(&message, e, &reply.parameters))
        }
    }
}

pub fn nsresource_allocate_userns(
    vl: Option<&mut Varlink>,
    name: Option<&str>,
    size: u64,
) -> Result<OwnedFd> {
    nsresource_allocate_userns_full(vl, name, size, 0)
}

/// Makes a user namespace known whose UIDs came from elsewhere.
pub fn nsresource_register_userns(
    vl: Option<&mut Varlink>,
    name: Option<&str>,
    userns_fd: Option<BorrowedFd>,
) -> Result {
    let name = name_or_default(name)?;
    let mut own_fd = None;
    let userns_fd = namespace(userns_fd, &mut own_fd, NamespaceType::User)?;
    let mut own = None;
    let vl = link(vl, &mut own, nsresource_connect)?;
    let userns_fd_idx = push(vl, userns_fd, "userns")?;

    let parameters = Builder::new()
        .string("name", name.as_str())
        .boolean("mangleName", true)
        .unsigned("userNamespaceFileDescriptor", userns_fd_idx);
    let reply = call(vl, "RegisterUserNamespace", parameters)?;
    match reply.error_id.as_deref() {
        None => Ok(()),
        Some(NOT_SUPPORTED) => Err(not_supported()),
        Some(e) => Err(failed(
            "Failed to register user namespace",
            e,
            &reply.parameters,
        )),
    }
}

/// What the calls have in common that add something to a user namespace. `false` if nsresourced does
/// not know the namespace, so that there is nothing to do.
fn add(
    vl: Option<&mut Varlink>,
    userns_fd: Option<BorrowedFd>,
    fd: BorrowedFd,
    [what, method, field, message]: [&str; 4],
) -> Result<bool> {
    let mut own_fd = None;
    let userns_fd = namespace(userns_fd, &mut own_fd, NamespaceType::User)?;
    let mut own = None;
    let vl = link(vl, &mut own, nsresource_connect)?;
    let userns_fd_idx = push(vl, userns_fd, "userns")?;
    let fd_idx = push(vl, fd, what)?;

    let parameters = Builder::new()
        .unsigned("userNamespaceFileDescriptor", userns_fd_idx)
        .unsigned(field, fd_idx);
    let reply = call(vl, method, parameters)?;
    match reply.error_id.as_deref() {
        None => Ok(true),
        Some(NOT_REGISTERED) => {
            log_debug!(
                "User namespace has not been allocated via namespace resource registry, not adding {what} to registration."
            );
            Ok(false)
        }
        Some(e) => Err(failed(message, e, &reply.parameters)),
    }
}

/// Whether nsresourced knows the namespace, and the mount was added therefore.
pub fn nsresource_add_mount(
    vl: Option<&mut Varlink>,
    userns_fd: Option<BorrowedFd>,
    mount_fd: BorrowedFd,
) -> Result<bool> {
    let call = [
        "mount",
        "AddMountToUserNamespace",
        "mountFileDescriptor",
        "Failed to mount image",
    ];
    add(vl, userns_fd, mount_fd, call)
}

pub fn nsresource_add_cgroup(
    vl: Option<&mut Varlink>,
    userns_fd: Option<BorrowedFd>,
    cgroup_fd: BorrowedFd,
) -> Result<bool> {
    let call = [
        "cgroup",
        "AddControlGroupToUserNamespace",
        "controlGroupFileDescriptor",
        "Failed to add cgroup to user namespace",
    ];
    add(vl, userns_fd, cgroup_fd, call)
}

#[derive(Default)]
struct InterfaceParams {
    host_interface_name: Option<String>,
    namespace_interface_name: Option<String>,
    interface_fd_index: u32,
}

/// The names of the interface on the host and in the network namespace, `None` if nsresourced does
/// not know the user namespace.
pub fn nsresource_add_netif_veth(
    vl: Option<&mut Varlink>,
    userns_fd: Option<BorrowedFd>,
    netns_fd: Option<BorrowedFd>,
    namespace_ifname: Option<&str>,
) -> Result<Option<(String, String)>> {
    static TABLE: &[json::DispatchField<InterfaceParams>] = sd_varlink::dispatch_table! { InterfaceParams;
        "hostInterfaceName", VariantType::String, json::dispatch_string, host_interface_name, json::MANDATORY;
        "namespaceInterfaceName", VariantType::String, json::dispatch_string, namespace_interface_name, json::MANDATORY;
    };

    let (mut own_userns, mut own_netns) = (None, None);
    let userns_fd = namespace(userns_fd, &mut own_userns, NamespaceType::User)?;
    let netns_fd = namespace(netns_fd, &mut own_netns, NamespaceType::Net)?;
    let mut own = None;
    let vl = link(vl, &mut own, nsresource_connect)?;
    let userns_fd_idx = push(vl, userns_fd, "userns")?;
    let netns_fd_idx = push(vl, netns_fd, "netns")?;

    let parameters = Builder::new()
        .unsigned("userNamespaceFileDescriptor", userns_fd_idx)
        .unsigned("networkNamespaceFileDescriptor", netns_fd_idx)
        .string("mode", "veth")
        .pair_condition(
            namespace_ifname.is_some(),
            "namespaceInterfaceName",
            namespace_ifname,
        );
    let reply = call(vl, "AddNetworkToUserNamespace", parameters)?;
    match reply.error_id.as_deref() {
        None => {}
        Some(NOT_REGISTERED) => {
            log_debug!(
                "User namespace has not been allocated via namespace resource registry, not adding network to registration."
            );
            return Ok(None);
        }
        Some(e) => {
            return Err(failed(
                "Failed to add network to user namespace",
                e,
                &reply.parameters,
            ));
        }
    }

    let mut p = InterfaceParams::default();
    json::dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut p,
    )?;
    Ok(p.host_interface_name.zip(p.namespace_interface_name))
}

/// The TAP device, and its name on the host.
pub fn nsresource_add_netif_tap(
    vl: Option<&mut Varlink>,
    userns_fd: Option<BorrowedFd>,
) -> Result<(OwnedFd, String)> {
    static TABLE: &[json::DispatchField<InterfaceParams>] = sd_varlink::dispatch_table! { InterfaceParams;
        "hostInterfaceName", VariantType::String, json::dispatch_string, host_interface_name, json::MANDATORY;
        "interfaceFileDescriptor", _, json::dispatch_uint32, interface_fd_index, json::MANDATORY;
    };

    let mut own_fd = None;
    let userns_fd = namespace(userns_fd, &mut own_fd, NamespaceType::User)?;
    let mut own = None;
    let vl = link(vl, &mut own, nsresource_connect)?;
    vl.set_allow_fd_passing_input(true)
        .map_err(|e| log_debug_errno!(e, "Failed to enable varlink fd passing for read"))?;
    let userns_fd_idx = push(vl, userns_fd, "userns")?;

    let parameters = Builder::new()
        .unsigned("userNamespaceFileDescriptor", userns_fd_idx)
        .string("mode", "tap");
    let mut reply = call(vl, "AddNetworkToUserNamespace", parameters)?;
    if let Some(e) = &reply.error_id {
        return Err(failed(
            "Failed to add network to user namespace",
            e,
            &reply.parameters,
        ));
    }

    let mut p = InterfaceParams::default();
    json::dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut p,
    )?;
    let fd = reply.take_fd(p.interface_fd_index as usize)?;
    Ok((fd, p.host_interface_name.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_short_and_unique() {
        let (a, b) = (make_pid_name().unwrap(), make_pid_name().unwrap());
        assert!(a.len() <= NAMESPACE_NAME_MAX && b.len() <= NAMESPACE_NAME_MAX);
        assert_ne!(a, b);
        assert!(a.contains(&std::process::id().to_string()));
    }
}
