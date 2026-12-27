//! Version 3 of the interface to send SCSI commands, `struct sg_io_hdr` of <scsi/sg.h>

use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr::null_mut;

use sd_basic::{Errno, Result};

const SG_IO: libc::Ioctl = 0x2285;
const SG_DXFER_NONE: i32 = -1;
const SG_DXFER_FROM_DEV: i32 = -3;

#[repr(C)]
pub struct SgIoHdr {
    interface_id: i32,
    dxfer_direction: i32,
    cmd_len: u8,
    mx_sb_len: u8,
    iovec_count: u16,
    dxfer_len: u32,
    dxferp: *mut u8,
    cmdp: *const u8,
    sbp: *mut u8,
    timeout: u32,
    flags: u32,
    pack_id: i32,
    usr_ptr: *mut u8,
    pub status: u8,
    pub masked_status: u8,
    pub msg_status: u8,
    pub sb_len_wr: u8,
    pub host_status: u16,
    pub driver_status: u16,
    resid: i32,
    duration: u32,
    pub info: u32,
}

impl SgIoHdr {
    /// Sends a command that reads into `buf`, unless that is empty. Success only means that the status is valid. A
    /// `timeout` of 0 milliseconds is the default one of the kernel.
    pub fn send(
        fd: BorrowedFd,
        cdb: &[u8],
        buf: &mut [u8],
        sense: &mut [u8],
        timeout: u32,
        flags: u32,
    ) -> Result<Self> {
        let mut hdr = Self {
            interface_id: 'S' as i32,
            dxfer_direction: if buf.is_empty() {
                SG_DXFER_NONE
            } else {
                SG_DXFER_FROM_DEV
            },
            cmd_len: cdb.len() as u8,
            mx_sb_len: sense.len() as u8,
            iovec_count: 0,
            dxfer_len: buf.len() as u32,
            dxferp: buf.as_mut_ptr(),
            cmdp: cdb.as_ptr(),
            sbp: sense.as_mut_ptr(),
            timeout,
            flags,
            pack_id: 0,
            usr_ptr: null_mut(),
            status: 0,
            masked_status: 0,
            msg_status: 0,
            sb_len_wr: 0,
            host_status: 0,
            driver_status: 0,
            resid: 0,
            duration: 0,
            info: 0,
        };
        // SAFETY: every pointer is to a buffer of the length given next to it.
        Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), SG_IO, &raw mut hdr) })?;
        Ok(hdr)
    }
}

#[cfg(test)]
#[test]
#[cfg(target_pointer_width = "64")]
fn sg_io_hdr_layout() {
    use std::mem::offset_of;
    assert_eq!(size_of::<SgIoHdr>(), 88);
    assert_eq!(offset_of!(SgIoHdr, usr_ptr), 56);
    assert_eq!(offset_of!(SgIoHdr, info), 80);
}
