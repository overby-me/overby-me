//! `src/imds/imds-util.c`

use sd_basic::string_table;
use sd_basic::string_util::string_has_cc;

/// A superficial check.
pub fn imds_key_is_valid(key: &str) -> bool {
    key.starts_with('/') && key.is_ascii() && !string_has_cc(key, "")
}

string_table! {
    /// Where to find what all providers have in some form.
    pub enum ImdsWellKnown {
        /// The same as "/", usually with something behind it.
        Base = "base",
        Hostname = "hostname",
        Region = "region",
        Zone = "zone",
        Ipv4Public = "ipv4-public",
        Ipv6Public = "ipv6-public",
        SshKey = "ssh-key",
        Userdata = "userdata",
        /// Usually with something behind it.
        UserdataBase = "userdata-base",
        UserdataBase64 = "userdata-base64",
    }
}

pub const IMDS_WELL_KNOWN_ALL: [ImdsWellKnown; 10] = [
    ImdsWellKnown::Base,
    ImdsWellKnown::Hostname,
    ImdsWellKnown::Region,
    ImdsWellKnown::Zone,
    ImdsWellKnown::Ipv4Public,
    ImdsWellKnown::Ipv6Public,
    ImdsWellKnown::SshKey,
    ImdsWellKnown::Userdata,
    ImdsWellKnown::UserdataBase,
    ImdsWellKnown::UserdataBase64,
];

impl ImdsWellKnown {
    /// Whether a key can be added to it.
    pub fn can_suffix(self) -> bool {
        matches!(self, Self::Base | Self::UserdataBase)
    }
}

string_table! {
    pub enum ImdsNetworkMode {
        /// Something else configures the network.
        Off = "off",
        /// With a "prohibit" route for the server, unless `SO_MARK` is set to 0x7FFF0815.
        Locked = "locked",
        /// Without such a route.
        Unlocked = "unlocked",
    }
}

/// The default of upstream's build option `imds-network`.
pub const IMDS_NETWORK_DEFAULT: ImdsNetworkMode = ImdsNetworkMode::Unlocked;

pub fn imds_network_mode_from_string(s: &str) -> Option<ImdsNetworkMode> {
    ImdsNetworkMode::from_string_with_boolean(s, ImdsNetworkMode::Locked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        for (key, valid) in [
            ("/", true),
            ("/a/b c", true),
            ("", false),
            ("a", false),
            ("/ø", false),
            ("/a\n", false),
        ] {
            assert_eq!(imds_key_is_valid(key), valid, "{key}");
        }
    }

    #[test]
    fn names() {
        for k in IMDS_WELL_KNOWN_ALL {
            assert_eq!(ImdsWellKnown::from_string(k.as_str()), Some(k));
        }
        for (s, mode) in [
            ("no", Some(ImdsNetworkMode::Off)),
            ("yes", Some(ImdsNetworkMode::Locked)),
            ("unlocked", Some(ImdsNetworkMode::Unlocked)),
            ("waldo", None),
        ] {
            assert_eq!(imds_network_mode_from_string(s), mode, "{s}");
        }
    }
}
