//! `src/libsystemd/sd-netlink`: messages to and from the kernel about network interfaces, addresses, routes and so on.
//!
//! A [`Message`] is built attribute by attribute, sent with [`Netlink::call`], and the reply is read in the same way.
//! What may be in a message is known from the tables of [`netlink_types_rtnl`], [`netlink_types_genl`],
//! [`netlink_types_nfnl`] and [`netlink_types_sdnl`], which also have the numbers of the attributes. Other constants
//! are in [`linux`].
//!
//! [`EventNetlink`] has callbacks for replies and for notifications on top of that.

#[macro_use(println)]
extern crate sd_basic;

#[macro_use]
mod netlink_types;

pub mod firewall_util;
pub mod linux;
mod netlink_event;
pub mod netlink_genl;
mod netlink_message;
mod netlink_message_nfnl;
mod netlink_message_rtnl;
mod netlink_sock_diag;
mod netlink_socket;
pub mod netlink_types_genl;
pub mod netlink_types_nfnl;
pub mod netlink_types_rtnl;
pub mod netlink_types_sdnl;
pub mod netlink_util;
mod sd_netlink;
#[doc(hidden)]
pub mod testing;

pub use netlink_event::{EventNetlink, MatchHandler, NetlinkSlot, ReplyHandler};
pub use netlink_message::{IfaCacheinfo, Message};
pub use netlink_message_nfnl::nfproto_is_valid;
pub use netlink_sock_diag::UnixDiagMsg;
pub use netlink_types::NLMSGERR_ATTR_MSG;
pub use sd_netlink::Netlink;

#[cfg(test)]
mod tests;
