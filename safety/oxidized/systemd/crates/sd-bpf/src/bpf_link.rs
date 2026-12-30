//! `src/shared/bpf-link.c`: attachments that last as long as their descriptor.

use std::ffi::CStr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

use sd_basic::fdset::FdSet;
use sd_basic::fileio::read_one_line_file;
use sd_basic::memory_util::Plain;
use sd_basic::parse_util::safe_atou;
use sd_basic::serialize::serialize_fd;
use sd_basic::{Errno, Result};

use crate::bpf_program::{
    BPF_LINK_CREATE, BPF_LSM_MAC, BPF_PERF_EVENT, BPF_RAW_TRACEPOINT_OPEN, bpf_fd,
};

/// For `BPF_LINK_CREATE`
#[repr(C)]
#[derive(Default)]
struct AttrLinkCreate {
    prog_fd: u32,
    target_fd: u32,
    attach_type: u32,
    flags: u32,
}

/// For `BPF_RAW_TRACEPOINT_OPEN`
#[repr(C)]
#[derive(Default)]
struct AttrRawTracepoint {
    name: u64,
    prog_fd: u32,
    pad: u32,
}

/// The first members of `struct bpf_link_info`, up to those of tracing links, which LSM ones are.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LinkInfo {
    pub link_type: u32,
    pub id: u32,
    pub prog_id: u32,
    pub pad: u32,
    pub attach_type: u32,
}

// SAFETY: only numbers.
unsafe impl Plain for LinkInfo {}

pub fn bpf_program_attach_cgroup(
    prog: BorrowedFd<'_>,
    cgroup_fd: BorrowedFd<'_>,
    attach_type: u32,
) -> Result<OwnedFd> {
    let mut attr = AttrLinkCreate {
        prog_fd: prog.as_raw_fd() as u32,
        target_fd: cgroup_fd.as_raw_fd() as u32,
        attach_type,
        flags: 0,
    };
    // SAFETY: the structure for this command, without addresses.
    unsafe { bpf_fd(BPF_LINK_CREATE, &mut attr) }
}

/// The program knows the hook since it was loaded.
pub fn bpf_program_attach_lsm(prog: BorrowedFd<'_>) -> Result<OwnedFd> {
    let prog_fd = prog.as_raw_fd() as u32;
    let mut attr = AttrLinkCreate {
        prog_fd,
        attach_type: BPF_LSM_MAC,
        ..Default::default()
    };
    // SAFETY: the structure for this command, without addresses.
    match unsafe { bpf_fd(BPF_LINK_CREATE, &mut attr) } {
        // Kernels before 6.0 only know the old way.
        Err(Errno::EINVAL) => {
            let mut attr = AttrRawTracepoint {
                prog_fd,
                ..Default::default()
            };
            // SAFETY: the structure for this command, without a name.
            unsafe { bpf_fd(BPF_RAW_TRACEPOINT_OPEN, &mut attr) }
        }
        r => r,
    }
}

/// `struct perf_event_attr`, version 0. The rest is 0.
#[repr(C)]
#[derive(Default)]
struct PerfEventAttr {
    event_type: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    /// The name of the function.
    config1: u64,
    /// The offset of the instruction.
    config2: u64,
}

const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;
const PERF_EVENT_IOC_ENABLE: libc::c_ulong = 0x2400;

/// Runs the program whenever the kernel enters `function`. Needs kernel 5.17, before that there are no such links.
pub fn bpf_program_attach_kprobe(prog: BorrowedFd<'_>, function: &CStr) -> Result<OwnedFd> {
    let event_type = read_one_line_file("/sys/bus/event_source/devices/kprobe/type")?;
    let mut attr = PerfEventAttr {
        event_type: safe_atou(&event_type)?,
        size: size_of::<PerfEventAttr>() as u32,
        config1: function.as_ptr() as u64,
        ..Default::default()
    };
    // SAFETY: the kernel gets the size of the structure, and the name lives longer than the call.
    let fd = Errno::result(unsafe {
        libc::syscall(
            libc::SYS_perf_event_open,
            &raw mut attr,
            -1,
            0,
            -1,
            PERF_FLAG_FD_CLOEXEC,
        )
    })?;
    // SAFETY: the descriptor is new.
    let perf = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
    let mut link = AttrLinkCreate {
        prog_fd: prog.as_raw_fd() as u32,
        target_fd: perf.as_raw_fd() as u32,
        attach_type: BPF_PERF_EVENT,
        flags: 0,
    };
    // SAFETY: the structure for this command, without addresses.
    let link = unsafe { bpf_fd(BPF_LINK_CREATE, &mut link)? };
    // SAFETY: takes no argument. The link keeps the event.
    Errno::result(unsafe { libc::ioctl(perf.as_raw_fd(), PERF_EVENT_IOC_ENABLE, 0) })?;
    Ok(link)
}

/// Whether the kernel supports links for this kind of program. One that does complains about the
/// cgroup.
pub fn bpf_can_link_program(prog: BorrowedFd<'_>, attach_type: u32) -> bool {
    let mut attr = AttrLinkCreate {
        prog_fd: prog.as_raw_fd() as u32,
        target_fd: -1i32 as u32,
        attach_type,
        flags: 0,
    };
    // SAFETY: the structure for this command, without addresses.
    let r = unsafe { bpf_fd(BPF_LINK_CREATE, &mut attr) };
    r.err() == Some(Errno::EBADF)
}

pub fn bpf_can_link_lsm_program(prog: BorrowedFd<'_>) -> bool {
    bpf_program_attach_lsm(prog).is_ok()
}

/// `ENOENT` if there is no link.
pub fn bpf_serialize_link(
    f: &mut String,
    fds: &mut FdSet,
    key: &str,
    link: Option<&OwnedFd>,
) -> Result {
    serialize_fd(f, fds, key, link.ok_or(Errno::ENOENT)?.as_fd()).map(drop)
}
