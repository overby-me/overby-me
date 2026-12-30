//! `src/shared/bpf-program.c`: BPF programs assembled by hand, and maps.

use std::ffi::CString;
use std::mem::size_of;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::OnceLock;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::escape::{UnescapeFlags, cescape, cunescape};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fdset::FdSet;
use sd_basic::memory_util::Plain;
use sd_basic::parse_util::parse_fd;
use sd_basic::path_util::path_equal;
use sd_basic::serialize::serialize_item_format;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};

// Everything below is the ABI of linux/bpf.h.

pub const BPF_MAP_CREATE: i32 = 0;
pub const BPF_MAP_LOOKUP_ELEM: i32 = 1;
pub const BPF_MAP_UPDATE_ELEM: i32 = 2;
pub const BPF_MAP_DELETE_ELEM: i32 = 3;
pub const BPF_PROG_LOAD: i32 = 5;
pub const BPF_OBJ_PIN: i32 = 6;
pub const BPF_OBJ_GET: i32 = 7;
pub const BPF_PROG_ATTACH: i32 = 8;
pub const BPF_PROG_DETACH: i32 = 9;
pub const BPF_MAP_GET_FD_BY_ID: i32 = 14;
pub const BPF_OBJ_GET_INFO_BY_FD: i32 = 15;
pub const BPF_RAW_TRACEPOINT_OPEN: i32 = 17;
pub const BPF_MAP_FREEZE: i32 = 22;
pub const BPF_LINK_CREATE: i32 = 28;
pub const BPF_LINK_GET_FD_BY_ID: i32 = 30;
pub const BPF_TOKEN_CREATE: i32 = 36;

pub const BPF_MAP_TYPE_HASH: u32 = 1;
pub const BPF_MAP_TYPE_ARRAY: u32 = 2;
pub const BPF_MAP_TYPE_LPM_TRIE: u32 = 11;
pub const BPF_MAP_TYPE_HASH_OF_MAPS: u32 = 13;
pub const BPF_MAP_TYPE_RINGBUF: u32 = 27;

pub const BPF_PROG_TYPE_UNSPEC: u32 = 0;
pub const BPF_PROG_TYPE_KPROBE: u32 = 2;
pub const BPF_PROG_TYPE_CGROUP_SKB: u32 = 8;
pub const BPF_PROG_TYPE_CGROUP_SOCK: u32 = 9;
pub const BPF_PROG_TYPE_CGROUP_DEVICE: u32 = 15;
pub const BPF_PROG_TYPE_CGROUP_SOCK_ADDR: u32 = 18;
pub const BPF_PROG_TYPE_LSM: u32 = 29;

pub const BPF_CGROUP_INET_INGRESS: u32 = 0;
pub const BPF_CGROUP_INET_EGRESS: u32 = 1;
pub const BPF_CGROUP_INET_SOCK_CREATE: u32 = 2;
pub const BPF_CGROUP_DEVICE: u32 = 6;
pub const BPF_CGROUP_INET4_BIND: u32 = 8;
pub const BPF_CGROUP_INET6_BIND: u32 = 9;
pub const BPF_LSM_MAC: u32 = 27;
pub const BPF_PERF_EVENT: u32 = 41;

pub const BPF_F_ALLOW_OVERRIDE: u32 = 1 << 0;
pub const BPF_F_ALLOW_MULTI: u32 = 1 << 1;
pub const BPF_F_SLEEPABLE: u32 = 1 << 4;
pub const BPF_F_NO_PREALLOC: u32 = 1 << 0;
pub const BPF_F_RDONLY_PROG: u32 = 1 << 7;
pub const BPF_F_MMAPABLE: u32 = 1 << 10;

pub const BPF_OBJ_NAME_LEN: usize = 16;

// Instruction classes
pub const BPF_LD: u8 = 0x00;
pub const BPF_LDX: u8 = 0x01;
pub const BPF_ST: u8 = 0x02;
pub const BPF_STX: u8 = 0x03;
pub const BPF_ALU: u8 = 0x04;
pub const BPF_JMP: u8 = 0x05;
pub const BPF_JMP32: u8 = 0x06;
pub const BPF_ALU64: u8 = 0x07;

// Sizes
pub const BPF_W: u8 = 0x00;
pub const BPF_H: u8 = 0x08;
pub const BPF_B: u8 = 0x10;
pub const BPF_DW: u8 = 0x18;

// Modes
pub const BPF_IMM: u8 = 0x00;
pub const BPF_MEM: u8 = 0x60;
pub const BPF_ATOMIC: u8 = 0xc0;

// Operand sources
pub const BPF_K: u8 = 0x00;
pub const BPF_X: u8 = 0x08;

// Arithmetic
pub const BPF_ADD: u8 = 0x00;
pub const BPF_SUB: u8 = 0x10;
pub const BPF_OR: u8 = 0x40;
pub const BPF_AND: u8 = 0x50;
pub const BPF_LSH: u8 = 0x60;
pub const BPF_RSH: u8 = 0x70;
pub const BPF_MOV: u8 = 0xb0;
pub const BPF_END: u8 = 0xd0;
pub const BPF_TO_BE: u8 = 0x08;

// Jumps
pub const BPF_JA: u8 = 0x00;
pub const BPF_JEQ: u8 = 0x10;
pub const BPF_JGT: u8 = 0x20;
pub const BPF_JGE: u8 = 0x30;
pub const BPF_JSET: u8 = 0x40;
pub const BPF_JNE: u8 = 0x50;
pub const BPF_CALL: u8 = 0x80;
pub const BPF_EXIT: u8 = 0x90;
pub const BPF_JLT: u8 = 0xa0;

pub const BPF_REG_0: u8 = 0;
pub const BPF_REG_1: u8 = 1;
pub const BPF_REG_2: u8 = 2;
pub const BPF_REG_3: u8 = 3;
pub const BPF_REG_4: u8 = 4;
pub const BPF_REG_5: u8 = 5;
pub const BPF_REG_6: u8 = 6;
pub const BPF_REG_7: u8 = 7;
pub const BPF_REG_8: u8 = 8;
pub const BPF_REG_9: u8 = 9;
/// The frame pointer.
pub const BPF_REG_10: u8 = 10;

pub const BPF_FUNC_MAP_LOOKUP_ELEM: i32 = 1;
pub const BPF_FUNC_MAP_UPDATE_ELEM: i32 = 2;
pub const BPF_FUNC_MAP_DELETE_ELEM: i32 = 3;
pub const BPF_FUNC_GET_CURRENT_PID_TGID: i32 = 14;
pub const BPF_FUNC_SKB_LOAD_BYTES: i32 = 26;
pub const BPF_FUNC_GET_CURRENT_CGROUP_ID: i32 = 80;
pub const BPF_FUNC_PROBE_READ_KERNEL: i32 = 113;
pub const BPF_FUNC_RINGBUF_OUTPUT: i32 = 130;
pub const BPF_FUNC_GET_CURRENT_TASK_BTF: i32 = 158;

pub const BPF_PSEUDO_MAP_FD: u8 = 1;
pub const BPF_PSEUDO_MAP_VALUE: u8 = 2;
pub const BPF_PSEUDO_KFUNC_CALL: u8 = 2;

/// `struct bpf_insn`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct BpfInsn {
    pub code: u8,
    /// Destination register in the lower, source register in the upper half.
    pub registers: u8,
    pub off: i16,
    pub imm: i32,
}

/// The macros of linux/bpf_insn.h.
impl BpfInsn {
    pub const fn raw(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> Self {
        // The two halves are bit fields in C, whose order depends on the byte order.
        let registers = if cfg!(target_endian = "little") {
            dst | src << 4
        } else {
            src | dst << 4
        };
        Self {
            code,
            registers,
            off,
            imm,
        }
    }

    pub const fn mov64_reg(dst: u8, src: u8) -> Self {
        Self::raw(BPF_ALU64 | BPF_MOV | BPF_X, dst, src, 0, 0)
    }

    pub const fn mov32_reg(dst: u8, src: u8) -> Self {
        Self::raw(BPF_ALU | BPF_MOV | BPF_X, dst, src, 0, 0)
    }

    pub const fn mov64_imm(dst: u8, imm: i32) -> Self {
        Self::raw(BPF_ALU64 | BPF_MOV | BPF_K, dst, 0, 0, imm)
    }

    pub const fn mov32_imm(dst: u8, imm: i32) -> Self {
        Self::raw(BPF_ALU | BPF_MOV | BPF_K, dst, 0, 0, imm)
    }

    pub const fn alu64_reg(op: u8, dst: u8, src: u8) -> Self {
        Self::raw(BPF_ALU64 | op | BPF_X, dst, src, 0, 0)
    }

    pub const fn alu64_imm(op: u8, dst: u8, imm: i32) -> Self {
        Self::raw(BPF_ALU64 | op | BPF_K, dst, 0, 0, imm)
    }

    pub const fn alu32_imm(op: u8, dst: u8, imm: i32) -> Self {
        Self::raw(BPF_ALU | op | BPF_K, dst, 0, 0, imm)
    }

    /// `dst = *(size *) (src + off)`
    pub const fn ldx_mem(size: u8, dst: u8, src: u8, off: i16) -> Self {
        Self::raw(BPF_LDX | size | BPF_MEM, dst, src, off, 0)
    }

    /// `*(size *) (dst + off) = src`
    pub const fn stx_mem(size: u8, dst: u8, src: u8, off: i16) -> Self {
        Self::raw(BPF_STX | size | BPF_MEM, dst, src, off, 0)
    }

    /// `*(size *) (dst + off) = imm`
    pub const fn st_mem(size: u8, dst: u8, off: i16, imm: i32) -> Self {
        Self::raw(BPF_ST | size | BPF_MEM, dst, 0, off, imm)
    }

    /// `lock *(size *) (dst + off) += src`
    pub const fn stx_xadd(size: u8, dst: u8, src: u8, off: i16) -> Self {
        Self::raw(BPF_STX | size | BPF_ATOMIC, dst, src, off, BPF_ADD as i32)
    }

    pub const fn jmp_reg(op: u8, dst: u8, src: u8, off: i16) -> Self {
        Self::raw(BPF_JMP | op | BPF_X, dst, src, off, 0)
    }

    pub const fn jmp32_reg(op: u8, dst: u8, src: u8, off: i16) -> Self {
        Self::raw(BPF_JMP32 | op | BPF_X, dst, src, off, 0)
    }

    pub const fn jmp_imm(op: u8, dst: u8, imm: i32, off: i16) -> Self {
        Self::raw(BPF_JMP | op | BPF_K, dst, 0, off, imm)
    }

    pub const fn jmp32_imm(op: u8, dst: u8, imm: i32, off: i16) -> Self {
        Self::raw(BPF_JMP32 | op | BPF_K, dst, 0, off, imm)
    }

    pub const fn jmp_a(off: i16) -> Self {
        Self::raw(BPF_JMP | BPF_JA, 0, 0, off, 0)
    }

    pub const fn call(func: i32) -> Self {
        Self::raw(BPF_JMP | BPF_CALL, 0, 0, 0, func)
    }

    /// A function of the kernel, by its number in the type information.
    pub const fn call_kfunc(btf_id: u32) -> Self {
        Self::raw(
            BPF_JMP | BPF_CALL,
            0,
            BPF_PSEUDO_KFUNC_CALL,
            0,
            btf_id as i32,
        )
    }

    pub const fn exit() -> Self {
        Self::raw(BPF_JMP | BPF_EXIT, 0, 0, 0, 0)
    }

    /// Two instructions. `src` says what the 64 bits stand for.
    pub const fn ld_imm64_raw(dst: u8, src: u8, low: i32, high: i32) -> [Self; 2] {
        [
            Self::raw(BPF_LD | BPF_DW | BPF_IMM, dst, src, 0, low),
            Self::raw(0, 0, 0, 0, high),
        ]
    }

    pub const fn ld_map_fd(dst: u8, map_fd: RawFd) -> [Self; 2] {
        Self::ld_imm64_raw(dst, BPF_PSEUDO_MAP_FD, map_fd, 0)
    }
}

const BPF_CGROUP_ATTACH_TYPE_TABLE: [(u32, &str); 18] = [
    (BPF_CGROUP_INET_INGRESS, "ingress"),
    (BPF_CGROUP_INET_EGRESS, "egress"),
    (BPF_CGROUP_INET_SOCK_CREATE, "sock_create"),
    (3, "sock_ops"),
    (BPF_CGROUP_DEVICE, "device"),
    (BPF_CGROUP_INET4_BIND, "bind4"),
    (BPF_CGROUP_INET6_BIND, "bind6"),
    (10, "connect4"),
    (11, "connect6"),
    (12, "post_bind4"),
    (13, "post_bind6"),
    (14, "sendmsg4"),
    (15, "sendmsg6"),
    (18, "sysctl"),
    (19, "recvmsg4"),
    (20, "recvmsg6"),
    (21, "getsockopt"),
    (22, "setsockopt"),
];

pub fn bpf_cgroup_attach_type_to_string(attach_type: u32) -> Option<&'static str> {
    BPF_CGROUP_ATTACH_TYPE_TABLE
        .iter()
        .find(|(t, _)| *t == attach_type)
        .map(|(_, s)| *s)
}

pub fn bpf_cgroup_attach_type_from_string(s: &str) -> Option<u32> {
    BPF_CGROUP_ATTACH_TYPE_TABLE
        .iter()
        .find(|(_, n)| *n == s)
        .map(|(t, _)| *t)
}

// The members of `union bpf_attr`. The kernel takes any size, and what is not passed as 0. It
// rejects garbage in padding, so all of it is explicit.

#[repr(C)]
#[derive(Default)]
pub struct AttrMapCreate {
    pub map_type: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub max_entries: u32,
    pub map_flags: u32,
    pub inner_map_fd: u32,
    pub numa_node: u32,
    pub map_name: [u8; BPF_OBJ_NAME_LEN],
}

#[repr(C)]
#[derive(Default)]
struct AttrMapElem {
    map_fd: u32,
    pad: u32,
    key: u64,
    value: u64,
    flags: u64,
}

#[repr(C)]
#[derive(Default)]
pub struct AttrProgLoad {
    pub prog_type: u32,
    pub insn_cnt: u32,
    pub insns: u64,
    pub license: u64,
    pub log_level: u32,
    pub log_size: u32,
    pub log_buf: u64,
    pub kern_version: u32,
    pub prog_flags: u32,
    pub prog_name: [u8; BPF_OBJ_NAME_LEN],
    pub prog_ifindex: u32,
    pub expected_attach_type: u32,
    pub prog_btf_fd: u32,
    pub func_info_rec_size: u32,
    pub func_info: u64,
    pub func_info_cnt: u32,
    pub line_info_rec_size: u32,
    pub line_info: u64,
    pub line_info_cnt: u32,
    pub attach_btf_id: u32,
}

#[repr(C)]
#[derive(Default)]
struct AttrObj {
    pathname: u64,
    bpf_fd: u32,
    file_flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct AttrAttach {
    target_fd: u32,
    attach_bpf_fd: u32,
    attach_type: u32,
    attach_flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct AttrInfo {
    bpf_fd: u32,
    info_len: u32,
    info: u64,
}

/// The syscall.
///
/// # Safety
/// `attr` is the structure for this command, and all addresses in it are right, also those that the kernel writes to.
pub unsafe fn bpf<T>(cmd: i32, attr: &mut T) -> Result<i32> {
    // SAFETY: the size of the attributes is passed along, and the caller vouches for their content.
    let r = unsafe { libc::syscall(libc::SYS_bpf, cmd, std::ptr::from_mut(attr), size_of::<T>()) };
    match Errno::result(r) {
        Ok(r) => Ok(r as i32),
        // ENOTSUPP, which the kernel sometimes forgets to translate, see bpf_get_error_translated().
        Err(_) if std::io::Error::last_os_error().raw_os_error() == Some(524) => {
            Err(Errno::EOPNOTSUPP)
        }
        Err(e) => Err(e),
    }
}

/// For the commands that return a new descriptor.
///
/// # Safety
/// As with [`bpf`], and the command is one of these.
pub unsafe fn bpf_fd<T>(cmd: i32, attr: &mut T) -> Result<OwnedFd> {
    // SAFETY: the caller vouches for the same.
    let fd = unsafe { bpf(cmd, attr) }?;
    // SAFETY: the kernel just made it for us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn ptr<T: ?Sized>(p: &T) -> u64 {
    std::ptr::from_ref(p).cast::<u8>() as u64
}

/// Whether BPF can be used at all, and otherwise why not. The answer is remembered.
pub fn bpf_program_supported() -> Result {
    static CACHED: OnceLock<Result> = OnceLock::new();
    *CACHED.get_or_init(|| {
        // One type stands for all that exist since kernel 5.4, our baseline.
        let mut program = bpf_program_new(BPF_PROG_TYPE_CGROUP_SKB, None).map_err(|e| {
            log_debug_errno!(e, "Can't allocate CGROUP SKB BPF program, assuming BPF is not supported")
        })?;
        bpf_program_add_instructions(&mut program, &[BpfInsn::mov64_imm(BPF_REG_0, 1), BpfInsn::exit()]).map_err(
            |e| {
                log_debug_errno!(
                    e,
                    "Can't add trivial instructions to CGROUP SKB BPF program, assuming BPF is not supported"
                )
            },
        )?;
        bpf_program_load_kernel(&mut program, None).map_err(|e| {
            log_debug_errno!(e, "Can't load kernel CGROUP SKB BPF program, assuming BPF is not supported")
        })?;

        // Without CONFIG_CGROUP_BPF such programs can be created, but not attached. Then this call
        // fails with EINVAL before it looks at the descriptors.
        let mut attr = AttrAttach {
            attach_type: BPF_CGROUP_INET_EGRESS,
            target_fd: -libc::EBADF as u32,
            attach_bpf_fd: -libc::EBADF as u32,
            ..Default::default()
        };
        // SAFETY: the structure for this command, without addresses.
        match unsafe { bpf(BPF_PROG_DETACH, &mut attr) } {
            Err(Errno::EBADF) => Ok(()),
            Err(e) => Err(log_debug_errno!(e, "Didn't get EBADF from invalid BPF_PROG_DETACH call")),
            Ok(_) => {
                log_debug!(
                    "Wut? Kernel accepted our invalid BPF_PROG_DETACH call? Something is weird, assuming BPF is broken and hence not supported."
                );
                Err(Errno::EBADE)
            }
        }
    })
}

/// Code, the program loaded from it, and its attachment to a cgroup. Any of these may be missing.
#[derive(Debug)]
pub struct BpfProgram {
    pub kernel_fd: Option<OwnedFd>,
    pub prog_type: u32,
    pub prog_name: Option<String>,
    pub instructions: Vec<BpfInsn>,
    /// The cgroup it is attached to. It is detached when this is dropped.
    pub attached_path: Option<String>,
    pub attached_type: u32,
    pub attached_flags: u32,
}

impl Drop for BpfProgram {
    /// Closing the last descriptor does not detach the program from its cgroup, which would then
    /// hold on to it for as long as it exists.
    fn drop(&mut self) {
        let _ = bpf_program_cgroup_detach(self);
    }
}

pub fn bpf_program_new(prog_type: u32, prog_name: Option<&str>) -> Result<BpfProgram> {
    if prog_name.is_some_and(|n| n.len() >= BPF_OBJ_NAME_LEN) {
        return Err(Errno::ENAMETOOLONG);
    }
    Ok(BpfProgram {
        kernel_fd: None,
        prog_type,
        prog_name: prog_name.map(str::to_owned),
        instructions: Vec::new(),
        attached_path: None,
        attached_type: 0,
        attached_flags: 0,
    })
}

/// The first members of `struct bpf_prog_info`, which is as much as the kernel then fills in.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ProgInfo {
    pub prog_type: u32,
    pub id: u32,
}

// SAFETY: only numbers.
unsafe impl Plain for ProgInfo {}

/// The first members of `struct bpf_map_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MapInfo {
    pub map_type: u32,
    pub id: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub max_entries: u32,
    pub map_flags: u32,
}

// SAFETY: only numbers.
unsafe impl Plain for MapInfo {}

/// `T` has to be a prefix of the info structure for this kind of object.
pub fn bpf_obj_get_info_by_fd<T: Plain + Default>(fd: BorrowedFd<'_>) -> Result<T> {
    let mut info = T::default();
    let mut attr = AttrInfo {
        bpf_fd: fd.as_raw_fd() as u32,
        info_len: size_of::<T>() as u32,
        info: std::ptr::from_mut(&mut info) as u64,
    };
    // SAFETY: the structure for this command. The kernel writes at most as much as there is room, and all contents are valid.
    unsafe { bpf(BPF_OBJ_GET_INFO_BY_FD, &mut attr)? };
    Ok(info)
}

/// A program somebody else pinned.
pub fn bpf_program_new_from_bpffs_path(path: &str) -> Result<BpfProgram> {
    let mut p = bpf_program_new(BPF_PROG_TYPE_UNSPEC, None)?;
    bpf_program_load_from_bpf_fs(&mut p, path)?;
    p.prog_type = bpf_obj_get_info_by_fd::<ProgInfo>(p.fd()?)?.prog_type;
    Ok(p)
}

impl BpfProgram {
    pub fn fd(&self) -> Result<BorrowedFd<'_>> {
        self.kernel_fd.as_ref().map(AsFd::as_fd).ok_or(Errno::EBADF)
    }
}

/// `EBUSY` once the program is loaded.
pub fn bpf_program_add_instructions(p: &mut BpfProgram, instructions: &[BpfInsn]) -> Result {
    if p.kernel_fd.is_some() {
        return Err(Errno::EBUSY);
    }
    p.instructions.extend_from_slice(instructions);
    Ok(())
}

pub fn object_name(name: &str) -> [u8; BPF_OBJ_NAME_LEN] {
    let mut n = [0; BPF_OBJ_NAME_LEN];
    for (to, from) in n[..BPF_OBJ_NAME_LEN - 1].iter_mut().zip(name.bytes()) {
        *to = from;
    }
    n
}

/// Does nothing if the program is loaded already. The verifier writes to `log_buf`.
pub fn bpf_program_load_kernel(p: &mut BpfProgram, log_buf: Option<&mut [u8]>) -> Result {
    if p.kernel_fd.is_some() {
        if let Some(b) = log_buf {
            b.fill(0);
        }
        return Ok(());
    }
    let mut attr = AttrProgLoad {
        prog_type: p.prog_type,
        insns: ptr(p.instructions.as_slice()),
        insn_cnt: p.instructions.len() as u32,
        license: ptr(c"GPL"),
        prog_name: object_name(p.prog_name.as_deref().unwrap_or_default()),
        ..Default::default()
    };
    if let Some(b) = log_buf {
        attr.log_level = 1;
        attr.log_size = b.len() as u32;
        attr.log_buf = b.as_mut_ptr() as u64;
    }
    // SAFETY: the structure for this command, in which the lengths are those of slices that are still borrowed.
    p.kernel_fd = Some(unsafe { bpf_fd(BPF_PROG_LOAD, &mut attr)? });
    Ok(())
}

/// How to load a program that is tied to a kind of hook.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProgramSpec<'a> {
    pub prog_type: u32,
    /// Only for debugging, cut off if it is too long.
    pub name: &'a str,
    pub expected_attach_type: u32,
    /// The number of the hook in the type information of the kernel, for LSM programs.
    pub attach_btf_id: u32,
    pub flags: u32,
}

/// Loads a program. If the verifier refuses it, what it says is logged at debug level.
pub fn bpf_prog_load(spec: &ProgramSpec, instructions: &[BpfInsn]) -> Result<OwnedFd> {
    let mut attr = AttrProgLoad {
        prog_type: spec.prog_type,
        insns: ptr(instructions),
        insn_cnt: instructions.len() as u32,
        license: ptr(c"GPL"),
        prog_flags: spec.flags,
        prog_name: object_name(spec.name),
        expected_attach_type: spec.expected_attach_type,
        attach_btf_id: spec.attach_btf_id,
        ..Default::default()
    };
    // SAFETY: the structure for this command, with the length of a slice that is still borrowed.
    unsafe { bpf_fd(BPF_PROG_LOAD, &mut attr) }.inspect_err(|_| {
        let mut log = vec![0u8; 256 * 1024];
        attr.log_level = 1;
        attr.log_size = log.len() as u32;
        attr.log_buf = log.as_mut_ptr() as u64;
        // Fails again, or runs out of space for the messages.
        // SAFETY: as above, and the kernel writes no more to the log than it is large.
        let _ = unsafe { bpf_fd(BPF_PROG_LOAD, &mut attr) };
        let text = log.split(|b| *b == 0).next().unwrap_or_default();
        for line in String::from_utf8_lossy(text).lines() {
            log_debug!("BPF verifier, {}: {line}", spec.name);
        }
    })
}

fn path_cstring(path: &str) -> Result<CString> {
    CString::new(path).ok().ok_or(Errno::EINVAL)
}

/// `EBUSY` if there is a program already.
pub fn bpf_program_load_from_bpf_fs(p: &mut BpfProgram, path: &str) -> Result {
    if p.kernel_fd.is_some() {
        return Err(Errno::EBUSY);
    }
    p.kernel_fd = Some(bpf_obj_get(path)?);
    Ok(())
}

/// Any object that was pinned in the BPF file system: a program, a map or a link.
pub fn bpf_obj_get(path: &str) -> Result<OwnedFd> {
    let path = path_cstring(path)?;
    let mut attr = AttrObj {
        pathname: ptr(path.as_c_str()),
        ..Default::default()
    };
    // SAFETY: the structure for this command, with a path that ends with a zero.
    unsafe { bpf_fd(BPF_OBJ_GET, &mut attr) }
}

fn open_cgroup(path: &str) -> Result<OwnedFd> {
    open(
        path,
        OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
}

/// Loads the program if necessary. `path` is a directory of the cgroup file system. `EBUSY` if it
/// is attached to somewhere else.
pub fn bpf_program_cgroup_attach(
    p: &mut BpfProgram,
    attach_type: u32,
    path: &str,
    flags: u32,
) -> Result {
    if ![0, BPF_F_ALLOW_OVERRIDE, BPF_F_ALLOW_MULTI].contains(&flags) {
        return Err(Errno::EINVAL);
    }
    if let Some(attached) = &p.attached_path {
        if !path_equal(attached, path)
            || p.attached_type != attach_type
            || p.attached_flags != flags
        {
            return Err(Errno::EBUSY);
        }
        // With this flag somebody else could have replaced our program by now, so do it again.
        if flags != BPF_F_ALLOW_OVERRIDE {
            return Ok(());
        }
    }

    bpf_program_load_kernel(p, None)?;
    let fd = open_cgroup(path)?;
    let mut attr = AttrAttach {
        target_fd: fd.as_raw_fd() as u32,
        attach_bpf_fd: p.fd()?.as_raw_fd() as u32,
        attach_type,
        attach_flags: flags,
    };
    // SAFETY: the structure for this command, without addresses.
    unsafe { bpf(BPF_PROG_ATTACH, &mut attr)? };

    p.attached_path = Some(path.to_owned());
    p.attached_type = attach_type;
    p.attached_flags = flags;
    Ok(())
}

/// `EUNATCH` if it is not attached.
pub fn bpf_program_cgroup_detach(p: &mut BpfProgram) -> Result {
    let path = p.attached_path.as_deref().ok_or(Errno::EUNATCH)?;
    match open_cgroup(path) {
        // The kernel did it when the cgroup was removed.
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(e),
        Ok(fd) => {
            let mut attr = AttrAttach {
                target_fd: fd.as_raw_fd() as u32,
                attach_bpf_fd: p.fd()?.as_raw_fd() as u32,
                attach_type: p.attached_type,
                attach_flags: 0,
            };
            // SAFETY: the structure for this command, without addresses.
            unsafe { bpf(BPF_PROG_DETACH, &mut attr)? };
        }
    }
    p.attached_path = None;
    Ok(())
}

fn map_name(name: &str) -> [u8; BPF_OBJ_NAME_LEN] {
    object_name(
        &name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>(),
    )
}

/// The name only is for debugging. It is shortened, and characters the kernel does not like are
/// replaced.
pub fn bpf_map_new(
    name: &str,
    map_type: u32,
    key_size: usize,
    value_size: usize,
    max_entries: usize,
    flags: u32,
) -> Result<OwnedFd> {
    let mut attr = AttrMapCreate {
        map_type,
        key_size: key_size as u32,
        value_size: value_size as u32,
        max_entries: max_entries as u32,
        map_flags: flags,
        map_name: map_name(name),
        ..Default::default()
    };
    // SAFETY: the structure for this command, without addresses.
    unsafe { bpf_fd(BPF_MAP_CREATE, &mut attr) }
}

/// A map from numbers to maps like `inner`.
pub fn bpf_map_new_of_maps(
    name: &str,
    key_size: usize,
    inner: BorrowedFd<'_>,
    max_entries: usize,
) -> Result<OwnedFd> {
    let mut attr = AttrMapCreate {
        map_type: BPF_MAP_TYPE_HASH_OF_MAPS,
        key_size: key_size as u32,
        value_size: size_of::<u32>() as u32,
        max_entries: max_entries as u32,
        inner_map_fd: inner.as_raw_fd() as u32,
        map_name: map_name(name),
        ..Default::default()
    };
    // SAFETY: the structure for this command, without addresses.
    unsafe { bpf_fd(BPF_MAP_CREATE, &mut attr) }
}

/// The kernel is not told how large key and value are, and goes by the sizes that the map was created with. `EINVAL` if these are others.
///
/// # Safety
/// `value` is an address and how many bytes the kernel may read there, or write to for `BPF_MAP_LOOKUP_ELEM`.
unsafe fn map_elem<K: ?Sized>(
    cmd: i32,
    fd: BorrowedFd<'_>,
    key: &K,
    value: Option<(u64, usize)>,
) -> Result {
    let info: MapInfo = bpf_obj_get_info_by_fd(fd)?;
    // For a lookup in one of these there is a value for each CPU.
    const PER_CPU: [u32; 4] = [5, 6, 10, 21];
    if PER_CPU.contains(&info.map_type)
        || size_of_val(key) != info.key_size as usize
        || value.is_some_and(|(_, size)| size != info.value_size as usize)
    {
        return Err(Errno::EINVAL);
    }
    let mut attr = AttrMapElem {
        map_fd: fd.as_raw_fd() as u32,
        key: ptr(key),
        value: value.map_or(0, |(address, _)| address),
        ..Default::default()
    };
    // SAFETY: the structure for these commands. The key has the right size, and so has the value, for which the caller vouches.
    unsafe { bpf(cmd, &mut attr).map(drop) }
}

/// Key and value have to be of the sizes the map was created with.
pub fn bpf_map_update_element<K: ?Sized, V: ?Sized>(
    fd: BorrowedFd<'_>,
    key: &K,
    value: &V,
) -> Result {
    let value = Some((ptr(value), size_of_val(value)));
    // SAFETY: the kernel only reads it.
    unsafe { map_elem(BPF_MAP_UPDATE_ELEM, fd, key, value) }
}

/// Key and value have to be of the sizes the map was created with.
pub fn bpf_map_lookup_element<K: ?Sized, V: Plain + Default>(
    fd: BorrowedFd<'_>,
    key: &K,
) -> Result<V> {
    let mut value = V::default();
    let buffer = Some((std::ptr::from_mut(&mut value) as u64, size_of::<V>()));
    // SAFETY: nobody else refers to it, and all contents are valid.
    unsafe { map_elem(BPF_MAP_LOOKUP_ELEM, fd, key, buffer)? };
    Ok(value)
}

/// The key has to be of the size the map was created with.
pub fn bpf_map_delete_element<K: ?Sized>(fd: BorrowedFd<'_>, key: &K) -> Result {
    // SAFETY: there is no value.
    unsafe { map_elem(BPF_MAP_DELETE_ELEM, fd, key, None) }
}

/// Nobody can change the map from user space anymore.
pub fn bpf_map_freeze(fd: BorrowedFd<'_>) -> Result {
    let mut attr = AttrMapElem {
        map_fd: fd.as_raw_fd() as u32,
        ..Default::default()
    };
    // SAFETY: the structure for this command, without addresses.
    unsafe { bpf(BPF_MAP_FREEZE, &mut attr).map(drop) }
}

pub fn bpf_program_pin(prog_fd: BorrowedFd<'_>, bpffs_path: &str) -> Result {
    bpf_obj_pin(prog_fd, bpffs_path)
}

/// The same for maps and links.
pub fn bpf_obj_pin(fd: BorrowedFd<'_>, bpffs_path: &str) -> Result {
    let path = path_cstring(bpffs_path)?;
    let mut attr = AttrObj {
        pathname: ptr(path.as_c_str()),
        bpf_fd: fd.as_raw_fd() as u32,
        ..Default::default()
    };
    // SAFETY: the structure for this command, with a path that ends with a zero.
    unsafe { bpf(BPF_OBJ_PIN, &mut attr).map(drop) }
}

pub fn bpf_program_get_id_by_fd(prog_fd: BorrowedFd<'_>) -> Result<u32> {
    Ok(bpf_obj_get_info_by_fd::<ProgInfo>(prog_fd)?.id)
}

/// The attachment belongs to the serialization afterwards: dropping the program leaves it alone.
pub fn bpf_program_serialize_attachment(
    f: &mut String,
    fds: &mut FdSet,
    key: &str,
    p: Option<&mut BpfProgram>,
) -> Result {
    let Some(p) = p else { return Ok(()) };
    let Some(path) = &p.attached_path else {
        return Ok(());
    };
    let copy = fds
        .put_dup(p.fd()?)
        .map_err(|e| log_error_errno!(e, "Failed to add BPF kernel fd to serialize"))?;
    let attached_type = bpf_cgroup_attach_type_to_string(p.attached_type).unwrap_or("(null)");
    serialize_item_format(
        f,
        key,
        format_args!("{copy} {attached_type} {}", cescape(path)),
    )?;
    p.attached_path = None;
    Ok(())
}

pub fn bpf_program_serialize_attachment_set(
    f: &mut String,
    fds: &mut FdSet,
    key: &str,
    set: &mut [BpfProgram],
) -> Result {
    set.iter_mut()
        .try_for_each(|p| bpf_program_serialize_attachment(f, fds, key, Some(p)))
}

pub fn bpf_program_deserialize_attachment(v: &str, fds: &mut FdSet) -> Result<BpfProgram> {
    let mut rest = Some(v);
    let sfd = extract_first_word(&mut rest, None, ExtractFlags::empty())?.ok_or(Errno::EINVAL)?;
    let ifd = parse_fd(&sfd)?;
    let sat = extract_first_word(&mut rest, None, ExtractFlags::empty())?.ok_or(Errno::EINVAL)?;
    let attached_type = bpf_cgroup_attach_type_from_string(&sat).ok_or(Errno::EINVAL)?;
    let path = rest.filter(|p| !p.is_empty()).ok_or(Errno::EINVAL)?;
    let path = cunescape(path, UnescapeFlags::empty())?;
    let fd = fds.remove(ifd)?;

    Ok(BpfProgram {
        kernel_fd: Some(fd),
        prog_type: BPF_PROG_TYPE_UNSPEC,
        prog_name: None,
        instructions: Vec::new(),
        attached_path: Some(path),
        attached_type,
        attached_flags: 0,
    })
}

const _: () = {
    const LAYOUT: &str = "not as the kernel lays it out";
    assert!(size_of::<BpfInsn>() == 8, "{}", LAYOUT);
    assert!(
        std::mem::offset_of!(AttrProgLoad, expected_attach_type) == 68,
        "{}",
        LAYOUT
    );
    assert!(
        std::mem::offset_of!(AttrProgLoad, attach_btf_id) == 108,
        "{}",
        LAYOUT
    );
    assert!(
        std::mem::offset_of!(AttrMapCreate, map_name) == 28,
        "{}",
        LAYOUT
    );
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of_val;

    #[test]
    fn attach_types_are_the_kernels() {
        for (t, name) in BPF_CGROUP_ATTACH_TYPE_TABLE {
            assert_eq!(bpf_cgroup_attach_type_to_string(t), Some(name));
            assert_eq!(bpf_cgroup_attach_type_from_string(name), Some(t));
        }
        assert_eq!(bpf_cgroup_attach_type_to_string(4), None);
        assert_eq!(bpf_cgroup_attach_type_from_string(""), None);
    }

    #[test]
    fn names_of_maps_are_escaped_and_cut_off() {
        assert_eq!(&map_name("4_foo-bar@x.service"), b"4_foo_bar_x.ser\0");
        assert_eq!(&map_name("ab")[..3], b"ab\0");
    }

    /// The kernel only knows the sizes of the map, and would write behind a value that is smaller.
    #[test]
    #[ignore = "needs root and a kernel of its own"]
    fn elements_have_the_sizes_of_the_map() {
        const PERCPU_ARRAY: u32 = 6;
        let map = |map_type| bpf_map_new("t", map_type, 4, 8, 2, 0).unwrap();
        let hash = map(BPF_MAP_TYPE_HASH);
        let fd = hash.as_fd();
        assert_eq!(bpf_map_update_element(fd, &1u32, &7u32), Err(Errno::EINVAL));
        assert_eq!(bpf_map_update_element(fd, &1u8, &7u64), Err(Errno::EINVAL));
        assert_eq!(bpf_map_update_element(fd, &1u32, &(7u64 << 40)), Ok(()));
        assert_eq!(bpf_map_lookup_element::<_, u64>(fd, &1u32), Ok(7 << 40));
        assert_eq!(
            bpf_map_lookup_element::<_, u32>(fd, &1u32),
            Err(Errno::EINVAL)
        );
        assert_eq!(bpf_map_delete_element(fd, &1u64), Err(Errno::EINVAL));
        assert_eq!(bpf_map_delete_element(fd, &1u32), Ok(()));
        let percpu = map(PERCPU_ARRAY);
        assert_eq!(
            bpf_map_lookup_element::<_, u64>(percpu.as_fd(), &1u32),
            Err(Errno::EINVAL)
        );
    }

    #[test]
    fn a_name_has_to_leave_room_for_the_nul() {
        assert!(bpf_program_new(BPF_PROG_TYPE_CGROUP_SKB, Some("fifteen_letters")).is_ok());
        assert_eq!(
            bpf_program_new(BPF_PROG_TYPE_CGROUP_SKB, Some("sixteen__letters")).err(),
            Some(Errno::ENAMETOOLONG)
        );
    }

    #[test]
    fn malformed_attachments_are_refused_before_the_descriptor_is_taken() {
        let mut fds = FdSet::new();
        for v in [
            "",
            "x",
            "3",
            "3 nope /sys/fs/cgroup",
            "3 egress",
            "3 egress /sys/fs/cgroup",
        ] {
            assert!(
                bpf_program_deserialize_attachment(v, &mut fds).is_err(),
                "{v}"
            );
        }
    }

    #[test]
    fn instructions_have_the_encoding_of_the_kernel() {
        let bytes = |i: BpfInsn| {
            let mut b = vec![i.code, i.registers];
            b.extend(i.off.to_ne_bytes());
            b.extend(i.imm.to_ne_bytes());
            assert_eq!(b.len(), size_of_val(&i));
            b
        };
        if cfg!(target_endian = "little") {
            // r6 = r1; r7 = *(u32 *)(r6 + 16); if r0 == 0 goto +2; exit
            assert_eq!(
                bytes(BpfInsn::mov64_reg(6, 1)),
                [0xbf, 0x16, 0, 0, 0, 0, 0, 0]
            );
            assert_eq!(
                bytes(BpfInsn::ldx_mem(BPF_W, 7, 6, 16)),
                [0x61, 0x67, 16, 0, 0, 0, 0, 0]
            );
            assert_eq!(
                bytes(BpfInsn::jmp_imm(BPF_JEQ, 0, 0, 2)),
                [0x15, 0, 2, 0, 0, 0, 0, 0]
            );
            assert_eq!(bytes(BpfInsn::exit()), [0x95, 0, 0, 0, 0, 0, 0, 0]);
            // lock *(u64 *)(r0 + 0) += r1; r1 = map_fd 5 ll
            assert_eq!(
                bytes(BpfInsn::stx_xadd(BPF_DW, 0, 1, 0)),
                [0xdb, 0x10, 0, 0, 0, 0, 0, 0]
            );
            assert_eq!(
                bytes(BpfInsn::ld_map_fd(1, 5)[0]),
                [0x18, 0x11, 0, 0, 5, 0, 0, 0]
            );
        }
    }
}
