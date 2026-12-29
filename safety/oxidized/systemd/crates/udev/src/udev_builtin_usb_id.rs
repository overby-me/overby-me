//! `src/udev/udev-builtin-usb_id.c`

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::read;
use sd_basic::device_nodes::encode_devnode_name;
use sd_basic::{Errno, Result};
use sd_device::{
    Device, log_device_debug, log_device_debug_errno, log_device_debug_errno_field,
    log_device_warning, udev_replace_chars, udev_replace_whitespace,
};

use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_def::UDEV_NAME_SIZE;
use crate::udev_event::UdevEvent;

const USB_CLASS_MASS_STORAGE: u32 = 0x08;

fn set_usb_iftype(if_class_num: u32) -> &'static str {
    match if_class_num {
        0x01 => "audio",
        0x03 => "hid",
        0x06 => "media",
        0x07 => "printer",
        USB_CLASS_MASS_STORAGE => "storage",
        0x09 => "hub",
        0x0e => "video",
        _ => "generic",
    }
}

fn set_usb_mass_storage_ifsubtype(type_num: u8) -> &'static str {
    match type_num {
        0x01 => "rbc",
        0x02 => "atapi",
        0x03 => "tape",
        // UFI
        0x04 => "floppy",
        // Transparent SPC-2 devices
        0x06 => "scsi",
        _ => "generic",
    }
}

fn set_scsi_type(type_num: u32) -> &'static str {
    match type_num {
        0x00 | 0x0e => "disk",
        0x01 => "tape",
        0x04 | 0x07 | 0x0f => "optical",
        0x05 => "cd",
        _ => "generic",
    }
}

const USB_DT_INTERFACE: u8 = 0x04;
/// sizeof(struct usb_interface_descriptor)
const USB_INTERFACE_DESCRIPTOR_SIZE: usize = 9;

/// Class, subclass and protocol of all interfaces that the descriptors have, each preceded by a colon, and with one at
/// the end. If the data is corrupt, returns false and what was found before, without the colon at the end.
fn parse_descriptors(mut buf: &[u8]) -> (String, bool) {
    let mut ifs_str = String::new();
    while buf.len() > USB_INTERFACE_DESCRIPTOR_SIZE && ifs_str.len() + 7 < UDEV_NAME_SIZE - 2 {
        let desc = buf;
        let length = usize::from(desc[0]);
        if length < 3 {
            break;
        }
        let Some(rest) = buf.get(length..) else {
            return (ifs_str, false);
        };
        buf = rest;

        let if_str = format!(":{:02x}{:02x}{:02x}", desc[5], desc[6], desc[7]);
        if desc[1] == USB_DT_INTERFACE && !ifs_str.contains(&if_str) {
            ifs_str += &if_str;
        }
    }
    if !ifs_str.is_empty() {
        ifs_str.push(':');
    }
    (ifs_str, true)
}

/// Empty if the descriptors cannot be read.
fn dev_if_packed_info(dev: &Device) -> String {
    let filename = format!("{}/descriptors", dev.syspath());
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let fd = match open(filename.as_str(), flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => {
            log_device_debug_errno!(dev, e, "Failed to open \"{filename}\"");
            return String::new();
        }
    };

    let mut buf = vec![0; 18 + 65535];
    // The descriptor of the device itself has 18 bytes.
    let Ok(size @ 18..) = read(&fd, &mut buf) else {
        log_device_warning!(dev, "Short read from \"{filename}\"");
        return String::new();
    };
    let (ifs_str, valid) = parse_descriptors(&buf[..size]);
    if !valid {
        log_device_debug!(dev, "Corrupt data read from \"{filename}\"");
    }
    ifs_str
}

/// The bytes of an attribute, which need not be valid UTF-8, up to the end of the line.
fn sysattr(dev: &Device, name: &str) -> Result<Vec<u8>> {
    let mut value = dev.sysattr_value_with_size(name)?;
    value.truncate(value.iter().position(|b| *b == 0).unwrap_or(value.len()));
    while value.last().is_some_and(|b| b"\n\r".contains(b)) {
        value.pop();
    }
    Ok(value)
}

/// Without spaces and special characters.
fn reformat(s: &[u8], len: usize) -> String {
    let mut s = udev_replace_whitespace(s, len);
    udev_replace_chars(&mut s, "");
    String::from_utf8_lossy(&s).into_owned()
}

/// Leaves out what does not fit in 255 characters, but never a part of a character or of an escape sequence.
fn encode(s: &[u8]) -> String {
    let mut encoded = encode_devnode_name(s);
    let mut end = 0;
    while let Some(c) = encoded[end..].chars().next() {
        let next = end
            + if c == '\\' {
                "\\x20".len()
            } else {
                c.len_utf8()
            };
        if next > 255 {
            encoded.truncate(end);
            break;
        }
        end = next;
    }
    encoded
}

/// What tells devices apart, as far as it is known.
#[derive(Default)]
struct UsbId {
    vendor: String,
    vendor_enc: String,
    model: String,
    model_enc: String,
    revision: String,
    serial: String,
    /// Target and LUN
    instance: String,
    type_: &'static str,
}

impl UsbId {
    fn set_vendor(&mut self, s: &[u8]) {
        (self.vendor, self.vendor_enc) = (reformat(s, 63), encode(s));
    }

    fn set_model(&mut self, s: &[u8]) {
        (self.model, self.model_enc) = (reformat(s, 63), encode(s));
    }

    /// Fills in what the SCSI device says, until something is missing.
    fn scsi_info(&mut self, dev: &Device) -> Result {
        let dev_scsi = &dev
            .parent_with_subsystem_devtype("scsi", Some("scsi_device"))
            .inspect_err(|r| {
                log_device_debug_errno_field!(dev, r, "Unable to find parent SCSI device");
            })?;
        let Some([_, _, target, lun]) = scsi_address(&dev_scsi.sysname()?) else {
            log_device_debug!(dev_scsi, "Invalid SCSI device");
            return Err(Errno::EINVAL);
        };

        // Generic SPC-2 device
        let failed = |what| {
            move |e| log_device_debug_errno!(dev_scsi, e, "Failed to get SCSI {what} attribute")
        };
        self.set_vendor(&sysattr(dev_scsi, "vendor").map_err(failed("vendor"))?);
        self.set_model(&sysattr(dev_scsi, "model").map_err(failed("model"))?);
        self.type_ = set_scsi_type(dev_scsi.sysattr_unsigned("type").map_err(failed("type"))?);
        self.revision = reformat(&sysattr(dev_scsi, "rev").map_err(failed("revision"))?, 63);

        // Some broken devices have the same identifiers for all luns.
        self.instance = format!("{target}:{lun}");
        Ok(())
    }

    /// Takes what is not known yet from the USB device.
    fn usb_info(&mut self, dev_usb: &Device, vendor_id: &str, product_id: &str) {
        if self.vendor.is_empty() {
            self.set_vendor(&sysattr(dev_usb, "manufacturer").unwrap_or_else(|_| vendor_id.into()));
        }
        if self.model.is_empty() {
            self.set_model(&sysattr(dev_usb, "product").unwrap_or_else(|_| product_id.into()));
        }
        if self.revision.is_empty()
            && let Ok(rev) = sysattr(dev_usb, "bcdDevice")
        {
            self.revision = reformat(&rev, 63);
        }
        // http://msdn.microsoft.com/en-us/library/windows/hardware/gg487321.aspx
        if let Ok(serial) = sysattr(dev_usb, "serial")
            && serial
                .iter()
                .all(|b| matches!(b, 0x20..=0x7f) && *b != b',')
        {
            self.serial = reformat(&serial, UDEV_NAME_SIZE - 1);
        }
    }

    /// The parts that are known, 255 characters at most.
    fn full_serial(&self) -> String {
        let mut s = format!("{}_{}", self.vendor, self.model);
        if !self.serial.is_empty() {
            s += &format!("_{}", self.serial);
        }
        if !self.instance.is_empty() {
            s += &format!("-{}", self.instance);
        }
        // Vendor and model are short, and everything after them is ASCII.
        s.truncate(255);
        s
    }
}

/// Host, bus, target and LUN from the name of a SCSI device.
pub(crate) fn scsi_address(sysname: &str) -> Option<[u32; 4]> {
    let mut numbers = sysname.splitn(4, ':');
    let mut next = || numbers.next();
    let address = [
        next()?,
        next()?,
        next()?,
        next()?.split(|c: char| !c.is_ascii_digit()).next()?,
    ];
    let [host, bus, target, lun] = address.map(|n| n.parse().ok());
    Some([host?, bus?, target?, lun?])
}

/// A unique USB identification is generated like this:
///
/// 1. Get the USB device type from InterfaceClass and InterfaceSubClass
/// 2. If the device type is 'Mass-Storage/SPC-2' or 'Mass-Storage/RBC', use the SCSI vendor and model as USB-Vendor and
///    USB-model.
/// 3. Otherwise, use the USB manufacturer and product as USB-Vendor and USB-model. Any non-printable characters in those
///    strings will be skipped; a slash '/' will be converted into a full stop '.'.
/// 4. If that fails, too, we will use idVendor and idProduct as USB-Vendor and USB-model.
/// 5. The USB identification is the USB-vendor and USB-model string concatenated with an underscore '_'.
/// 6. If the device supplies a serial number, this number is concatenated with the identification with an underscore
///    '_'.
fn builtin_usb_id(event: &mut UdevEvent, _argv: &[String]) -> Result {
    let dev = &event.dev;
    let mut id = UsbId::default();
    let (mut ifnum, mut driver) = (None, None);

    let (dev_usb, packed_if) = if dev.is_devtype(Some("usb_device")) != Ok(false) {
        (dev.clone(), dev_if_packed_info(dev))
    } else {
        let dev_interface = dev
            .parent_with_subsystem_devtype("usb", Some("usb_interface"))
            .map_err(|e| log_device_debug_errno!(dev, e, "Failed to access usb_interface"))?;
        ifnum = dev_interface.sysattr_safe_string("bInterfaceNumber").ok();
        driver = dev_interface.sysattr_safe_string("driver").ok();

        let if_class_num = dev_interface
            .sysattr_unsigned_full("bInterfaceClass", 16)
            .map_err(|e| {
                log_device_debug_errno!(
                    &dev_interface,
                    e,
                    "Failed to read bInterfaceClass attribute"
                )
            })?;
        let mut protocol = 0;
        if if_class_num != USB_CLASS_MASS_STORAGE {
            id.type_ = set_usb_iftype(if_class_num);
        } else if let Ok(n) = dev_interface.sysattr_unsigned_full("bInterfaceSubClass", 16) {
            protocol = n;
            id.type_ = set_usb_mass_storage_ifsubtype(protocol as u8);
        }
        log_device_debug!(
            &dev_interface,
            "if_class:{if_class_num} protocol:{protocol}"
        );

        let dev_usb = dev_interface
            .parent_with_subsystem_devtype("usb", Some("usb_device"))
            .inspect_err(|e| {
                log_device_debug_errno_field!(
                    &dev_interface,
                    e,
                    "Failed to find parent 'usb' device"
                );
            })?;
        let packed_if = dev_if_packed_info(&dev_usb);

        // Mass storage: SCSI or ATAPI
        if matches!(protocol, 6 | 2) {
            let _ = id.scsi_info(dev);
        }
        (dev_usb, packed_if)
    };

    let usb_attribute = |name| {
        dev_usb
            .sysattr_value(name)
            .map_err(|e| log_device_debug_errno!(&dev_usb, e, "Failed to get {name} attribute"))
    };
    let (vendor_id, product_id) = (usb_attribute("idVendor")?, usb_attribute("idProduct")?);
    id.usb_info(&dev_usb, &vendor_id, &product_id);
    let serial = id.full_serial();

    let add = |key: &str, value: &str| {
        let _ = udev_builtin_add_property(event, key, Some(value));
    };
    let add_known = |key: &str, value: &str| {
        if !value.is_empty() {
            add(key, value);
        }
    };
    let add_all = |prefix: &str| {
        add(&format!("{prefix}MODEL"), &id.model);
        add(&format!("{prefix}MODEL_ENC"), &id.model_enc);
        add(&format!("{prefix}MODEL_ID"), &product_id);
        add(&format!("{prefix}SERIAL"), &serial);
        add_known(&format!("{prefix}SERIAL_SHORT"), &id.serial);
        add(&format!("{prefix}VENDOR"), &id.vendor);
        add(&format!("{prefix}VENDOR_ENC"), &id.vendor_enc);
        add(&format!("{prefix}VENDOR_ID"), &vendor_id);
        add(&format!("{prefix}REVISION"), &id.revision);
        add_known(&format!("{prefix}TYPE"), id.type_);
        add_known(&format!("{prefix}INSTANCE"), &id.instance);
    };

    if dev.property_value("ID_BUS").is_ok() {
        log_device_debug!(
            dev,
            "ID_BUS property is already set, setting only properties prefixed with \"ID_USB_\"."
        );
    } else {
        add("ID_BUS", "usb");
        add_all("ID_");
    }
    add_all("ID_USB_");

    add_known("ID_USB_INTERFACES", &packed_if);
    if let Some(ifnum) = ifnum {
        add("ID_USB_INTERFACE_NUM", &ifnum);
    }
    if let Some(driver) = driver {
        add("ID_USB_DRIVER", &driver);
    }
    Ok(())
}

pub const UDEV_BUILTIN_USB_ID: UdevBuiltin = UdevBuiltin {
    name: "usb_id",
    cmd: builtin_usb_id,
    help: "USB device properties",
    init: None,
    exit: None,
    should_reload: None,
    run_once: true,
};

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: [u8; 18] = [18, 1, 0, 2, 0, 0, 0, 64, 1, 2, 3, 4, 5, 6, 1, 2, 3, 1];
    const CONFIGURATION: [u8; 9] = [9, 2, 0, 0, 2, 1, 0, 0x80, 50];
    const ENDPOINT: [u8; 7] = [7, 5, 0x81, 3, 8, 0, 10];

    fn interface(class: u8, subclass: u8, protocol: u8) -> [u8; 9] {
        [9, 4, 0, 0, 1, class, subclass, protocol, 0]
    }

    #[test]
    fn descriptors() {
        let (hid, storage) = (interface(3, 1, 2), interface(8, 6, 0x50));
        let all = [
            &DEVICE[..],
            &CONFIGURATION,
            &hid,
            &ENDPOINT,
            &storage,
            &ENDPOINT,
            &hid,
            &ENDPOINT,
        ]
        .concat();
        assert_eq!(
            parse_descriptors(&all),
            (":030102:080650:".to_string(), true)
        );
        assert_eq!(parse_descriptors(&DEVICE), (String::new(), true));

        // A descriptor that goes beyond the end, and one of length 0
        let corrupt = [&DEVICE[..], &hid, &[200, 2, 0, 0, 0, 0, 0, 0, 0, 0]].concat();
        assert_eq!(parse_descriptors(&corrupt), (":030102".to_string(), false));
        let end = [&DEVICE[..], &hid, &[0; 20], &storage].concat();
        assert_eq!(parse_descriptors(&end), (":030102:".to_string(), true));

        let many: Vec<u8> = (0..=255).flat_map(|n| interface(0xff, 0, n)).collect();
        assert_eq!(parse_descriptors(&many).0.len(), 72 * 7 + 1);
    }

    #[test]
    fn scsi_addresses() {
        assert_eq!(scsi_address("6:0:12:345"), Some([6, 0, 12, 345]));
        assert_eq!(scsi_address("6:0:1:2x"), Some([6, 0, 1, 2]));
        for bad in ["6:0:1", "6:0:1:", "target6:0:0", ""] {
            assert_eq!(scsi_address(bad), None, "{bad}");
        }
    }

    #[test]
    fn long_model() {
        assert_eq!(encode(b"a b"), "a\\x20b");
        assert_eq!(encode(&[b'a'; 300]), "a".repeat(255));
        assert_eq!(encode(&[b' '; 126]), "\\x20".repeat(63));
        assert_eq!(
            encode("\u{20ac}".repeat(100).as_bytes()),
            "\u{20ac}".repeat(85)
        );
    }

    #[test]
    fn long_serial() {
        let id = UsbId {
            vendor: "v".repeat(63),
            model: "m".repeat(63),
            serial: "s".repeat(300),
            instance: "0:0".to_string(),
            ..Default::default()
        };
        assert_eq!(
            id.full_serial(),
            format!("{}_{}_{}", "v".repeat(63), "m".repeat(63), "s".repeat(127))
        );
    }
}
