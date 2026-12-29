//! `src/core/bpf-restrict-fsaccess.c` and `src/bpf/restrict-fsaccess.bpf.c`:
//! RestrictFileSystemAccess=, which lets the system execute only what is on signed dm-verity devices,
//! or in the initramfs while that is in use.
//!
//! Some of the programs track which devices are signed, some decide about execve(), mmap() and
//! mprotect(), and the others keep everybody but PID 1 from tampering with all of this.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use sd_basic::devnum_util::stat_dev_to_kernel;
use sd_basic::errno::errno_of;
use sd_basic::fdset::FdSet;
use sd_basic::fileio::read_boolean_file;
use sd_basic::initrd_util::in_initrd;
use sd_basic::lsm_util::lsm_supported;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key};
use sd_basic::seccomp_util::seccomp_restrict_ptrace;
use sd_basic::serialize::{serialize_bool_elide, serialize_fd};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_error_errno_field,
    log_info, log_warning, log_warning_errno,
};

use crate::bpf::{RESTRICT_FSACCESS_LINK_NAMES, RestrictFileSystemAccess};
use crate::bpf_asm::{Assembler, Label};
use crate::bpf_link::{LinkInfo, bpf_program_attach_lsm};
use crate::bpf_program::*;
use crate::bpf_util::{Btf, bpf_kernel_has_kfunc};
use crate::manager::Manager;

/// How many dm-verity devices can be tracked.
const DMVERITY_DEVICES_MAX: usize = 16 * 1024;

const N_LINKS: usize = RESTRICT_FSACCESS_LINK_NAMES.len();

const BPF_LINK_TYPE_TRACING: u32 = 2;

/// The global variables of the programs, in a map of a single element. A PID 1 of another version may
/// find it after a re-execution, so this has to be the layout that upstream's compiler chose.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bss {
    /// The device of the initramfs, 0 to not trust any.
    pub initramfs_s_dev: u32,
    // What the guard protects. No object has the ID 0.
    pub protected_map_id_verity: u32,
    pub protected_map_id_bss: u32,
    pub protected_prog_ids: [u32; N_LINKS],
    pub protected_link_ids: [u32; N_LINKS],
}

const INITRAMFS_S_DEV: u32 = std::mem::offset_of!(Bss, initramfs_s_dev) as u32;
const PROTECTED_MAP_ID_VERITY: u32 = std::mem::offset_of!(Bss, protected_map_id_verity) as u32;
const PROTECTED_MAP_ID_BSS: u32 = std::mem::offset_of!(Bss, protected_map_id_bss) as u32;
const PROTECTED_PROG_IDS: u32 = std::mem::offset_of!(Bss, protected_prog_ids) as u32;
const PROTECTED_LINK_IDS: u32 = std::mem::offset_of!(Bss, protected_link_ids) as u32;

const _: () = assert!(
    size_of::<Bss>() == 84 && INITRAMFS_S_DEV == 0 && PROTECTED_LINK_IDS == 48,
    "not the layout of upstream's programs"
);

/// Sizes of the variables of earlier versions, and how many links those had. Each link adds to the
/// size, so that tells them apart.
const PREVIOUS_VERSIONS: [(u32, usize); 1] = [(84, 9)];

// What the hooks get
const PROT_WRITE: i32 = 2;
const PROT_EXEC: i32 = 4;
const VM_EXEC: i32 = 4;
const PTRACE_MODE_ATTACH: i32 = 2;

// Variables on the stack
const TMP: i16 = -8;
const MNT_DEV: i16 = -12;
const DATA_DEV: i16 = -16;
const WIDE: i16 = -24;

/// Writes the programs for the running kernel.
struct Writer<'a> {
    btf: &'a Btf,
    verity_devices: BorrowedFd<'a>,
    bss: BorrowedFd<'a>,
    /// The number of `bpf_real_data_inode()`. It finds the file system that has the data of a file on
    /// an overlayfs. Without it such files are not trusted.
    real_data_inode: Option<u32>,
}

impl Writer<'_> {
    /// Argument `n` of the hook, from the context in r1.
    fn argument(a: &mut Assembler, reg: u8, n: i16) {
        a.emit(&[BpfInsn::ldx_mem(BPF_DW, reg, BPF_REG_1, 8 * n)]);
    }

    fn jump_if_pid1(a: &mut Assembler, to: Label) {
        a.emit(&[
            BpfInsn::call(BPF_FUNC_GET_CURRENT_PID_TGID),
            BpfInsn::alu64_imm(BPF_RSH, BPF_REG_0, 32),
        ]);
        a.jump_if(BPF_JEQ, BPF_REG_0, 1, to);
    }

    /// The end of most programs: 0 at `allow`, `-EPERM` at `deny`.
    fn verdicts(a: &mut Assembler, allow: Label, deny: Label) {
        a.bind(allow);
        a.return_imm(0);
        a.bind(deny);
        a.return_imm(-libc::EPERM);
    }

    /// Remembers whether the device has a valid signature. In the `compat` variant only the size of
    /// it is looked at, as kernels before 6.16 do not let programs read a `const void *` argument.
    /// dm-verity passes either both or none.
    fn bdev_setintegrity(&self, compat: bool) -> Result<Vec<BpfInsn>> {
        const VALID: i16 = -5;
        const DEV: i16 = -4;
        let sig_valid = self
            .btf
            .enumerator("lsm_integrity_type", "LSM_INT_DMVERITY_SIG_VALID")?;
        let mut a = Assembler::new();
        let (store, out) = (a.label(), a.label());

        Self::argument(&mut a, BPF_REG_2, 1);
        a.jump32_if(BPF_JNE, BPF_REG_2, sig_valid, out);
        // The arguments are bdev, type, value and size.
        Self::argument(&mut a, BPF_REG_3, 3);
        if !compat {
            Self::argument(&mut a, BPF_REG_4, 2);
        }
        Self::argument(&mut a, BPF_REG_2, 0);
        a.emit(&[
            BpfInsn::ldx_mem(
                BPF_W,
                BPF_REG_2,
                BPF_REG_2,
                self.btf.member("block_device", "bd_dev")? as i16,
            ),
            BpfInsn::stx_mem(BPF_W, BPF_REG_10, BPF_REG_2, DEV),
            BpfInsn::mov64_imm(BPF_REG_5, 0),
        ]);
        a.jump_if(BPF_JEQ, BPF_REG_3, 0, store);
        if !compat {
            a.jump_if(BPF_JEQ, BPF_REG_4, 0, store);
        }
        a.emit(&[BpfInsn::mov64_imm(BPF_REG_5, 1)]);
        a.bind(store);
        a.emit(&[BpfInsn::stx_mem(BPF_B, BPF_REG_10, BPF_REG_5, VALID)]);
        a.load_map(BPF_REG_1, self.verity_devices);
        a.stack_address(BPF_REG_2, DEV);
        a.stack_address(BPF_REG_3, VALID);
        a.emit(&[
            BpfInsn::mov64_imm(BPF_REG_4, 0),
            BpfInsn::call(BPF_FUNC_MAP_UPDATE_ELEM),
        ]);
        a.bind(out);
        a.return_imm(0);
        Ok(a.finish())
    }

    fn bdev_free(&self) -> Result<Vec<BpfInsn>> {
        const DEV: i16 = -4;
        let mut a = Assembler::new();
        Self::argument(&mut a, BPF_REG_1, 0);
        a.emit(&[
            BpfInsn::ldx_mem(
                BPF_W,
                BPF_REG_1,
                BPF_REG_1,
                self.btf.member("block_device", "bd_dev")? as i16,
            ),
            BpfInsn::stx_mem(BPF_W, BPF_REG_10, BPF_REG_1, DEV),
        ]);
        a.stack_address(BPF_REG_2, DEV);
        a.load_map(BPF_REG_1, self.verity_devices);
        a.emit(&[BpfInsn::call(BPF_FUNC_MAP_DELETE_ELEM)]);
        a.return_imm(0);
        Ok(a.finish())
    }

    /// From the file in `reg` to the device of its file system.
    fn read_s_dev_of_file(&self, a: &mut Assembler, reg: u8, dst: i16) -> Result {
        let chain = [
            self.btf.member("file", "f_inode")?,
            self.btf.member("inode", "i_sb")?,
            self.btf.member("super_block", "s_dev")?,
        ];
        a.core_read(reg, &chain, 4, TMP, dst);
        Ok(())
    }

    /// Whether a file is on the initramfs is a question about what is mounted, which for a union is
    /// the device of the union itself. The signed device is the one with the data.
    fn check_trusted_dev(&self, a: &mut Assembler, allow: Label, deny: Label) {
        let check_map = a.label();
        a.load_map_value(BPF_REG_1, self.bss, INITRAMFS_S_DEV);
        a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_2, BPF_REG_1, 0)]);
        a.jump_if(BPF_JEQ, BPF_REG_2, 0, check_map);
        a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_3, BPF_REG_10, MNT_DEV)]);
        a.jump_if_reg(BPF_JEQ, BPF_REG_2, BPF_REG_3, allow);

        a.bind(check_map);
        a.map_lookup(self.verity_devices, DATA_DEV);
        a.jump_if(BPF_JEQ, BPF_REG_0, 0, deny);
        a.emit(&[BpfInsn::ldx_mem(BPF_B, BPF_REG_1, BPF_REG_0, 0)]);
        a.jump_if(BPF_JNE, BPF_REG_1, 0, allow);
        a.jump(deny);
    }

    /// Of a file as the user sees it, in r7. May sleep.
    fn check_trusted_file(&self, a: &mut Assembler, allow: Label, deny: Label) -> Result {
        self.read_s_dev_of_file(a, BPF_REG_7, MNT_DEV)?;
        match self.real_data_inode {
            Some(id) => {
                a.emit(&[
                    BpfInsn::mov64_reg(BPF_REG_1, BPF_REG_7),
                    BpfInsn::raw(BPF_JMP | BPF_CALL, 0, BPF_PSEUDO_KFUNC_CALL, 0, id as i32),
                ]);
                a.jump_if(BPF_JEQ, BPF_REG_0, 0, deny);
                let chain = [
                    self.btf.member("inode", "i_sb")?,
                    self.btf.member("super_block", "s_dev")?,
                ];
                a.core_read(BPF_REG_0, &chain, 4, TMP, DATA_DEV);
            }
            None => Self::data_dev_is_mnt_dev(a),
        }
        self.check_trusted_dev(a, allow, deny);
        Ok(())
    }

    fn data_dev_is_mnt_dev(a: &mut Assembler) {
        a.emit(&[
            BpfInsn::ldx_mem(BPF_W, BPF_REG_1, BPF_REG_10, MNT_DEV),
            BpfInsn::stx_mem(BPF_W, BPF_REG_10, BPF_REG_1, DATA_DEV),
        ]);
    }

    fn bprm_check(&self) -> Result<Vec<BpfInsn>> {
        let mut a = Assembler::new();
        let (allow, deny) = (a.label(), a.label());
        Self::argument(&mut a, BPF_REG_1, 0);
        // Loading it directly, and not with the helper, is what makes the verifier trust the pointer.
        let file = self.btf.member("linux_binprm", "file")? as i16;
        a.emit(&[BpfInsn::ldx_mem(BPF_DW, BPF_REG_7, BPF_REG_1, file)]);
        self.check_trusted_file(&mut a, allow, deny)?;
        Self::verdicts(&mut a, allow, deny);
        Ok(a.finish())
    }

    /// Nothing may be writable and executable at once. Goes on if it is to be executable.
    fn check_prot(a: &mut Assembler, allow: Label, deny: Label) {
        let is_exec = a.label();
        a.jump_if(BPF_JSET, BPF_REG_2, PROT_EXEC, is_exec);
        a.jump(allow);
        a.bind(is_exec);
        a.jump_if(BPF_JSET, BPF_REG_2, PROT_WRITE, deny);
    }

    /// Also sees the dynamic loader, which the kernel maps without asking `bprm_check()`.
    fn mmap_file(&self) -> Result<Vec<BpfInsn>> {
        let mut a = Assembler::new();
        let (allow, deny) = (a.label(), a.label());
        // The arguments are file, reqprot, prot and flags.
        Self::argument(&mut a, BPF_REG_7, 0);
        Self::argument(&mut a, BPF_REG_2, 2);
        Self::check_prot(&mut a, allow, deny);
        // Anonymous memory
        a.jump_if(BPF_JEQ, BPF_REG_7, 0, deny);
        self.check_trusted_file(&mut a, allow, deny)?;
        Self::verdicts(&mut a, allow, deny);
        Ok(a.finish())
    }

    /// Runs with a lock held under which it cannot sleep. The file of a mapping is that of the lower
    /// layer already, so there is no need to.
    fn file_mprotect(&self) -> Result<Vec<BpfInsn>> {
        let mut a = Assembler::new();
        let (allow, deny) = (a.label(), a.label());
        // The arguments are vma, reqprot and prot.
        Self::argument(&mut a, BPF_REG_6, 0);
        Self::argument(&mut a, BPF_REG_2, 2);
        Self::check_prot(&mut a, allow, deny);

        // It is executable already.
        a.core_read(
            BPF_REG_6,
            &[self.btf.member("vm_area_struct", "vm_flags")?],
            8,
            TMP,
            WIDE,
        );
        a.emit(&[BpfInsn::ldx_mem(BPF_DW, BPF_REG_1, BPF_REG_10, WIDE)]);
        a.jump_if(BPF_JSET, BPF_REG_1, VM_EXEC, allow);

        // Then something was written to it, and it is not what is in the file anymore.
        a.core_read(
            BPF_REG_6,
            &[self.btf.member("vm_area_struct", "anon_vma")?],
            8,
            TMP,
            WIDE,
        );
        a.emit(&[BpfInsn::ldx_mem(BPF_DW, BPF_REG_1, BPF_REG_10, WIDE)]);
        a.jump_if(BPF_JNE, BPF_REG_1, 0, deny);

        let vm_file = self.btf.member("vm_area_struct", "vm_file")? as i16;
        a.emit(&[BpfInsn::ldx_mem(BPF_DW, BPF_REG_7, BPF_REG_6, vm_file)]);
        a.jump_if(BPF_JEQ, BPF_REG_7, 0, deny);
        self.read_s_dev_of_file(&mut a, BPF_REG_7, MNT_DEV)?;
        Self::data_dev_is_mnt_dev(&mut a);
        self.check_trusted_dev(&mut a, allow, deny);
        Self::verdicts(&mut a, allow, deny);
        Ok(a.finish())
    }

    /// Nobody may attach to PID 1, which includes reading its memory and getting its descriptors.
    fn ptrace_guard(&self) -> Result<Vec<BpfInsn>> {
        let mut a = Assembler::new();
        let (allow, deny) = (a.label(), a.label());
        Self::argument(&mut a, BPF_REG_2, 0);
        Self::argument(&mut a, BPF_REG_3, 1);
        let tgid = self.btf.member("task_struct", "tgid")? as i16;
        a.emit(&[
            BpfInsn::ldx_mem(BPF_W, BPF_REG_2, BPF_REG_2, tgid),
            BpfInsn::alu64_imm(BPF_AND, BPF_REG_3, PTRACE_MODE_ATTACH),
        ]);
        a.jump_if(BPF_JNE, BPF_REG_2, 1, allow);
        a.jump_if(BPF_JEQ, BPF_REG_3, 0, allow);
        Self::jump_if_pid1(&mut a, allow);
        a.jump(deny);
        Self::verdicts(&mut a, allow, deny);
        Ok(a.finish())
    }

    /// Denies access to an object whose ID, in the register, is one of `n` variables from `offset` on.
    fn deny_protected(&self, a: &mut Assembler, id: u8, offset: u32, n: usize, deny: Label) {
        a.load_map_value(BPF_REG_2, self.bss, offset);
        for i in 0..n {
            a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_3, BPF_REG_2, 4 * i as i16)]);
            a.jump_if_reg(BPF_JEQ, id, BPF_REG_3, deny);
        }
    }

    /// Everything that makes a descriptor for a map goes through here.
    fn bpf_map_guard(&self) -> Result<Vec<BpfInsn>> {
        let mut a = Assembler::new();
        let (allow, deny) = (a.label(), a.label());
        Self::argument(&mut a, BPF_REG_6, 0);
        Self::jump_if_pid1(&mut a, allow);
        let id = self.btf.member("bpf_map", "id")? as i16;
        a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_1, BPF_REG_6, id)]);
        a.jump_if(BPF_JEQ, BPF_REG_1, 0, allow);
        self.deny_protected(&mut a, BPF_REG_1, PROTECTED_MAP_ID_VERITY, 1, deny);
        self.deny_protected(&mut a, BPF_REG_1, PROTECTED_MAP_ID_BSS, 1, deny);
        Self::verdicts(&mut a, allow, deny);
        Ok(a.finish())
    }

    /// The same for programs.
    fn bpf_prog_guard(&self) -> Result<Vec<BpfInsn>> {
        const ID: i16 = MNT_DEV;
        let mut a = Assembler::new();
        let (allow, deny) = (a.label(), a.label());
        Self::argument(&mut a, BPF_REG_6, 0);
        Self::jump_if_pid1(&mut a, allow);
        a.core_read(
            BPF_REG_6,
            &[
                self.btf.member("bpf_prog", "aux")?,
                self.btf.member("bpf_prog_aux", "id")?,
            ],
            4,
            TMP,
            ID,
        );
        a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_1, BPF_REG_10, ID)]);
        a.jump_if(BPF_JEQ, BPF_REG_1, 0, allow);
        self.deny_protected(&mut a, BPF_REG_1, PROTECTED_PROG_IDS, N_LINKS, deny);
        Self::verdicts(&mut a, allow, deny);
        Ok(a.finish())
    }

    /// There is no hook of this kind for links. They are not pinned, so what is left is asking for one
    /// by its ID.
    fn bpf_guard(&self) -> Result<Vec<BpfInsn>> {
        let mut a = Assembler::new();
        let (allow, deny) = (a.label(), a.label());
        // The arguments are cmd, attr and size.
        Self::argument(&mut a, BPF_REG_6, 1);
        Self::argument(&mut a, BPF_REG_7, 0);
        Self::jump_if_pid1(&mut a, allow);
        a.jump32_if(BPF_JNE, BPF_REG_7, BPF_LINK_GET_FD_BY_ID, allow);
        let link_id = self.btf.member("bpf_attr", "link_id")? as i16;
        a.emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_1, BPF_REG_6, link_id)]);
        a.jump_if(BPF_JEQ, BPF_REG_1, 0, allow);
        self.deny_protected(&mut a, BPF_REG_1, PROTECTED_LINK_IDS, N_LINKS, deny);
        Self::verdicts(&mut a, allow, deny);
        Ok(a.finish())
    }
}

/// Everything loaded, but not attached yet.
pub struct RestrictFsaccessPrograms {
    verity_devices: OwnedFd,
    bss: OwnedFd,
    /// In the order of the links.
    pub programs: Vec<OwnedFd>,
    pub have_real_data_inode: bool,
}

impl RestrictFsaccessPrograms {
    /// To be called before they are attached.
    pub fn trust_initramfs(&self, s_dev: u32) -> Result {
        let bss = Bss {
            initramfs_s_dev: s_dev,
            ..Default::default()
        };
        bpf_map_update_element(self.bss.as_fd(), &0u32, &bss)
            .map_err(|e| log_error_errno!(e, "bpf-restrict-fsaccess: Failed to write .bss map"))
    }

    /// The links are in the order of [`RESTRICT_FSACCESS_LINK_NAMES`]. Without the last reference to
    /// one its program is detached.
    pub fn attach(&self) -> Result<Vec<OwnedFd>> {
        self.programs
            .iter()
            .map(|prog| bpf_program_attach_lsm(prog.as_fd()))
            .collect()
    }
}

fn restrict_fsaccess_load_variant(
    btf: &Btf,
    compat: bool,
    have_real_data_inode: bool,
) -> Result<RestrictFsaccessPrograms> {
    let verity_devices = bpf_map_new(
        "verity_devices",
        BPF_MAP_TYPE_HASH,
        size_of::<u32>(),
        size_of::<u8>(),
        DMVERITY_DEVICES_MAX,
        0,
    )?;
    let bss = bpf_map_new(
        "restrict.bss",
        BPF_MAP_TYPE_ARRAY,
        size_of::<u32>(),
        size_of::<Bss>(),
        1,
        BPF_F_MMAPABLE,
    )?;
    let real_data_inode = if have_real_data_inode {
        Some(btf.function("bpf_real_data_inode")?)
    } else {
        None
    };
    let w = Writer {
        btf,
        verity_devices: verity_devices.as_fd(),
        bss: bss.as_fd(),
        real_data_inode,
    };

    let programs = [
        ("bdev_setintegrity", 0, w.bdev_setintegrity(compat)?),
        ("bdev_free_security", 0, w.bdev_free()?),
        ("bprm_check_security", BPF_F_SLEEPABLE, w.bprm_check()?),
        ("mmap_file", BPF_F_SLEEPABLE, w.mmap_file()?),
        ("file_mprotect", 0, w.file_mprotect()?),
        ("ptrace_access_check", 0, w.ptrace_guard()?),
        ("bpf_map", 0, w.bpf_map_guard()?),
        ("bpf_prog", 0, w.bpf_prog_guard()?),
        ("bpf", 0, w.bpf_guard()?),
    ];
    let programs = programs.iter().map(|(hook, flags, instructions)| {
        let spec = ProgramSpec {
            prog_type: BPF_PROG_TYPE_LSM,
            name: "restrict_fsaccess",
            expected_attach_type: BPF_LSM_MAC,
            attach_btf_id: btf.function(&format!("bpf_lsm_{hook}"))?,
            flags: *flags,
        };
        bpf_prog_load(&spec, instructions).map_err(|e| {
            log_debug_errno!(
                e,
                "bpf-restrict-fsaccess: Failed to load the program for the hook {hook}"
            )
        })
    });
    let programs = programs.collect::<Result<Vec<_>>>()?;
    Ok(RestrictFsaccessPrograms {
        verity_devices,
        bss,
        programs,
        have_real_data_inode,
    })
}

/// Loads the best variant that the kernel accepts.
pub fn bpf_restrict_fsaccess_prepare() -> Result<RestrictFsaccessPrograms> {
    static HAVE_REAL_DATA_INODE: OnceLock<bool> = OnceLock::new();

    let btf = Btf::load_vmlinux().map_err(|e| {
        log_error_errno!(
            e,
            "bpf-restrict-fsaccess: Failed to load the type information of the kernel"
        )
    })?;
    let mut have_real_data_inode =
        *HAVE_REAL_DATA_INODE.get_or_init(|| bpf_kernel_has_kfunc("bpf_real_data_inode"));
    loop {
        let resolution = if have_real_data_inode {
            " and union filesystem resolution"
        } else {
            ""
        };
        match restrict_fsaccess_load_variant(&btf, false, have_real_data_inode) {
            Ok(programs) => {
                log_debug!(
                    "bpf-restrict-fsaccess: Loaded with full const void * access{resolution}."
                );
                return Ok(programs);
            }
            Err(e) => log_debug!(
                "bpf-restrict-fsaccess: Full version failed to load ({}), trying compat variant.",
                sd_basic::errno::strerror(e)
            ),
        }
        match restrict_fsaccess_load_variant(&btf, true, have_real_data_inode) {
            Ok(programs) => {
                log_debug!(
                    "bpf-restrict-fsaccess: Loaded with compat bdev_setintegrity{resolution}."
                );
                return Ok(programs);
            }
            Err(e) if !have_real_data_inode => {
                return Err(log_error_errno!(
                    e,
                    "bpf-restrict-fsaccess: Failed to load BPF object (compat)"
                ));
            }
            // That the function exists does not mean that programs may call it. Rather go without, and
            // deny files on union file systems, than not start.
            Err(e) => {
                log_warning_errno!(
                    e,
                    "bpf-restrict-fsaccess: Kernel BTF advertises bpf_real_data_inode() but loading with it failed, \
                     retrying without union filesystem resolution"
                );
                have_real_data_inode = false;
            }
        }
    }
}

/// The first members of `struct bpf_map_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct MapInfo {
    map_type: u32,
    id: u32,
    key_size: u32,
    value_size: u32,
}

/// Tells the guards what to protect. From then on only we can get at these objects.
pub fn bpf_restrict_fsaccess_populate_guard(
    obj: &RestrictFsaccessPrograms,
    links: &[OwnedFd],
) -> Result<Bss> {
    let mut bss: Bss = bpf_map_lookup_element(obj.bss.as_fd(), &0u32)
        .map_err(|e| log_error_errno!(e, "bpf-restrict-fsaccess: Failed to read .bss map"))?;
    bss.protected_map_id_verity = bpf_obj_get_info_by_fd::<MapInfo>(obj.verity_devices.as_fd())
        .map_err(|e| {
            log_error_errno!(
                e,
                "bpf-restrict-fsaccess: Failed to get verity_devices map ID"
            )
        })?
        .id;
    bss.protected_map_id_bss = bpf_obj_get_info_by_fd::<MapInfo>(obj.bss.as_fd())
        .map_err(|e| log_error_errno!(e, "bpf-restrict-fsaccess: Failed to get .bss map ID"))?
        .id;
    for (i, link) in links.iter().enumerate() {
        let info: LinkInfo = bpf_obj_get_info_by_fd(link.as_fd()).map_err(|e| {
            log_error_errno!(
                e,
                "bpf-restrict-fsaccess: Failed to get link/prog IDs for {}",
                RESTRICT_FSACCESS_LINK_NAMES[i]
            )
        })?;
        bss.protected_link_ids[i] = info.id;
        bss.protected_prog_ids[i] = info.prog_id;
    }
    bpf_map_update_element(obj.bss.as_fd(), &0u32, &bss)
        .map_err(|e| log_error_errno!(e, "bpf-restrict-fsaccess: Failed to write .bss map"))?;
    log_info!(
        "bpf-restrict-fsaccess: Guard globals populated (verity_map={}, bss_map={})",
        bss.protected_map_id_verity,
        bss.protected_map_id_bss
    );
    Ok(bss)
}

fn dm_verity_require_signatures() -> bool {
    match read_boolean_file("/sys/module/dm_verity/parameters/require_signatures") {
        Ok(b) => b,
        Err(e) => {
            if e != Errno::ENOENT {
                log_warning_errno!(
                    e,
                    "bpf-restrict-fsaccess: Failed to read dm-verity require_signatures"
                );
            }
            false
        }
    }
}

/// Whether writing to /proc/self/mem changes memory that is read-only, which would be a way around
/// everything. The kernel ignores options it does not know, so what is on its command line is not
/// enough to go by.
fn proc_mem_can_force_override() -> Result<bool> {
    // SAFETY: has no preconditions.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    // SAFETY: new memory at an address the kernel chooses, that nobody else knows of.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page_size,
            libc::PROT_READ,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(Errno::last());
    }
    let r = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/proc/self/mem")
        .map_err(|e| errno_of(&e))
        .and_then(|f| match f.write_at(&[0], p as u64) {
            Ok(0) => Err(Errno::EIO),
            Ok(_) => Ok(true),
            Err(e) if errno_of(&e) == Errno::EIO => Ok(false),
            Err(e) => Err(errno_of(&e)),
        });
    // SAFETY: the memory from above, which is not used anymore.
    unsafe { libc::munmap(p, page_size) };
    r
}

fn restrict_fsaccess_check_proc_mem() -> Result {
    let value = proc_cmdline_get_key("proc_mem.force_override", ProcCmdlineFlags::empty())
        .map_err(|e| {
            log_error_errno!(
                e,
                "bpf-restrict-fsaccess: Failed to read the kernel command line"
            )
        })?;
    if value.as_deref() != Some("never") {
        log_error!(
            "bpf-restrict-fsaccess: proc_mem.force_override is not set to \"never\", so \
             /proc/<pid>/mem can rewrite executable pages and bypass \
             RestrictFileSystemAccess=. Add proc_mem.force_override=never to the kernel \
             command line, or boot with systemd.restrict_filesystem_access=no to disable \
             the policy."
        );
        return Err(Errno::EPERM);
    }
    let can_override = proc_mem_can_force_override().map_err(|e| {
        log_error_errno!(
            e,
            "bpf-restrict-fsaccess: Failed to probe whether /proc/self/mem overrides memory protections"
        )
    })?;
    if can_override {
        log_error!(
            "bpf-restrict-fsaccess: proc_mem.force_override=never is on the kernel command \
             line, but a write through /proc/self/mem still overrides memory protections. \
             The kernel apparently does not support the option (Linux 6.12 or newer is \
             required). Boot with systemd.restrict_filesystem_access=no to disable the \
             policy."
        );
        return Err(Errno::EPERM);
    }
    Ok(())
}

/// What the kernel has to provide.
pub fn bpf_restrict_fsaccess_check_prerequisites() -> Result {
    match lsm_supported("bpf") {
        Ok(true) => log_debug!("bpf-restrict-fsaccess: BPF LSM: supported."),
        Ok(false) => {
            log_error!(
                "bpf-restrict-fsaccess: BPF LSM hook not enabled in the kernel, not supported."
            );
            return Err(Errno::EOPNOTSUPP);
        }
        Err(Errno::ENOPKG) => {
            log_error_errno_field!(
                Errno::ENOPKG,
                "bpf-restrict-fsaccess: securityfs not mounted, BPF LSM not available."
            );
            return Err(Errno::ENOPKG);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "bpf-restrict-fsaccess: Can't determine whether the BPF LSM module is used"
            ));
        }
    }
    if !dm_verity_require_signatures() {
        log_error!(
            "bpf-restrict-fsaccess: dm-verity require_signatures is not enabled. \
             RestrictFileSystemAccess= requires the kernel to enforce dm-verity signatures. \
             Set dm_verity.require_signatures=1 on the kernel command line."
        );
        return Err(Errno::ENOKEY);
    }
    log_debug!("bpf-restrict-fsaccess: dm-verity require_signatures: enabled.");
    restrict_fsaccess_check_proc_mem()
}

/// The filter stays when we execute ourselves again, so it is not installed twice.
fn restrict_fsaccess_install_ptrace_filter(m: &mut Manager) -> Result {
    if m.bpf.restrict_fsaccess_ptrace_filter {
        return Ok(());
    }
    match seccomp_restrict_ptrace() {
        Ok(()) => {}
        Err(Errno::EOPNOTSUPP) => {
            log_error_errno_field!(
                Errno::EOPNOTSUPP,
                "bpf-restrict-fsaccess: seccomp support is not available, cannot block ptrace() code injection."
            );
            return Err(Errno::EOPNOTSUPP);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "bpf-restrict-fsaccess: Failed to install the ptrace() seccomp filter"
            ));
        }
    }
    m.bpf.restrict_fsaccess_ptrace_filter = true;
    Ok(())
}

/// How many links an earlier PID 1 passed on. They are always a prefix of ours.
fn restrict_fsaccess_have_deserialized_fds(m: &Manager) -> Result<usize> {
    let has = |name: &str| {
        m.bpf
            .restrict_fsaccess_link_fds
            .iter()
            .any(|(n, _)| n == name)
    };
    let n = RESTRICT_FSACCESS_LINK_NAMES
        .iter()
        .take_while(|name| has(name))
        .count();
    if let Some(name) = RESTRICT_FSACCESS_LINK_NAMES[n..]
        .iter()
        .find(|name| has(name))
    {
        log_error!(
            "bpf-restrict-fsaccess: Link FD for {name} deserialized, but not those of the programs before it, \
             refusing to continue with partial enforcement."
        );
        return Err(Errno::EBADFD);
    }
    Ok(n)
}

/// Checks that the descriptors are what they are said to be, and all there are.
fn restrict_fsaccess_validate_deserialized_fds(m: &mut Manager, n_links: usize) -> Result {
    for (name, fd) in &m.bpf.restrict_fsaccess_link_fds {
        let Ok(info) = bpf_obj_get_info_by_fd::<LinkInfo>(fd.as_fd()) else {
            log_error!(
                "bpf-restrict-fsaccess: Deserialized FD for {name} is not a valid BPF object, aborting."
            );
            return Err(Errno::ENOTRECOVERABLE);
        };
        if info.link_type != BPF_LINK_TYPE_TRACING || info.attach_type != BPF_LSM_MAC {
            log_error!(
                "bpf-restrict-fsaccess: Deserialized FD for {name} is not an LSM tracing link (type={} attach={}), aborting.",
                info.link_type,
                info.attach_type
            );
            return Err(Errno::ENOTRECOVERABLE);
        }
    }

    let Some(bss) = &m.bpf.restrict_fsaccess_bss_map_fd else {
        log_error!(
            "bpf-restrict-fsaccess: No .bss map FD deserialized along with the link FDs, aborting."
        );
        return Err(Errno::EBADF);
    };
    let Ok(info) = bpf_obj_get_info_by_fd::<MapInfo>(bss.as_fd()) else {
        log_error!(
            "bpf-restrict-fsaccess: Deserialized FD for .bss map is not a valid BPF map, aborting."
        );
        return Err(Errno::ENOTRECOVERABLE);
    };

    let is_foreign = info.value_size as usize != size_of::<Bss>();
    m.bpf.restrict_fsaccess_foreign_bss = is_foreign;
    let expected = if is_foreign {
        let version = PREVIOUS_VERSIONS
            .iter()
            .find(|(size, _)| *size == info.value_size);
        let Some((_, n)) = version else {
            log_error!(
                "bpf-restrict-fsaccess: Deserialized .bss map of {} bytes matches no known version, refusing to continue.",
                info.value_size
            );
            return Err(Errno::EBADFD);
        };
        *n
    } else {
        N_LINKS
    };
    if n_links != expected {
        log_error!(
            "bpf-restrict-fsaccess: {n_links} link FDs deserialized, but the programs' version has {expected}, \
             refusing to continue with partial enforcement."
        );
        return Err(Errno::EBADFD);
    }
    Ok(())
}

/// A single store, so that the programs see either the old value or the new one, and nothing else of
/// the map is touched.
fn restrict_fsaccess_clear_initramfs_trust(bss: BorrowedFd<'_>) -> Result {
    // SAFETY: has no preconditions.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    // SAFETY: a new mapping at an address the kernel chooses.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            bss.as_raw_fd(),
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(log_error_errno!(
            Errno::last(),
            "bpf-restrict-fsaccess: Failed to mmap .bss map"
        ));
    }
    let field = p.wrapping_byte_add(INITRAMFS_S_DEV as usize).cast();
    // SAFETY: a mapping starts at a page and this one is larger than `Bss`, so the member is in it
    // and aligned. Nobody else in this process accesses it.
    let field = unsafe { AtomicU32::from_ptr(field) };
    field.store(0, Ordering::SeqCst);
    // SAFETY: the mapping from above, which is not used anymore.
    if let Err(e) = Errno::result(unsafe { libc::munmap(p, page_size) }) {
        log_warning_errno!(
            e,
            "bpf-restrict-fsaccess: Failed to munmap .bss map, ignoring"
        );
    }
    log_info!("bpf-restrict-fsaccess: Cleared initramfs trust window after switch_root.");
    Ok(())
}

/// Takes over the programs that are active already.
fn recover(m: &mut Manager, n_links: usize) -> Result {
    restrict_fsaccess_validate_deserialized_fds(m, n_links)?;
    if m.bpf.restrict_fsaccess_foreign_bss {
        // Happens on every boot with an initrd of an older version.
        log_warning!(
            "bpf-restrict-fsaccess: Recovered the link FDs of an older version, {} stay detached \
             until a boot where this version starts first, i.e. without an initrd or with one of this version.",
            RESTRICT_FSACCESS_LINK_NAMES[n_links..].join(", ")
        );
    } else {
        log_info!(
            "bpf-restrict-fsaccess: Recovered link FDs from previous exec, programs still attached."
        );
    }

    if m.switching_root {
        if m.bpf.restrict_fsaccess_foreign_bss {
            // That version did it before it switched.
            log_debug!(
                "bpf-restrict-fsaccess: Not touching the .bss of a previous version's programs."
            );
        } else if let Some(bss) = &m.bpf.restrict_fsaccess_bss_map_fd {
            restrict_fsaccess_clear_initramfs_trust(bss.as_fd())?;
        }
    }

    // Older versions did not care about these. It is too late to refuse, so only complain.
    let _ = restrict_fsaccess_check_proc_mem();
    let _ = restrict_fsaccess_install_ptrace_filter(m);
    Ok(())
}

/// Called at the end of the startup, before the manager stops switching root.
pub fn bpf_restrict_fsaccess_setup(m: &mut Manager) -> Result {
    if !m.is_system() || m.bpf.restrict_filesystem_access == RestrictFileSystemAccess::No {
        return Ok(());
    }
    let n_links = restrict_fsaccess_have_deserialized_fds(m)?;
    if n_links > 0 {
        return recover(m, n_links);
    }

    bpf_restrict_fsaccess_check_prerequisites()?;
    restrict_fsaccess_install_ptrace_filter(m)?;
    let obj = bpf_restrict_fsaccess_prepare()?;
    if !obj.have_real_data_inode {
        log_info!(
            "bpf-restrict-fsaccess: Kernel does not provide the bpf_real_data_inode() kfunc, \
             files on union filesystems are not resolved to their backing device and will be denied."
        );
    }

    if in_initrd() {
        // Not /, which is meant to become writable and not executable. What is executed is in /usr/.
        let st = nix::sys::stat::stat("/usr/").map_err(|e| {
            log_error_errno!(e, "bpf-restrict-fsaccess: Failed to stat /usr/ filesystem")
        })?;
        let s_dev = stat_dev_to_kernel(st.st_dev);
        obj.trust_initramfs(s_dev)?;
        log_info!(
            "bpf-restrict-fsaccess: Initramfs trusted (s_dev={}:{})",
            s_dev >> 20,
            s_dev & 0xf_ffff
        );
    }

    let links = obj
        .attach()
        .map_err(|e| log_error_errno!(e, "bpf-restrict-fsaccess: Failed to attach BPF programs"))?;
    log_info!("bpf-restrict-fsaccess: LSM BPF programs attached");

    bpf_restrict_fsaccess_populate_guard(&obj, &links)?;

    m.bpf.restrict_fsaccess_link_fds = RESTRICT_FSACCESS_LINK_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .zip(links)
        .collect();
    m.bpf.restrict_fsaccess_bss_map_fd = Some(obj.bss);
    Ok(())
}

/// To be called before the initramfs is unmounted: after that some other file system could get its
/// device number, and would be trusted.
pub fn bpf_restrict_fsaccess_close_initramfs_trust(m: &Manager) -> Result {
    let Some(bss) = m
        .bpf
        .restrict_fsaccess_bss_map_fd
        .as_ref()
        .filter(|_| in_initrd())
    else {
        return Ok(());
    };
    if m.bpf.restrict_fsaccess_foreign_bss {
        log_error!(
            "bpf-restrict-fsaccess: Cannot close the initramfs trust window of a previous version's programs, \
             refusing to switch root."
        );
        return Err(Errno::EBADF);
    }
    restrict_fsaccess_clear_initramfs_trust(bss.as_fd())
}

pub fn bpf_restrict_fsaccess_serialize(m: &mut Manager, f: &mut String, fds: &mut FdSet) -> Result {
    if !m.is_system() {
        return Ok(());
    }
    // The filter stays even if the setting is turned off.
    serialize_bool_elide(
        f,
        "restrict-fsaccess-ptrace-filter",
        m.bpf.restrict_fsaccess_ptrace_filter,
    )?;
    if m.bpf.restrict_filesystem_access == RestrictFileSystemAccess::No {
        return Ok(());
    }
    for name in RESTRICT_FSACCESS_LINK_NAMES {
        if let Some((_, fd)) = m
            .bpf
            .restrict_fsaccess_link_fds
            .iter()
            .find(|(n, _)| n == name)
        {
            serialize_fd(f, fds, name, fd.as_fd())?;
        }
    }
    if let Some(fd) = &m.bpf.restrict_fsaccess_bss_map_fd {
        serialize_fd(f, fds, "restrict-fsaccess-bss-map", fd.as_fd())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the first variant is ever used on a current kernel.
    #[test]
    #[ignore = "needs root and a kernel of its own"]
    fn the_kernel_accepts_all_variants() {
        let btf = Btf::load_vmlinux().unwrap();
        for compat in [false, true] {
            for have_real_data_inode in [false, true] {
                let obj = restrict_fsaccess_load_variant(&btf, compat, have_real_data_inode)
                    .unwrap_or_else(|e| {
                        panic!("compat={compat} have_real_data_inode={have_real_data_inode}: {e}")
                    });
                assert_eq!(obj.attach().unwrap().len(), N_LINKS);
            }
        }
    }
}
