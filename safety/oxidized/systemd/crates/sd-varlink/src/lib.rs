//! Varlink: the protocol on the client and the server side, the interface definition language,
//! and the JSON helpers both need.

pub mod interfaces;
pub mod json;
pub mod json_stream;
pub mod process;
mod sd_varlink;
pub mod sd_varlink_idl;
mod socket_util;
#[cfg(test)]
mod tests;
mod varlink_server;
pub mod varlink_util;

pub use sd_varlink::{
    ERROR_DISCONNECTED, ERROR_EXPECTED_MORE, ERROR_EXPECTED_UPGRADE,
    ERROR_INTERACTIVE_AUTHENTICATION_REQUIRED, ERROR_INTERFACE_NOT_FOUND, ERROR_INVALID_PARAMETER,
    ERROR_METHOD_NOT_FOUND, ERROR_METHOD_NOT_IMPLEMENTED, ERROR_PERMISSION_DENIED, ERROR_PROTOCOL,
    ERROR_SYSTEM, ERROR_TIMEOUT, Reply, Step, Varlink, error_errno_parameters,
    error_is_invalid_parameter, error_to_errno,
};
pub use sd_varlink_idl as idl;
pub use socket_util::UCred;
pub use varlink_server::{
    InvocationFlags, Link, LinkId, MODE_INVALID, MethodFn, PollItem, SERVER_MODE_MKDIR_0755,
    Server, ServerFlags, Source, invocation,
};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ReplyFlags: u32 {
        const ERROR = 1 << 0;
        const CONTINUES = 1 << 1;
        /// The error did not come from the peer, but was made up here.
        const LOCAL = 1 << 2;
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct MethodFlags: u32 {
        const ONEWAY = 1 << 0;
        const MORE = 1 << 1;
        const UPGRADE = 1 << 2;
    }
}
