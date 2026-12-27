//! `netif-naming-scheme.c`: how names are made up, which must not change for a system that is installed already.
//!
//! Every time the logic changes it gets a flag, and every release has a scheme with the flags of its logic, which can
//! be asked for on the kernel command line or in the environment.

use std::sync::OnceLock;

use bitflags::bitflags;
use sd_basic::env_util::getenv;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key};
use sd_basic::{Errno, Result, log_info, log_warning, string_table};
use sd_device::Device;

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct NamingSchemeFlags: u32 {
        /// "v" suffix for SR-IOV.
        const SR_IOV_V = 1 << 0;
        /// NPAR "ARI".
        const NPAR_ARI = 1 << 1;
        /// "ib" prefix for infiniband.
        const INFINIBAND = 1 << 2;
        /// The value 0 of acpi_index is used.
        const ZERO_ACPI_INDEX = 1 << 3;
        /// Devices may be renamed again.
        const ALLOW_RERENAMES = 1 << 4;
        /// MAC addresses are generated from the device name.
        const STABLE_VIRTUAL_MACS = 1 << 5;
        const NETDEVSIM = 1 << 6;
        /// ID_NET_LABEL_ONBOARD does not get the prefix for the interface type.
        const LABEL_NOPREFIX = 1 << 7;
        /// Names that nspawn has to shorten include a hash.
        const NSPAWN_LONG_HASH = 1 << 8;
        /// The PCI hotplug slot of a PCI bridge is not used.
        const BRIDGE_NO_SLOT = 1 << 9;
        /// function_id identifies PCI hotplug slots.
        const SLOT_FUNCTION_ID = 1 << 10;
        /// The onboard index may use all 16 bits.
        const INDEX_16BIT = 1 << 11;
        /// NAME= replaces invalid characters like in interface names.
        const REPLACE_STRICTLY = 1 << 12;
        /// Names for Xen netfront devices.
        const XEN_VIF = 1 << 13;
        /// The hotplug slot of a bridge is used if the PCI device is multifunction. Not since v255, see issue #28929.
        const BRIDGE_MULTIFUNCTION_SLOT = 1 << 14;
        /// Names from devicetree aliases of the parent's OF node.
        const DEVICETREE_ALIASES = 1 << 15;
        const USB_HOST = 1 << 16;
        /// "r" suffix for SR-IOV VF representors.
        const SR_IOV_R = 1 << 17;
        /// firmware_node/sun has the PCI slot number.
        const FIRMWARE_NODE_SUN = 1 << 18;
        /// Aliases of OF nodes of a netdev itself, not just its parent. See PR #33958.
        const DEVICETREE_PORT_ALIASES = 1 << 19;
        /// The INTERFACE property rather than the sysname if there is no renaming.
        const USE_INTERFACE_PROPERTY = 1 << 20;
        const DEVICETREE_ALIASES_WLAN = 1 << 21;
        /// "mc" prefix for MCTP devices.
        const MCTP = 1 << 22;
        /// Names for auxiliary sub-function devices, from the PCI path of the parent and their sfnum.
        const SUBFUNC = 1 << 23;

        const V238 = 0;
        const V239 = Self::V238.bits() | Self::SR_IOV_V.bits() | Self::NPAR_ARI.bits();
        const V240 = Self::V239.bits() | Self::INFINIBAND.bits() | Self::ZERO_ACPI_INDEX.bits()
            | Self::ALLOW_RERENAMES.bits();
        const V241 = Self::V240.bits() | Self::STABLE_VIRTUAL_MACS.bits();
        const V243 = Self::V241.bits() | Self::NETDEVSIM.bits() | Self::LABEL_NOPREFIX.bits();
        const V245 = Self::V243.bits() | Self::NSPAWN_LONG_HASH.bits();
        const V247 = Self::V245.bits() | Self::BRIDGE_NO_SLOT.bits();
        const V249 = Self::V247.bits() | Self::SLOT_FUNCTION_ID.bits() | Self::INDEX_16BIT.bits()
            | Self::REPLACE_STRICTLY.bits();
        const V250 = Self::V249.bits() | Self::XEN_VIF.bits();
        const V251 = Self::V250.bits() | Self::BRIDGE_MULTIFUNCTION_SLOT.bits();
        const V252 = Self::V251.bits() | Self::DEVICETREE_ALIASES.bits();
        const V253 = Self::V252.bits() | Self::USB_HOST.bits();
        /// This was added later, and has never been the default of version 254.
        const V254 = Self::V253.bits() | Self::SR_IOV_R.bits();
        const V255 = Self::V254.bits() & !Self::BRIDGE_MULTIFUNCTION_SLOT.bits();
        const V257 = Self::V255.bits() | Self::FIRMWARE_NODE_SUN.bits() | Self::DEVICETREE_PORT_ALIASES.bits();
        const V258 = Self::V257.bits() | Self::USE_INTERFACE_PROPERTY.bits();
        const V259 = Self::V258.bits() | Self::DEVICETREE_ALIASES_WLAN.bits();
        const V260 = Self::V259.bits() | Self::MCTP.bits();
        const V261 = Self::V260.bits() | Self::SUBFUNC.bits();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct NamingScheme {
    pub name: &'static str,
    pub flags: NamingSchemeFlags,
}

macro_rules! schemes {
    ($($name:literal $flags:ident,)*) => {
        &[$(NamingScheme { name: $name, flags: NamingSchemeFlags::$flags }),*]
    };
}

static NAMING_SCHEMES: &[NamingScheme] = schemes! {
    "v238" V238,
    "v239" V239,
    "v240" V240,
    "v241" V241,
    "v243" V243,
    "v245" V245,
    "v247" V247,
    "v249" V249,
    "v250" V250,
    "v251" V251,
    "v252" V252,
    "v253" V253,
    "v254" V254,
    "v255" V255,
    "v257" V257,
    "v258" V258,
    "v259" V259,
    "v260" V260,
    "v261" V261,
};

pub const DEFAULT_NET_NAMING_SCHEME: &str = "latest";

pub fn naming_scheme_from_name(name: &str) -> Option<&'static NamingScheme> {
    if name == "latest" {
        NAMING_SCHEMES.last()
    } else {
        NAMING_SCHEMES.iter().find(|s| s.name == name)
    }
}

fn acquire_naming_scheme() -> &'static NamingScheme {
    let cmdline = proc_cmdline_get_key("net.naming_scheme", ProcCmdlineFlags::empty())
        .ok()
        .flatten();
    let requested = match getenv("NET_NAMING_SCHEME") {
        // The command line takes precedence over this form.
        Some(e) if e.starts_with(':') => Some(cmdline.unwrap_or_else(|| e[1..].to_owned())),
        e => e.or(cmdline),
    };
    if let Some(k) = requested {
        if let Some(scheme) = naming_scheme_from_name(&k) {
            log_info!("Using interface naming scheme '{}'.", scheme.name);
            return scheme;
        }
        log_warning!("Unknown interface naming scheme '{k}' requested, ignoring.");
    }

    let scheme = naming_scheme_from_name(DEFAULT_NET_NAMING_SCHEME).unwrap_or(&NAMING_SCHEMES[0]);
    log_info!("Using default interface naming scheme '{}'.", scheme.name);
    scheme
}

/// The scheme to use. The first call determines it.
pub fn naming_scheme() -> &'static NamingScheme {
    static CACHE: OnceLock<&'static NamingScheme> = OnceLock::new();
    CACHE.get_or_init(acquire_naming_scheme)
}

pub fn naming_scheme_has(flags: NamingSchemeFlags) -> bool {
    naming_scheme().flags.contains(flags)
}

string_table! {
    pub enum NamePolicy {
        Kernel = "kernel",
        Keep = "keep",
        Database = "database",
        Onboard = "onboard",
        Slot = "slot",
        Path = "path",
        Mac = "mac",
    }
}

/// Only those that give a name.
pub fn alternative_names_policy_from_string(s: &str) -> Option<NamePolicy> {
    NamePolicy::from_string(s).filter(|p| !matches!(p, NamePolicy::Kernel | NamePolicy::Keep))
}

/// The hardware database can prohibit that a sysfs attribute is used for names, or all of them.
fn naming_sysattr_allowed(dev: &Device, sysattr: &str) -> Result<bool> {
    let property = format!("ID_NET_NAME_ALLOW_{}", sysattr.to_ascii_uppercase());
    for property in [&property, "ID_NET_NAME_ALLOW"] {
        match dev.property_bool(property) {
            Err(Errno::ENOENT) => {}
            r => return r,
        }
    }
    Ok(true)
}

fn check_sysattr_allowed(dev: &Device, sysattr: &str) -> Result {
    if naming_sysattr_allowed(dev, sysattr)? {
        Ok(())
    } else {
        Err(Errno::ENOENT)
    }
}

pub fn device_get_sysattr_int_filtered(device: &Device, sysattr: &str) -> Result<i32> {
    check_sysattr_allowed(device, sysattr)?;
    device.sysattr_int(sysattr)
}

pub fn device_get_sysattr_unsigned_filtered(device: &Device, sysattr: &str) -> Result<u32> {
    check_sysattr_allowed(device, sysattr)?;
    device.sysattr_unsigned(sysattr)
}

pub fn device_get_sysattr_bool_filtered(device: &Device, sysattr: &str) -> Result<bool> {
    check_sysattr_allowed(device, sysattr)?;
    device.sysattr_bool(sysattr)
}

pub fn device_get_sysattr_safe_string_filtered(device: &Device, sysattr: &str) -> Result<String> {
    check_sysattr_allowed(device, sysattr)?;
    device.sysattr_safe_string(sysattr)
}
