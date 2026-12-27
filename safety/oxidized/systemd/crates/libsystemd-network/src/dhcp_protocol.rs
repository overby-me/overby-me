//! The header of the messages of DHCPv4, and the names of what can be in them.

use std::net::Ipv4Addr;

use sd_basic::string_table;
use sd_basic::time::{USEC_PER_SEC, Usec};

pub use crate::sd_dhcp_protocol::*;

/// `MIN_V6ONLY_WAIT` of RFC 8925, section 3.4.
pub const MIN_V6ONLY_WAIT_USEC: Usec = 300 * USEC_PER_SEC;

pub const DHCP_MAGIC_COOKIE: u32 = 0x6382_5363;

pub const DHCP_MESSAGE_HEADER_SIZE: usize = 240;
/// BOOTP has no magic number, but 64 bytes specific to the vendor instead.
pub const BOOTP_MESSAGE_SIZE: usize = DHCP_MESSAGE_HEADER_SIZE - 4 + 64;

pub const DHCP_PORT_SERVER: u16 = 67;
pub const DHCP_PORT_CLIENT: u16 = 68;

/// `DHCPMessageHeader`, with numbers in the byte order of the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DhcpMessageHeader {
    pub op: u8,
    pub htype: u8,
    pub hlen: u8,
    pub hops: u8,
    pub xid: u32,
    pub secs: u16,
    pub flags: u16,
    pub ciaddr: Ipv4Addr,
    pub yiaddr: Ipv4Addr,
    pub siaddr: Ipv4Addr,
    pub giaddr: Ipv4Addr,
    pub chaddr: [u8; 16],
    pub sname: [u8; 64],
    pub file: [u8; 128],
    pub magic: u32,
}

impl Default for DhcpMessageHeader {
    fn default() -> Self {
        Self::from_bytes(&[0; DHCP_MESSAGE_HEADER_SIZE])
    }
}

impl DhcpMessageHeader {
    pub fn from_bytes(bytes: &[u8; DHCP_MESSAGE_HEADER_SIZE]) -> Self {
        fn at<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
            std::array::from_fn(|i| bytes[offset + i])
        }
        let address = |offset| Ipv4Addr::from(at::<4>(bytes, offset));
        Self {
            op: bytes[0],
            htype: bytes[1],
            hlen: bytes[2],
            hops: bytes[3],
            xid: u32::from_be_bytes(at(bytes, 4)),
            secs: u16::from_be_bytes(at(bytes, 8)),
            flags: u16::from_be_bytes(at(bytes, 10)),
            ciaddr: address(12),
            yiaddr: address(16),
            siaddr: address(20),
            giaddr: address(24),
            chaddr: at(bytes, 28),
            sname: at(bytes, 44),
            file: at(bytes, 108),
            magic: u32::from_be_bytes(at(bytes, 236)),
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(DHCP_MESSAGE_HEADER_SIZE);
        bytes.extend([self.op, self.htype, self.hlen, self.hops]);
        bytes.extend(self.xid.to_be_bytes());
        bytes.extend(self.secs.to_be_bytes());
        bytes.extend(self.flags.to_be_bytes());
        for address in [self.ciaddr, self.yiaddr, self.siaddr, self.giaddr] {
            bytes.extend(address.octets());
        }
        bytes.extend(self.chaddr);
        bytes.extend(self.sname);
        bytes.extend(self.file);
        bytes.extend(self.magic.to_be_bytes());
        bytes
    }
}

// BOOTPMessageType
pub const BOOTREQUEST: u8 = 1;
pub const BOOTREPLY: u8 = 2;

pub fn bootp_message_type_to_string(message_type: u8) -> Option<&'static str> {
    match message_type {
        BOOTREQUEST => Some("BOOTREQUEST"),
        BOOTREPLY => Some("BOOTREPLY"),
        _ => None,
    }
}

// DHCPMessageType
pub const DHCP_DISCOVER: u8 = 1;
pub const DHCP_OFFER: u8 = 2;
pub const DHCP_REQUEST: u8 = 3;
pub const DHCP_DECLINE: u8 = 4;
pub const DHCP_ACK: u8 = 5;
pub const DHCP_NAK: u8 = 6;
pub const DHCP_RELEASE: u8 = 7;
pub const DHCP_INFORM: u8 = 8;
pub const DHCP_FORCERENEW: u8 = 9;
pub const DHCP_LEASEQUERY: u8 = 10;
pub const DHCP_LEASEUNASSIGNED: u8 = 11;
pub const DHCP_LEASEUNKNOWN: u8 = 12;
pub const DHCP_LEASEACTIVE: u8 = 13;
pub const DHCP_BULKLEASEQUERY: u8 = 14;
pub const DHCP_LEASEQUERYDONE: u8 = 15;
pub const DHCP_ACTIVELEASEQUERY: u8 = 16;
pub const DHCP_LEASEQUERYSTATUS: u8 = 17;
pub const DHCP_TLS: u8 = 18;

pub fn dhcp_message_type_to_string(message_type: u8) -> Option<&'static str> {
    Some(match message_type {
        DHCP_DISCOVER => "DISCOVER",
        DHCP_OFFER => "OFFER",
        DHCP_REQUEST => "REQUEST",
        DHCP_DECLINE => "DECLINE",
        DHCP_ACK => "ACK",
        DHCP_NAK => "NAK",
        DHCP_RELEASE => "RELEASE",
        DHCP_INFORM => "INFORM",
        DHCP_FORCERENEW => "FORCERENEW",
        DHCP_LEASEQUERY => "LEASEQUERY",
        DHCP_LEASEUNASSIGNED => "LEASEUNASSIGNED",
        DHCP_LEASEUNKNOWN => "LEASEUNKNOWN",
        DHCP_LEASEACTIVE => "LEASEACTIVE",
        DHCP_BULKLEASEQUERY => "BULKLEASEQUERY",
        DHCP_LEASEQUERYDONE => "LEASEQUERYDONE",
        DHCP_ACTIVELEASEQUERY => "ACTIVELEASEQUERY",
        DHCP_LEASEQUERYSTATUS => "LEASEQUERYSTATUS",
        DHCP_TLS => "TLS",
        _ => return None,
    })
}

// DHCPOptionOverload
pub const DHCP_OVERLOAD_NONE: u8 = 0;
pub const DHCP_OVERLOAD_FILE: u8 = 1 << 0;
pub const DHCP_OVERLOAD_SNAME: u8 = 1 << 1;

pub const DHCP_MAX_FQDN_LENGTH: usize = 255;

pub const DHCP_FQDN_FLAG_S: u8 = 1 << 0;
pub const DHCP_FQDN_FLAG_O: u8 = 1 << 1;
pub const DHCP_FQDN_FLAG_E: u8 = 1 << 2;
pub const DHCP_FQDN_FLAG_N: u8 = 1 << 3;

/// For [`SD_DHCP_RELAY_AGENT_FLAGS`].
pub const DHCP_RELAY_AGENT_FLAG_UNICAST: u8 = 1 << 0;

string_table! {
    pub enum DhcpState {
        Stopped = "stopped",
        Init = "initialization",
        Selecting = "selecting",
        InitReboot = "init-reboot",
        Rebooting = "rebooting",
        Requesting = "requesting",
        Bound = "bound",
        Renewing = "renewing",
        Rebinding = "rebinding",
    }
}

#[expect(clippy::too_many_lines, reason = "a table of the names of all options")]
pub fn dhcp_option_code_to_string(code: u8) -> Option<&'static str> {
    Some(match code {
        SD_DHCP_OPTION_PAD => "pad",
        SD_DHCP_OPTION_SUBNET_MASK => "subnet mask",
        SD_DHCP_OPTION_TIME_OFFSET => "time offset",
        SD_DHCP_OPTION_ROUTER => "router",
        SD_DHCP_OPTION_TIME_SERVER => "time server",
        SD_DHCP_OPTION_NAME_SERVER => "name server",
        SD_DHCP_OPTION_DOMAIN_NAME_SERVER => "domain name server",
        SD_DHCP_OPTION_LOG_SERVER => "log server",
        SD_DHCP_OPTION_QUOTES_SERVER => "quotes server",
        SD_DHCP_OPTION_LPR_SERVER => "LPR server",
        SD_DHCP_OPTION_IMPRESS_SERVER => "impress server",
        SD_DHCP_OPTION_RLP_SERVER => "RLP server",
        SD_DHCP_OPTION_HOST_NAME => "hostname",
        SD_DHCP_OPTION_BOOT_FILE_SIZE => "boot file size",
        SD_DHCP_OPTION_MERIT_DUMP_FILE => "merit dump file",
        SD_DHCP_OPTION_DOMAIN_NAME => "domain name",
        SD_DHCP_OPTION_SWAP_SERVER => "swap server",
        SD_DHCP_OPTION_ROOT_PATH => "root path",
        SD_DHCP_OPTION_EXTENSION_FILE => "extension file",
        SD_DHCP_OPTION_FORWARD => "IP forwarding",
        SD_DHCP_OPTION_SOURCE_ROUTE => "source routing",
        SD_DHCP_OPTION_POLICY_FILTER => "policy filter",
        SD_DHCP_OPTION_MAX_DATAGRAM_ASSEMBLY => "max datagram assembly",
        SD_DHCP_OPTION_DEFAULT_IP_TTL => "default IP TTL",
        SD_DHCP_OPTION_MTU_TIMEOUT => "MTU timeout",
        SD_DHCP_OPTION_MTU_PLATEAU => "MTU plateau",
        SD_DHCP_OPTION_MTU_INTERFACE => "MTU size",
        SD_DHCP_OPTION_MTU_SUBNET => "MTU subnet",
        SD_DHCP_OPTION_BROADCAST => "broadcast address",
        SD_DHCP_OPTION_MASK_DISCOVERY => "mask discovery",
        SD_DHCP_OPTION_MASK_SUPPLIER => "mask supplier",
        SD_DHCP_OPTION_ROUTER_DISCOVERY => "router discovery",
        SD_DHCP_OPTION_ROUTER_REQUEST => "router request",
        SD_DHCP_OPTION_STATIC_ROUTE => "static route",
        SD_DHCP_OPTION_TRAILERS => "trailers",
        SD_DHCP_OPTION_ARP_TIMEOUT => "ARP timeout",
        SD_DHCP_OPTION_ETHERNET => "Ethernet encapsulation",
        SD_DHCP_OPTION_DEFAULT_TCP_TTL => "default TCP TTL",
        SD_DHCP_OPTION_KEEPALIVE_TIME => "keepalive time",
        SD_DHCP_OPTION_KEEPALIVE_DATA => "keepalive data",
        SD_DHCP_OPTION_NIS_DOMAIN => "NIS domain",
        SD_DHCP_OPTION_NIS_SERVER => "NIS server",
        SD_DHCP_OPTION_NTP_SERVER => "NTP server",
        SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION => "vendor-specific information",
        SD_DHCP_OPTION_NETBIOS_NAME_SERVER => "NETBIOS name server",
        SD_DHCP_OPTION_NETBIOS_DIST_SERVER => "NETBIOS distribution server",
        SD_DHCP_OPTION_NETBIOS_NODE_TYPE => "NETBIOS node type",
        SD_DHCP_OPTION_NETBIOS_SCOPE => "NETBIOS scope",
        SD_DHCP_OPTION_X_WINDOW_FONT => "X Window font",
        SD_DHCP_OPTION_X_WINDOW_MANAGER => "X Window manager",
        SD_DHCP_OPTION_REQUESTED_IP_ADDRESS => "requested IP address",
        SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME => "lease time",
        SD_DHCP_OPTION_OVERLOAD => "overload",
        SD_DHCP_OPTION_MESSAGE_TYPE => "message type",
        SD_DHCP_OPTION_SERVER_IDENTIFIER => "server identifier",
        SD_DHCP_OPTION_PARAMETER_REQUEST_LIST => "parameter request list",
        SD_DHCP_OPTION_ERROR_MESSAGE => "error message",
        SD_DHCP_OPTION_MAXIMUM_MESSAGE_SIZE => "max message size",
        SD_DHCP_OPTION_RENEWAL_TIME => "renewal time",
        SD_DHCP_OPTION_REBINDING_TIME => "rebinding time",
        SD_DHCP_OPTION_VENDOR_CLASS_IDENTIFIER => "vendor class identifier",
        SD_DHCP_OPTION_CLIENT_IDENTIFIER => "client identifier",
        SD_DHCP_OPTION_NETWARE_IP_DOMAIN => "NetWare IP domain",
        SD_DHCP_OPTION_NETWARE_IP_OPTION => "NetWare IP option",
        SD_DHCP_OPTION_NIS_DOMAIN_NAME => "NIS+ v3 domain",
        SD_DHCP_OPTION_NIS_SERVER_ADDR => "NIS+ v3 server",
        SD_DHCP_OPTION_BOOT_SERVER_NAME => "TFTP server name",
        SD_DHCP_OPTION_BOOT_FILENAME => "boot file name",
        SD_DHCP_OPTION_HOME_AGENT_ADDRESS => "home agent address",
        SD_DHCP_OPTION_SMTP_SERVER => "SMTP server",
        SD_DHCP_OPTION_POP3_SERVER => "POP3 server",
        SD_DHCP_OPTION_NNTP_SERVER => "NNTP server",
        SD_DHCP_OPTION_WWW_SERVER => "WWW server",
        SD_DHCP_OPTION_FINGER_SERVER => "finger server",
        SD_DHCP_OPTION_IRC_SERVER => "IRC server",
        SD_DHCP_OPTION_STREETTALK_SERVER => "StreetTalk server",
        SD_DHCP_OPTION_STDA_SERVER => "STDA server",
        SD_DHCP_OPTION_USER_CLASS => "user class",
        SD_DHCP_OPTION_DIRECTORY_AGENT => "directory agent",
        SD_DHCP_OPTION_SERVICE_SCOPE => "service scope",
        SD_DHCP_OPTION_RAPID_COMMIT => "rapid commit",
        SD_DHCP_OPTION_FQDN => "FQDN",
        SD_DHCP_OPTION_RELAY_AGENT_INFORMATION => "relay agent information",
        SD_DHCP_OPTION_ISNS => "iSNS",
        SD_DHCP_OPTION_NDS_SERVER => "NDS server",
        SD_DHCP_OPTION_NDS_TREE_NAME => "NDS tree name",
        SD_DHCP_OPTION_NDS_CONTEXT => "NDS context",
        SD_DHCP_OPTION_BCMCS_CONTROLLER_DOMAIN_NAME => "BCMCS controller domain name",
        SD_DHCP_OPTION_BCMCS_CONTROLLER_ADDRESS => "BCMCS controller address",
        SD_DHCP_OPTION_AUTHENTICATION => "authentication",
        SD_DHCP_OPTION_CLIENT_LAST_TRANSACTION_TIME => "client last transaction time",
        SD_DHCP_OPTION_ASSOCIATED_IP => "associated IP",
        SD_DHCP_OPTION_CLIENT_SYSTEM => "client system",
        SD_DHCP_OPTION_CLIENT_NDI => "client NDI",
        SD_DHCP_OPTION_LDAP => "LDAP",
        SD_DHCP_OPTION_UUID => "UUID",
        SD_DHCP_OPTION_USER_AUTHENTICATION => "user authentication",
        SD_DHCP_OPTION_GEOCONF_CIVIC => "geoconf civic",
        SD_DHCP_OPTION_POSIX_TIMEZONE => "posix timezone",
        SD_DHCP_OPTION_TZDB_TIMEZONE => "tzdb timezone",
        SD_DHCP_OPTION_IPV6_ONLY_PREFERRED => "IPv6-only preferred",
        SD_DHCP_OPTION_DHCP4O6_SOURCE_ADDRESS => "DHCPv4 over DHCPv6 source address",
        SD_DHCP_OPTION_NETINFO_ADDRESS => "Netinfo address",
        SD_DHCP_OPTION_NETINFO_TAG => "Netinfo tag",
        SD_DHCP_OPTION_DHCP_CAPTIVE_PORTAL => "captive portal",
        SD_DHCP_OPTION_AUTO_CONFIG => "auto config",
        SD_DHCP_OPTION_NAME_SERVICE_SEARCH => "name service search",
        SD_DHCP_OPTION_SUBNET_SELECTION => "subnet selection",
        SD_DHCP_OPTION_DOMAIN_SEARCH => "domain search",
        SD_DHCP_OPTION_SIP_SERVER => "SIP server",
        SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE => "classless static route",
        SD_DHCP_OPTION_CABLELABS_CLIENT_CONFIGURATION => "CableLabs client configuration",
        SD_DHCP_OPTION_GEOCONF => "geoconf",
        SD_DHCP_OPTION_VENDOR_IDENTIFYING_VENDOR_CLASS => "vendor-identifying vendor class",
        SD_DHCP_OPTION_VENDOR_IDENTIFYING_VENDOR_SPECIFIC_INFORMATION => {
            "vendor-identifying vendor-specific information"
        }
        SD_DHCP_OPTION_PANA_AGENT => "PANA agent",
        SD_DHCP_OPTION_LOST_SERVER_FQDN => "LoST server",
        SD_DHCP_OPTION_CAPWAP_AC_ADDRESS => "CAPWAP access controller address",
        SD_DHCP_OPTION_MOS_ADDRESS => "MoS address",
        SD_DHCP_OPTION_MOS_FQDN => "MoS FQDN",
        SD_DHCP_OPTION_SIP_SERVICE_DOMAIN => "SIP service domain",
        SD_DHCP_OPTION_ANDSF_ADDRESS => "ANDSF address",
        SD_DHCP_OPTION_SZTP_REDIRECT => "SZTP server",
        SD_DHCP_OPTION_GEOLOC => "geospatial location",
        SD_DHCP_OPTION_FORCERENEW_NONCE_CAPABLE => "forcerenew nonce capable",
        SD_DHCP_OPTION_RDNSS_SELECTION => "RDNSS selection",
        SD_DHCP_OPTION_DOTS_RI => "DOTS agent name",
        SD_DHCP_OPTION_DOTS_ADDRESS => "DOTS agent address",
        SD_DHCP_OPTION_TFTP_SERVER_ADDRESS => "TFTP server address",
        SD_DHCP_OPTION_STATUS_CODE => "status code",
        SD_DHCP_OPTION_BASE_TIME => "base time",
        SD_DHCP_OPTION_START_TIME_OF_STATE => "start time of state",
        SD_DHCP_OPTION_QUERY_START_TIME => "query start time",
        SD_DHCP_OPTION_QUERY_END_TIME => "query end time",
        SD_DHCP_OPTION_DHCP_STATE => "DHCP state",
        SD_DHCP_OPTION_DATA_SOURCE => "data source",
        SD_DHCP_OPTION_PCP_SERVER => "PCP server",
        SD_DHCP_OPTION_PORT_PARAMS => "port parameter",
        SD_DHCP_OPTION_MUD_URL => "MUD URL",
        SD_DHCP_OPTION_V4_DNR => "encrypted DNS server",
        SD_DHCP_OPTION_PXELINUX_MAGIC => "PXELinux magic",
        SD_DHCP_OPTION_CONFIGURATION_FILE => "configuration file",
        SD_DHCP_OPTION_PATH_PREFIX => "path prefix",
        SD_DHCP_OPTION_REBOOT_TIME => "reboot time",
        SD_DHCP_OPTION_6RD => "6rd",
        SD_DHCP_OPTION_ACCESS_DOMAIN => "access network domain",
        SD_DHCP_OPTION_SUBNET_ALLOCATION => "subnet allocation",
        SD_DHCP_OPTION_VIRTUAL_SUBNET_SELECTION => "virtual subnet selection",
        SD_DHCP_OPTION_PRIVATE_CLASSLESS_STATIC_ROUTE => "(private) classless static route",
        SD_DHCP_OPTION_PRIVATE_PROXY_AUTODISCOVERY => "(private) proxy autodiscovery",
        SD_DHCP_OPTION_END => "end",
        _ => return None,
    })
}
