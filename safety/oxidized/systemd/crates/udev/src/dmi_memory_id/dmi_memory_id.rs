//! dmi_memory_id: `src/udev/dmi_memory_id/dmi_memory_id.c`, which is based on dmidecode.
//!
//! References are to the "System Management BIOS Reference Specification, Version 3.7.0",
//! <http://www.dmtf.org/standards/smbios>. Please reference every value you add or modify, especially if the
//! information does not come from there.

#[macro_use(print)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::fmt::{Display, Write};
use std::process::ExitCode;

use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::string_util::{string_has_cc, strstrip};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_full_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_short};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

#[path = "../udev_parse_config.rs"]
mod udev_parse_config;

use udev_parse_config::udev_parse_config;

const OUT_OF_SPEC_STR: &str = "<OUT OF SPEC>";

const SYS_ENTRY_FILE: &str = "/sys/firmware/dmi/tables/smbios_entry_point";
const SYS_TABLE_FILE: &str = "/sys/firmware/dmi/tables/DMI";

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["dmi_memory_id"],
    abstract_: "Identify memory devices from DMI/SMBIOS data.",
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    // Accepted, but not documented.
    option_short("V", "", ""),
    option(
        "F",
        "from-dump",
        "FILE",
        "Read DMI information from a binary file",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// One structure of the table, followed by its strings.
struct DmiHeader<'a> {
    length: usize,
    data: &'a [u8],
}

/// Everything is little endian, as of version 2.8.0.
fn number(data: &[u8], offset: usize, size: usize) -> u64 {
    data[offset..offset + size]
        .iter()
        .rev()
        .fold(0, |n, b| n << 8 | u64::from(*b))
}

impl DmiHeader<'_> {
    fn byte(&self, offset: usize) -> u8 {
        self.data[offset]
    }

    fn word(&self, offset: usize) -> u16 {
        number(self.data, offset, 2) as u16
    }

    fn dword(&self, offset: usize) -> u32 {
        number(self.data, offset, 4) as u32
    }

    fn qword(&self, offset: usize) -> u64 {
        number(self.data, offset, 8)
    }

    fn string(&self, s: u8) -> &[u8] {
        if s == 0 {
            return b"Not Specified";
        }
        self.data[self.length..]
            .split(|b| *b == 0)
            .take_while(|string| !string.is_empty())
            .nth(usize::from(s) - 1)
            .unwrap_or(b"<BAD INDEX>")
    }
}

/// The checksum covers `len` bytes.
fn verify_checksum(buf: &[u8], len: usize) -> bool {
    buf.get(..len)
        .is_some_and(|b| b.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)) == 0)
}

fn verify_checksum_offset(buf: &[u8], length_offset: usize, min_length: usize) -> bool {
    let len = usize::from(buf[length_offset]);
    len >= min_length && verify_checksum(buf, len)
}

/// Looks up what a code means. 0 is never valid, and neither are the names left empty.
fn lookup(table: &[&'static str], code: u8) -> &'static str {
    code.checked_sub(1)
        .and_then(|i| table.get(usize::from(i)))
        .filter(|s| !s.is_empty())
        .unwrap_or(&OUT_OF_SPEC_STR)
}

/// The names of all bits that are set. Bit 0 is reserved.
fn lookup_bits(table: &[&'static str], code: u16) -> String {
    let names: Vec<_> = table
        .iter()
        .enumerate()
        .filter(|(i, _)| code >> (i + 1) & 1 == 1)
        .map(|(_, s)| *s)
        .collect();
    names.join(" ")
}

/// `%.1g` of a value given in thousandths, that is, with a single significant digit.
fn format_one_digit(code: u16) -> String {
    let s = format!("{:.0e}", f64::from(code) / 1000.0);
    match s.split_once('e') {
        Some((digit, "0")) => digit.to_string(),
        Some((digit, "-1")) => format!("0.{digit}"),
        Some((digit, exponent)) => format!("{digit}e+{exponent:0>2}"),
        None => s,
    }
}

/// The properties found so far.
#[derive(Default)]
struct Properties {
    out: String,
    next_slot_num: u32,
}

impl Properties {
    fn add(&mut self, key: impl Display, value: impl Display) {
        let _ = writeln!(self.out, "MEMORY_{key}={value}");
    }

    /// 7.17 Physical Memory Array (Type 16)
    fn memory_array(&mut self, h: &DmiHeader) {
        log_debug!("Physical Memory Array");
        // 7.17.2, Use == "System Memory"
        if h.length < 0x0F || h.byte(0x05) != 0x03 {
            return;
        }
        log_debug!("Use: System Memory");

        // 7.17.1
        let location = match h.byte(0x04) {
            0xA0 => "PC-98/C20 Add-on Card",
            0xA1 => "PC-98/C24 Add-on Card",
            0xA2 => "PC-98/E Add-on Card",
            0xA3 => "PC-98/Local Bus Add-on Card",
            0xA4 => "CXL Add-on Card",
            code => lookup(
                &[
                    "Other",
                    "Unknown",
                    "System Board Or Motherboard",
                    "ISA Add-on Card",
                    "EISA Add-on Card",
                    "PCI Add-on Card",
                    "MCA Add-on Card",
                    "PCMCIA Add-on Card",
                    "Proprietary Add-on Card",
                    "NuBus",
                ],
                code,
            ),
        };
        self.add("ARRAY_LOCATION", location);

        // 7.17.3
        let types = [
            "Other",
            "Unknown",
            "None",
            "Parity",
            "Single-bit ECC",
            "Multi-bit ECC",
            "CRC",
        ];
        match lookup(&types, h.byte(0x06)) {
            "None" => {}
            t => self.add("ARRAY_EC_TYPE", t),
        }

        match h.dword(0x07) {
            0x80000000 if h.length < 0x17 => {}
            0x80000000 => self.add("ARRAY_MAX_CAPACITY", h.qword(0x0F)),
            kilobytes => self.add("ARRAY_MAX_CAPACITY", u64::from(kilobytes) << 10),
        }
    }

    /// 7.18 Memory Device (Type 17)
    #[expect(
        clippy::too_many_lines,
        reason = "the list of properties, one function in C"
    )]
    fn memory_device(&mut self, h: &DmiHeader) {
        let slot_num = self.next_slot_num;
        self.next_slot_num += 1;
        log_debug!("Memory Device: {slot_num}");

        let mut add = |key: &str, value: &dyn Display| {
            self.add(format_args!("DEVICE_{slot_num}_{key}"), value)
        };
        let string = |s: u8| {
            let s = std::str::from_utf8(h.string(s)).ok().map(strstrip);
            s.filter(|s| !s.is_empty() && !string_has_cc(s, ""))
                .unwrap_or_default()
        };

        if h.length < 0x15 {
            return;
        }
        // If no memory module is present, the width may be 0.
        for (key, width) in [("TOTAL_WIDTH", h.word(0x08)), ("DATA_WIDTH", h.word(0x0A))] {
            if !matches!(width, 0 | 0xFFFF) {
                add(key, &width);
            }
        }
        match h.word(0x0C) {
            0x7FFF if h.length >= 0x20 => add("SIZE", &(u64::from(h.dword(0x1C)) << 20)),
            0 => add("PRESENT", &0),
            0xFFFF => {}
            // The unit is kilobytes.
            size if size & 0x8000 != 0 => add("SIZE", &(u64::from(size & 0x7FFF) << 10)),
            size => add("SIZE", &(u64::from(size) << 20)),
        }
        // 7.18.1
        let form_factors = [
            "Other",
            "Unknown",
            "SIMM",
            "SIP",
            "Chip",
            "DIP",
            "ZIP",
            "Proprietary Card",
            "DIMM",
            "TSOP",
            "Row Of Chips",
            "RIMM",
            "SODIMM",
            "SRIMM",
            "FB-DIMM",
            "Die",
        ];
        add("FORM_FACTOR", &lookup(&form_factors, h.byte(0x0E)));
        match h.byte(0x0F) {
            0 => {}
            0xFF => add("SET", &"Unknown"),
            set => add("SET", &set),
        }
        for (key, s) in [
            ("LOCATOR", string(h.byte(0x10))),
            ("BANK_LOCATOR", string(h.byte(0x11))),
        ] {
            if !s.is_empty() {
                add(key, &s);
            }
        }
        // 7.18.2
        let types = [
            "Other",
            "Unknown",
            "DRAM",
            "EDRAM",
            "VRAM",
            "SRAM",
            "RAM",
            "ROM",
            "Flash",
            "EEPROM",
            "FEPROM",
            "EPROM",
            "CDRAM",
            "3DRAM",
            "SDRAM",
            "SGRAM",
            "RDRAM",
            "DDR",
            "DDR2",
            "DDR2 FB-DIMM",
            "Reserved",
            "Reserved",
            "Reserved",
            "DDR3",
            "FBD2",
            "DDR4",
            "LPDDR",
            "LPDDR2",
            "LPDDR3",
            "LPDDR4",
            "Logical non-volatile device",
            "HBM",
            "HBM2",
            "DDR5",
            "LPDDR5",
            "HBM3",
        ];
        add("TYPE", &lookup(&types, h.byte(0x12)));
        // 7.18.3
        let details = [
            "Other",
            "Unknown",
            "Fast-paged",
            "Static Column",
            "Pseudo-static",
            "RAMBUS",
            "Synchronous",
            "CMOS",
            "EDO",
            "Window DRAM",
            "Cache DRAM",
            "Non-Volatile",
            "Registered (Buffered)",
            "Unbuffered (Unregistered)",
            "LRDIMM",
        ];
        match lookup_bits(&details, h.word(0x13)) {
            detail if detail.is_empty() => add("TYPE_DETAIL", &"None"),
            detail => add("TYPE_DETAIL", &detail),
        }

        if h.length < 0x17 {
            return;
        }
        if h.word(0x15) != 0 {
            add("SPEED_MTS", &h.word(0x15));
        }

        if h.length < 0x1B {
            return;
        }
        for (key, s) in [
            ("MANUFACTURER", string(h.byte(0x17))),
            ("SERIAL_NUMBER", string(h.byte(0x18))),
            ("ASSET_TAG", string(h.byte(0x19))),
            ("PART_NUMBER", string(h.byte(0x1A))),
        ] {
            if !s.is_empty() {
                add(key, &s);
            }
        }

        if h.length < 0x1C {
            return;
        }
        if h.byte(0x1B) & 0x0F != 0 {
            add("RANK", &(h.byte(0x1B) & 0x0F));
        }

        if h.length < 0x22 {
            return;
        }
        if h.word(0x20) != 0 {
            add("CONFIGURED_SPEED_MTS", &h.word(0x20));
        }

        if h.length < 0x28 {
            return;
        }
        for (key, millivolts) in [
            ("MINIMUM_VOLTAGE", h.word(0x22)),
            ("MAXIMUM_VOLTAGE", h.word(0x24)),
            ("CONFIGURED_VOLTAGE", h.word(0x26)),
        ] {
            match millivolts {
                0 => {}
                v if v % 100 != 0 => add(key, &(f64::from(v) / 1000.0)),
                v => add(key, &format_one_digit(v)),
            }
        }

        if h.length < 0x34 {
            return;
        }
        // 7.18.6
        let technologies = [
            "Other",
            "Unknown",
            "DRAM",
            "NVDIMM-N",
            "NVDIMM-F",
            "NVDIMM-P",
            "Intel Optane persistent memory",
        ];
        add("MEMORY_TECHNOLOGY", &lookup(&technologies, h.byte(0x28)));
        // 7.18.7
        let modes = [
            "Other",
            "Unknown",
            "Volatile memory",
            "Byte-accessible persistent memory",
            "Block-accessible persistent memory",
        ];
        if h.word(0x29) & 0xFFFE != 0 {
            add(
                "MEMORY_OPERATING_MODE_CAPABILITY",
                &lookup_bits(&modes, h.word(0x29)),
            );
        }
        let firmware_version = string(h.byte(0x2B));
        if !firmware_version.is_empty() {
            add("FIRMWARE_VERSION", &firmware_version);
        }
        for (manufacturer_key, manufacturer, product_key, product) in [
            (
                "MODULE_MANUFACTURER_ID",
                h.word(0x2C),
                "MODULE_PRODUCT_ID",
                h.word(0x2E),
            ),
            (
                "MEMORY_SUBSYSTEM_CONTROLLER_MANUFACTURER_ID",
                h.word(0x30),
                "MEMORY_SUBSYSTEM_CONTROLLER_PRODUCT_ID",
                h.word(0x32),
            ),
        ] {
            // 7.18.8, 7.18.10: the low byte is the number of continuation codes, with odd parity.
            if manufacturer != 0 {
                let (bank, id) = ((manufacturer & 0x7F) + 1, manufacturer >> 8);
                add(
                    manufacturer_key,
                    &format_args!("Bank {bank}, Hex 0x{id:02X}"),
                );
            }
            // 7.18.9, 7.18.11
            if product != 0 {
                add(product_key, &format_args!("0x{product:04X}"));
            }
        }

        // 7.18.12, 7.18.13
        for (key, offset) in [
            ("NON_VOLATILE_SIZE", 0x34),
            ("VOLATILE_SIZE", 0x3C),
            ("CACHE_SIZE", 0x44),
            ("LOGICAL_SIZE", 0x4C),
        ] {
            if h.length < offset + 8 {
                return;
            }
            let size = h.qword(offset);
            if !matches!(size, 0 | u64::MAX) {
                add(key, &size);
            }
        }
    }
}

/// `num` is the number of structures, 0 if not known.
fn dmi_table_decode(buf: &[u8], num: u16) -> String {
    let mut properties = Properties::default();
    let mut data = buf;
    let mut i = 0u16;
    // 4 is the length of the header of a structure.
    while (i < num || num == 0) && data.len() >= 4 {
        let (type_, length) = (data[0], usize::from(data[1]));
        // A short entry is invalid, and there is no way to find the one after it. 127 is the end of the table.
        if length < 4 || type_ == 127 {
            break;
        }

        // The strings after the structure end with an empty one. The table may end before.
        let strings = data.get(length..).unwrap_or_default();
        let Some(end) = strings.windows(2).position(|w| w == [0, 0]) else {
            break;
        };
        let (structure, rest) = data.split_at(length + end + 2);

        let h = DmiHeader {
            length,
            data: structure,
        };
        match type_ {
            16 => properties.memory_array(&h),
            17 => properties.memory_device(&h),
            _ => {}
        }
        data = rest;
        i = i.wrapping_add(1);
    }

    if properties.next_slot_num > 0 {
        properties.add("ARRAY_NUM_DEVICES", properties.next_slot_num);
    }
    properties.out
}

fn dmi_table(base: u64, len: u32, num: u16, devmem: &str, no_file_offset: bool) -> Result {
    // The file may be shorter than announced. For version 3 this is expected, as only the maximum size is known, and
    // for all of them the kernel truncates the table if it cannot parse it.
    let offset = if no_file_offset { 0 } else { base };
    let buf = read_full_file_full(
        AT_FDCWD,
        devmem,
        Some(offset),
        Some(len as usize),
        ReadFullFileFlags::empty(),
        None,
    )
    .map_err(|e| log_error_errno!(e, "Failed to read table"))?;
    print!("{}", dmi_table_decode(&buf, num));
    Ok(())
}

/// For the entry points of version 3.
fn smbios3_decode(buf: &[u8], devmem: &str, no_file_offset: bool) -> Result {
    if !verify_checksum_offset(buf, 0x06, 0x18) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Entry point length out of range or checksum is invalid ({} bytes, buffer size is {}).",
            buf[0x06],
            buf.len()
        ));
    }
    dmi_table(
        number(buf, 0x10, 8),
        number(buf, 0x0C, 4) as u32,
        0,
        devmem,
        no_file_offset,
    )
}

fn smbios_decode(buf: &[u8], devmem: &str, no_file_offset: bool) -> Result {
    if !verify_checksum_offset(buf, 0x05, 0x1F)
        || !buf[0x10..].starts_with(b"_DMI_")
        || !verify_checksum(&buf[0x10..], 0x0F)
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Failed to verify checksum."
        ));
    }
    decode_v2(&buf[0x10..], devmem, no_file_offset)
}

fn legacy_decode(buf: &[u8], devmem: &str, no_file_offset: bool) -> Result {
    if !verify_checksum(buf, 0x0F) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Failed to verify checksum."
        ));
    }
    decode_v2(buf, devmem, no_file_offset)
}

/// The legacy entry point is also part of the one of version 2.
fn decode_v2(buf: &[u8], devmem: &str, no_file_offset: bool) -> Result {
    let (base, len, num) = (
        number(buf, 0x08, 4),
        number(buf, 0x06, 2),
        number(buf, 0x0C, 2),
    );
    dmi_table(base, len as u32, num as u16, devmem, no_file_offset)
}

#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let _ = udev_parse_config();
    log_setup();

    let mut source_file = None;
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None),
            "version" | "V" => {
                sd_shared::build::version();
                return Ok(0);
            }
            "from-dump" => source_file = Some(opts.arg().to_string()),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF),
            _ => unreachable!(),
        }
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program takes no arguments."
        ));
    }

    let entry_file = source_file.as_deref().unwrap_or(SYS_ENTRY_FILE);
    let buf = read_full_file_full(
        AT_FDCWD,
        entry_file,
        Some(0),
        Some(0x20),
        ReadFullFileFlags::empty(),
        None,
    )
    .map_err(|e| {
        let level = if source_file.is_none() && e == Errno::ENOENT {
            LOG_DEBUG
        } else {
            LOG_ERR
        };
        log_full_errno!(level, e, "Reading \"{entry_file}\" failed")
    })?;

    // The kernel has the table in a file of its own, a dump has it at the offset.
    let no_file_offset = source_file.is_none();
    let table_file = source_file.as_deref().unwrap_or(SYS_TABLE_FILE);
    if buf.len() >= 24 && buf.starts_with(b"_SM3_") {
        smbios3_decode(&buf, table_file, no_file_offset)?;
    } else if buf.len() >= 31 && buf.starts_with(b"_SM_") {
        smbios_decode(&buf, table_file, no_file_offset)?;
    } else if buf.len() >= 15 && buf.starts_with(b"_DMI_") {
        legacy_decode(&buf, table_file, no_file_offset)?;
    } else {
        return Err(Errno::EINVAL);
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_significant_digit() {
        for (code, expected) in [
            (100, "0.1"),
            (900, "0.9"),
            (1000, "1"),
            (1100, "1"),
            (1200, "1"),
            (1500, "2"),
            (2500, "2"),
            (3500, "4"),
            (9500, "1e+01"),
            (12000, "1e+01"),
            (65500, "7e+01"),
        ] {
            assert_eq!(format_one_digit(code), expected, "{code}");
        }
    }

    #[test]
    fn table() {
        let mut device = vec![
            17, 0x15, 0, 0, 0, 0, 0, 0, 72, 0, 64, 0, 0x00, 0x20, 9, 0, 1, 3, 0x1a, 0x82, 0x20,
        ];
        device.extend(b"DIMM 0\0 BANK\0\0");
        let end = [127, 4, 1, 0, 0, 0];
        let expected = "MEMORY_DEVICE_0_TOTAL_WIDTH=72\n\
             MEMORY_DEVICE_0_DATA_WIDTH=64\n\
             MEMORY_DEVICE_0_SIZE=8589934592\n\
             MEMORY_DEVICE_0_FORM_FACTOR=DIMM\n\
             MEMORY_DEVICE_0_LOCATOR=DIMM 0\n\
             MEMORY_DEVICE_0_BANK_LOCATOR=<BAD INDEX>\n\
             MEMORY_DEVICE_0_TYPE=DDR4\n\
             MEMORY_DEVICE_0_TYPE_DETAIL=Other Synchronous Registered (Buffered)\n\
             MEMORY_ARRAY_NUM_DEVICES=1\n";
        assert_eq!(dmi_table_decode(&[&device, &end[..]].concat(), 0), expected);
        assert_eq!(dmi_table_decode(&device, 1), expected);
        // The rest is not part of the table.
        assert_eq!(
            dmi_table_decode(&[&device[..], &device[..20]].concat(), 0),
            expected
        );
        assert_eq!(dmi_table_decode(&device[..device.len() - 1], 1), "");
        assert_eq!(dmi_table_decode(&[17, 3, 0, 0, 0, 0], 0), "");
    }
}
