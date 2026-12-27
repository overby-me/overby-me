//! `src/bpf/userns-restrict.bpf.c`: keeps user namespaces that we provisioned from leaving objects owned by their
//! transient UID/GID range behind on file systems that outlive the namespace. Such ranges are recycled, so these objects
//! would later belong to somebody else.
//!
//! Each program asks whether the file system dies together with the user namespace, i.e. whether `sb->s_user_ns` is at or
//! below the provisioned one, and whether the ID reaches the disk, or is translated by an idmapped mount before. A client
//! can influence neither of the two fields.
//!
//! ACLs are not covered, as there is no hook with a path for them. They never define ownership.

use std::ffi::CString;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use sd_basic::uid_classification::{
    CONTAINER_UID_MAX, CONTAINER_UID_MIN, DYNAMIC_UID_MAX, DYNAMIC_UID_MIN,
};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_bpf::bpf_asm::{Assembler, Label};
use sd_bpf::bpf_program::*;
use sd_bpf::bpf_util::Btf;

/// The kernel refuses to nest below a user namespace whose level is above 32, so this includes the initial one.
const USER_NAMESPACE_DEPTH_MAX: i32 = 34;

const UID_GID_MAP_MAX_BASE_EXTENTS: i32 = 5;
const UID_GID_MAP_MAX_EXTENTS: i32 = 340;

// `struct uid_gid_extent`: three numbers of 32 bits.
const EXTENT_FIRST: i16 = 0;
const EXTENT_LOWER_FIRST: i16 = 4;
const EXTENT_COUNT: i16 = 8;
const EXTENT_SIZE: i32 = 12;

const BTRFS_SUPER_MAGIC: i32 = 0x9123_683E_u32 as i32;
const OVERLAYFS_SUPER_MAGIC: i32 = 0x794c_7630;
const CGROUP2_SUPER_MAGIC: i32 = 0x6367_7270;
const RENAME_WHITEOUT: i32 = 1 << 2;
/// `O_TMPFILE` without `O_DIRECTORY`
const O_TMPFILE_FLAG: i32 = 1 << 22;
const BTRFS_IOC_SUBVOL_CREATE: i32 = 0x5000_940e;
const BTRFS_IOC_SUBVOL_CREATE_V2: i32 = 0x5000_9418;

pub struct Maps {
    pub userns_managed: OwnedFd,
    pub userns_setgroups_deny: OwnedFd,
    pub userns_ringbuf: OwnedFd,
}

// Slots on the stack.
const MOUNT: i16 = -8;
const CRED: i16 = -16;
const MANAGED: i16 = -24;
const FS_USERNS: i16 = -32;
const EXTENTS: i16 = -40;
const EXTENT: i16 = -56;
const INODE: i16 = -60;
const FSUID: i16 = -64;
const FSGID: i16 = -68;
const UID: i16 = -72;
const GID: i16 = -76;

/// Where the members are that we look at, in the running kernel.
struct Offsets {
    path_mnt: i16,
    file_mnt: i16,
    file_f_flags: i16,
    mnt_sb: i16,
    mnt_idmap: i16,
    s_user_ns: i16,
    s_magic: i16,
    s_fs_info: i16,
    task_cred: i16,
    cred_user_ns: i16,
    cred_fsuid: i16,
    cred_fsgid: i16,
    userns_parent: i16,
    userns_inum: i16,
    /// The UID and the GID map.
    userns_map: [i16; 2],
    idmap_map: [i16; 2],
    nr_extents: i16,
    extent: i16,
    forward: i16,
    reverse: i16,
    /// `ovl_fs.layers` and `ovl_layer.mnt`, unless overlayfs is not available.
    overlay: Option<(u32, u32)>,
}

impl Offsets {
    fn new(btf: &Btf, overlay: Option<(u32, u32)>) -> Result<Self> {
        let member = |s: &str, m: &str| {
            // The immediate offset of an instruction has 16 bits.
            i16::try_from(btf.member(s, m)?).or(Err(Errno::ERANGE))
        };
        let path_mnt = member("path", "mnt")?;
        Ok(Self {
            path_mnt,
            file_mnt: member("file", "f_path")? + path_mnt,
            file_f_flags: member("file", "f_flags")?,
            mnt_sb: member("vfsmount", "mnt_sb")?,
            mnt_idmap: member("vfsmount", "mnt_idmap")?,
            s_user_ns: member("super_block", "s_user_ns")?,
            s_magic: member("super_block", "s_magic")?,
            s_fs_info: member("super_block", "s_fs_info")?,
            task_cred: member("task_struct", "cred")?,
            cred_user_ns: member("cred", "user_ns")?,
            cred_fsuid: member("cred", "fsuid")?,
            cred_fsgid: member("cred", "fsgid")?,
            userns_parent: member("user_namespace", "parent")?,
            userns_inum: member("user_namespace", "ns")? + member("ns_common", "inum")?,
            userns_map: [
                member("user_namespace", "uid_map")?,
                member("user_namespace", "gid_map")?,
            ],
            idmap_map: [
                member("mnt_idmap", "uid_map")?,
                member("mnt_idmap", "gid_map")?,
            ],
            nr_extents: member("uid_gid_map", "nr_extents")?,
            extent: member("uid_gid_map", "extent")?,
            forward: member("uid_gid_map", "forward")?,
            reverse: member("uid_gid_map", "reverse")?,
            overlay,
        })
    }

    /// The layout of overlayfs is private to it. If it is a module only that has it, once it is loaded.
    fn overlay(btf: &mut Btf) -> Option<(u32, u32)> {
        if btf.structure("ovl_fs").is_err()
            && let Err(e) = btf.add_module("overlay")
        {
            log_debug_errno!(e, "Failed to load type information of overlayfs, ignoring");
        }
        Some((
            btf.member("ovl_fs", "layers").ok()?,
            btf.member("ovl_layer", "mnt").ok()?,
        ))
    }
}

/// The hooks end with one of these.
struct Verdict {
    allow: Label,
    deny: Label,
}

struct Program<'a> {
    a: Assembler,
    o: &'a Offsets,
    maps: &'a Maps,
    v: Verdict,
}

impl<'a> Program<'a> {
    fn new(o: &'a Offsets, maps: &'a Maps) -> Self {
        let mut a = Assembler::new();
        let v = Verdict {
            allow: a.label(),
            deny: a.label(),
        };
        Self { a, o, maps, v }
    }

    /// For the LSM hooks: r6 is the first argument, r9 the context. If a program before this one refused already that is
    /// what counts, and this is the case for `return ret` everywhere in C.
    fn begin(&mut self, n_args: i16) {
        let go_on = self.a.label();
        self.a.emit(&[
            BpfInsn::mov64_reg(BPF_REG_9, BPF_REG_1),
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_0, BPF_REG_9, 8 * n_args),
        ]);
        self.a.jump32_if(BPF_JEQ, BPF_REG_0, 0, go_on);
        self.a.emit(&[BpfInsn::exit()]);
        self.a.bind(go_on);
        self.a
            .emit(&[BpfInsn::ldx_mem(BPF_DW, BPF_REG_6, BPF_REG_9, 0)]);
    }

    fn end(mut self) -> Vec<BpfInsn> {
        self.a.bind(self.v.allow);
        self.a.return_imm(0);
        self.a.bind(self.v.deny);
        self.a.return_imm(-libc::EPERM);
        self.a.finish()
    }

    fn store(&mut self, size: u8, slot: i16, reg: u8) {
        self.a
            .emit(&[BpfInsn::stx_mem(size, BPF_REG_10, reg, slot)]);
    }

    fn load(&mut self, size: u8, reg: u8, slot: i16) {
        self.a
            .emit(&[BpfInsn::ldx_mem(size, reg, BPF_REG_10, slot)]);
    }

    /// Goes to `transient` if the ID in the register is one that we hand out.
    fn if_transient(&mut self, reg: u8, transient: Label) {
        for (min, max) in [
            (DYNAMIC_UID_MIN, DYNAMIC_UID_MAX),
            (CONTAINER_UID_MIN, CONTAINER_UID_MAX),
        ] {
            let other = self.a.label();
            self.a.jump32_if(BPF_JLT, reg, min as i32, other);
            self.a.jump32_if(BPF_JGT, reg, max as i32, other);
            self.a.jump(transient);
            self.a.bind(other);
        }
    }

    /// Finds the closest user namespace at or above the one in r6 that we provisioned, and leaves it in [`MANAGED`].
    /// Walking upwards is what keeps a nested one from shaking off the policy. Goes to `none` if there is none, and refuses
    /// if the chain is longer than the kernel permits, since then we cannot tell.
    fn find_managed_userns(&mut self, none: Label) {
        let [again, found] = [(); 2].map(|()| self.a.label());
        self.a.emit(&[BpfInsn::mov64_imm(BPF_REG_7, 0)]);
        self.a.bind(again);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_W,
            BPF_REG_1,
            BPF_REG_6,
            self.o.userns_inum,
        )]);
        self.store(BPF_W, INODE, BPF_REG_1);
        self.a.map_lookup(self.maps.userns_managed.as_fd(), INODE);
        self.a.jump_if(BPF_JNE, BPF_REG_0, 0, found);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_6,
            self.o.userns_parent,
        )]);
        self.a.jump_if(BPF_JEQ, BPF_REG_6, 0, none);
        self.a.emit(&[BpfInsn::alu64_imm(BPF_ADD, BPF_REG_7, 1)]);
        self.a
            .jump_if(BPF_JLT, BPF_REG_7, USER_NAMESPACE_DEPTH_MAX, again);
        self.a.jump(self.v.deny);
        self.a.bind(found);
        self.store(BPF_DW, MANAGED, BPF_REG_6);
    }

    /// Goes to `below` if the user namespace in r6 is the one in [`MANAGED`], or nested below it. Refuses if there are
    /// more levels than there can be.
    fn userns_is_below(&mut self, below: Label) {
        let [again, not_below] = [(); 2].map(|()| self.a.label());
        self.load(BPF_DW, BPF_REG_8, MANAGED);
        self.a.emit(&[BpfInsn::mov64_imm(BPF_REG_7, 0)]);
        self.a.bind(again);
        self.a.jump_if_reg(BPF_JEQ, BPF_REG_6, BPF_REG_8, below);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_6,
            self.o.userns_parent,
        )]);
        self.a.jump_if(BPF_JEQ, BPF_REG_6, 0, not_below);
        self.a.emit(&[BpfInsn::alu64_imm(BPF_ADD, BPF_REG_7, 1)]);
        self.a
            .jump_if(BPF_JLT, BPF_REG_7, USER_NAMESPACE_DEPTH_MAX, again);
        self.a.jump(self.v.deny);
        self.a.bind(not_below);
    }

    /// Leaves the extents of the map at r6 + `map` in r7, and their number in r9. Large maps have two arrays elsewhere, each
    /// sorted by one end, whose addresses share the storage of the inline extents. The kernel bisects them, a linear search
    /// finds the same. Goes to `empty` if there are none, and to `failed` if we cannot find out.
    fn uid_gid_map_extents(&mut self, map: i16, up: bool, empty: Label, failed: Label) {
        let [large, done] = [(); 2].map(|()| self.a.label());
        let array = if up { self.o.reverse } else { self.o.forward };
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_W,
            BPF_REG_9,
            BPF_REG_6,
            map + self.o.nr_extents,
        )]);
        self.a.jump_if(BPF_JEQ, BPF_REG_9, 0, empty);
        self.a.emit(&[BpfInsn::mov64_reg(BPF_REG_7, BPF_REG_6)]);
        self.a
            .jump_if(BPF_JGT, BPF_REG_9, UID_GID_MAP_MAX_BASE_EXTENTS, large);
        self.a.emit(&[BpfInsn::alu64_imm(
            BPF_ADD,
            BPF_REG_7,
            i32::from(map + self.o.extent),
        )]);
        self.a.jump(done);
        self.a.bind(large);
        self.a.emit(&[BpfInsn::alu64_imm(
            BPF_ADD,
            BPF_REG_7,
            i32::from(map + array),
        )]);
        self.probe_read(EXTENTS, 8, BPF_REG_7, failed);
        self.load(BPF_DW, BPF_REG_7, EXTENTS);
        self.a.jump_if(BPF_JEQ, BPF_REG_7, 0, failed);
        self.a.bind(done);
    }

    /// Copies from the kernel. Unlike with loads the verifier does not care about the address, so it can change in a loop.
    fn probe_read(&mut self, slot: i16, size: i32, from: u8, failed: Label) {
        self.a.stack_address(BPF_REG_1, slot);
        self.a.emit(&[
            BpfInsn::mov32_imm(BPF_REG_2, size),
            BpfInsn::mov64_reg(BPF_REG_3, from),
            BpfInsn::call(BPF_FUNC_PROBE_READ_KERNEL),
        ]);
        self.a.jump_if(BPF_JNE, BPF_REG_0, 0, failed);
    }

    /// Runs `body` with each extent in turn in [`EXTENT`]. It gets the label that goes on with the next one, and has to leave
    /// r6, r7 and r9 alone.
    fn for_each_extent(&mut self, body: impl FnOnce(&mut Self, Label)) {
        let [again, next, done] = [(); 3].map(|()| self.a.label());
        self.a.emit(&[BpfInsn::mov64_imm(BPF_REG_6, 0)]);
        self.a.bind(again);
        self.a.jump_if_reg(BPF_JGE, BPF_REG_6, BPF_REG_9, done);
        self.probe_read(EXTENT, EXTENT_SIZE, BPF_REG_7, self.v.deny);
        body(self, next);
        self.a.bind(next);
        self.a.emit(&[
            BpfInsn::alu64_imm(BPF_ADD, BPF_REG_7, EXTENT_SIZE),
            BpfInsn::alu64_imm(BPF_ADD, BPF_REG_6, 1),
        ]);
        self.a
            .jump_if(BPF_JLT, BPF_REG_6, UID_GID_MAP_MAX_EXTENTS, again);
        self.a.bind(done);
    }

    /// `map_id_range_up()` or `map_id_range_down()` of the kernel: translates the ID in r8 through the map at r6 + `map`. The
    /// result is -1 if the ID is not mapped. A map that we cannot read tells us nothing, so then we refuse.
    fn uid_gid_map_translate(&mut self, map: i16, up: bool) {
        let [unmapped, done] = [(); 2].map(|()| self.a.label());
        let (from, to) = if up {
            (EXTENT_LOWER_FIRST, EXTENT_FIRST)
        } else {
            (EXTENT_FIRST, EXTENT_LOWER_FIRST)
        };
        self.uid_gid_map_extents(map, up, unmapped, self.v.deny);
        self.for_each_extent(|p, next| {
            p.load(BPF_W, BPF_REG_1, EXTENT + from);
            p.a.jump_if_reg(BPF_JGT, BPF_REG_1, BPF_REG_8, next);
            p.a.emit(&[
                BpfInsn::mov64_reg(BPF_REG_2, BPF_REG_8),
                BpfInsn::alu64_reg(BPF_SUB, BPF_REG_2, BPF_REG_1),
            ]);
            p.load(BPF_W, BPF_REG_3, EXTENT + EXTENT_COUNT);
            p.a.jump_if_reg(BPF_JGE, BPF_REG_2, BPF_REG_3, next);
            p.load(BPF_W, BPF_REG_8, EXTENT + to);
            p.a.emit(&[
                BpfInsn::alu64_reg(BPF_ADD, BPF_REG_8, BPF_REG_2),
                BpfInsn::mov32_reg(BPF_REG_8, BPF_REG_8),
            ]);
            p.a.jump(done);
        });
        self.a.bind(unmapped);
        self.a.emit(&[BpfInsn::mov32_imm(BPF_REG_8, -1)]);
        self.a.bind(done);
    }

    /// `from_vfsuid()` or `from_vfsgid()` of the kernel: what is recorded on disk if the ID in `from` creates an object on
    /// [`MOUNT`], whose user namespace is [`FS_USERNS`]. -1 if the ID does not map, then the kernel refuses anyway.
    fn mount_map_id(&mut self, from: i16, gid: usize, to: i16) {
        let [store, skip] = [(); 2].map(|()| self.a.label());
        self.load(BPF_W, BPF_REG_8, from);
        self.load(BPF_DW, BPF_REG_6, MOUNT);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_6,
            self.o.mnt_idmap,
        )]);
        self.a.jump_if(BPF_JEQ, BPF_REG_6, 0, store);

        // The kernel's nop_mnt_idmap and invalid_mnt_idmap have empty maps. With the latter the operation fails later on,
        // so to take it for an identity mapping only makes us stricter.
        let map = self.o.idmap_map[gid];
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_W,
            BPF_REG_1,
            BPF_REG_6,
            map + self.o.nr_extents,
        )]);
        self.a.jump_if(BPF_JEQ, BPF_REG_1, 0, skip);
        self.uid_gid_map_translate(map, true);
        self.a.jump32_if(BPF_JEQ, BPF_REG_8, -1, store);
        self.a.bind(skip);

        // initial_idmapping(): only the initial user namespace has no parent.
        self.load(BPF_DW, BPF_REG_6, FS_USERNS);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_1,
            BPF_REG_6,
            self.o.userns_parent,
        )]);
        self.a.jump_if(BPF_JEQ, BPF_REG_1, 0, store);
        self.uid_gid_map_translate(self.o.userns_map[gid], false);
        self.a.bind(store);
        self.store(BPF_W, to, BPF_REG_8);
    }

    /// Loads the credentials of the calling task to r6.
    fn current_cred(&mut self) {
        self.a.emit(&[
            BpfInsn::call(BPF_FUNC_GET_CURRENT_TASK_BTF),
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_6, BPF_REG_0, self.o.task_cred),
        ]);
        self.a.jump_if(BPF_JEQ, BPF_REG_6, 0, self.v.deny);
    }

    /// Allows everything on the mount in r1 if it is a cgroupfs, which has a single superblock that belongs to the initial
    /// user namespace, and cannot be idmapped. There a transient range only owns the cgroup that we delegated to it. Loads the
    /// superblock to r1, else.
    fn mount_is_exempt(&mut self) {
        self.a.emit(&[
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_1, BPF_REG_1, self.o.mnt_sb),
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_2, BPF_REG_1, self.o.s_magic),
        ]);
        self.a
            .jump32_if(BPF_JEQ, BPF_REG_2, CGROUP2_SUPER_MAGIC, self.v.allow);
    }

    /// Decides whether the calling task may create an object on the mount in r6: not if it would end up owned by a transient
    /// ID on a file system that outlives the user namespace.
    fn validate_mount(mut self) -> Vec<BpfInsn> {
        let (allow, deny) = (self.v.allow, self.v.deny);
        let transient = self.a.label();
        self.store(BPF_DW, MOUNT, BPF_REG_6);
        self.current_cred();
        self.store(BPF_DW, CRED, BPF_REG_6);
        for (offset, slot) in [(self.o.cred_fsuid, FSUID), (self.o.cred_fsgid, FSGID)] {
            self.a
                .emit(&[BpfInsn::ldx_mem(BPF_W, BPF_REG_7, BPF_REG_6, offset)]);
            self.store(BPF_W, slot, BPF_REG_7);
        }
        for slot in [FSUID, FSGID] {
            self.load(BPF_W, BPF_REG_7, slot);
            self.if_transient(BPF_REG_7, transient);
        }
        // Others are never recycled by us.
        self.a.jump(allow);

        self.a.bind(transient);
        self.load(BPF_DW, BPF_REG_6, CRED);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_6,
            self.o.cred_user_ns,
        )]);
        self.find_managed_userns(allow);
        self.load(BPF_DW, BPF_REG_1, MOUNT);
        self.mount_is_exempt();
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_1,
            self.o.s_user_ns,
        )]);
        self.store(BPF_DW, FS_USERNS, BPF_REG_6);
        self.userns_is_below(allow);

        self.mount_map_id(FSUID, 0, UID);
        self.mount_map_id(FSGID, 1, GID);
        for slot in [UID, GID] {
            self.load(BPF_W, BPF_REG_7, slot);
            self.if_transient(BPF_REG_7, deny);
        }
        self.a.jump(allow);
        self.end()
    }

    /// For hooks whose argument with this index is a path.
    fn path_hook(mut self, n_args: i16, path: i16) -> Vec<BpfInsn> {
        self.begin(n_args);
        self.a.emit(&[
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_6, BPF_REG_9, 8 * path),
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_6, BPF_REG_6, self.o.path_mnt),
        ]);
        self.validate_mount()
    }

    /// IDs arrive with the idmapping of the mount applied already, unlike in the other hooks, so we can look at them
    /// directly. User namespaces that others provisioned may write to our ranges, as systemd-nspawn --private-users=pick does.
    fn path_chown(mut self) -> Vec<BpfInsn> {
        self.begin(3);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_6,
            self.o.path_mnt,
        )]);
        self.store(BPF_DW, MOUNT, BPF_REG_6);
        for (arg, slot) in [(1, UID), (2, GID)] {
            self.a
                .emit(&[BpfInsn::ldx_mem(BPF_DW, BPF_REG_7, BPF_REG_9, 8 * arg)]);
            self.store(BPF_W, slot, BPF_REG_7);
        }
        self.current_cred();
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_6,
            self.o.cred_user_ns,
        )]);
        self.find_managed_userns(self.v.allow);
        self.load(BPF_DW, BPF_REG_1, MOUNT);
        self.mount_is_exempt();
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_1,
            self.o.s_user_ns,
        )]);
        self.userns_is_below(self.v.allow);
        for slot in [UID, GID] {
            self.load(BPF_W, BPF_REG_7, slot);
            self.if_transient(BPF_REG_7, self.v.deny);
        }
        self.a.jump(self.v.allow);
        self.end()
    }

    /// A process on the host can open an `O_TMPFILE` again through /proc/self/fd, without keeping the user namespace of its
    /// creator alive. So the inode can outlive its transient IDs, even if `O_EXCL` prevents that it gets a name.
    fn file_open(mut self) -> Vec<BpfInsn> {
        let tmpfile = self.a.label();
        self.begin(1);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_W,
            BPF_REG_1,
            BPF_REG_6,
            self.o.file_f_flags,
        )]);
        self.a
            .jump32_if(BPF_JSET, BPF_REG_1, O_TMPFILE_FLAG, tmpfile);
        self.a.jump(self.v.allow);
        self.a.bind(tmpfile);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_6,
            self.o.file_mnt,
        )]);
        self.validate_mount()
    }

    /// `RENAME_WHITEOUT` puts a whiteout that belongs to the calling task in place of the source, past the hook for mknod().
    fn path_rename(mut self) -> Vec<BpfInsn> {
        let whiteout = self.a.label();
        self.begin(5);
        self.a
            .emit(&[BpfInsn::ldx_mem(BPF_DW, BPF_REG_1, BPF_REG_9, 8 * 4)]);
        self.a
            .jump32_if(BPF_JSET, BPF_REG_1, RENAME_WHITEOUT, whiteout);
        self.a.jump(self.v.allow);
        self.a.bind(whiteout);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_6,
            self.o.path_mnt,
        )]);
        self.validate_mount()
    }

    /// Btrfs creates the root inodes of subvolumes without calling any of the hooks for paths or inodes.
    fn file_ioctl(mut self) -> Vec<BpfInsn> {
        let create = self.a.label();
        self.begin(3);
        self.a
            .emit(&[BpfInsn::ldx_mem(BPF_DW, BPF_REG_1, BPF_REG_9, 8)]);
        self.a
            .jump32_if(BPF_JEQ, BPF_REG_1, BTRFS_IOC_SUBVOL_CREATE, create);
        self.a
            .jump32_if(BPF_JEQ, BPF_REG_1, BTRFS_IOC_SUBVOL_CREATE_V2, create);
        self.a.jump(self.v.allow);
        self.a.bind(create);
        self.a.emit(&[
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_6, BPF_REG_6, self.o.file_mnt),
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_1, BPF_REG_6, self.o.mnt_sb),
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_1, BPF_REG_1, self.o.s_magic),
        ]);
        self.a
            .jump32_if(BPF_JNE, BPF_REG_1, BTRFS_SUPER_MAGIC, self.v.allow);
        self.validate_mount()
    }

    /// Goes to `refuse` unless the map at r6 + `map`, that of an idmapped mount, never leads to a transient ID on disk. IDs
    /// that no extent covers make the write fail, so they do no harm. An empty map is the identity mapping.
    fn idmap_map_neutralizes_transient(&mut self, map: i16, refuse: Label) {
        self.uid_gid_map_extents(map, true, refuse, refuse);
        self.for_each_extent(|p, next| {
            p.load(BPF_W, BPF_REG_2, EXTENT + EXTENT_COUNT);
            p.a.jump_if(BPF_JEQ, BPF_REG_2, 0, next);
            p.load(BPF_W, BPF_REG_1, EXTENT + EXTENT_FIRST);
            // The last one, in 64 bits.
            p.a.emit(&[
                BpfInsn::alu64_reg(BPF_ADD, BPF_REG_2, BPF_REG_1),
                BpfInsn::alu64_imm(BPF_ADD, BPF_REG_2, -1),
            ]);
            for (min, max) in [
                (DYNAMIC_UID_MIN, DYNAMIC_UID_MAX),
                (CONTAINER_UID_MIN, CONTAINER_UID_MAX),
            ] {
                let no_overlap = p.a.label();
                p.a.jump_if(BPF_JGT, BPF_REG_1, max as i32, no_overlap);
                p.a.jump_if(BPF_JLT, BPF_REG_2, min as i32, no_overlap);
                p.a.jump(refuse);
                p.a.bind(no_overlap);
            }
        });
    }

    /// A write to an overlay mount creates the real inode on the upper layer past the hooks for paths. The one that is called
    /// sees the overlay itself, which belongs to the user namespace of the client. So the upper layer is judged here, when it is
    /// mounted, whether that is read-only (which can be changed later) or not. The work directory has to be on the same mount.
    ///
    /// What overlayfs did to the upper layer before this hook is called cannot be undone: the directories work and index.
    fn sb_kern_mount(mut self, rdonly_cast: u32, vfsmount: u32) -> Vec<BpfInsn> {
        const TMP: i16 = -88;
        const RESULT: i16 = -96;
        const SUPER_BLOCK: i16 = -104;
        let (allow, deny) = (self.v.allow, self.v.deny);
        self.begin(1);
        self.store(BPF_DW, SUPER_BLOCK, BPF_REG_6);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_1,
            BPF_REG_6,
            self.o.s_magic,
        )]);
        self.a
            .jump32_if(BPF_JNE, BPF_REG_1, OVERLAYFS_SUPER_MAGIC, allow);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_6,
            self.o.s_user_ns,
        )]);
        self.find_managed_userns(allow);

        let Some((layers, mnt)) = self.o.overlay else {
            self.a.jump(deny);
            return self.end();
        };
        // One member at a time: only the last one may be missing, everything else means that we could not read it.
        self.load(BPF_DW, BPF_REG_6, SUPER_BLOCK);
        for (offset, missing) in [
            (self.o.s_fs_info as u32, deny),
            (layers, deny),
            (mnt, allow),
        ] {
            self.a.core_read(BPF_REG_6, &[offset], 8, TMP, RESULT);
            self.load(BPF_DW, BPF_REG_6, RESULT);
            self.a.jump_if(BPF_JEQ, BPF_REG_6, 0, missing);
        }

        // To the verifier that is a number, so it has to be told what the address is.
        self.a.emit(&[
            BpfInsn::mov64_reg(BPF_REG_1, BPF_REG_6),
            BpfInsn::mov64_imm(BPF_REG_2, vfsmount as i32),
            BpfInsn::call_kfunc(rdonly_cast),
        ]);
        self.store(BPF_DW, MOUNT, BPF_REG_0);
        self.a.emit(&[
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_6, BPF_REG_0, self.o.mnt_sb),
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_6, BPF_REG_6, self.o.s_user_ns),
        ]);
        self.store(BPF_DW, FS_USERNS, BPF_REG_6);
        self.userns_is_below(allow);

        // It outlives the namespace. That is fine in the initial user namespace, if its idmapping maps our ranges away.
        self.load(BPF_DW, BPF_REG_6, FS_USERNS);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_1,
            BPF_REG_6,
            self.o.userns_parent,
        )]);
        self.a.jump_if(BPF_JNE, BPF_REG_1, 0, deny);
        for map in self.o.idmap_map {
            self.load(BPF_DW, BPF_REG_6, MOUNT);
            self.a.emit(&[BpfInsn::ldx_mem(
                BPF_DW,
                BPF_REG_6,
                BPF_REG_6,
                self.o.mnt_idmap,
            )]);
            self.a.jump_if(BPF_JEQ, BPF_REG_6, 0, deny);
            self.idmap_map_neutralizes_transient(map, deny);
        }
        self.a.jump(allow);
        self.end()
    }

    /// Looks for the closest user namespace that is in one of the maps. A task could get around this otherwise with one more
    /// user namespace that has the same users and groups.
    fn task_fix_setgroups(mut self) -> Vec<BpfInsn> {
        let again = self.a.label();
        self.begin(2);
        self.a.emit(&[
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_6, BPF_REG_6, self.o.cred_user_ns),
            BpfInsn::mov64_imm(BPF_REG_7, 0),
        ]);
        self.a.bind(again);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_W,
            BPF_REG_1,
            BPF_REG_6,
            self.o.userns_inum,
        )]);
        self.store(BPF_W, INODE, BPF_REG_1);
        self.a
            .map_lookup(self.maps.userns_setgroups_deny.as_fd(), INODE);
        self.a.jump_if(BPF_JNE, BPF_REG_0, 0, self.v.deny);
        self.a.map_lookup(self.maps.userns_managed.as_fd(), INODE);
        self.a.jump_if(BPF_JNE, BPF_REG_0, 0, self.v.allow);
        self.a.emit(&[BpfInsn::ldx_mem(
            BPF_DW,
            BPF_REG_6,
            BPF_REG_6,
            self.o.userns_parent,
        )]);
        self.a.jump_if(BPF_JEQ, BPF_REG_6, 0, self.v.allow);
        self.a.emit(&[BpfInsn::alu64_imm(BPF_ADD, BPF_REG_7, 1)]);
        self.a
            .jump_if(BPF_JLT, BPF_REG_7, USER_NAMESPACE_DEPTH_MAX, again);
        self.a.jump(self.v.deny);
        self.end()
    }

    /// Tells us that a user namespace that is in one of the maps just went away. There is no better hook for that.
    fn retire_userns_sysctls(mut self, rdonly_cast: u32, user_namespace: u32) -> Vec<BpfInsn> {
        let notify = self.a.label();
        self.a.emit(&[
            BpfInsn::ldx_mem(BPF_DW, BPF_REG_1, BPF_REG_1, FIRST_ARGUMENT),
            BpfInsn::mov64_imm(BPF_REG_2, user_namespace as i32),
            BpfInsn::call_kfunc(rdonly_cast),
            BpfInsn::ldx_mem(BPF_W, BPF_REG_1, BPF_REG_0, self.o.userns_inum),
        ]);
        self.store(BPF_W, INODE, BPF_REG_1);
        for map in [&self.maps.userns_managed, &self.maps.userns_setgroups_deny] {
            self.a.map_lookup(map.as_fd(), INODE);
            self.a.jump_if(BPF_JNE, BPF_REG_0, 0, notify);
        }
        self.a.return_imm(0);
        self.a.bind(notify);
        self.a.load_map(BPF_REG_1, self.maps.userns_ringbuf.as_fd());
        self.a.stack_address(BPF_REG_2, INODE);
        self.a.emit(&[
            BpfInsn::mov64_imm(BPF_REG_3, 4),
            BpfInsn::mov64_imm(BPF_REG_4, 0),
            BpfInsn::call(BPF_FUNC_RINGBUF_OUTPUT),
        ]);
        self.a.return_imm(0);
        self.a.finish()
    }
}

/// Of a function of the kernel, in `struct pt_regs`.
const FIRST_ARGUMENT: i16 = if cfg!(target_arch = "x86_64") {
    112
} else if cfg!(target_arch = "aarch64") {
    0
} else if cfg!(target_arch = "riscv64") {
    80
} else {
    panic!("unknown layout of pt_regs")
};

/// What a program is attached to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    /// The name of an LSM hook.
    Lsm(&'static str),
    Kprobe(&'static str),
}

impl Hook {
    /// The programs are called `userns_restrict_*` in C, this is what comes after that.
    pub fn name(self) -> &'static str {
        match self {
            Self::Lsm(name) | Self::Kprobe(name) => name,
        }
    }
}

fn load_lsm(btf: &Btf, name: &'static str, instructions: &[BpfInsn]) -> Result<(Hook, OwnedFd)> {
    let spec = ProgramSpec {
        prog_type: BPF_PROG_TYPE_LSM,
        name: "userns_restrict",
        expected_attach_type: BPF_LSM_MAC,
        attach_btf_id: btf.function(&format!("bpf_lsm_{name}"))?,
        ..Default::default()
    };
    Ok((Hook::Lsm(name), bpf_prog_load(&spec, instructions)?))
}

/// Loads all programs, in the order of C, without attaching them.
pub fn load(maps: &Maps) -> Result<Vec<(Hook, OwnedFd)>> {
    let mut btf = Btf::load_vmlinux()?;
    let rdonly_cast = btf.function("bpf_rdonly_cast")?;
    let (vfsmount, user_namespace) = (btf.structure("vfsmount")?, btf.structure("user_namespace")?);
    let has_compat_ioctl = btf.function("bpf_lsm_file_ioctl_compat").is_ok();
    let overlay = Offsets::overlay(&mut btf);
    let o = Offsets::new(&btf, overlay)?;
    let p = || Program::new(&o, maps);

    let mut programs = vec![
        load_lsm(&btf, "path_chown", &p().path_chown())?,
        load_lsm(&btf, "path_mkdir", &p().path_hook(3, 0))?,
        // Regular files, too, except for those with O_TMPFILE.
        load_lsm(&btf, "path_mknod", &p().path_hook(4, 0))?,
        load_lsm(&btf, "path_symlink", &p().path_hook(3, 0))?,
        load_lsm(&btf, "path_link", &p().path_hook(3, 1))?,
        load_lsm(&btf, "file_open", &p().file_open())?,
        load_lsm(&btf, "path_rename", &p().path_rename())?,
        load_lsm(&btf, "file_ioctl", &p().file_ioctl())?,
    ];
    if has_compat_ioctl {
        programs.push(load_lsm(&btf, "file_ioctl_compat", &p().file_ioctl())?);
    }
    programs.push(load_lsm(
        &btf,
        "sb_kern_mount",
        &p().sb_kern_mount(rdonly_cast, vfsmount),
    )?);
    programs.push(load_lsm(
        &btf,
        "task_fix_setgroups",
        &p().task_fix_setgroups(),
    )?);
    let spec = ProgramSpec {
        prog_type: BPF_PROG_TYPE_KPROBE,
        name: "userns_restrict",
        ..Default::default()
    };
    let instructions = p().retire_userns_sysctls(rdonly_cast, user_namespace);
    programs.push((
        Hook::Kprobe("retire_userns_sysctls"),
        bpf_prog_load(&spec, &instructions)?,
    ));
    Ok(programs)
}

/// The hook as it is called on the command line of the kernel, for [`sd_bpf::bpf_link`].
pub fn attach(hook: Hook, program: BorrowedFd<'_>) -> Result<OwnedFd> {
    match hook {
        Hook::Lsm(_) => sd_bpf::bpf_link::bpf_program_attach_lsm(program),
        Hook::Kprobe(function) => {
            let Ok(function) = CString::new(function) else {
                return Err(Errno::EINVAL);
            };
            sd_bpf::bpf_link::bpf_program_attach_kprobe(program, &function)
        }
    }
}
