//! cdrom_id: `src/udev/cdrom_id/cdrom_id.c`

#[macro_use(print)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::fmt::{Display, Write};
use std::ops::Range;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::errno::errno_is_device_absent;
use sd_basic::ioctl::{NumberRequest, ioctl_arg};
use sd_basic::log::{LOG_DEBUG, LogTarget, log_open, log_set_max_level, log_set_target};
use sd_basic::random_util::random_u64_range;
use sd_basic::string_table;
use sd_basic::time::{USEC_PER_MSEC, usleep_safe};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_warning_errno,
};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_shared::{log_error_synthetic, log_full_synthetic};
use sd_varlink::json::FormatFlags;

#[path = "../sg_io_hdr.rs"]
mod sg_io_hdr;
#[path = "../udev_parse_config.rs"]
mod udev_parse_config;

use sg_io_hdr::SgIoHdr;
use udev_parse_config::udev_parse_config;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["cdrom_id"],
    abstract_: "Identify CD/DVD drives and their media.",
    argspec: &["DEVICE"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option(
        "l",
        "lock-media",
        "",
        "Lock the media (to enable eject request events)",
    ),
    option("u", "unlock-media", "", "Unlock the media"),
    option("e", "eject-media", "", "Eject the media"),
    option("d", "debug", "", "Print debug messages to stderr"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// A profile of the MMC specification, as the drive reports it.
type Feature = u16;

/// Sector erase
const FEATURE_MO_SE: Feature = 0x03;
/// Write once
const FEATURE_MO_WO: Feature = 0x04;
/// Advance storage
const FEATURE_MO_AS: Feature = 0x05;
const FEATURE_CD_ROM: Feature = 0x08;
const FEATURE_CD_R: Feature = 0x09;
const FEATURE_CD_RW: Feature = 0x0a;
const FEATURE_DVD_ROM: Feature = 0x10;
const FEATURE_DVD_R: Feature = 0x11;
const FEATURE_DVD_RAM: Feature = 0x12;
/// Restricted overwrite mode
const FEATURE_DVD_RW_RO: Feature = 0x13;
/// Sequential mode
const FEATURE_DVD_RW_SEQ: Feature = 0x14;
/// Sequential recording
const FEATURE_DVD_R_DL_SEQ: Feature = 0x15;
/// Jump recording
const FEATURE_DVD_R_DL_JR: Feature = 0x16;
/// Download disc recording, DVD for CSS managed recording
const FEATURE_DVD_R_DDR: Feature = 0x18;
const FEATURE_DVD_PLUS_RW: Feature = 0x1a;
const FEATURE_DVD_PLUS_RW_DL: Feature = 0x2a;
/// Sequential recording mode
const FEATURE_BD_R_SRM: Feature = 0x41;
/// Random recording mode
const FEATURE_BD_R_RRM: Feature = 0x42;
/// No profiles, but capabilities the kernel knows about.
const FEATURE_MRW: Feature = 0x5b;
const FEATURE_MRW_W: Feature = 0x5c;

const FEATURE_NAMES: &[(Feature, &str)] = &[
    (0x01, "RW_NONREMOVABLE"),
    (0x02, "RW_REMOVABLE"),
    (FEATURE_MO_SE, "MO_SE"),
    (FEATURE_MO_WO, "MO_WO"),
    (FEATURE_MO_AS, "MO_AS"),
    (FEATURE_CD_ROM, "CD"),
    (FEATURE_CD_R, "CD_R"),
    (FEATURE_CD_RW, "CD_RW"),
    (FEATURE_DVD_ROM, "DVD"),
    (FEATURE_DVD_R, "DVD_R"),
    (FEATURE_DVD_RAM, "DVD_RAM"),
    (FEATURE_DVD_RW_RO, "DVD_RW_RO"),
    (FEATURE_DVD_RW_SEQ, "DVD_RW_SEQ"),
    (FEATURE_DVD_R_DL_SEQ, "DVD_R_DL_SEQ"),
    (FEATURE_DVD_R_DL_JR, "DVD_R_DL_JR"),
    (0x17, "DVD_RW_DL"),
    (FEATURE_DVD_R_DDR, "DVD_R_DDR"),
    (FEATURE_DVD_PLUS_RW, "DVD_PLUS_RW"),
    (0x1b, "DVD_PLUS_R"),
    (0x20, "DDCD"),
    (0x21, "DDCD_R"),
    (0x22, "DDCD_RW"),
    (FEATURE_DVD_PLUS_RW_DL, "DVD_PLUS_RW_DL"),
    (0x2b, "DVD_PLUS_R_DL"),
    (0x40, "BD"),
    (FEATURE_BD_R_SRM, "BD_R_SRM"),
    (FEATURE_BD_R_RRM, "BD_R_RRM"),
    (0x43, "BD_RE"),
    (0x50, "HDDVD"),
    (0x51, "HDDVD_R"),
    (0x52, "HDDVD_RAM"),
    (0x53, "HDDVD_RW"),
    (0x58, "HDDVD_R_DL"),
    (0x5a, "HDDVD_RW_DL"),
    (FEATURE_MRW, "MRW"),
    (FEATURE_MRW_W, "MRW_W"),
];

string_table! {
    /// As the drive numbers them.
    enum MediaState {
        Blank = "blank",
        Appendable = "appendable",
        Complete = "complete",
        Other = "other",
    }
}

// SAFETY: it takes a number.
const CDROM_CLEAR_OPTIONS: NumberRequest = unsafe { NumberRequest::new(0x5321) };
// SAFETY: as above.
const CDROM_DRIVE_STATUS: NumberRequest = unsafe { NumberRequest::new(0x5326) };
// SAFETY: as above.
const CDROM_LOCKDOOR: NumberRequest = unsafe { NumberRequest::new(0x5329) };
// SAFETY: it takes nothing.
const CDROM_GET_CAPABILITY: NumberRequest = unsafe { NumberRequest::new(0x5331) };

const CDO_LOCK: libc::c_ulong = 0x8;
const CDSL_CURRENT: libc::c_ulong = i32::MAX as libc::c_ulong;
const CDS_DISC_OK: i32 = 4;

const CDC_CD_R: i32 = 0x2000;
const CDC_CD_RW: i32 = 0x4000;
const CDC_DVD: i32 = 0x8000;
const CDC_DVD_R: i32 = 0x10000;
const CDC_DVD_RAM: i32 = 0x20000;
const CDC_MRW: i32 = 0x80000;
const CDC_MRW_W: i32 = 0x100000;

const GPCMD_INQUIRY: u8 = 0x12;
const GPCMD_START_STOP_UNIT: u8 = 0x1b;
const GPCMD_READ_FORMAT_CAPACITIES: u8 = 0x23;
const GPCMD_READ_10: u8 = 0x28;
const GPCMD_READ_TOC_PMA_ATIP: u8 = 0x43;
const GPCMD_GET_CONFIGURATION: u8 = 0x46;
const GPCMD_READ_DISC_INFO: u8 = 0x51;
const GPCMD_READ_DVD_STRUCTURE: u8 = 0xad;

const SG_FLAG_DIRECT_IO: u32 = 1;
const SG_FLAG_LUN_INHIBIT: u32 = 2;
const SG_INFO_OK_MASK: u32 = 1;
const CHECK_CONDITION: u8 = 0x01;

/// What came of a command that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScsiError {
    Errno(Errno),
    Sense { sk: u8, asc: u8, ascq: u8 },
}

impl ScsiError {
    fn log_debug(self, msg: &str) -> Errno {
        match self {
            Self::Errno(e) => log_debug_errno!(e, "Failed to {msg}"),
            Self::Sense { sk, asc, ascq } => log_full_synthetic!(
                LOG_DEBUG,
                Errno::EIO,
                "Failed to {msg} with SK={sk:X}/ASC={asc:02X}/ACQ={ascq:02X}"
            ),
        }
    }
}

fn scsi_cmd_run(fd: BorrowedFd, cdb: &[u8], buf: &mut [u8]) -> std::result::Result<(), ScsiError> {
    // `struct request_sense` of <linux/cdrom.h>
    let mut sense = [0; 64];
    let io = SgIoHdr::send(
        fd,
        cdb,
        buf,
        &mut sense,
        0,
        SG_FLAG_LUN_INHIBIT | SG_FLAG_DIRECT_IO,
    )
    .map_err(ScsiError::Errno)?;
    if io.info & SG_INFO_OK_MASK == 0 {
        return Ok(());
    }
    let (sk, asc, ascq) = (sense[2] & 0xF, sense[12], sense[13]);
    if io.masked_status & CHECK_CONDITION != 0 && (sk, asc, ascq) != (0, 0, 0) {
        return Err(ScsiError::Sense { sk, asc, ascq });
    }
    Err(ScsiError::Errno(Errno::EIO))
}

fn scsi_cmd_run_and_log(fd: BorrowedFd, cdb: &[u8], buf: &mut [u8], msg: &str) -> Result {
    scsi_cmd_run(fd, cdb, buf).map_err(|e| e.log_debug(msg))
}

fn media_lock(fd: BorrowedFd, lock: bool) {
    // Disable the kernel's lock logic.
    if let Err(e) = ioctl_arg(fd, CDROM_CLEAR_OPTIONS, CDO_LOCK) {
        log_debug_errno!(
            e,
            "Failed to issue ioctl(CDROM_CLEAR_OPTIONS, CDO_LOCK), ignoring"
        );
    }
    if let Err(e) = ioctl_arg(fd, CDROM_LOCKDOOR, lock.into()) {
        log_debug_errno!(e, "Failed to issue ioctl(CDROM_LOCKDOOR)");
    }
}

fn media_eject(fd: BorrowedFd) -> Result {
    scsi_cmd_run_and_log(
        fd,
        &[GPCMD_START_STOP_UNIT, 0, 0, 0, 0x02, 0],
        &mut [],
        "start/stop unit",
    )
}

fn be16(data: &[u8]) -> u16 {
    u16::from_be_bytes([data[0], data[1]])
}

fn be32(data: &[u8]) -> u32 {
    u32::from_be_bytes([data[0], data[1], data[2], data[3]])
}

/// What is known about the drive and the medium.
#[derive(Debug, Default, PartialEq, Eq)]
struct Context {
    drive_features: Vec<Feature>,
    media_feature: Option<Feature>,
    has_media: bool,
    media_state: Option<MediaState>,
    media_session_next: u16,
    media_session_count: u16,
    media_track_count: u16,
    media_track_count_data: u32,
    media_track_count_audio: u32,
    media_session_last_offset: u64,
}

impl Context {
    fn drive_has_feature(&self, f: Feature) -> bool {
        self.drive_features.contains(&f)
    }

    fn set_drive_feature(&mut self, f: Feature) {
        if !self.drive_has_feature(f) {
            self.drive_features.push(f);
        }
    }

    fn cd_capability_compat(&mut self, fd: BorrowedFd) -> Result {
        let capability = ioctl_arg(fd, CDROM_GET_CAPABILITY, 0).inspect_err(|e| {
            log_debug_errno_field!(e, "CDROM_GET_CAPABILITY failed");
        })?;
        for (flag, feature) in [
            (CDC_CD_R, FEATURE_CD_R),
            (CDC_CD_RW, FEATURE_CD_RW),
            (CDC_DVD, FEATURE_DVD_ROM),
            (CDC_DVD_R, FEATURE_DVD_R),
            (CDC_DVD_RAM, FEATURE_DVD_RAM),
            (CDC_MRW, FEATURE_MRW),
            (CDC_MRW_W, FEATURE_MRW_W),
        ] {
            if capability & flag != 0 {
                self.set_drive_feature(feature);
            }
        }
        Ok(())
    }

    fn cd_media_compat(&mut self, fd: BorrowedFd) -> Result {
        let status = ioctl_arg(fd, CDROM_DRIVE_STATUS, CDSL_CURRENT)
            .map_err(|e| log_debug_errno!(e, "ioctl(CDROM_DRIVE_STATUS) failed"))?;
        if status != CDS_DISC_OK {
            let what = match status {
                0 => "no info",
                1 => "no disc",
                2 => "tray open",
                3 => "drive not ready",
                _ => "unknown status",
            };
            return Err(log_full_synthetic!(
                LOG_DEBUG,
                Errno::ENOMEDIUM,
                "ioctl(CDROM_DRIVE_STATUS) → {status} ({what}), ignoring."
            ));
        }
        self.has_media = true;
        Ok(())
    }

    fn cd_inquiry(&self, fd: BorrowedFd) -> Result {
        let mut inq = [0; 36];
        scsi_cmd_run_and_log(
            fd,
            &[GPCMD_INQUIRY, 0, 0, 0, inq.len() as u8, 0],
            &mut inq,
            "inquire",
        )?;
        if inq[0] & 0x1F != 5 {
            return Err(log_full_synthetic!(
                LOG_DEBUG,
                Errno::EINVAL,
                "Not an MMC unit."
            ));
        }
        let text = |range: Range<usize>| {
            String::from_utf8_lossy(inq[range].split(|b| *b == 0).next().unwrap_or_default())
        };
        log_debug!(
            "INQUIRY: [{}][{}][{}]",
            text(8..16),
            text(16..32),
            text(32..36)
        );
        Ok(())
    }

    /// Like [`Context::cd_profiles`].
    fn cd_profiles_old_mmc(&mut self, fd: BorrowedFd) -> Result<bool> {
        // `disc_information` of <linux/cdrom.h>
        let mut discinfo = [0; 36];
        let mut read = |len: usize| {
            let cdb = [GPCMD_READ_DISC_INFO, 0, 0, 0, 0, 0, 0, 0, len as u8, 0];
            scsi_cmd_run_and_log(fd, &cdb, &mut discinfo[..len], "read disc information")?;
            Ok::<_, Errno>(usize::from(be16(&discinfo)) + 2)
        };
        // Not all drives have the same length, so ask again for what this one says it can supply.
        if read(2).and_then(|len| read(len.min(36))).is_ok() {
            self.old_mmc_disc_info(discinfo[2]);
            return Ok(false);
        }
        if !self.has_media {
            return Err(log_full_synthetic!(
                LOG_DEBUG,
                Errno::ENOMEDIUM,
                "no current profile, assuming no media."
            ));
        }
        log_debug!("No current profile, but disc is present; assuming CD-ROM.");
        self.media_feature = Some(FEATURE_CD_ROM);
        self.media_track_count = 1;
        self.media_track_count_data = 1;
        Ok(true)
    }

    fn old_mmc_disc_info(&mut self, flags: u8) {
        let (erasable, disc_status) = (flags >> 4 & 1 == 1, flags & 0x3);
        self.has_media = true;
        self.media_feature = Some(if erasable {
            FEATURE_CD_RW
        } else if disc_status < 2 && self.drive_has_feature(FEATURE_CD_R) {
            FEATURE_CD_R
        } else {
            FEATURE_CD_ROM
        });
    }

    /// Returns whether there is a medium that is worth a closer look.
    fn cd_profiles(&mut self, fd: BorrowedFd) -> Result<bool> {
        let mut features = vec![0; 65530];
        let cdb = |len: usize| {
            [
                GPCMD_GET_CONFIGURATION,
                0,
                0,
                0,
                0,
                0,
                0,
                (len >> 8) as u8,
                len as u8,
                0,
            ]
        };

        match scsi_cmd_run(fd, &cdb(8), &mut features[..8]) {
            Ok(()) => {}
            Err(ScsiError::Sense {
                sk: 0x5,
                asc: 0x20 | 0x24,
                ..
            }) => {
                log_debug!(
                    "Drive is pre-MMC2 and does not support 46h get configuration command; trying to work around the \
                     problem."
                );
                return self.cd_profiles_old_mmc(fd);
            }
            Err(e) => return Err(e.log_debug("get configuration")),
        }

        let cur_profile = be16(&features[6..]);
        self.has_media = cur_profile > 0;
        if self.has_media {
            log_debug!("current profile {cur_profile:#04x}");
            self.media_feature = Some(cur_profile);
        } else {
            log_debug!("no current profile, assuming no media");
        }

        let len = match features_len(&features) {
            ..=8 => features.len(),
            len => len,
        };
        scsi_cmd_run_and_log(fd, &cdb(len), &mut features[..len], "get configuration")?;

        // In case the drive decided to have other features suddenly.
        let len = features_len(&features);
        self.parse_features(&features[..len]);
        Ok(self.has_media)
    }

    fn parse_features(&mut self, features: &[u8]) {
        let mut rest = features.get(8..).unwrap_or_default();
        while let [f0, f1, _, len, data @ ..] = rest
            && !data.is_empty()
        {
            let feature = be16(&[*f0, *f1]);
            let (data, next) = data.split_at_checked((*len).into()).unwrap_or((data, &[]));
            if feature == 0 {
                log_debug!(
                    "GET CONFIGURATION: feature 'profiles', with {} entries",
                    len / 4
                );
                data.as_chunks::<4>()
                    .0
                    .iter()
                    .for_each(|profile| self.set_drive_feature(be16(profile)));
            } else {
                log_debug!(
                    "GET CONFIGURATION: feature 0x{feature:04x} <ignored>, with 0x{len:02x} bytes"
                );
            }
            rest = next;
        }
    }

    /// Returns true if there is nothing more to find out about the state.
    fn dvd_ram_media_update_state(&mut self, fd: BorrowedFd) -> Result<bool> {
        if self.media_feature != Some(FEATURE_DVD_RAM) {
            return Ok(false);
        }

        // A write protected DVD-RAM may report "complete" status.
        let mut dvdstruct = [0; 8];
        let cdb = [
            GPCMD_READ_DVD_STRUCTURE,
            0,
            0,
            0,
            0,
            0,
            0,
            0xC0,
            0,
            dvdstruct.len() as u8,
            0,
            0,
        ];
        scsi_cmd_run_and_log(fd, &cdb, &mut dvdstruct, "read DVD structure")?;
        if dvdstruct[4] & 0x02 != 0 {
            self.media_state = Some(MediaState::Complete);
            log_debug!("Write-protected DVD-RAM media inserted");
            return Ok(true);
        }

        // Do not try to read unformatted media.
        let mut format = [0; 12];
        let cdb = [
            GPCMD_READ_FORMAT_CAPACITIES,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            format.len() as u8,
            0,
        ];
        scsi_cmd_run_and_log(fd, &cdb, &mut format, "read DVD format capacities")?;
        self.dvd_ram_format(&format)
    }

    fn dvd_ram_format(&mut self, format: &[u8; 12]) -> Result<bool> {
        let len = format[3];
        if len & 7 != 0 || len < 16 {
            return Err(log_full_synthetic!(
                LOG_DEBUG,
                Errno::EINVAL,
                "Invalid format capacities length."
            ));
        }
        match format[8] & 3 {
            1 => {
                // The last format was interrupted or failed, as blank discs are formatted by the factory. Leave it at
                // that, formatting takes quite a while and is not started automatically.
                log_debug!("Unformatted DVD-RAM media inserted.");
                Ok(true)
            }
            2 => {
                log_debug!("Formatted DVD-RAM media inserted.");
                Ok(false)
            }
            3 => {
                self.has_media = false;
                Err(log_full_synthetic!(
                    LOG_DEBUG,
                    Errno::ENOMEDIUM,
                    "Format capacities returned no media."
                ))
            }
            _ => Ok(false),
        }
    }

    fn dvd_media_update_state(&mut self, fd: BorrowedFd) -> Result {
        if self.dvd_ram_media_update_state(fd)? {
            return Ok(());
        }

        // Take a closer look at formatted media. Unformatted DVD+RW has "blank" status, DVD-RAM was examined earlier.
        let mut buffer = vec![0; 32 * 2048];
        let cdb = [
            GPCMD_READ_10,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            (buffer.len() / 2048) as u8,
            0,
        ];
        scsi_cmd_run_and_log(fd, &cdb, &mut buffer, "read first 32 blocks")
            .inspect_err(|_| self.has_media = false)?;
        self.dvd_contents(&buffer);
        Ok(())
    }

    /// The disc is not blank if there is anything in block 16 (ISO and UDF) or 0 (FAT32 boot sector, ext2 superblock,
    /// and so on).
    fn dvd_contents(&mut self, buffer: &[u8]) {
        let block = buffer.chunks(2048).enumerate();
        let has_data = |n: usize| {
            block
                .clone()
                .any(|(i, b)| i == n && b.iter().any(|c| *c != 0))
        };
        if let Some(n) = [16, 0].into_iter().find(|n| has_data(*n)) {
            log_debug!("Data in block {n}, assuming complete.");
        } else {
            log_debug!("No data in blocks 0 or 16, assuming blank.");
            self.media_state = Some(MediaState::Blank);
        }
    }

    fn cd_media_info(&mut self, fd: BorrowedFd) -> Result {
        let mut header = [0; 32];
        let cdb = [
            GPCMD_READ_DISC_INFO,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            header.len() as u8,
            0,
        ];
        scsi_cmd_run_and_log(fd, &cdb, &mut header, "read disc information")?;

        if self.media_info_state(&header) {
            self.dvd_media_update_state(fd)?;
        }
        self.media_info_counts(&header);
        Ok(())
    }

    /// Returns whether the contents have to be checked.
    fn media_info_state(&mut self, header: &[u8; 32]) -> bool {
        self.has_media = true;
        log_debug!("disk type {:02x}", header[8]);

        let state = MediaState::ALL[usize::from(header[2] & 0x03)];
        log_debug!("hardware reported media status: {state}");

        // Not for plain CDROM, some fake cdroms return 0 for "blank" media here.
        if self.media_feature != Some(FEATURE_CD_ROM) {
            self.media_state = Some(state);
        }

        // Fresh DVD-RW in restricted overwrite mode reports itself as "appendable", while "blank" is consistent with
        // what is reported after blanking, and what userspace expects.
        if self.media_feature == Some(FEATURE_DVD_RW_RO) && state == MediaState::Appendable {
            self.media_state = Some(MediaState::Blank);
        }

        // Once formatted, DVD+RW, and DVD-RW in restricted mode, are always "complete", DVD-RAM is "other", or
        // "complete" if write protected.
        matches!(
            self.media_feature,
            Some(
                FEATURE_DVD_RW_RO | FEATURE_DVD_PLUS_RW | FEATURE_DVD_PLUS_RW_DL | FEATURE_DVD_RAM
            )
        ) && matches!(state, MediaState::Complete | MediaState::Other)
    }

    fn media_info_counts(&mut self, header: &[u8; 32]) {
        // "other" is e. g. DVD-RAM, can't append sessions there; DVDs in restricted overwrite mode can never append,
        // only in sequential mode.
        if self.media_feature != Some(FEATURE_DVD_RW_RO) && header[2] & 0x03 < 2 {
            self.media_session_next = be16(&[header[10], header[5]]);
        }
        self.media_session_count = be16(&[header[9], header[4]]);
        self.media_track_count = be16(&[header[11], header[6]]);
    }

    fn cd_media_toc(&mut self, fd: BorrowedFd) -> Result {
        let mut header = [0; 12];
        let cdb = |session: u8, track: u8, len: usize| {
            [
                GPCMD_READ_TOC_PMA_ATIP,
                0,
                session,
                0,
                0,
                0,
                track,
                (len >> 8) as u8,
                len as u8,
                0,
            ]
        };
        scsi_cmd_run_and_log(fd, &cdb(0, 1, header.len()), &mut header, "read TOC")?;

        let len = usize::from(be16(&header)) + 2;
        let (first, last) = (header[2], header[3]);
        log_debug!("READ TOC: len: {len}, start track: {first}, end track: {last}");

        if len > 65536 {
            return Err(Errno::EPERM);
        }
        // Empty media has no tracks.
        if len < 8 {
            return Ok(());
        }

        let mut toc = vec![0; len];
        scsi_cmd_run_and_log(fd, &cdb(0, first, len), &mut toc, "read TOC (tracks)")?;
        self.count_tracks(&toc, first, last);

        scsi_cmd_run_and_log(
            fd,
            &cdb(1, 0, header.len()),
            &mut header,
            "read TOC (multi session)",
        )?;
        let block = be32(&header[8..]);
        log_debug!("last track {} starts at block {block}", header[4 + 2]);
        self.media_session_last_offset = u64::from(block) * 2048;
        Ok(())
    }

    /// Neither goes beyond the last valid track nor beyond the data, in case that the number of tracks is too large.
    fn count_tracks(&mut self, toc: &[u8], first: u8, last: u8) {
        // A first track after the last one means a very large number.
        let num_tracks = u32::from(last).wrapping_sub(first.into()).wrapping_add(1);
        let tracks = toc.get(4..).unwrap_or_default().as_chunks::<8>().0;
        for track in tracks.iter().take(num_tracks as usize) {
            let is_data_track = track[1] & 0x04 != 0;
            log_debug!(
                "track={} info={:#x}({}) start_block={}",
                track[2],
                track[1] & 0x0F,
                if is_data_track { "data" } else { "audio" },
                be32(&track[4..])
            );
            if is_data_track {
                self.media_track_count_data += 1;
            } else {
                self.media_track_count_audio += 1;
            }
        }
    }

    fn properties(&self) -> String {
        let mut out = String::from("ID_CDROM=1\n");
        let mut add = |key: &str, value: &dyn Display| {
            let _ = writeln!(out, "ID_CDROM_{key}={value}");
        };

        for name in self.drive_features.iter().filter_map(|f| feature_name(*f)) {
            add(name, &1);
        }
        for name in feature_groups(&self.drive_features) {
            add(name, &1);
        }

        if self.has_media {
            add("MEDIA", &1);
            match self.media_feature {
                Some(feature) => {
                    if let Some(name) = feature_name(feature) {
                        add(&format!("MEDIA_{name}"), &1);
                    }
                }
                None => log_debug!("Unknown feature 0x{:02x}, ignoring.", -libc::EINVAL),
            }
            for name in feature_groups(self.media_feature.as_slice()) {
                add(&format!("MEDIA_{name}"), &1);
            }
        }

        if let Some(state) = self.media_state {
            add("MEDIA_STATE", &state);
        }
        for (key, value) in [
            ("MEDIA_SESSION_NEXT", self.media_session_next),
            ("MEDIA_SESSION_COUNT", self.media_session_count),
        ] {
            if value > 0 {
                add(key, &value);
            }
        }
        if self.media_session_count > 1 && self.media_session_last_offset > 0 {
            add("MEDIA_SESSION_LAST_OFFSET", &self.media_session_last_offset);
        }
        for (key, value) in [
            ("MEDIA_TRACK_COUNT", self.media_track_count.into()),
            ("MEDIA_TRACK_COUNT_AUDIO", self.media_track_count_audio),
            ("MEDIA_TRACK_COUNT_DATA", self.media_track_count_data),
        ] {
            if value > 0 {
                add(key, &value);
            }
        }
        out
    }
}

fn feature_name(feature: Feature) -> Option<&'static str> {
    match FEATURE_NAMES.binary_search_by_key(&feature, |f| f.0) {
        Ok(i) => Some(FEATURE_NAMES[i].1),
        Err(_) => {
            log_debug!("Unknown feature {feature:#04x}, ignoring.");
            None
        }
    }
}

/// The names that stand for more than one profile.
fn feature_groups(features: &[Feature]) -> impl Iterator<Item = &'static str> {
    [
        (&[FEATURE_MO_SE, FEATURE_MO_WO, FEATURE_MO_AS][..], "MO"),
        (&[FEATURE_DVD_RW_RO, FEATURE_DVD_RW_SEQ], "DVD_RW"),
        (&[FEATURE_DVD_R_DL_SEQ, FEATURE_DVD_R_DL_JR], "DVD_R_DL"),
        (&[FEATURE_DVD_R_DDR], "DVD_R"),
        (&[FEATURE_BD_R_SRM, FEATURE_BD_R_RRM], "BD_R"),
    ]
    .into_iter()
    .filter(|(group, _)| group.iter().any(|f| features.contains(f)))
    .map(|(_, name)| name)
}

/// The length of the reply to GET CONFIGURATION, of which more than what fits cannot be read.
fn features_len(features: &[u8]) -> usize {
    let len = be32(features) as usize;
    log_debug!("GET CONFIGURATION: size of features buffer {len}");
    if len > features.len() {
        log_debug!("Cannot get features in a single query, truncating.");
    }
    len.min(features.len())
}

fn open_drive(node: &str) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let mut attempts = 0;
    loop {
        attempts += 1;
        match open(node, flags, Mode::empty()) {
            Ok(fd) => {
                log_debug!("probing: '{node}'");
                return Ok(fd);
            }
            Err(Errno::EBUSY) if attempts <= 10 => {}
            Err(e) => return Err(log_debug_errno!(e, "Unable to open '{node}'")),
        }
        let _ = usleep_safe(100 * USEC_PER_MSEC + random_u64_range(100 * USEC_PER_MSEC));
    }
}

/// Finds out what drive and medium are, as far as the drive tells.
fn probe(c: &mut Context, fd: BorrowedFd) -> Result {
    // Without a medium there are still the profiles of the drive.
    let _ = c.cd_media_compat(fd);
    c.cd_inquiry(fd)?;
    if c.cd_profiles(fd)? {
        let _ = c.cd_media_toc(fd);
        let _ = c.cd_media_info(fd);
    }
    Ok(())
}

#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let _ = udev_parse_config();
    log_setup();

    let (mut lock, mut unlock, mut eject) = (false, false, false);
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None),
            "version" => {
                sd_shared::build::version();
                return Ok(0);
            }
            "lock-media" => lock = true,
            "unlock-media" => unlock = true,
            "eject-media" => eject = true,
            "debug" => {
                log_set_target(LogTarget::Console);
                log_set_max_level(LOG_DEBUG);
                let _ = log_open();
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF),
            _ => unreachable!(),
        }
    }
    let args = opts.args();
    let [node] = &args[..] else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Need exactly one DEVICE argument."
        ));
    };

    let fd = match open_drive(node) {
        Err(e) if errno_is_device_absent(e) => return Ok(0),
        r => r.map_err(|e| log_warning_errno!(e, "Failed to open device node '{node}'"))?,
    };
    let fd = fd.as_fd();

    let mut c = Context::default();
    c.cd_capability_compat(fd)?;
    let _ = probe(&mut c, fd);

    // Lock the media, so that eject button events are enabled.
    if lock && c.has_media {
        log_debug!("PREVENT_ALLOW_MEDIUM_REMOVAL (lock)");
        media_lock(fd, true);
    }
    if unlock && c.has_media {
        log_debug!("PREVENT_ALLOW_MEDIUM_REMOVAL (unlock)");
        media_lock(fd, false);
    }
    if eject {
        log_debug!("PREVENT_ALLOW_MEDIUM_REMOVAL (unlock)");
        media_lock(fd, false);
        log_debug!("START_STOP_UNIT (eject)");
        let _ = media_eject(fd);
    }

    print!("{}", c.properties());
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_names_are_sorted() {
        assert!(FEATURE_NAMES.is_sorted_by_key(|f| f.0));
    }

    /// Header with length and current profile, the profiles list, and a feature that is cut off.
    #[test]
    fn features() {
        let mut c = Context::default();
        c.parse_features(&[
            0, 0, 0, 30, 0, 0, 0, 0x13, // header
            0, 0, 3, 12, 0, 0x13, 1, 0, 0, 0x14, 0, 0, 0, 0x08, 0, 0, // profiles
            0, 1, 3, 8, 0, 0, 0, 2, // core
        ]);
        assert_eq!(
            c.drive_features,
            [FEATURE_DVD_RW_RO, FEATURE_DVD_RW_SEQ, FEATURE_CD_ROM]
        );

        c.parse_features(&[
            0, 0, 0, 14, 0, 0, 0, 0, 0, 0, 3, 200, 0, 0x5b, 0, 0, 0, 0x5c,
        ]);
        assert_eq!(c.drive_features.last(), Some(&FEATURE_MRW));
        c.parse_features(&[]);
        assert_eq!(c.drive_features.len(), 4);
    }

    #[test]
    fn appendable_dvd() {
        let mut c = Context {
            drive_features: vec![FEATURE_DVD_R, FEATURE_DVD_R_DL_SEQ, 0x99],
            media_feature: Some(FEATURE_DVD_R),
            ..Default::default()
        };
        let mut header = [0; 32];
        (
            header[2], header[4], header[5], header[6], header[9], header[11],
        ) = (0x15, 2, 3, 4, 0, 1);
        assert!(!c.media_info_state(&header));
        c.media_info_counts(&header);
        c.media_session_last_offset = 4096;
        c.count_tracks(
            &[
                0, 26, 1, 3, 0, 4, 1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 4, 3, 0, 0, 0, 2,
                0, 0, 4,
            ],
            1,
            2,
        );
        assert_eq!(
            c.properties(),
            "ID_CDROM=1\n\
             ID_CDROM_DVD_R=1\n\
             ID_CDROM_DVD_R_DL_SEQ=1\n\
             ID_CDROM_DVD_R_DL=1\n\
             ID_CDROM_MEDIA=1\n\
             ID_CDROM_MEDIA_DVD_R=1\n\
             ID_CDROM_MEDIA_STATE=appendable\n\
             ID_CDROM_MEDIA_SESSION_NEXT=3\n\
             ID_CDROM_MEDIA_SESSION_COUNT=2\n\
             ID_CDROM_MEDIA_SESSION_LAST_OFFSET=4096\n\
             ID_CDROM_MEDIA_TRACK_COUNT=260\n\
             ID_CDROM_MEDIA_TRACK_COUNT_AUDIO=1\n\
             ID_CDROM_MEDIA_TRACK_COUNT_DATA=1\n"
        );
    }

    #[test]
    fn rewritable_media_state() {
        let mut c = Context {
            media_feature: Some(FEATURE_DVD_RW_RO),
            ..Default::default()
        };
        let mut header = [0; 32];
        header[2] = 1;
        assert!(!c.media_info_state(&header));
        assert_eq!(c.media_state, Some(MediaState::Blank));

        header[2] = 2;
        assert!(c.media_info_state(&header));
        let mut buffer = vec![0; 32 * 2048];
        c.dvd_contents(&buffer);
        assert_eq!(c.media_state, Some(MediaState::Blank));
        c.media_info_state(&header);
        buffer[16 * 2048 + 1] = 1;
        c.dvd_contents(&buffer);
        assert_eq!(c.media_state, Some(MediaState::Complete));

        c.media_feature = Some(FEATURE_CD_ROM);
        c.media_state = None;
        assert!(!c.media_info_state(&header));
        assert_eq!(c.media_state, None);
    }

    #[test]
    fn dvd_ram_format() {
        let mut c = Context {
            has_media: true,
            ..Default::default()
        };
        let format = |len, kind| [0, 0, 0, len, 0, 0, 0, 0, kind, 0, 8, 0];
        assert_eq!(c.dvd_ram_format(&format(8, 2)), Err(Errno::EINVAL));
        assert_eq!(c.dvd_ram_format(&format(16, 1)), Ok(true));
        assert_eq!(c.dvd_ram_format(&format(16, 2)), Ok(false));
        assert!(c.has_media);
        assert_eq!(c.dvd_ram_format(&format(16, 3)), Err(Errno::ENOMEDIUM));
        assert!(!c.has_media);
    }

    #[test]
    fn old_mmc() {
        let mut c = Context {
            drive_features: vec![FEATURE_CD_R],
            ..Default::default()
        };
        for (flags, feature) in [
            (0x10, FEATURE_CD_RW),
            (0x01, FEATURE_CD_R),
            (0x02, FEATURE_CD_ROM),
        ] {
            c.old_mmc_disc_info(flags);
            assert_eq!(c.media_feature, Some(feature));
        }
    }
}
