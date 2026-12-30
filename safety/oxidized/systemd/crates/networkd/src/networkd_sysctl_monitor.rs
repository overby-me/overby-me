//! `src/bpf/sysctl-monitor.bpf.c`: a program that the kernel runs whenever somebody writes to a sysctl below net/. It reports what is
//! written, except by ourselves.
//!
//! Upstream's program also compares the old with the new value, in a loop that the verifier does not like without a helper that
//! needs type information. Here [`SysctlWriteEvent::parse`] does that.

use std::os::fd::BorrowedFd;

use sd_bpf::bpf_asm::Assembler;
use sd_bpf::bpf_program::*;

use crate::prelude::*;

pub const BPF_PROG_TYPE_CGROUP_SYSCTL: u32 = 23;
pub const BPF_CGROUP_SYSCTL: u32 = 18;
pub const BPF_MAP_TYPE_CGROUP_ARRAY: u32 = 8;

/// Signed: less than.
const BPF_JSLT: u8 = 0xc0;

const BPF_FUNC_GET_CURRENT_COMM: i32 = 16;
const BPF_FUNC_CURRENT_TASK_UNDER_CGROUP: i32 = 37;
const BPF_FUNC_SYSCTL_GET_NAME: i32 = 101;
const BPF_FUNC_SYSCTL_GET_CURRENT_VALUE: i32 = 102;
const BPF_FUNC_SYSCTL_GET_NEW_VALUE: i32 = 103;

/// `struct sysctl_write_event`, which has to fit on the stack of 512 bytes.
const ERRORCODE: usize = 4;
const PID: usize = 8;
const CGROUP_ID: usize = 16;
const COMM: usize = 24;
const PATH: usize = 40;
const CURRENT: usize = 140;
const NEWVALUE: usize = 300;
const COMM_SIZE: usize = 16;
const PATH_SIZE: usize = 100;
const VALUE_SIZE: usize = 160;
const EVENT_SIZE: usize = 464;

/// Where a member is on the stack.
fn slot(offset: usize) -> i16 {
    offset as i16 - EVENT_SIZE as i16
}

/// `sysctl_monitor()`. The first map has our own cgroup.
pub fn sysctl_monitor_program(
    cgroup_map: BorrowedFd<'_>,
    written_sysctls: BorrowedFd<'_>,
) -> Vec<BpfInsn> {
    const CTX: u8 = BPF_REG_6;
    let mut a = Assembler::new();
    let (allow, send, failed) = (a.label(), a.label(), a.label());

    // Reads are allowed. The first member of struct bpf_sysctl is `write`.
    a.emit(&[
        BpfInsn::mov64_reg(CTX, BPF_REG_1),
        BpfInsn::ldx_mem(BPF_W, BPF_REG_0, CTX, 0),
    ]);
    a.jump_if(BPF_JEQ, BPF_REG_0, 0, allow);

    for offset in (0..EVENT_SIZE).step_by(8) {
        a.emit(&[BpfInsn::st_mem(BPF_DW, BPF_REG_10, slot(offset), 0)]);
    }
    a.emit(&[
        BpfInsn::st_mem(BPF_W, BPF_REG_10, slot(0), 1),
        BpfInsn::call(BPF_FUNC_GET_CURRENT_PID_TGID),
        BpfInsn::alu64_imm(BPF_RSH, BPF_REG_0, 32),
        BpfInsn::stx_mem(BPF_W, BPF_REG_10, BPF_REG_0, slot(PID)),
        BpfInsn::call(BPF_FUNC_GET_CURRENT_CGROUP_ID),
        BpfInsn::stx_mem(BPF_DW, BPF_REG_10, BPF_REG_0, slot(CGROUP_ID)),
    ]);

    a.load_map(BPF_REG_1, cgroup_map);
    a.emit(&[
        BpfInsn::mov32_imm(BPF_REG_2, 0),
        BpfInsn::call(BPF_FUNC_CURRENT_TASK_UNDER_CGROUP),
    ]);
    a.jump32_if(BPF_JSLT, BPF_REG_0, 0, failed);
    a.jump32_if(BPF_JEQ, BPF_REG_0, 1, allow);

    let read = |a: &mut Assembler, function: i32, offset: usize, size: usize| {
        a.emit(&[BpfInsn::mov64_reg(BPF_REG_1, CTX)]);
        a.stack_address(BPF_REG_2, slot(offset));
        a.emit(&[
            BpfInsn::mov32_imm(BPF_REG_3, size as i32),
            BpfInsn::mov32_imm(BPF_REG_4, 0),
            BpfInsn::call(function),
        ]);
        a.jump32_if(BPF_JSLT, BPF_REG_0, 0, failed);
    };
    read(&mut a, BPF_FUNC_SYSCTL_GET_NAME, PATH, PATH_SIZE);
    a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_0, BPF_REG_10, slot(PATH))]);
    a.jump32_if(BPF_JNE, BPF_REG_0, i32::from_ne_bytes(*b"net/"), allow);

    // This fails if the process is gone already, which does not matter.
    a.stack_address(BPF_REG_1, slot(COMM));
    a.emit(&[
        BpfInsn::mov32_imm(BPF_REG_2, COMM_SIZE as i32),
        BpfInsn::call(BPF_FUNC_GET_CURRENT_COMM),
    ]);

    read(
        &mut a,
        BPF_FUNC_SYSCTL_GET_CURRENT_VALUE,
        CURRENT,
        VALUE_SIZE,
    );
    read(&mut a, BPF_FUNC_SYSCTL_GET_NEW_VALUE, NEWVALUE, VALUE_SIZE);
    a.jump(send);

    a.bind(failed);
    a.emit(&[BpfInsn::stx_mem(
        BPF_W,
        BPF_REG_10,
        BPF_REG_0,
        slot(ERRORCODE),
    )]);

    a.bind(send);
    a.load_map(BPF_REG_1, written_sysctls);
    a.stack_address(BPF_REG_2, slot(0));
    a.emit(&[
        BpfInsn::mov32_imm(BPF_REG_3, EVENT_SIZE as i32),
        BpfInsn::mov32_imm(BPF_REG_4, 0),
        BpfInsn::call(BPF_FUNC_RINGBUF_OUTPUT),
    ]);

    a.bind(allow);
    a.return_imm(1);
    a.finish()
}

pub struct SysctlWriteEvent {
    pub pid: i32,
    pub comm: String,
    /// Below /proc/sys/.
    pub path: String,
    pub current: String,
    pub newvalue: String,
}

impl SysctlWriteEvent {
    /// Nothing if the value stays the same. An error from the kernel is returned as `Err(Some(error))`, `None` stands for an event
    /// that is not ours.
    pub fn parse(data: &[u8]) -> std::result::Result<Option<Self>, Option<Errno>> {
        let data: &[u8; EVENT_SIZE] = data.first_chunk().ok_or(None)?;
        let i32_at = |at: usize| {
            data[at..]
                .first_chunk()
                .map_or(0, |b| i32::from_ne_bytes(*b))
        };
        if i32_at(0) != 1 {
            return Err(None);
        }
        if i32_at(ERRORCODE) != 0 {
            return Err(Some(Errno::from_raw(i32_at(ERRORCODE).saturating_abs())));
        }
        let text = |at: usize, size: usize| {
            let bytes = data[at..at + size]
                .split(|b| *b == 0)
                .next()
                .unwrap_or_default();
            String::from_utf8_lossy(bytes).into_owned()
        };
        // The kernel and programs add a newline.
        let value = |at| {
            text(at, VALUE_SIZE)
                .trim_end_matches(['\n', '\r', ' ', '\t'])
                .to_owned()
        };
        let (current, newvalue) = (value(CURRENT), value(NEWVALUE));
        if current == newvalue {
            return Ok(None);
        }
        Ok(Some(Self {
            pid: i32_at(PID),
            comm: text(COMM, COMM_SIZE),
            path: text(PATH, PATH_SIZE),
            current,
            newvalue,
        }))
    }
}

#[cfg(test)]
#[path = "tests/networkd_sysctl_monitor_oracle.rs"]
mod oracle;
