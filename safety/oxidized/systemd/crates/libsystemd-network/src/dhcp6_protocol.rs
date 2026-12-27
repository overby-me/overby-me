//! What messages of DHCPv6 are made of.

use std::net::Ipv6Addr;

use sd_basic::time::{USEC_PER_SEC, Usec};
use sd_basic::{Errno, string_table};

/// Type and transaction ID.
pub const DHCP6_MESSAGE_HEADER_SIZE: usize = 4;

pub const IN6_ADDR_ALL_DHCP6_RELAY_AGENTS_AND_SERVERS: Ipv6Addr =
    Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 2);

pub const DHCP6_PORT_SERVER: u16 = 547;
pub const DHCP6_PORT_CLIENT: u16 = 546;

pub const DHCP6_INF_TIMEOUT: Usec = USEC_PER_SEC;
pub const DHCP6_INF_MAX_RT: Usec = 120 * USEC_PER_SEC;
pub const DHCP6_SOL_TIMEOUT: Usec = USEC_PER_SEC;
pub const DHCP6_SOL_MAX_RT: Usec = 120 * USEC_PER_SEC;
pub const DHCP6_REQ_TIMEOUT: Usec = USEC_PER_SEC;
pub const DHCP6_REQ_MAX_RT: Usec = 120 * USEC_PER_SEC;
pub const DHCP6_REQ_MAX_RC: u8 = 10;
pub const DHCP6_REN_TIMEOUT: Usec = 10 * USEC_PER_SEC;
pub const DHCP6_REN_MAX_RT: Usec = 600 * USEC_PER_SEC;
pub const DHCP6_REB_TIMEOUT: Usec = 10 * USEC_PER_SEC;
pub const DHCP6_REB_MAX_RT: Usec = 600 * USEC_PER_SEC;

string_table! {
    pub enum Dhcp6State {
        Stopped = "stopped",
        InformationRequest = "information-request",
        Solicitation = "solicitation",
        Request = "request",
        Bound = "bound",
        Renew = "renew",
        Rebind = "rebind",
        Stopping = "stopping",
    }
}

/// Numbers on the wire, and a function that describes them.
macro_rules! wire_table {
    ($to_string:ident: $type:ty { $($name:ident = $value:literal, $text:literal;)+ }) => {
        $(pub const $name: $type = $value;)+

        pub fn $to_string(value: $type) -> Option<&'static str> {
            match value {
                $($name => Some($text),)+
                _ => None,
            }
        }
    };
}

wire_table! {
    dhcp6_message_type_to_string: u8 {
        DHCP6_MESSAGE_SOLICIT = 1, "Solicit";
        DHCP6_MESSAGE_ADVERTISE = 2, "Advertise";
        DHCP6_MESSAGE_REQUEST = 3, "Request";
        DHCP6_MESSAGE_CONFIRM = 4, "Confirm";
        DHCP6_MESSAGE_RENEW = 5, "Renew";
        DHCP6_MESSAGE_REBIND = 6, "Rebind";
        DHCP6_MESSAGE_REPLY = 7, "Reply";
        DHCP6_MESSAGE_RELEASE = 8, "Release";
        DHCP6_MESSAGE_DECLINE = 9, "Decline";
        DHCP6_MESSAGE_RECONFIGURE = 10, "Reconfigure";
        DHCP6_MESSAGE_INFORMATION_REQUEST = 11, "Information Request";
        DHCP6_MESSAGE_RELAY_FORWARD = 12, "Relay Forward";
        DHCP6_MESSAGE_RELAY_REPLY = 13, "Relay Reply";
        DHCP6_MESSAGE_LEASE_QUERY = 14, "Lease Query";
        DHCP6_MESSAGE_LEASE_QUERY_REPLY = 15, "Lease Query Reply";
        DHCP6_MESSAGE_LEASE_QUERY_DONE = 16, "Lease Query Done";
        DHCP6_MESSAGE_LEASE_QUERY_DATA = 17, "Lease Query Data";
        DHCP6_MESSAGE_RECONFIGURE_REQUEST = 18, "Reconfigure Request";
        DHCP6_MESSAGE_RECONFIGURE_REPLY = 19, "Reconfigure Reply";
        DHCP6_MESSAGE_DHCPV4_QUERY = 20, "DHCPv4 Query";
        DHCP6_MESSAGE_DHCPV4_RESPONSE = 21, "DHCPv4 Response";
        DHCP6_MESSAGE_ACTIVE_LEASE_QUERY = 22, "Active Lease Query";
        DHCP6_MESSAGE_START_TLS = 23, "Start TLS";
        DHCP6_MESSAGE_BINDING_UPDATE = 24, "Binding Update";
        DHCP6_MESSAGE_BINDING_REPLY = 25, "Binding Reply";
        DHCP6_MESSAGE_POOL_REQUEST = 26, "Pool Request";
        DHCP6_MESSAGE_POOL_RESPONSE = 27, "Pool Response";
        DHCP6_MESSAGE_UPDATE_REQUEST = 28, "Update Request";
        DHCP6_MESSAGE_UPDATE_REQUEST_ALL = 29, "Update Request All";
        DHCP6_MESSAGE_UPDATE_DONE = 30, "Update Done";
        DHCP6_MESSAGE_CONNECT = 31, "Connect";
        DHCP6_MESSAGE_CONNECT_REPLY = 32, "Connect Reply";
        DHCP6_MESSAGE_DISCONNECT = 33, "Disconnect";
        DHCP6_MESSAGE_STATE = 34, "State";
        DHCP6_MESSAGE_CONTACT = 35, "Contact";
        DHCP6_MESSAGE_ADDR_REG_INFORM = 36, "Address Registration Inform";
        DHCP6_MESSAGE_ADDR_REG_REPLY = 37, "Address Registration Reply";
    }
}

wire_table! {
    dhcp6_message_status_to_string: u16 {
        DHCP6_STATUS_SUCCESS = 0, "Success";
        DHCP6_STATUS_UNSPEC_FAIL = 1, "Unspecified failure";
        DHCP6_STATUS_NO_ADDRS_AVAIL = 2, "No addresses available";
        DHCP6_STATUS_NO_BINDING = 3, "Binding unavailable";
        DHCP6_STATUS_NOT_ON_LINK = 4, "Not on link";
        DHCP6_STATUS_USE_MULTICAST = 5, "Use multicast";
        DHCP6_STATUS_NO_PREFIX_AVAIL = 6, "No prefix available";
        DHCP6_STATUS_UNKNOWN_QUERY_TYPE = 7, "Unknown query type";
        DHCP6_STATUS_MALFORMED_QUERY = 8, "Malformed query";
        DHCP6_STATUS_NOT_CONFIGURED = 9, "Not configured";
        DHCP6_STATUS_NOT_ALLOWED = 10, "Not allowed";
        DHCP6_STATUS_QUERY_TERMINATED = 11, "Query terminated";
        DHCP6_STATUS_DATA_MISSING = 12, "Data missing";
        DHCP6_STATUS_CATCHUP_COMPLETE = 13, "Catch up complete";
        DHCP6_STATUS_NOT_SUPPORTED = 14, "Not supported";
        DHCP6_STATUS_TLS_CONNECTION_REFUSED = 15, "TLS connection refused";
        DHCP6_STATUS_ADDRESS_IN_USE = 16, "Address in use";
        DHCP6_STATUS_CONFIGURATION_CONFLICT = 17, "Configuration conflict";
        DHCP6_STATUS_MISSING_BINDING_INFORMATION = 18, "Missing binding information";
        DHCP6_STATUS_OUTDATED_BINDING_INFORMATION = 19, "Outdated binding information";
        DHCP6_STATUS_SERVER_SHUTTING_DOWN = 20, "Server shutting down";
        DHCP6_STATUS_DNS_UPDATE_NOT_SUPPORTED = 21, "DNS update not supported";
        DHCP6_STATUS_EXCESSIVE_TIME_SKEW = 22, "Excessive time skew";
    }
}

pub const DHCP6_NTP_SUBOPTION_SRV_ADDR: u16 = 1;
pub const DHCP6_NTP_SUBOPTION_MC_ADDR: u16 = 2;
pub const DHCP6_NTP_SUBOPTION_SRV_FQDN: u16 = 3;

/// Asks the server to update the AAAA record.
pub const DHCP6_FQDN_FLAG_S: u8 = 1 << 0;

/// Of a status other than success.
pub fn dhcp6_message_status_to_errno(status: u16) -> Errno {
    match status {
        DHCP6_STATUS_NO_BINDING => Errno::EADDRNOTAVAIL,
        _ => Errno::EINVAL,
    }
}
