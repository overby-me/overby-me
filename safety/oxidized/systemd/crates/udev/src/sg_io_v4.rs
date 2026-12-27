//! Version 4 of the interface to send SCSI commands, `struct sg_io_v4` of <linux/bsg.h>. Not every driver has it.

use std::os::fd::{AsRawFd, BorrowedFd};

use sd_basic::{Errno, Result};

const SG_IO: libc::Ioctl = 0x2285;
const BSG_PROTOCOL_SCSI: u32 = 0;
const BSG_SUB_PROTOCOL_SCSI_CMD: u32 = 0;

#[repr(C)]
#[derive(Default)]
pub struct SgIoV4 {
    guard: i32,
    protocol: u32,
    subprotocol: u32,
    request_len: u32,
    request: u64,
    request_tag: u64,
    request_attr: u32,
    request_priority: u32,
    request_extra: u32,
    max_response_len: u32,
    response: u64,
    dout_iovec_count: u32,
    dout_xfer_len: u32,
    din_iovec_count: u32,
    din_xfer_len: u32,
    dout_xferp: u64,
    din_xferp: u64,
    timeout: u32,
    flags: u32,
    usr_ptr: u64,
    spare_in: u32,
    pub driver_status: u32,
    pub transport_status: u32,
    pub device_status: u32,
    retry_delay: u32,
    info: u32,
    duration: u32,
    pub response_len: u32,
    din_resid: i32,
    dout_resid: i32,
    generated_tag: u64,
    spare_out: u32,
    padding: u32,
}

impl SgIoV4 {
    /// Sends a command that reads into `buf`. Success only means that the status is valid. A `timeout` of 0
    /// milliseconds is the default one of the kernel.
    pub fn send(
        fd: BorrowedFd,
        cdb: &[u8],
        buf: &mut [u8],
        sense: &mut [u8],
        timeout: u32,
    ) -> Result<Self> {
        let mut io = Self {
            guard: 'Q' as i32,
            protocol: BSG_PROTOCOL_SCSI,
            subprotocol: BSG_SUB_PROTOCOL_SCSI_CMD,
            request_len: cdb.len() as u32,
            request: cdb.as_ptr() as u64,
            max_response_len: sense.len() as u32,
            response: sense.as_mut_ptr() as u64,
            din_xfer_len: buf.len() as u32,
            din_xferp: buf.as_mut_ptr() as u64,
            timeout,
            ..Self::default()
        };
        // SAFETY: every pointer is to a buffer of the length given next to it.
        Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), SG_IO, &raw mut io) })?;
        Ok(io)
    }
}

#[cfg(test)]
#[test]
fn sg_io_v4_layout() {
    use std::mem::offset_of;
    assert_eq!(size_of::<SgIoV4>(), 160);
    assert_eq!(offset_of!(SgIoV4, din_xferp), 80);
    assert_eq!(offset_of!(SgIoV4, response_len), 132);
}
