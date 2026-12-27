//! ata_id: `src/udev/ata_id/ata_id.c`

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::fmt::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::process::ExitCode;

use nix::fcntl::OFlag;
use sd_basic::device_nodes::encode_devnode_name;
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_device::{udev_replace_chars, udev_replace_whitespace};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_shared::{log_error_synthetic, log_full_synthetic};
use sd_varlink::json::FormatFlags;

#[path = "../device_node.rs"]
mod device_node;
#[path = "../sg_io_hdr.rs"]
mod sg_io_hdr;
#[path = "../sg_io_v4.rs"]
mod sg_io_v4;
#[path = "../udev_parse_config.rs"]
mod udev_parse_config;

use device_node::open_device_node;
use sg_io_hdr::SgIoHdr;
use sg_io_v4::SgIoV4;
use udev_parse_config::udev_parse_config;

const COMMAND_TIMEOUT_MSEC: u32 = 30 * 1000;
const HDIO_GET_IDENTITY: libc::Ioctl = 0x030d;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["ata_id"],
    abstract_: "Identify ATA storage devices.",
    argspec: &["DEVICE"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("x", "export", "", "Print values as environment keys"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// The data of IDENTIFY DEVICE, 256 words in the byte order of the CPU, except that strings are readable.
type Identify = [u8; 512];

fn word(identify: &Identify, offset: usize) -> u16 {
    u16::from_ne_bytes([identify[offset * 2], identify[offset * 2 + 1]])
}

/// Offset and length in bytes. The offset is that of `struct hd_driveid`, too.
const SERIAL: (usize, usize) = (10 * 2, 20);
const FW_REV: (usize, usize) = (23 * 2, 8);
const MODEL: (usize, usize) = (27 * 2, 40);

/// Not every driver has version 4 of the interface.
enum Reply {
    V4(SgIoV4),
    V3(SgIoHdr),
}

fn sg_io(fd: BorrowedFd, cdb: &[u8], buf: &mut [u8], sense: &mut [u8; 32]) -> Result<Reply> {
    match SgIoV4::send(fd, cdb, buf, sense, COMMAND_TIMEOUT_MSEC) {
        Ok(io) => return Ok(Reply::V4(io)),
        Err(Errno::EINVAL) => {}
        Err(e) => return Err(log_debug_errno!(e, "ioctl v4 failed")),
    }
    SgIoHdr::send(fd, cdb, buf, sense, COMMAND_TIMEOUT_MSEC, 0)
        .map(Reply::V3)
        .map_err(|e| log_debug_errno!(e, "ioctl v3 failed"))
}

fn disk_scsi_inquiry_command(fd: BorrowedFd, buf: &mut [u8; 36]) -> Result {
    // INQUIRY, see SPC-4 section 6.4
    let cdb = [0x12, 0, 0, 0, buf.len() as u8, 0];
    match sg_io(fd, &cdb, buf, &mut [0; 32])? {
        Reply::V4(io) if (io.device_status, io.transport_status, io.driver_status) != (0, 0, 0) => {
            Err(log_full_synthetic!(
                LOG_DEBUG,
                Errno::EIO,
                "ioctl v4 failed."
            ))
        }
        Reply::V3(io) if (io.status, io.host_status, io.driver_status) != (0, 0, 0) => Err(
            log_full_synthetic!(LOG_DEBUG, Errno::EIO, "ioctl v3 failed."),
        ),
        _ => Ok(()),
    }
}

/// Whether the sense data has the descriptor with the registers of the device, which is what we asked for.
fn has_ata_status_return(sense: &[u8; 32]) -> bool {
    sense[0] & 0x7f == 0x72 && sense[8..10] == [0x9, 0xc]
}

fn disk_identify_command(fd: BorrowedFd, buf: &mut Identify) -> Result {
    // ATA Pass-Through 12 byte command, see T10 04-262r8. PIO Data-in, OFF_LINE=0, CK_COND=1, T_DIR=1, BYT_BLOK=1,
    // T_LENGTH=2, one sector, ATA IDENTIFY DEVICE.
    let cdb = [0xa1, 4 << 1, 0x2e, 0, 1, 0, 0, 0, 0, 0xEC, 0, 0];
    let mut sense = [0; 32];
    let reply = sg_io(fd, &cdb, buf, &mut sense)?;
    // Some disks have the information in the fixed format instead.
    let is_fixed = sense[0] & 0x7f == 0x70 && sense[12..14] == [0, 0x1d];
    if matches!(reply, Reply::V4(_)) && !has_ata_status_return(&sense) && !is_fixed {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EIO,
            "ioctl v4 failed."
        ));
    }
    Ok(())
}

fn disk_identify_packet_device_command(fd: BorrowedFd, buf: &mut Identify) -> Result {
    // The same as 16 byte command, ATA IDENTIFY PACKET DEVICE.
    let cdb = [0x85, 4 << 1, 0x2e, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0xA1, 0];
    let mut sense = [0; 32];
    let reply = sg_io(fd, &cdb, buf, &mut sense)?;
    if matches!(reply, Reply::V4(_)) && !has_ata_status_return(&sense) {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EIO,
            "ioctl v4 failed."
        ));
    }
    Ok(())
}

/// Returns the peripheral device type. The data is as the disk sent it, even after an error.
fn disk_identify(fd: BorrowedFd, identify: &mut Identify) -> Result<u8> {
    // MMC's BLANK command has the same code as ATA PASS_THROUGH (12), which could blank a medium by accident. Hence
    // ask for the type of the device first. This also ensures that it understands SCSI commands, or that libata
    // emulates them. See http://bugs.debian.org/cgi-bin/bugreport.cgi?bug=556635
    let mut inquiry_buf = [0; 36];
    disk_scsi_inquiry_command(fd, &mut inquiry_buf)?;

    // SPC-4, section 6.4.2: Standard INQUIRY data
    let peripheral_device_type = inquiry_buf[0] & 0x1f;
    match peripheral_device_type {
        0x05 => disk_identify_packet_device_command(fd, identify)?,
        0x00 | 0x14 => disk_identify_command(fd, identify)?,
        _ => {
            return Err(log_full_synthetic!(
                LOG_DEBUG,
                Errno::EIO,
                "Unsupported device type."
            ));
        }
    }

    if identify.iter().all(|b| *b == 0) {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EIO,
            "IDENTIFY data is all zeroes."
        ));
    }
    Ok(peripheral_device_type)
}

fn disk_identify_fixup(identify: &mut Identify) {
    let is_string = |i: usize| {
        [SERIAL, FW_REV, MODEL]
            .iter()
            .any(|(off, len)| (*off..off + len).contains(&i))
    };
    for (i, b) in identify.as_chunks_mut().0.iter_mut().enumerate() {
        *b = if is_string(i * 2) {
            [b[1], b[0]]
        } else {
            u16::from_le_bytes(*b).to_ne_bytes()
        };
    }
}

/// What the kernel found out itself. Strings are readable already.
fn get_identity(fd: BorrowedFd, device: &str) -> Result<Identify> {
    let mut id = [0; 512];
    // SAFETY: `struct hd_driveid` has this size.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), HDIO_GET_IDENTITY, id.as_mut_ptr()) })
        .map_err(|e| log_debug_errno!(e, "{device}: HDIO_GET_IDENTITY failed"))?;
    Ok(id)
}

fn string(id: &Identify, (off, len): (usize, usize)) -> String {
    let mut s = udev_replace_whitespace(&id[off..], len);
    udev_replace_chars(&mut s, "");
    String::from_utf8_lossy(&s).into_owned()
}

fn model_and_serial(id: &Identify) -> String {
    let (model, serial) = (string(id, MODEL), string(id, SERIAL));
    if serial.is_empty() {
        model
    } else {
        format!("{model}_{serial}")
    }
}

/// `id` is the same as `identify`, or comes from the kernel if the disk did not tell, and `identify` is incomplete.
fn properties(id: &Identify, identify: &Identify, peripheral_device_type: Option<u8>) -> String {
    let mut out = String::new();
    let mut add = |key: &str, value: &dyn std::fmt::Display| {
        let _ = writeln!(out, "ID_{key}={value}");
    };

    // The disk speaks the ATA protocol.
    add("ATA", &1);
    let config = word(id, 0) >> 8;
    add(
        "TYPE",
        &match config & 0x1f {
            _ if config & 0x80 == 0 => "disk",
            0 | 5 => "cd",
            1 => "tape",
            7 => "optical",
            _ => "generic",
        },
    );
    add("BUS", &"ata");
    let model = &id[MODEL.0..MODEL.0 + MODEL.1];
    let model = model.split(|b| *b == 0).next().unwrap_or_default();
    add("MODEL", &string(id, MODEL));
    add("MODEL_ENC", &encode_devnode_name(model));
    add("REVISION", &string(id, FW_REV));
    add("SERIAL", &model_and_serial(id));
    let serial = string(id, SERIAL);
    if !serial.is_empty() {
        add("SERIAL_SHORT", &serial);
    }

    let (command_set_1, cfs_enable_1) = (word(id, 82), word(id, 85));
    let (command_set_2, cfs_enable_2) = (word(id, 83), word(id, 86));
    let dlf = word(id, 128);
    let bit = |word: u16, n: u32| word >> n & 1;

    for (n, name) in [
        (5, "WRITE_CACHE"),
        (6, "READ_LOOKAHEAD"),
        (10, "FEATURE_SET_HPA"),
        (3, "FEATURE_SET_PM"),
        (1, "FEATURE_SET_SECURITY"),
        (0, "FEATURE_SET_SMART"),
    ] {
        if bit(command_set_1, n) == 0 {
            continue;
        }
        let enabled = bit(cfs_enable_1, n);
        add(&format!("ATA_{name}"), &1);
        add(&format!("ATA_{name}_ENABLED"), &enabled);
        if name != "FEATURE_SET_SECURITY" {
            continue;
        }

        let mut security = |key: &str, value: &dyn std::fmt::Display| {
            add(&format!("ATA_FEATURE_SET_SECURITY_{key}"), value);
        };
        security("ERASE_UNIT_MIN", &(u32::from(word(id, 89)) * 2));
        if enabled == 1 {
            security("LEVEL", &if bit(dlf, 8) == 1 { "maximum" } else { "high" });
        }
        if bit(dlf, 5) == 1 {
            security("ENHANCED_ERASE_UNIT_MIN", &(u32::from(word(id, 90)) * 2));
        }
        for (n, key) in [(4, "EXPIRE"), (3, "FROZEN"), (2, "LOCKED")] {
            if bit(dlf, n) == 1 {
                security(key, &1);
            }
        }
    }

    for (n, name) in [(9, "AAM"), (5, "PUIS"), (3, "APM")] {
        if bit(command_set_2, n) == 0 {
            continue;
        }
        let enabled = bit(cfs_enable_2, n);
        add(&format!("ATA_FEATURE_SET_{name}"), &1);
        add(&format!("ATA_FEATURE_SET_{name}_ENABLED"), &enabled);
        if name == "AAM" {
            let acoustic = word(id, 94);
            add(
                "ATA_FEATURE_SET_AAM_VENDOR_RECOMMENDED_VALUE",
                &(acoustic >> 8),
            );
            add("ATA_FEATURE_SET_AAM_CURRENT_VALUE", &(acoustic & 0xff));
        }
        if name == "APM" && enabled == 1 {
            add("ATA_FEATURE_SET_APM_CURRENT_VALUE", &(word(id, 91) & 0xff));
        }
    }
    if bit(command_set_2, 0) == 1 {
        add("ATA_DOWNLOAD_MICROCODE", &1);
    }

    // Word 76 has the capabilities of a SATA device. With 0x0000 or 0xffff the device does not claim to be one.
    let sata = word(identify, 76);
    if !matches!(sata, 0x0000 | 0xffff) {
        add("ATA_SATA", &1);
        // Signaling rates of 3.0 Gb/s and of 1.5 Gb/s, see SATA 2.6.
        for (n, key) in [
            (2, "ATA_SATA_SIGNAL_RATE_GEN2"),
            (1, "ATA_SATA_SIGNAL_RATE_GEN1"),
        ] {
            if bit(sata, n) == 1 {
                add(key, &1);
            }
        }
    }

    // Word 217 is the nominal media rotation rate, where 1 means that nothing rotates.
    match word(identify, 217) {
        0x0001 => add("ATA_ROTATION_RATE_RPM", &0),
        rpm @ 0x0401..=0xfffe => add("ATA_ROTATION_RATE_RPM", &rpm),
        _ => {}
    }

    // Words 108-111 contain a mandatory World Wide Name in the NAA IEEE Registered identifier format, where the first
    // digit is 5. All other values are reserved.
    if word(identify, 108) & 0xf000 == 0x5000 {
        let wwwn = (108..112).fold(0u64, |n, i| n << 16 | u64::from(word(identify, i)));
        add("WWN", &format_args!("{wwwn:#x}"));
        add("WWN_WITH_EXTENSION", &format_args!("{wwwn:#x}"));
    }

    // From Linux's include/linux/ata.h
    if matches!(word(identify, 0), 0x848a | 0x844a) || word(identify, 83) & 0xc004 == 0x4004 {
        add("ATA_CFA", &1);
    }

    if let Some(t) = peripheral_device_type {
        add("ATA_PERIPHERAL_DEVICE_TYPE", &t);
    }
    out
}

#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let _ = udev_parse_config();
    log_setup();

    let mut export = false;
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None),
            "version" => {
                sd_shared::build::version();
                return Ok(0);
            }
            "export" => export = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF),
            _ => unreachable!(),
        }
    }
    let args = opts.args();
    let [device] = &args[..] else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Need exactly one DEVICE argument."
        ));
    };

    let Some(fd) = open_device_node(device, OFlag::O_NONBLOCK)? else {
        return Ok(0);
    };
    let mut identify = [0; 512];
    let peripheral_device_type = disk_identify(fd.as_fd(), &mut identify).ok();
    let id = if peripheral_device_type.is_some() {
        disk_identify_fixup(&mut identify);
        identify
    } else {
        get_identity(fd.as_fd(), device)?
    };

    if export {
        print!("{}", properties(&id, &identify, peripheral_device_type));
    } else {
        println!("{}", model_and_serial(&id));
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk as it answers: strings swapped, everything else little endian.
    fn disk() -> Identify {
        let mut identify = [0; 512];
        for ((off, len), s) in [
            (SERIAL, "      S1 23/4"),
            (FW_REV, "2.0"),
            (MODEL, "Example  Disk\\1 (µ)"),
        ] {
            let s = [s.as_bytes(), &[b' '; 40]].concat();
            for i in (0..len).step_by(2) {
                (identify[off + i], identify[off + i + 1]) = (s[i + 1], s[i]);
            }
        }
        for (n, w) in [
            (0, 0x0040u16),
            (76, 0x0006),
            (82, 0x0463),
            (83, 0x4229),
            (85, 0x0022),
            (86, 0x0208),
            (89, 60),
            (90, 40000),
            (91, 0x80fe),
            (94, 0xd0fe),
            (108, 0x5002),
            (109, 0x538e),
            (110, 0x0001),
            (111, 0x0bcd),
            (128, 0x0129),
            (217, 7200),
        ] {
            identify[n * 2..n * 2 + 2].copy_from_slice(&w.to_le_bytes());
        }
        identify
    }

    #[test]
    fn exported_properties() {
        let mut identify = disk();
        disk_identify_fixup(&mut identify);
        assert_eq!(model_and_serial(&identify), "Example_Disk_1__µ__S1_23_4");
        assert_eq!(
            properties(&identify, &identify, Some(0)),
            "ID_ATA=1\n\
             ID_TYPE=disk\n\
             ID_BUS=ata\n\
             ID_MODEL=Example_Disk_1__µ_\n\
             ID_MODEL_ENC=Example\\x20\\x20Disk\\x5c1\\x20\\x28µ\\x29\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\\x20\n\
             ID_REVISION=2.0\n\
             ID_SERIAL=Example_Disk_1__µ__S1_23_4\n\
             ID_SERIAL_SHORT=S1_23_4\n\
             ID_ATA_WRITE_CACHE=1\n\
             ID_ATA_WRITE_CACHE_ENABLED=1\n\
             ID_ATA_READ_LOOKAHEAD=1\n\
             ID_ATA_READ_LOOKAHEAD_ENABLED=0\n\
             ID_ATA_FEATURE_SET_HPA=1\n\
             ID_ATA_FEATURE_SET_HPA_ENABLED=0\n\
             ID_ATA_FEATURE_SET_SECURITY=1\n\
             ID_ATA_FEATURE_SET_SECURITY_ENABLED=1\n\
             ID_ATA_FEATURE_SET_SECURITY_ERASE_UNIT_MIN=120\n\
             ID_ATA_FEATURE_SET_SECURITY_LEVEL=maximum\n\
             ID_ATA_FEATURE_SET_SECURITY_ENHANCED_ERASE_UNIT_MIN=80000\n\
             ID_ATA_FEATURE_SET_SECURITY_FROZEN=1\n\
             ID_ATA_FEATURE_SET_SMART=1\n\
             ID_ATA_FEATURE_SET_SMART_ENABLED=0\n\
             ID_ATA_FEATURE_SET_AAM=1\n\
             ID_ATA_FEATURE_SET_AAM_ENABLED=1\n\
             ID_ATA_FEATURE_SET_AAM_VENDOR_RECOMMENDED_VALUE=208\n\
             ID_ATA_FEATURE_SET_AAM_CURRENT_VALUE=254\n\
             ID_ATA_FEATURE_SET_PUIS=1\n\
             ID_ATA_FEATURE_SET_PUIS_ENABLED=0\n\
             ID_ATA_FEATURE_SET_APM=1\n\
             ID_ATA_FEATURE_SET_APM_ENABLED=1\n\
             ID_ATA_FEATURE_SET_APM_CURRENT_VALUE=254\n\
             ID_ATA_DOWNLOAD_MICROCODE=1\n\
             ID_ATA_SATA=1\n\
             ID_ATA_SATA_SIGNAL_RATE_GEN2=1\n\
             ID_ATA_SATA_SIGNAL_RATE_GEN1=1\n\
             ID_ATA_ROTATION_RATE_RPM=7200\n\
             ID_WWN=0x5002538e00010bcd\n\
             ID_WWN_WITH_EXTENSION=0x5002538e00010bcd\n\
             ID_ATA_PERIPHERAL_DEVICE_TYPE=0\n"
        );
    }

    #[test]
    fn packet_device() {
        let mut identify = [0; 512];
        identify[..2].copy_from_slice(&0x85c0u16.to_le_bytes());
        let out = properties(&identify, &identify, Some(5));
        assert!(
            out.contains("ID_TYPE=cd\n")
                && out.contains("ID_SERIAL=\n")
                && !out.contains("SERIAL_SHORT")
        );
        assert!(!out.contains("SATA") && !out.contains("WWN") && !out.contains("RPM"));
    }
}
