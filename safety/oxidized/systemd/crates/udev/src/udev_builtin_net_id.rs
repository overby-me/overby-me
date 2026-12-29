// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/udev-builtin-net_id.c`: predictable names of network interfaces, based on
//!
//! - index numbers that the firmware has for on-board devices,
//! - index numbers that the firmware has for PCI Express hotplug slots,
//! - the physical or geographical location of the hardware,
//! - the MAC address.
//!
//! See <https://systemd.io/PREDICTABLE_INTERFACE_NAMES>. When this changes, man/systemd.net-naming-scheme.xml has to
//! change as well.

use nix::fcntl::AtFlags;
use nix::unistd::{AccessFlags, faccessat};
use sd_basic::dirent_util::read_entries_all;
use sd_basic::ether_addr_util::{
    HwAddrData, hw_addr_to_string, hw_addr_to_string_full, parse_hw_addr,
};
use sd_basic::fileio::read_virtual_file;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::parse_util::{
    SAFE_ATO_REFUSE_LEADING_WHITESPACE, SAFE_ATO_REFUSE_LEADING_ZERO, SAFE_ATO_REFUSE_PLUS_MINUS,
    safe_atou, safe_atou_full, safe_atou64,
};
use sd_basic::path_util::{path_equal, path_find_first_component, path_startswith};
use sd_basic::string_util::strna;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_device::{
    Device, log_device_debug, log_device_debug_errno, log_device_debug_errno_field,
    log_device_warning_errno,
};
use sd_net_shared::netif_naming_scheme::{
    NamingSchemeFlags as Naming, device_get_sysattr_bool_filtered, device_get_sysattr_int_filtered,
    device_get_sysattr_safe_string_filtered, device_get_sysattr_unsigned_filtered, naming_scheme,
    naming_scheme_has,
};

use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_builtin_hwdb::udev_builtin_hwdb_lookup;
use crate::udev_event::UdevEvent;

const ONBOARD_14BIT_INDEX_MAX: u32 = (1 << 14) - 1;
const ONBOARD_16BIT_INDEX_MAX: u32 = (1 << 16) - 1;

/// The size that alternative names have at most, including a NUL.
const ALTIFNAMSIZ: usize = 128;

/// `NET_ADDR_PERM` of linux/netdevice.h
const NET_ADDR_PERM: u32 = 0;

const ARPHRD_MCTP: u32 = 290;

/// Logs a message for which there is no error from elsewhere, and returns this one.
macro_rules! refuse {
    ($dev:expr, $error:ident, $($arg:tt)+) => {{
        log_device_debug!($dev, $($arg)+);
        return Err(Errno::$error);
    }};
}

/// Names that are too long are not used. Returns as much of it as is possible, for messages.
fn add_name<'a>(event: &UdevEvent, key: &str, name: &'a str) -> &'a str {
    if name.len() < ALTIFNAMSIZ {
        let _ = udev_builtin_add_property(event, key, Some(name));
    }
    &name[..name.floor_char_boundary(ALTIFNAMSIZ - 1)]
}

/// The digits that `s` begins with, and the rest.
fn split_number(s: &str) -> Option<(u32, &str)> {
    let (digits, rest) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    Some((digits.parse().ok()?, rest))
}

/// There is only one virtio bus per parent device, so that these can be ignored. See
/// <https://lore.kernel.org/virtualization/CAPXgP137A=CdmggtVPUZXbnpTbU9Tewq-sOjg9T8ohYktct1kQ@mail.gmail.com/>
fn device_get_parent_skip_virtio(dev: &Device) -> Result<Device> {
    let mut parent = dev.parent()?;
    while parent.in_subsystem(&["virtio"])? {
        parent = parent.parent()?;
    }
    Ok(parent)
}

/// The parent, if it is in one of these subsystems and not just some other ancestor is.
fn get_matching_parent(
    dev: &Device,
    parent_subsystems: &[&str],
    skip_virtio: bool,
) -> Result<Device> {
    let parent = if skip_virtio {
        device_get_parent_skip_virtio(dev)?
    } else {
        dev.parent()?
    };
    if parent.in_subsystem(parent_subsystems)? {
        Ok(parent)
    } else {
        Err(Errno::ENODEV)
    }
}

/// What follows the prefix in the path, up to the next slash.
fn get_first_syspath_component(dev: &Device, prefix: &str) -> Result<String> {
    let syspath = dev.syspath();
    let mut p = path_startswith(&syspath, prefix).ok_or(Errno::EINVAL)?;
    let component = path_find_first_component(&mut p, false)?;
    Ok(component.map(|c| c.name.to_owned()).unwrap_or_default())
}

/// The physical function of a virtual one, and the suffix for that.
fn get_virtfn_info(pcidev: &Device) -> Result<(Device, String)> {
    let syspath = pcidev.syspath();
    let physfn_pcidev = pcidev.new_child("physfn")?;

    // The number is in the name of the link to the virtual function, like virtfn0.
    for (name, child) in physfn_pcidev.children().unwrap_or_default() {
        if let Some(n) = name.strip_prefix("virtfn")
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
            && child.syspath() == syspath
        {
            return Ok((physfn_pcidev, format!("v{n}")));
        }
    }
    Err(Errno::ENOENT)
}

/// The PCI function of a sub-function, and the suffix for that. The function may be a virtual one.
fn get_subfunc_info(aux_dev: &Device) -> Result<(Device, String)> {
    // The number that the user gave it with "devlink port add ... sfnum N". Currently only mlx5_core has this.
    let sfnum = device_get_sysattr_unsigned_filtered(aux_dev, "sfnum")?;
    let parent = aux_dev.parent()?;
    if !parent.in_subsystem(&["pci"])? {
        return Err(Errno::ENODEV);
    }
    Ok((parent, format!("S{sfnum}")))
}

/// Names like "pf0vf1" are those of representors of virtual functions.
fn parse_vf_representor(phys_port_name: &str) -> Option<u32> {
    let (_, rest) = split_number(phys_port_name.strip_prefix("pf")?)?;
    split_number(rest.strip_prefix("vf")?).map(|n| n.0)
}

fn get_port_specifier(dev: &Device) -> Result<Option<String>> {
    // The kernel may know the name on the front panel.
    let phys_port_name =
        device_get_sysattr_safe_string_filtered(dev, "phys_port_name").unwrap_or_default();
    if !phys_port_name.is_empty() {
        if naming_scheme_has(Naming::SR_IOV_R)
            && let Some(vf_id) = parse_vf_representor(&phys_port_name)
        {
            return Ok(Some(format!("r{vf_id}")));
        }
        return Ok(Some(format!("n{phys_port_name}")));
    }

    // Or the function has several ports with numbers.
    let dev_port = device_get_sysattr_unsigned_filtered(dev, "dev_port")
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device port index"))?;
    Ok((dev_port > 0).then(|| format!("d{dev_port}")))
}

/// Some firmware reports rubbish, like VMware 2^24-1. No system has this many interfaces, but s390 uses all 16 bits.
fn is_valid_onboard_index(idx: u32) -> bool {
    let max = if naming_scheme_has(Naming::INDEX_16BIT) {
        ONBOARD_16BIT_INDEX_MAX
    } else {
        ONBOARD_14BIT_INDEX_MAX
    };
    idx <= max
}

fn pci_get_onboard_index(dev: &Device) -> Result<u32> {
    // From the ACPI _DSM, or SMBIOS type 41.
    let idx = device_get_sysattr_unsigned_filtered(dev, "acpi_index")
        .or_else(|_| device_get_sysattr_unsigned_filtered(dev, "index"))
        .map_err(|e| log_device_debug_errno!(dev, e, "Could not obtain onboard index"))?;
    if idx == 0 && !naming_scheme_has(Naming::ZERO_ACPI_INDEX) {
        refuse!(
            dev,
            EINVAL,
            "Naming scheme does not allow onboard index==0."
        );
    }
    if !is_valid_onboard_index(idx) {
        refuse!(dev, EINVAL, "Not a valid onboard index: {idx}");
    }
    Ok(idx)
}

fn names_pci_onboard(event: &UdevEvent, pci_dev: &Device, prefix: &str, suffix: &str) -> Result {
    let idx = pci_get_onboard_index(pci_dev)?;
    let port = get_port_specifier(&event.dev)?;
    let name = format!(
        "{prefix}o{idx}{}{suffix}",
        port.as_deref().unwrap_or_default()
    );
    let name = add_name(event, "ID_NET_NAME_ONBOARD", &name);
    log_device_debug!(
        &event.dev,
        "PCI onboard index identifier: index={idx} port={} {} {name}",
        strna(port.as_deref()),
        glyph(Glyph::ArrowRight)
    );
    Ok(())
}

fn names_pci_onboard_label(event: &UdevEvent, pci_dev: &Device, prefix: &str) -> Result {
    let label = device_get_sysattr_safe_string_filtered(pci_dev, "label")
        .map_err(|e| log_device_debug_errno!(pci_dev, e, "Failed to get PCI onboard label"))?;
    let prefix = if naming_scheme_has(Naming::LABEL_NOPREFIX) {
        ""
    } else {
        prefix
    };
    add_name(event, "ID_NET_LABEL_ONBOARD", &format!("{prefix}{label}"));
    log_device_debug!(&event.dev, "Onboard label from PCI device: {label}");
    Ok(())
}

fn is_pci_multifunction(dev: &Device) -> bool {
    /// Offset in the configuration space.
    const PCI_HEADER_TYPE: usize = 0x0e;
    const PCI_HEADER_TYPE_MULTIFUNC: u8 = 0x80;
    let config = read_virtual_file(
        &format!("{}/config", dev.syspath()),
        Some(PCI_HEADER_TYPE + 1),
    );
    config.is_ok_and(|(c, _)| {
        c.get(PCI_HEADER_TYPE)
            .is_some_and(|t| t & PCI_HEADER_TYPE_MULTIFUNC != 0)
    })
}

fn is_pci_bridge(dev: &Device) -> bool {
    // The modalias ends in sc, class and subclass, of which 04 is a PCI bridge.
    let is_bridge = device_get_sysattr_safe_string_filtered(dev, "modalias").is_ok_and(|v| {
        v.starts_with("pci:")
            && v.rsplit_once('s')
                .is_some_and(|(_, c)| c.starts_with("c04"))
    });
    if is_bridge {
        log_device_debug!(dev, "Device is a PCI bridge.");
    }
    is_bridge
}

/// The directories /sys/bus/pci/slots/ has.
struct Slots {
    pci: Device,
    dir: nix::dir::Dir,
    /// Those with a number for a name.
    numbers: Vec<(String, u32)>,
}

impl Slots {
    fn open(dev: &Device) -> Result<Self> {
        let pci = Device::new_from_subsystem_sysname("subsystem", "pci").map_err(|e| {
            log_debug_errno!(e, "Failed to create sd_device object for pci subsystem")
        })?;
        let mut dir = pci
            .opendir(Some("slots"))
            .map_err(|e| log_device_debug_errno!(dev, e, "Cannot open 'slots' subdirectory"))?;
        let numbers = read_entries_all(&mut dir)
            .unwrap_or_default()
            .iter()
            .filter(|e| e.kind == libc::DT_DIR)
            .filter_map(|e| {
                let name = e.name()?;
                let slot = safe_atou(name).ok().filter(|n| *n > 0)?;
                Some((name.to_owned(), slot))
            })
            .collect();
        Ok(Self { pci, dir, numbers })
    }

    /// Only s390 has function_id. The name of the slot is that in hexadecimal, so that it is enough to check whether
    /// this exists. Each function has a slot of its own, hence the domain does not matter. See
    /// <https://docs.kernel.org/arch/s390/pci.html>
    fn parse_function_id(&self, dev: &Device) -> Result<Option<u32>> {
        if !naming_scheme_has(Naming::SLOT_FUNCTION_ID) {
            return Ok(None);
        }
        let Ok(attr) = device_get_sysattr_safe_string_filtered(dev, "function_id") else {
            return Ok(None);
        };
        let Ok(function_id) = safe_atou64(&attr) else {
            return Err(log_device_debug_errno_field!(
                dev,
                Errno::EINVAL,
                "Failed to parse function_id, ignoring: '{attr}'"
            ));
        };
        let Some(slot) = u32::try_from(function_id).ok().filter(|id| *id > 0) else {
            refuse!(
                dev,
                EINVAL,
                "Invalid function id (0x{function_id:x}), ignoring."
            );
        };
        let filename = format!("{slot:08x}");
        faccessat(
            &self.dir,
            filename.as_str(),
            AccessFlags::F_OK,
            AtFlags::empty(),
        )
        .map_err(|e| {
            log_device_debug_errno!(
                dev,
                e,
                "Cannot access '{filename}' under pci slots, ignoring"
            )
        })?;
        Ok(Some(slot))
    }

    /// The address of a slot is that of the device without the function.
    fn find_address(&self, dev: &Device) -> Result<Option<u32>> {
        let sysname = dev
            .sysname()
            .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get sysname"))?;
        Ok(self.numbers.iter().find_map(|(name, slot)| {
            let address = device_get_sysattr_safe_string_filtered(
                &self.pci,
                &format!("slots/{name}/address"),
            )
            .ok()?;
            sysname.starts_with(&address).then_some(*slot)
        }))
    }
}

/// Returns the slot, and whether the domain has to be ignored.
fn pci_get_hotplug_slot(dev: &Device) -> Result<(u32, bool)> {
    let slots = Slots::open(dev)?;
    let mut slot_dev = dev.clone();
    loop {
        if let Some(slot) = slots.parse_function_id(&slot_dev)? {
            return Ok((slot, true));
        }
        if let Some(slot) = slots.find_address(&slot_dev)? {
            // A bridge can have other children, and their names would collide.
            if naming_scheme_has(Naming::BRIDGE_NO_SLOT) && is_pci_bridge(&slot_dev) {
                if !naming_scheme_has(Naming::BRIDGE_MULTIFUNCTION_SLOT) {
                    refuse!(
                        dev,
                        ESTALE,
                        "Not using slot information because the PCI device is a bridge."
                    );
                }
                if !is_pci_multifunction(dev) {
                    refuse!(
                        dev,
                        ESTALE,
                        "Not using slot information because the PCI device associated with the hotplug slot is a \
                         bridge and the PCI device has a single function."
                    );
                }
            }
            return Ok((slot, false));
        }
        slot_dev = slot_dev
            .parent_with_subsystem_devtype("pci", None)
            .ok()
            .ok_or(Errno::ENOENT)?;
    }
}

fn get_device_firmware_node_sun(dev: &Device) -> Result<u32> {
    let attr = device_get_sysattr_safe_string_filtered(dev, "firmware_node/sun").map_err(|e| {
        log_device_debug_errno!(dev, e, "Failed to read firmware_node/sun, ignoring")
    })?;
    let sun = safe_atou(&attr).map_err(|e| {
        log_device_debug_errno!(
            dev,
            e,
            "Failed to parse firmware_node/sun '{attr}', ignoring"
        )
    })?;
    if sun == 0 {
        refuse!(dev, EINVAL, "firmware_node/sun == 0, ignoring.");
    }
    Ok(sun)
}

/// The ACPI _SUN of the device, or of the port that it is attached to.
fn pci_get_slot_from_firmware_node_sun(dev: &Device) -> Result<u32> {
    if !naming_scheme_has(Naming::FIRMWARE_NODE_SUN) {
        return Err(Errno::EOPNOTSUPP);
    }
    if let Ok(slot) = get_device_firmware_node_sun(dev) {
        return Ok(slot);
    }
    let slot_dev = dev
        .parent_with_subsystem_devtype("pci", None)
        .map_err(|e| {
            log_device_debug_errno!(dev, e, "Failed to find parent PCI device, ignoring")
        })?;
    if is_pci_bridge(&slot_dev) && !is_pci_multifunction(dev) {
        refuse!(
            dev,
            ESTALE,
            "Not using slot information because the parent PCI slot is a bridge and the PCI device is not \
             multifunction."
        );
    }
    get_device_firmware_node_sun(&slot_dev)
        .ok()
        .ok_or(Errno::ENOENT)
}

/// Domain, bus, slot and function in names like 0000:00:1f.6.
fn parse_pci_sysname(sysname: &str) -> Option<(u32, u32, u32, u32)> {
    let hex = |s| u32::from_str_radix(s, 16).ok();
    let (domain, rest) = sysname.split_once(':')?;
    let (bus, rest) = rest.split_once(':')?;
    let (slot, func) = rest.split_once('.')?;
    Some((hex(domain)?, hex(bus)?, hex(slot)?, split_number(func)?.0))
}

struct PciSlotSpecifiers {
    domain: Option<String>,
    bus_and_slot: String,
    func: Option<String>,
}

fn get_pci_slot_specifiers(dev: &Device) -> Result<PciSlotSpecifiers> {
    let sysname = dev
        .sysname()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get sysname"))?;
    let Some((domain, bus, slot, mut func)) = parse_pci_sysname(&sysname) else {
        refuse!(
            dev,
            EINVAL,
            "Failed to parse slot information from PCI device sysname."
        );
    };

    // Then the slot is just the upper 5 of 8 bits of the function number.
    if naming_scheme_has(Naming::NPAR_ARI)
        && device_get_sysattr_bool_filtered(dev, "ari_enabled") == Ok(true)
    {
        func += slot * 8;
    }

    let include_domain = dev
        .property_bool("ID_NET_NAME_INCLUDE_DOMAIN")
        .unwrap_or_else(|e| {
            if e != Errno::ENOENT {
                log_device_warning_errno!(
                    dev,
                    e,
                    "Failed to read property \"ID_NET_NAME_INCLUDE_DOMAIN\", ignoring"
                );
            }
            domain > 0
        });
    Ok(PciSlotSpecifiers {
        domain: include_domain.then(|| format!("P{domain}")),
        bus_and_slot: format!("p{bus}s{slot}"),
        func: (func > 0 || is_pci_multifunction(dev)).then(|| format!("f{func}")),
    })
}

fn names_pci_slot(event: &UdevEvent, pci_dev: &Device, prefix: &str, suffix: &str) -> Result {
    let PciSlotSpecifiers {
        mut domain,
        bus_and_slot,
        func,
    } = get_pci_slot_specifiers(pci_dev)?;
    let port = get_port_specifier(&event.dev)?;
    let arrow = glyph(Glyph::ArrowRight);
    let name_of = |domain: &Option<String>, slot: &str| {
        let [domain, func, port] = [domain, &func, &port].map(|s| s.as_deref().unwrap_or_default());
        format!("{prefix}{domain}{slot}{func}{port}{suffix}")
    };

    // The numbers that the kernel has for bus and slot.
    let name = name_of(&domain, &bus_and_slot);
    let name = add_name(event, "ID_NET_NAME_PATH", &name);
    log_device_debug!(
        &event.dev,
        "PCI path identifier: domain={} bus_and_slot={bus_and_slot} func={} port={} {arrow} {name}",
        strna(domain.as_deref()),
        strna(func.as_deref()),
        strna(port.as_deref())
    );

    let slot = match pci_get_slot_from_firmware_node_sun(pci_dev) {
        Ok(slot) => slot,
        Err(_) => {
            let (slot, ignore_domain) = pci_get_hotplug_slot(pci_dev)?;
            if ignore_domain {
                domain = None;
            }
            slot
        }
    };
    let name = name_of(&domain, &format!("s{slot}"));
    let name = add_name(event, "ID_NET_NAME_SLOT", &name);
    log_device_debug!(
        &event.dev,
        "PCI slot identifier: domain={} slot={slot} func={} port={} {arrow} {name}",
        strna(domain.as_deref()),
        strna(func.as_deref()),
        strna(port.as_deref())
    );
    Ok(())
}

/// ibmveth and ibmvnic have a slot that is chosen in the HMC, so that it does not change. There is only one bus, whose
/// number is ignored: /devices/vio/30000002/net/eth1.
fn names_vio(event: &UdevEvent, prefix: &str) -> Result {
    let dev = &event.dev;
    if get_matching_parent(dev, &["vio"], false).is_err() {
        return Ok(());
    }
    log_device_debug!(dev, "Parent device is in the vio subsystem.");

    let s = get_first_syspath_component(dev, "/sys/devices/vio/")
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get VIO bus ID and slot ID"))?;
    if s.len() != 8 {
        refuse!(
            dev,
            EINVAL,
            "VIO bus ID and slot ID have invalid length: '{s}'"
        );
    }
    if !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        refuse!(
            dev,
            EINVAL,
            "VIO bus ID and slot ID contain invalid characters: '{s}'"
        );
    }
    let slotid = safe_atou_full(&s[4..], 16)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to parse VIO slot from '{s}'"))?;

    add_name(event, "ID_NET_NAME_SLOT", &format!("{prefix}v{slotid}"));
    log_device_debug!(
        dev,
        "Vio slot identifier: slotid={slotid} {} v{slotid}",
        glyph(Glyph::ArrowRight)
    );
    Ok(())
}

/// Platform devices on ARM64 are called after their ACPI table, like HISI00C2:00: vendor with 3 or 4 characters, model
/// in hexadecimal, and instance.
fn names_platform(event: &UdevEvent, prefix: &str) -> Result {
    let dev = &event.dev;
    if get_matching_parent(dev, &["platform"], false).is_err() {
        return Ok(());
    }
    log_device_debug!(dev, "Parent device is in the platform subsystem.");

    let p = get_first_syspath_component(dev, "/sys/devices/platform/")
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get platform ID"))?;
    let vendor_len = match p.as_bytes() {
        [_, _, _, _, _, _, _, b':', _, _] if p.is_ascii() => 3,
        [_, _, _, _, _, _, _, _, b':', _, _] if p.is_ascii() => 4,
        _ => return Err(Errno::EOPNOTSUPP),
    };
    let (vendor, rest) = p.split_at(vendor_len);
    let (model_str, instance_str) = (&rest[..4], &rest[5..]);
    let is_valid = |b: u8| b.is_ascii_uppercase() || (vendor_len == 4 && b.is_ascii_digit());
    if !vendor.bytes().all(is_valid) {
        refuse!(
            dev,
            EINVAL,
            "Platform vendor contains invalid characters: '{vendor}'"
        );
    }
    let vendor = vendor.to_ascii_lowercase();
    let model = safe_atou_full(model_str, 16).map_err(|e| {
        log_device_debug_errno!(dev, e, "Failed to parse model number \"{model_str}\"")
    })?;
    let instance = safe_atou_full(instance_str, 16).map_err(|e| {
        log_device_debug_errno!(dev, e, "Failed to parse instance id \"{instance_str}\"")
    })?;

    let name = format!("a{vendor}{model:x}i{instance}");
    add_name(event, "ID_NET_NAME_PATH", &format!("{prefix}{name}"));
    log_device_debug!(
        dev,
        "Platform identifier: vendor={vendor} model={model:x} instance={instance} {} {name}",
        glyph(Glyph::ArrowRight)
    );
    Ok(())
}

/// Returns whether there is an alias that begins like this.
fn names_devicetree_alias_prefix(
    event: &UdevEvent,
    prefix: &str,
    alias_prefix: &str,
) -> Result<bool> {
    let dev = &event.dev;
    let own_ofnode = if naming_scheme_has(Naming::DEVICETREE_PORT_ALIASES) {
        dev.new_child("of_node")
            .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device of_node, ignoring"))
            .ok()
    } else {
        None
    };
    let ofnode_dev = match own_ofnode {
        Some(ofnode_dev) => ofnode_dev,
        None => {
            let parent = dev
                .parent()
                .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get parent device"))?;
            parent
                .new_child("of_node")
                .map_err(|e| log_device_debug_errno!(&parent, e, "Failed to get device of_node"))?
        }
    };

    // A symlink to /sys/firmware/devicetree/base.
    let devicetree_dev = Device::new_from_path("/proc/device-tree").map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to create sd-device object from '/proc/device-tree'"
        )
    })?;
    let (ofnode_syspath, devicetree_syspath) = (ofnode_dev.syspath(), devicetree_dev.syspath());
    let Some(ofnode_path) = path_startswith(&ofnode_syspath, &devicetree_syspath) else {
        refuse!(
            &ofnode_dev,
            EINVAL,
            "The device '{ofnode_syspath}' is not a child device of '{devicetree_syspath}'."
        );
    };
    // Aliases are absolute in the devicetree, like /soc/ethernet@deadbeef.
    let ofnode_path = format!("/{ofnode_path}");

    let aliases_dev = devicetree_dev.new_child("aliases").map_err(|e| {
        log_device_debug_errno!(&devicetree_dev, e, "Failed to get 'aliases' child device")
    })?;
    let alias_path = |alias: &str| device_get_sysattr_safe_string_filtered(&aliases_dev, alias);
    for alias in aliases_dev.sysattrs() {
        let Some(alias_index) = alias.strip_prefix(alias_prefix) else {
            continue;
        };
        if !alias_path(&alias).is_ok_and(|p| path_equal(&ofnode_path, &p)) {
            continue;
        }

        // No index means 0, unless there is an alias with this index as well.
        let alias_prefix_0 = format!("{alias_prefix}0");
        let (i, conflict) = if alias_index.is_empty() {
            (0, alias_prefix_0.as_str())
        } else {
            let i = safe_atou(alias_index).map_err(|e| {
                log_device_debug_errno!(dev, e, "Could not get index of alias '{alias}'")
            })?;
            (i, alias_prefix)
        };
        if i == 0 && alias_path(conflict).is_ok() {
            refuse!(
                dev,
                EEXIST,
                "DeviceTree alias conflict: '{alias_prefix}' and '{alias_prefix_0}' both exist."
            );
        }

        add_name(event, "ID_NET_NAME_ONBOARD", &format!("{prefix}d{i}"));
        log_device_debug!(
            dev,
            "DeviceTree identifier: alias_index={i} {} \"d{i}\"",
            glyph(Glyph::ArrowRight)
        );
        return Ok(true);
    }
    Ok(false)
}

fn names_devicetree(event: &UdevEvent, prefix: &str) -> Result {
    if !naming_scheme_has(Naming::DEVICETREE_ALIASES) {
        return Ok(());
    }
    let found = match prefix {
        "en" => names_devicetree_alias_prefix(event, prefix, "ethernet")?,
        // Some devicetrees call these ethernetN, too.
        "wl" if naming_scheme_has(Naming::DEVICETREE_ALIASES_WLAN) => {
            names_devicetree_alias_prefix(event, prefix, "wifi")?
                || names_devicetree_alias_prefix(event, prefix, "ethernet")?
        }
        _ => return Err(Errno::EOPNOTSUPP),
    };
    if found { Ok(()) } else { Err(Errno::ENOENT) }
}

fn names_pci(event: &UdevEvent, prefix: &str) -> Result {
    // Between a sub-function and its PCI function is an auxiliary device, that only adds a suffix.
    let subfunc = if naming_scheme_has(Naming::SUBFUNC) {
        get_matching_parent(&event.dev, &["auxiliary"], false)
            .and_then(|aux| get_subfunc_info(&aux))
            .ok()
    } else {
        None
    };
    let (mut parent, subfunc_suffix) = match subfunc {
        Some((parent, suffix)) => (parent, Some(suffix)),
        None => match get_matching_parent(&event.dev, &["pci"], true) {
            Ok(parent) => (parent, None),
            Err(_) => return Ok(()),
        },
    };

    // A virtual function has the name of the physical one, with a suffix. Together these are like "v0S88".
    let mut virtfn_suffix = None;
    if naming_scheme_has(Naming::SR_IOV_V)
        && let Ok((physfn, suffix)) = get_virtfn_info(&parent)
    {
        parent = physfn;
        virtfn_suffix = Some(suffix);
    }

    // The label is that of the physical port.
    if virtfn_suffix.is_none() && subfunc_suffix.is_none() {
        let _ = names_pci_onboard_label(event, &parent, prefix);
    }
    let suffix = virtfn_suffix.unwrap_or_default() + &subfunc_suffix.unwrap_or_default();
    let _ = names_pci_onboard(event, &parent, prefix, &suffix);
    let _ = names_pci_slot(event, &parent, prefix, &suffix);
    Ok(())
}

/// USB interfaces are called bus-ports:config.interface, like 2-3.4:1.0.
fn get_usb_specifier(dev: &Device) -> Result<String> {
    let sysname = dev
        .sysname()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get sysname"))?;
    macro_rules! split {
        ($s:expr, $separator:literal) => {{
            let Some(parts) = $s.split_once($separator) else {
                refuse!(
                    dev,
                    EINVAL,
                    "sysname \"{sysname}\" does not have '{}' in the expected place.",
                    $separator
                );
            };
            parts
        }};
    }
    let (_, rest) = split!(sysname, '-');
    let (ports, rest) = split!(rest, ':');
    let (config, interf) = split!(rest, '.');

    // The usual values are left out.
    let ports = ports.replace('.', "u");
    let config = Some(config).filter(|c| *c != "1");
    let interf = Some(interf).filter(|i| *i != "0");
    let mut buf = format!("u{ports}");
    if let Some(config) = config {
        buf += &format!("c{config}");
    }
    if let Some(interf) = interf {
        buf += &format!("i{interf}");
    }
    log_device_debug!(
        dev,
        "USB name identifier: ports={ports} config={} interface={} {} {buf}",
        strna(config),
        strna(interf),
        glyph(Glyph::ArrowRight)
    );
    Ok(buf)
}

fn names_usb(event: &UdevEvent, prefix: &str) -> Result {
    let dev = &event.dev;
    let usbdev = dev
        .parent_with_subsystem_devtype("usb", Some("usb_interface"))
        .map_err(|e| log_device_debug_errno!(dev, e, "Could not find USB parent device"))?;
    let suffix = get_usb_specifier(&usbdev)?;

    // Most have the USB host on the PCI bus.
    match usbdev.parent_with_subsystem_devtype("pci", None) {
        Ok(pcidev) => names_pci_slot(event, &pcidev, prefix, &suffix),
        Err(Errno::ENOENT) if naming_scheme_has(Naming::USB_HOST) => {
            add_name(event, "ID_NET_NAME_PATH", &format!("{prefix}{suffix}"));
            Ok(())
        }
        Err(e) => Err(log_device_debug_errno!(
            &usbdev,
            e,
            "Failed to get parent PCI bus"
        )),
    }
}

/// Names like bcma0:1 have the bus and the core.
fn parse_bcma_sysname(sysname: &str) -> Option<u32> {
    let (_, rest) = split_number(sysname.strip_prefix("bcma")?)?;
    split_number(rest.strip_prefix(':')?).map(|n| n.0)
}

fn names_bcma(event: &UdevEvent, prefix: &str) -> Result {
    let dev = &event.dev;
    let bcmadev = dev
        .parent_with_subsystem_devtype("bcma", None)
        .map_err(|e| log_device_debug_errno!(dev, e, "Could not get BCMA parent device"))?;
    let pcidev = bcmadev
        .parent_with_subsystem_devtype("pci", None)
        .map_err(|e| log_device_debug_errno!(dev, e, "Could not get PCI parent device"))?;

    let sysname = bcmadev
        .sysname()
        .map_err(|e| log_device_debug_errno!(&bcmadev, e, "Failed to get sysname"))?;
    let Some(core) = parse_bcma_sysname(&sysname) else {
        refuse!(&bcmadev, EINVAL, "Failed to parse BCMA device information.");
    };
    let suffix = (core > 0).then(|| format!("b{core}"));
    log_device_debug!(
        &bcmadev,
        "BCMA core identifier: core={core} {} \"{}\"",
        glyph(Glyph::ArrowRight),
        strna(suffix.as_deref())
    );
    names_pci_slot(event, &pcidev, prefix, &suffix.unwrap_or_default())
}

/// The bus-ID, like 0.0.0600, identifies the devices of the channel subsystem of System z.
fn names_ccw(event: &UdevEvent, prefix: &str) -> Result {
    let dev = &event.dev;
    let Ok(cdev) = get_matching_parent(dev, &["ccwgroup", "ccw"], true) else {
        return Ok(());
    };
    log_device_debug!(dev, "Device is CCW.");

    let bus_id = cdev
        .sysname()
        .map_err(|e| log_device_debug_errno!(&cdev, e, "Failed to get sysname"))?;
    if !matches!(bus_id.len(), 8 | 9) {
        refuse!(&cdev, EINVAL, "Invalid bus_id: '{bus_id}'");
    }
    // Leading zeroes are left out, except for the last one of 0.0.0000.
    let stripped = bus_id.trim_start_matches(['.', '0']);
    let bus_id = if stripped.is_empty() { "0" } else { stripped };

    add_name(event, "ID_NET_NAME_PATH", &format!("{prefix}c{bus_id}"));
    log_device_debug!(
        dev,
        "CCW identifier: ccw_busid={bus_id} {} \"c{bus_id}\"",
        glyph(Glyph::ArrowRight)
    );
    Ok(())
}

/// Looks up the vendor.
fn ieee_oui(event: &mut UdevEvent, hw_addr: &HwAddrData) -> Result {
    let ether = hw_addr.ether().ok_or(Errno::EOPNOTSUPP)?;
    // The prefix of Xerox is misused by many.
    if ether[..3] == [0; 3] {
        return Err(Errno::EINVAL);
    }
    let oui: String = ether.iter().map(|b| format!("{b:02X}")).collect();
    udev_builtin_hwdb_lookup(event, None, &format!("OUI:{oui}"), None).map(drop)
}

fn names_mac(event: &mut UdevEvent, prefix: &str) -> Result {
    let dev = &event.dev.clone();
    let iftype = device_get_sysattr_unsigned_filtered(dev, "type")
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to read 'type' attribute"))?;

    // The persistent part of the address has 8 bytes, which do not fit into a name.
    // TODO: but into an alternative name.
    if iftype == u32::from(libc::ARPHRD_INFINIBAND) {
        refuse!(
            dev,
            EOPNOTSUPP,
            "Not generating MAC name for infiniband device."
        );
    }

    let assign_type = device_get_sysattr_unsigned_filtered(dev, "addr_assign_type")
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to read/parse addr_assign_type"))?;
    if assign_type != NET_ADDR_PERM {
        refuse!(
            dev,
            EINVAL,
            "addr_assign_type={assign_type}, MAC address is not permanent."
        );
    }

    let s = device_get_sysattr_safe_string_filtered(dev, "address")
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to read 'address' attribute"))?;
    let hw_addr = parse_hw_addr(&s)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to parse 'address' attribute"))?;
    let len = hw_addr.bytes().len();
    if len != 6 {
        refuse!(
            dev,
            EOPNOTSUPP,
            "Not generating MAC name for device with MAC address of length {len}."
        );
    }

    let name = format!("x{}", hw_addr_to_string_full(&hw_addr, false));
    add_name(event, "ID_NET_NAME_MAC", &format!("{prefix}{name}"));
    log_device_debug!(
        dev,
        "MAC address identifier: hw_addr={} {} {name}",
        hw_addr_to_string(&hw_addr),
        glyph(Glyph::ArrowRight)
    );
    let _ = ieee_oui(event, &hw_addr);
    Ok(())
}

fn names_netdevsim(event: &UdevEvent, prefix: &str) -> Result {
    let dev = &event.dev;
    if !naming_scheme_has(Naming::NETDEVSIM) {
        return Ok(());
    }
    let netdevsimdev = dev.parent_with_subsystem_devtype("netdevsim", None)?;
    let addr = netdevsimdev
        .sysnum_unsigned()
        .map_err(|e| log_device_debug_errno!(&netdevsimdev, e, "Failed to get device sysnum"))?;
    let phys_port_name = device_get_sysattr_safe_string_filtered(dev, "phys_port_name")
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get 'phys_port_name' attribute"))?;
    if phys_port_name.is_empty() {
        refuse!(dev, EOPNOTSUPP, "The 'phys_port_name' attribute is empty.");
    }

    let name = format!("{prefix}i{addr}n{phys_port_name}");
    let name = add_name(event, "ID_NET_NAME_PATH", &name);
    log_device_debug!(
        dev,
        "Netdevsim identifier: address={addr}, port_name={phys_port_name} {} {}",
        glyph(Glyph::ArrowRight),
        &name[prefix.len()..]
    );
    Ok(())
}

/// The slot is in the name of the virtual interface, /sys/devices/vif-N.
fn names_xen(event: &UdevEvent, prefix: &str) -> Result {
    let dev = &event.dev;
    if !naming_scheme_has(Naming::XEN_VIF) || get_matching_parent(dev, &["xen"], false).is_err() {
        return Ok(());
    }
    let vif = get_first_syspath_component(dev, "/sys/devices/")
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get Xen VIF name"))?;
    let Some(p) = vif.strip_prefix("vif-") else {
        refuse!(dev, EINVAL, "Invalid vif name: '{vif}'.");
    };
    const FLAGS: u32 = SAFE_ATO_REFUSE_PLUS_MINUS
        | SAFE_ATO_REFUSE_LEADING_ZERO
        | SAFE_ATO_REFUSE_LEADING_WHITESPACE;
    let id = safe_atou_full(p, FLAGS | 10)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to parse vif index from '{p}'"))?;

    add_name(event, "ID_NET_NAME_SLOT", &format!("{prefix}X{id}"));
    log_device_debug!(
        dev,
        "Xen identifier: id={id} {} X{id}",
        glyph(Glyph::ArrowRight)
    );
    Ok(())
}

/// `EOPNOTSUPP` for types of interfaces that do not get names.
fn get_ifname_prefix(dev: &Device) -> Result<&'static str> {
    let iftype = device_get_sysattr_unsigned_filtered(dev, "type")?;
    match u16::try_from(iftype) {
        Ok(libc::ARPHRD_ETHER) => Ok(if dev.is_devtype(Some("wlan")) == Ok(true) {
            "wl"
        } else if dev.is_devtype(Some("wwan")) == Ok(true) {
            "ww"
        } else {
            "en"
        }),
        Ok(libc::ARPHRD_INFINIBAND) if naming_scheme_has(Naming::INFINIBAND) => Ok("ib"),
        Ok(libc::ARPHRD_SLIP) => Ok("sl"),
        _ if iftype == ARPHRD_MCTP && naming_scheme_has(Naming::MCTP) => Ok("mc"),
        _ => Err(Errno::EOPNOTSUPP),
    }
}

/// Like VLANs, that are on top of another interface.
fn device_is_stacked(dev: &Device) -> Result<bool> {
    let ifindex = dev.ifindex()?;
    Ok(device_get_sysattr_int_filtered(dev, "iflink")? != ifindex)
}

fn builtin_net_id(event: &mut UdevEvent, _argv: &[String]) -> Result {
    let dev = event.dev.clone();
    let stacked = device_is_stacked(&dev).map_err(|e| {
        log_device_debug_errno!(&dev, e, "Failed to check if the device is stacked")
    })?;
    if stacked {
        return Ok(());
    }
    let prefix = match get_ifname_prefix(&dev) {
        Ok(prefix) => prefix,
        Err(e) => {
            log_device_debug_errno!(
                &dev,
                e,
                "Failed to determine prefix for network interface naming, ignoring"
            );
            return Ok(());
        }
    };

    let _ = udev_builtin_add_property(event, "ID_NET_NAMING_SCHEME", Some(naming_scheme().name));

    // Whatever fails has logged why, and the others are tried nevertheless.
    let _ = names_mac(event, prefix);
    let sources = [
        names_devicetree,
        names_ccw,
        names_vio,
        names_platform,
        names_netdevsim,
        names_xen,
        names_pci,
        names_usb,
        names_bcma,
    ];
    for names in sources {
        let _ = names(event, prefix);
    }
    Ok(())
}

/// Chooses the naming scheme early, so that not every worker logs about it.
fn builtin_net_id_init() {
    naming_scheme();
}

pub const UDEV_BUILTIN_NET_ID: UdevBuiltin = UdevBuiltin {
    name: "net_id",
    cmd: builtin_net_id,
    help: "Network device properties",
    init: Some(builtin_net_id_init),
    exit: None,
    should_reload: None,
    run_once: false,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysnames() {
        assert_eq!(parse_pci_sysname("0000:00:1f.6"), Some((0, 0, 0x1f, 6)));
        assert_eq!(
            parse_pci_sysname("10000:e1:00.0"),
            Some((0x10000, 0xe1, 0, 0))
        );
        assert_eq!(parse_pci_sysname("0000:00:1f"), None);
        assert_eq!(parse_pci_sysname("0000:00.1"), None);
        assert_eq!(parse_pci_sysname("x:00:1f.6"), None);
        assert_eq!(parse_bcma_sysname("bcma0:1"), Some(1));
        assert_eq!(parse_bcma_sysname("bcma0"), None);
        assert_eq!(parse_bcma_sysname("bcma:1"), None);
    }

    #[test]
    fn vf_representors() {
        assert_eq!(parse_vf_representor("pf0vf12"), Some(12));
        assert_eq!(parse_vf_representor("pf0"), None);
        assert_eq!(parse_vf_representor("pf0sf88"), None);
        assert_eq!(parse_vf_representor("p0"), None);
        assert_eq!(parse_vf_representor("pf0vf-1"), None);
    }
}
