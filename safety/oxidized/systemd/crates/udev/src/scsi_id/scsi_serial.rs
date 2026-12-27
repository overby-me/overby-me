//! `src/udev/scsi_id/scsi_serial.c`

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::devnum_util::format_devnum;
use sd_basic::hexdecoct::hexchar;
use sd_basic::random_util::random_u64_range;
use sd_basic::time::{USEC_PER_MSEC, usleep_safe};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};

use crate::sg_io_hdr::SgIoHdr;
use crate::sg_io_v4::SgIoV4;

/// The maximum length of the serial number, including added prefixes such as vendor and product (model) strings.
const MAX_SERIAL_LEN: usize = 512;

const DEF_TIMEOUT_MSEC: u32 = 5000;
const SENSE_BUFF_LEN: usize = 32;

/// This is a nice value for some devices, especially some of the usb mass storage devices.
const SCSI_INQ_BUFF_LEN: usize = 254;
type InquiryBuffer = [u8; SCSI_INQ_BUFF_LEN];

const VENDOR_LENGTH: usize = 8;
const MODEL_LENGTH: usize = 16;

const INQUIRY_CMD: u8 = 0x12;

// Types of identifiers, see the SCSI Primary Commands specification for VPD page 0x83.
const SCSI_ID_VENDOR_SPECIFIC: u8 = 0;
const SCSI_ID_T10_VENDOR: u8 = 1;
const SCSI_ID_EUI_64: u8 = 2;
const SCSI_ID_NAA: u8 = 3;
const SCSI_ID_TGTGROUP: u8 = 5;

const SCSI_ID_NAA_IEEE_REG: u8 = 0x05;
const SCSI_ID_NAA_IEEE_REG_EXTENDED: u8 = 0x06;

const SCSI_ID_BINARY: u8 = 1;
const SCSI_ID_ASCII: u8 = 2;

/// Type, NAA subtype if that matters, and code set.
type SearchValues = (u8, Option<u8>, u8);

/// Which identifier to take, by priority.
const ID_SEARCH_LIST: [SearchValues; 13] = [
    (SCSI_ID_TGTGROUP, None, SCSI_ID_BINARY),
    (
        SCSI_ID_NAA,
        Some(SCSI_ID_NAA_IEEE_REG_EXTENDED),
        SCSI_ID_BINARY,
    ),
    (
        SCSI_ID_NAA,
        Some(SCSI_ID_NAA_IEEE_REG_EXTENDED),
        SCSI_ID_ASCII,
    ),
    (SCSI_ID_NAA, Some(SCSI_ID_NAA_IEEE_REG), SCSI_ID_BINARY),
    (SCSI_ID_NAA, Some(SCSI_ID_NAA_IEEE_REG), SCSI_ID_ASCII),
    // Devices already exist using NAA values that are now marked reserved. As long as the IEEE extended one is found
    // first, it does not matter which other one is used. A device that returns several non-IEEE descriptors in a random
    // order gets different names, though.
    (SCSI_ID_NAA, None, SCSI_ID_BINARY),
    (SCSI_ID_NAA, None, SCSI_ID_ASCII),
    (SCSI_ID_EUI_64, None, SCSI_ID_BINARY),
    (SCSI_ID_EUI_64, None, SCSI_ID_ASCII),
    (SCSI_ID_T10_VENDOR, None, SCSI_ID_BINARY),
    (SCSI_ID_T10_VENDOR, None, SCSI_ID_ASCII),
    (SCSI_ID_VENDOR_SPECIFIC, None, SCSI_ID_BINARY),
    (SCSI_ID_VENDOR_SPECIFIC, None, SCSI_ID_ASCII),
];

const DID_TRANSPORT_DISRUPTED: u32 = 0x0e;
const DRIVER_SENSE: u32 = 0x08;

const RECOVERED_ERROR: u8 = 0x01;
const ILLEGAL_REQUEST: u8 = 0x05;

const SCSI_CHECK_CONDITION: u32 = 0x02;
const SCSI_COMMAND_TERMINATED: u32 = 0x22;

/// Which page of the vital product data the serial number is from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageCode {
    /// The best one that the device has.
    #[default]
    Unspecified,
    Page80,
    Page83,
    Page83PreSpc3,
}

const PAGE_80: u8 = 0x80;
const PAGE_83: u8 = 0x83;

/// A string as C has it: whatever is up to the first NUL.
#[derive(Clone)]
pub struct Buffer<const N: usize>([u8; N]);

impl<const N: usize> Default for Buffer<N> {
    fn default() -> Self {
        Self([0; N])
    }
}

fn until_nul(s: &[u8]) -> &[u8] {
    s.split(|b| *b == 0).next().unwrap_or_default()
}

impl<const N: usize> Buffer<N> {
    pub fn as_bytes(&self) -> &[u8] {
        until_nul(&self.0)
    }

    /// Leaves out what does not fit.
    fn set(&mut self, s: &[u8]) {
        let s = until_nul(s);
        let n = s.len().min(N - 1);
        self.0 = [0; N];
        self.0[..n].copy_from_slice(&s[..n]);
    }

    fn write(&mut self, at: usize, s: &[u8]) {
        self.0[at..at + s.len()].copy_from_slice(s);
    }
}

#[derive(Default)]
pub struct ScsiIdDevice {
    pub vendor: Buffer<9>,
    pub model: Buffer<17>,
    pub revision: Buffer<5>,
    /// Major and minor number, for messages
    pub kernel: String,
    pub serial: Buffer<MAX_SERIAL_LEN>,
    pub serial_short: Buffer<MAX_SERIAL_LEN>,
    pub type_: u8,
    pub use_sg: i32,
    /// Always from page 0x80, e.g. 'B3G1P8500RWT', may not be unique
    pub unit_serial_number: Buffer<MAX_SERIAL_LEN>,
    /// In hexadecimal, e.g. '50014ee0016eb572'
    pub wwn: Buffer<17>,
    /// In hexadecimal, e.g. '0xe00000d80000'
    pub wwn_vendor_extension: Buffer<17>,
    /// In hexadecimal
    pub tgpt_group: String,
}

/// What came of a command, in version 3 or 4 of the interface.
#[derive(Clone, Copy, Default)]
struct Status {
    scsi: u32,
    /// Only version 3 has it.
    msg: Option<u8>,
    host: u32,
    driver: u32,
    sense: [u8; SENSE_BUFF_LEN],
    sense_len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorCategory {
    Clean,
    /// Illegal or unsupported command
    NotSupported,
    Retry,
    Failed,
}

fn sg_err_category(status: &Status) -> ErrorCategory {
    let scsi_status = status.scsi & 0x7e;
    if (scsi_status, status.host, status.driver) == (0, 0, 0) {
        return ErrorCategory::Clean;
    }
    if matches!(scsi_status, SCSI_CHECK_CONDITION | SCSI_COMMAND_TERMINATED)
        || status.driver & 0xf == DRIVER_SENSE
    {
        let sense_key = if status.sense[0] & 0x2 != 0 {
            status.sense[1]
        } else {
            status.sense[2]
        } & 0xf;
        return match sense_key {
            _ if status.sense_len <= 2 => ErrorCategory::Failed,
            RECOVERED_ERROR => ErrorCategory::Clean,
            ILLEGAL_REQUEST => ErrorCategory::NotSupported,
            _ => ErrorCategory::Failed,
        };
    }
    if status.host == DID_TRANSPORT_DISRUPTED {
        ErrorCategory::Retry
    } else {
        ErrorCategory::Failed
    }
}

/// Logs sense key, asc and ascq.
fn scsi_dump_sense(kernel: &str, sense: &[u8; SENSE_BUFF_LEN], sb_len: usize) {
    if sb_len < 1 {
        log_debug!("{kernel}: sense buffer empty");
        return;
    }
    let too_small = |s: usize| {
        log_debug!(
            "{kernel}: sense buffer too small {sb_len} bytes, {} bytes too short",
            s - sb_len
        );
    };

    let (sense_class, code) = (sense[0] >> 4 & 0x07, sense[0] & 0xf);
    if sense_class != 7 {
        if sb_len < 4 {
            too_small(4);
            return;
        }
        if sense[0] < 15 {
            log_debug!("{kernel}: old sense key: {:#x}", sense[0] & 0x0f);
        } else {
            log_debug!("{kernel}: sense = {:2x} {:2x}", sense[0], sense[2]);
        }
        log_debug!("{kernel}: non-extended sense class {sense_class} code {code:#x}");
        return;
    }

    // Extended sense data
    let s = usize::from(sense[7]) + 8;
    if sb_len < s {
        too_small(s);
        return;
    }
    let (sense_key, asc, ascq) = match code {
        0x0 | 0x1 if s < 14 => {
            log_debug!("{kernel}: sense result too small {s} bytes");
            return;
        }
        0x0 | 0x1 => (sense[2] & 0xf, sense[12], sense[13]),
        0x2 | 0x3 => (sense[1] & 0xf, sense[2], sense[3]),
        _ => {
            log_debug!("{kernel}: invalid sense code {code:#x}");
            return;
        }
    };
    log_debug!("{kernel}: sense key {sense_key:#x} ASC {asc:#x} ASCQ {ascq:#x}");
}

fn scsi_dump(kernel: &str, status: &Status) {
    let msg = status.msg.map(|m| format!("{m:#x} ")).unwrap_or_default();
    log_debug!(
        "{kernel}: sg_io failed status {:#x} {:#x} {msg}{:#x}",
        status.driver,
        status.host,
        status.scsi
    );
    if status.scsi == SCSI_CHECK_CONDITION {
        scsi_dump_sense(kernel, &status.sense, status.sense_len);
    }
}

/// What follows the header of a page, as far as it fits.
fn page_data(page: &InquiryBuffer) -> &[u8] {
    &page[4..(4 + usize::from(page[3])).min(SCSI_INQ_BUFF_LEN)]
}

fn hex(data: &[u8]) -> Vec<u8> {
    data.iter()
        .flat_map(|b| [hexchar(b >> 4), hexchar(*b)])
        .collect()
}

impl ScsiIdDevice {
    /// Falls back to version 3 of the interface for good if the driver does not have version 4.
    fn send(&mut self, fd: BorrowedFd, cdb: &[u8], buf: &mut [u8]) -> Result<Status> {
        let mut sense = [0; SENSE_BUFF_LEN];
        if self.use_sg == 4 {
            match SgIoV4::send(fd, cdb, buf, &mut sense, 0) {
                Ok(io) => {
                    return Ok(Status {
                        scsi: io.device_status,
                        msg: None,
                        host: io.transport_status,
                        driver: io.driver_status,
                        sense,
                        sense_len: io.response_len as usize,
                    });
                }
                Err(Errno::EINVAL | Errno::ENOSYS) => self.use_sg = 3,
                Err(e) => return Err(e),
            }
        }
        let io = SgIoHdr::send(fd, cdb, buf, &mut sense, DEF_TIMEOUT_MSEC, 0)?;
        Ok(Status {
            scsi: io.status.into(),
            msg: Some(io.msg_status),
            host: io.host_status.into(),
            driver: io.driver_status.into(),
            sense,
            sense_len: io.sb_len_wr.into(),
        })
    }

    /// Reads a page of the vital product data, or without one the standard data.
    fn scsi_inquiry(
        &mut self,
        fd: BorrowedFd,
        vpd_page: Option<u8>,
        buf: &mut InquiryBuffer,
    ) -> Result {
        let (evpd, page) = (u8::from(vpd_page.is_some()), vpd_page.unwrap_or(0));
        let inq_cmd = [INQUIRY_CMD, evpd, page, 0, buf.len() as u8, 0];

        let mut inquire = || {
            for _ in 0..3 {
                let status = self
                    .send(fd, &inq_cmd, buf)
                    .map_err(|e| log_debug_errno!(e, "{}: ioctl failed", self.kernel))?;
                match sg_err_category(&status) {
                    ErrorCategory::Clean => return Ok(()),
                    ErrorCategory::NotSupported => {
                        buf[1] = 0;
                        return Ok(());
                    }
                    ErrorCategory::Retry => {}
                    ErrorCategory::Failed => {
                        scsi_dump(&self.kernel, &status);
                        break;
                    }
                }
            }
            Err(Errno::EPERM)
        };
        inquire().inspect_err(|_| {
            log_debug!(
                "{}: Unable to get INQUIRY vpd {evpd} page {page:#x}.",
                self.kernel
            );
        })
    }

    /// Gets a page whose number has to be in the reply. None if there is none.
    fn read_page(&mut self, fd: BorrowedFd, page: u8) -> Option<InquiryBuffer> {
        let mut buf = [0; SCSI_INQ_BUFF_LEN];
        self.scsi_inquiry(fd, Some(page), &mut buf).ok()?;
        if buf[1] != page {
            log_debug!("{}: Invalid page {page:#04x}", self.kernel);
            return None;
        }
        Some(buf)
    }

    /// Gets the list of supported pages.
    fn do_scsi_page0_inquiry(&mut self, fd: BorrowedFd) -> Option<Vec<u8>> {
        let mut buffer = [0; SCSI_INQ_BUFF_LEN];
        self.scsi_inquiry(fd, Some(0), &mut buffer).ok()?;
        self.supported_pages(&buffer).map(<[u8]>::to_vec)
    }

    fn supported_pages<'a>(&self, buffer: &'a InquiryBuffer) -> Option<&'a [u8]> {
        let len = usize::from(buffer[3]);
        if buffer[1] != 0 {
            log_debug!("{}: page 0 not available.", self.kernel);
            return None;
        }
        if len > buffer.len() {
            log_debug!("{}: page 0 buffer too long {len}", self.kernel);
            return None;
        }
        // Some ill behaved devices return the standard inquiry here rather than the evpd data. Assume that if the
        // vendor id appears in the page.
        if len > MODEL_LENGTH && self.vendor.as_bytes() == until_nul(&buffer[8..8 + VENDOR_LENGTH])
        {
            log_debug!("{}: invalid page0 data", self.kernel);
            return None;
        }
        Some(page_data(buffer))
    }

    /// Vendor and model with their padding.
    fn vendor_model(&self) -> Option<Vec<u8>> {
        for (what, s, len) in [
            ("vendor", self.vendor.as_bytes(), VENDOR_LENGTH),
            ("model", self.model.as_bytes(), MODEL_LENGTH),
        ] {
            if s.len() != len {
                log_debug!(
                    "{}: bad {what} string \"{}\"",
                    self.kernel,
                    String::from_utf8_lossy(s)
                );
                return None;
            }
        }
        Some([self.vendor.as_bytes(), self.model.as_bytes()].concat())
    }

    /// Checks one descriptor of page 0x83, and takes over the serial number if it is what we search for.
    fn check_fill_0x83_id(
        &mut self,
        descriptor: &[u8],
        (id_type, naa_type, code_set): SearchValues,
    ) -> bool {
        // The association must be with the device, or with the target port for a target port group.
        match descriptor[1] & 0x30 {
            0x00 => {}
            0x10 if id_type == SCSI_ID_TGTGROUP => {}
            _ => return false,
        }
        if descriptor[1] & 0x0f != id_type
            || naa_type.is_some_and(|t| t != descriptor[4] >> 4)
            || descriptor[0] & 0x0f != code_set
        {
            return false;
        }

        let id = &descriptor[4..4 + usize::from(descriptor[3])];
        // One byte for NUL, and one for the type.
        let mut len = if code_set == SCSI_ID_ASCII {
            id.len()
        } else {
            id.len() * 2
        } + 2;
        if id_type == SCSI_ID_VENDOR_SPECIFIC {
            len += VENDOR_LENGTH + MODEL_LENGTH;
        }
        if MAX_SERIAL_LEN < len {
            log_debug!(
                "{}: length {MAX_SERIAL_LEN} too short - need {len}",
                self.kernel
            );
            return false;
        }

        if id_type == SCSI_ID_TGTGROUP {
            self.tgpt_group = format!("{:x}", u16::from_be_bytes([descriptor[6], descriptor[7]]));
            return false;
        }

        self.serial.write(0, &[hexchar(id_type)]);
        // A vendor specific identifier is not unique across all vendors and models, unlike SCSI_ID_T10_VENDOR, where
        // the vendor is included.
        if id_type == SCSI_ID_VENDOR_SPECIFIC {
            let Some(vendor_model) = self.vendor_model() else {
                return false;
            };
            self.serial.write(1, &vendor_model);
            self.serial.write(1 + vendor_model.len(), &[0]);
        }

        let start = self.serial.as_bytes().len();
        if code_set == SCSI_ID_ASCII {
            self.serial.write(start, id);
        } else {
            self.serial.write(start, &hex(id));
        }
        self.serial_short.set(&self.serial.0[start..]);

        if id_type == SCSI_ID_NAA {
            self.wwn.set(&self.serial.0[start..]);
            self.wwn_vendor_extension.set(&self.serial.0[start + 16..]);
        }
        true
    }

    /// Takes the raw binary of a page as devices before SPC-3 have it.
    fn fill_0x83_prespc3(&mut self, page_83: &InquiryBuffer) {
        self.serial.write(0, &[hexchar(SCSI_ID_NAA)]);
        self.serial.write(1, &hex(page_data(page_83)));
    }

    /// Whether a reply is according to SCSI-2, i.e. a WWN of 16 bytes comes right after the header of 4 bytes. Model 4,
    /// 5, and (some) model 6 EMC Symmetrix devices do this. In SPC-2 and SPC-3 the 7th byte is a reserved one of the
    /// first descriptor, hence zero. For these devices it is a part of the OUI, 0x006048.
    fn is_prespc3(page_83: &InquiryBuffer) -> bool {
        page_83[6] != 0
    }

    /// Gets the device identification page. Returns whether there is a serial number.
    fn do_scsi_page83_inquiry(&mut self, fd: BorrowedFd) -> bool {
        // Also pick up the serial number of page 0x80.
        if let Some(buf) = self.read_page(fd, PAGE_80) {
            self.unit_serial_number.set(page_data(&buf));
        }
        self.read_page(fd, PAGE_83)
            .is_some_and(|page_83| self.parse_page83(&page_83))
    }

    fn parse_page83(&mut self, page_83: &InquiryBuffer) -> bool {
        // XXX Some devices (IBM 3542) return all spaces for an identifier if the LUN is not actually configured. This
        // leads to identifiers of the form: "1            ".
        if Self::is_prespc3(page_83) {
            self.fill_0x83_prespc3(page_83);
            self.serial_short = self.serial.clone();
            return true;
        }

        let page_end = (usize::from(u16::from_be_bytes([page_83[2], page_83[3]])) + 3)
            .min(SCSI_INQ_BUFF_LEN - 5);
        ID_SEARCH_LIST.into_iter().any(|search_value| {
            let mut j = 4;
            while j <= page_end {
                // The one of a target port group is read up to the 8th byte in any case.
                let len = usize::from(page_83[j + 3]) + 4;
                let Some(descriptor) = page_83.get(j..j + len.max(8)) else {
                    break;
                };
                if self.check_fill_0x83_id(descriptor, search_value) {
                    return true;
                }
                j += len;
            }
            false
        })
    }

    /// The same for devices that are compliant neither with SPC-2 nor with SPC-3. None if the reply is of these.
    fn do_scsi_page83_prespc3_inquiry(&mut self, fd: BorrowedFd) -> Option<bool> {
        let Some(page_83) = self.read_page(fd, PAGE_83) else {
            return Some(false);
        };
        if !Self::is_prespc3(&page_83) {
            return None;
        }
        self.fill_0x83_prespc3(&page_83);
        Some(true)
    }

    /// Gets the unit serial number page. Returns whether there is a serial number.
    fn do_scsi_page80_inquiry(&mut self, fd: BorrowedFd) -> bool {
        self.read_page(fd, PAGE_80)
            .is_some_and(|buf| self.parse_page80(&buf))
    }

    fn parse_page80(&mut self, buf: &InquiryBuffer) -> bool {
        let id = page_data(buf);
        // The prefix avoids an unlikely collision with the vendor specific type of page 0x83, which has a '0'.
        self.serial.write(0, b"S");
        let Some(vendor_model) = self.vendor_model() else {
            return false;
        };
        self.serial.write(1, &vendor_model);
        self.serial.write(1 + vendor_model.len(), id);
        self.serial_short.set(id);
        true
    }

    pub fn scsi_std_inquiry(&mut self, devname: &str) -> Result {
        let fd = open_device(devname)
            .map_err(|e| log_debug_errno!(e, "scsi_id: cannot open {devname}"))?;
        let st = fstat(&fd).map_err(|e| log_debug_errno!(e, "scsi_id: cannot stat {devname}"))?;
        self.kernel = format_devnum(st.st_rdev);

        let mut buf = [0; SCSI_INQ_BUFF_LEN];
        self.scsi_inquiry(fd.as_fd(), None, &mut buf)?;
        self.vendor.set(&buf[8..16]);
        self.model.set(&buf[16..32]);
        self.revision.set(&buf[32..36]);
        self.type_ = buf[0] & 0x1f;
        Ok(())
    }

    /// Looks for a serial number. What was found before a failure is kept.
    pub fn scsi_get_serial(&mut self, devname: &str, page_code: PageCode) {
        let mut attempts = 0;
        let fd = loop {
            attempts += 1;
            match open_device(devname) {
                Ok(fd) => break fd,
                Err(Errno::EBUSY) if attempts < 20 => {
                    let _ =
                        usleep_safe(200 * USEC_PER_MSEC + random_u64_range(100 * USEC_PER_MSEC));
                }
                Err(_) => return,
            }
        };
        let fd = fd.as_fd();

        match page_code {
            PageCode::Page80 => {
                self.do_scsi_page80_inquiry(fd);
            }
            PageCode::Page83 => {
                self.do_scsi_page83_inquiry(fd);
            }
            PageCode::Page83PreSpc3 => {
                if self.do_scsi_page83_prespc3_inquiry(fd).is_none() {
                    self.do_scsi_page83_inquiry(fd);
                }
            }
            // By default, try from best to worst of supported pages: 0x83 then 0x80. Without the list of them do not
            // try anything else. Deny list the device if a specific page should be used for it.
            PageCode::Unspecified => {
                let Some(pages) = self.do_scsi_page0_inquiry(fd) else {
                    return;
                };
                let _ = pages
                    .iter()
                    .any(|p| *p == PAGE_83 && self.do_scsi_page83_inquiry(fd))
                    || pages
                        .iter()
                        .any(|p| *p == PAGE_80 && self.do_scsi_page80_inquiry(fd));
            }
        }
    }
}

fn open_device(devname: &str) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    open(devname, flags, Mode::empty())
}

#[cfg(test)]
#[path = "scsi_serial_tests.rs"]
mod tests;
