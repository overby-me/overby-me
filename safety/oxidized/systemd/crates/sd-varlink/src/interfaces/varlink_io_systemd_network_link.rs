use super::varlink_io_systemd_network::TYPE_ADDRESS;
use super::varlink_io_systemd_network::TYPE_BIT_RATES;
use super::varlink_io_systemd_network::TYPE_DHC_PV6_CLIENT;
use super::varlink_io_systemd_network::TYPE_DHC_PV6_CLIENT_PD;
use super::varlink_io_systemd_network::TYPE_DHC_PV6_CLIENT_VENDOR_OPTION;
use super::varlink_io_systemd_network::TYPE_DHCP_LEASE;
use super::varlink_io_systemd_network::TYPE_DHCP_SERVER;
use super::varlink_io_systemd_network::TYPE_DHCP_SERVER_LEASE;
use super::varlink_io_systemd_network::TYPE_DNS;
use super::varlink_io_systemd_network::TYPE_DNS_SETTING;
use super::varlink_io_systemd_network::TYPE_DNSSEC_NEGATIVE_TRUST_ANCHOR;
use super::varlink_io_systemd_network::TYPE_DOMAIN;
use super::varlink_io_systemd_network::TYPE_INTERFACE;
use super::varlink_io_systemd_network::TYPE_LINK_ADDRESS_STATE;
use super::varlink_io_systemd_network::TYPE_LINK_ONLINE_STATE;
use super::varlink_io_systemd_network::TYPE_LINK_REQUIRED_ADDRESS_FAMILY;
use super::varlink_io_systemd_network::TYPE_LINK_STATE;
use super::varlink_io_systemd_network::TYPE_LLDP_NEIGHBOR;
use super::varlink_io_systemd_network::TYPE_N_DISC;
use super::varlink_io_systemd_network::TYPE_NEIGHBOR;
use super::varlink_io_systemd_network::TYPE_NEXT_HOP;
use super::varlink_io_systemd_network::TYPE_NEXT_HOP_GROUP;
use super::varlink_io_systemd_network::TYPE_NTP;
use super::varlink_io_systemd_network::TYPE_PREF64;
use super::varlink_io_systemd_network::TYPE_PRIVATE_OPTION;
use super::varlink_io_systemd_network::TYPE_ROUTE;
use super::varlink_io_systemd_network::TYPE_SIP;
use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const METHOD_DESCRIBE: Symbol = method(
    "Describe",
    &[
        comment(
            "Index of the interface. If specified together with InterfaceName, both must reference the same link.",
        ),
        input("InterfaceIndex", INT, NULLABLE),
        comment(
            "Name of the interface. If specified together with InterfaceIndex, both must reference the same link.",
        ),
        input("InterfaceName", STRING, NULLABLE),
        comment("Interface description"),
        output_by_type("Interface", "Interface", 0),
    ],
);

pub const METHOD_UP: Symbol = method(
    "Up",
    &[
        comment(
            "Index of the interface. If specified together with InterfaceName, both must reference the same link.",
        ),
        input("InterfaceIndex", INT, NULLABLE),
        comment(
            "Name of the interface. If specified together with InterfaceIndex, both must reference the same link.",
        ),
        input("InterfaceName", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_DOWN: Symbol = method(
    "Down",
    &[
        comment(
            "Index of the interface. If specified together with InterfaceName, both must reference the same link.",
        ),
        input("InterfaceIndex", INT, NULLABLE),
        comment(
            "Name of the interface. If specified together with InterfaceIndex, both must reference the same link.",
        ),
        input("InterfaceName", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_RENEW: Symbol = method(
    "Renew",
    &[
        comment(
            "Index of the interface. If specified together with InterfaceName, both must reference the same link.",
        ),
        input("InterfaceIndex", INT, NULLABLE),
        comment(
            "Name of the interface. If specified together with InterfaceIndex, both must reference the same link.",
        ),
        input("InterfaceName", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_FORCE_RENEW: Symbol = method(
    "ForceRenew",
    &[
        comment(
            "Index of the interface. If specified together with InterfaceName, both must reference the same link.",
        ),
        input("InterfaceIndex", INT, NULLABLE),
        comment(
            "Name of the interface. If specified together with InterfaceIndex, both must reference the same link.",
        ),
        input("InterfaceName", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_RECONFIGURE: Symbol = method(
    "Reconfigure",
    &[
        comment(
            "Index of the interface. If specified together with InterfaceName, both must reference the same link.",
        ),
        input("InterfaceIndex", INT, NULLABLE),
        comment(
            "Name of the interface. If specified together with InterfaceIndex, both must reference the same link.",
        ),
        input("InterfaceName", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const ERROR_INTERFACE_UNMANAGED: Symbol = error("InterfaceUnmanaged", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_NETWORK_LINK: Interface = interface(
    "io.systemd.Network.Link",
    &[
        symbol_comment("Bring the specified link up."),
        METHOD_UP,
        symbol_comment("Bring the specified link down."),
        METHOD_DOWN,
        symbol_comment("Renew DHCP leases on the specified link."),
        METHOD_RENEW,
        symbol_comment("Force-renew DHCP server leases on the specified link."),
        METHOD_FORCE_RENEW,
        symbol_comment("Unconditionally reconfigure the specified link."),
        METHOD_RECONFIGURE,
        symbol_comment("Describe the specified link by index or name."),
        METHOD_DESCRIBE,
        symbol_comment("The specified interface is not managed by systemd-networkd."),
        ERROR_INTERFACE_UNMANAGED,
        TYPE_ADDRESS,
        TYPE_BIT_RATES,
        TYPE_DHCP_LEASE,
        TYPE_DHCP_SERVER,
        TYPE_DHCP_SERVER_LEASE,
        TYPE_DHC_PV6_CLIENT,
        TYPE_DHC_PV6_CLIENT_PD,
        TYPE_DHC_PV6_CLIENT_VENDOR_OPTION,
        TYPE_DNS,
        TYPE_DNSSEC_NEGATIVE_TRUST_ANCHOR,
        TYPE_DNS_SETTING,
        TYPE_DOMAIN,
        TYPE_INTERFACE,
        TYPE_LINK_STATE,
        TYPE_LINK_ADDRESS_STATE,
        TYPE_LINK_ONLINE_STATE,
        TYPE_LINK_REQUIRED_ADDRESS_FAMILY,
        TYPE_LLDP_NEIGHBOR,
        TYPE_N_DISC,
        TYPE_NEIGHBOR,
        TYPE_NEXT_HOP,
        TYPE_NEXT_HOP_GROUP,
        TYPE_NTP,
        TYPE_PREF64,
        TYPE_PRIVATE_OPTION,
        TYPE_ROUTE,
        TYPE_SIP,
    ],
);
