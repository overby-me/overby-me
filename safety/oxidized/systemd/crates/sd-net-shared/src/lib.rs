//! What udev, networkd and others share about network interfaces, from `src/shared`.

#[macro_use]
mod log_link;

pub mod arphrd_util;
mod ethtool_link_mode;
pub mod ethtool_util;
pub mod net_condition;
pub mod netif_naming_scheme;
pub mod netif_sriov;
pub mod netif_util;
pub mod vlan_util;
pub mod wifi_util;

pub use log_link::log_interface_internal;

#[cfg(test)]
mod tests;
