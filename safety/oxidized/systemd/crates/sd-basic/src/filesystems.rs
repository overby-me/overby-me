use crate::{Errno, Result};

pub type FsType = libc::c_long;

pub const AAFS_MAGIC: FsType = 0x5a3c_69f0;
pub const ADFS_SUPER_MAGIC: FsType = 0xadf5;
pub const AFFS_SUPER_MAGIC: FsType = 0xadff;
pub const AFS_FS_MAGIC: FsType = 0x6b41_4653;
pub const AFS_SUPER_MAGIC: FsType = 0x5346_414f;
pub const ANON_INODE_FS_MAGIC: FsType = 0x904_1934;
pub const AUTOFS_SUPER_MAGIC: FsType = 0x187;
pub const BALLOON_KVM_MAGIC: FsType = 0x1366_1366;
pub const BCACHEFS_SUPER_MAGIC: FsType = 0xca45_1a4e;
pub const BDEVFS_MAGIC: FsType = 0x6264_6576;
pub const BINDERFS_SUPER_MAGIC: FsType = 0x6c6f_6f70;
pub const BINFMTFS_MAGIC: FsType = 0x4249_4e4d;
pub const BPF_FS_MAGIC: FsType = 0xcafe_4a11;
pub const BTRFS_SUPER_MAGIC: FsType = 0x9123_683e;
pub const BTRFS_TEST_MAGIC: FsType = 0x7372_7279;
pub const CGROUP_SUPER_MAGIC: FsType = 0x27_e0eb;
pub const CEPH_SUPER_MAGIC: FsType = 0xc3_6400;
pub const CGROUP2_SUPER_MAGIC: FsType = 0x6367_7270;
pub const CIFS_SUPER_MAGIC: FsType = 0xff53_4d42;
pub const SMB2_SUPER_MAGIC: FsType = 0xfe53_4d42;
pub const CODA_SUPER_MAGIC: FsType = 0x7375_7245;
pub const CONFIGFS_MAGIC: FsType = 0x6265_6570;
pub const CRAMFS_MAGIC: FsType = 0x28cd_3d45;
pub const DAXFS_MAGIC: FsType = 0x6464_6178;
pub const DEBUGFS_MAGIC: FsType = 0x6462_6720;
pub const DEVMEM_MAGIC: FsType = 0x454d_444d;
pub const DEVPTS_SUPER_MAGIC: FsType = 0x1cd1;
pub const TMPFS_MAGIC: FsType = 0x102_1994;
pub const DMA_BUF_MAGIC: FsType = 0x444d_4142;
pub const ECRYPTFS_SUPER_MAGIC: FsType = 0xf15f;
pub const EFIVARFS_MAGIC: FsType = 0xde5e_81e4;
pub const EFS_SUPER_MAGIC: FsType = 0x41_4a53;
pub const EROFS_SUPER_MAGIC_V1: FsType = 0xe0f5_e1e2;
pub const EXT2_SUPER_MAGIC: FsType = 0xef53;
pub const EXT3_SUPER_MAGIC: FsType = 0xef53;
pub const EXT4_SUPER_MAGIC: FsType = 0xef53;
pub const EXFAT_SUPER_MAGIC: FsType = 0x2011_bab0;
pub const F2FS_SUPER_MAGIC: FsType = 0xf2f5_2010;
pub const FAIL_FS_MAGIC: FsType = 0x4641_494c;
pub const FUSE_SUPER_MAGIC: FsType = 0x6573_5546;
pub const FUSE_CTL_SUPER_MAGIC: FsType = 0x6573_5543;
pub const GFS2_MAGIC: FsType = 0x116_1970;
pub const GUEST_MEMFD_MAGIC: FsType = 0x474d_454d;
pub const HOSTFS_SUPER_MAGIC: FsType = 0xc0_ffee;
pub const HPFS_SUPER_MAGIC: FsType = 0xf995_e849;
pub const HUGETLBFS_MAGIC: FsType = 0x9584_58f6;
pub const ISOFS_SUPER_MAGIC: FsType = 0x9660;
pub const JFFS2_SUPER_MAGIC: FsType = 0x72b6;
pub const MINIX_SUPER_MAGIC: FsType = 0x137f;
pub const MINIX_SUPER_MAGIC2: FsType = 0x138f;
pub const MINIX2_SUPER_MAGIC: FsType = 0x2468;
pub const MINIX2_SUPER_MAGIC2: FsType = 0x2478;
pub const MINIX3_SUPER_MAGIC: FsType = 0x4d5a;
pub const MQUEUE_MAGIC: FsType = 0x1980_0202;
pub const MSDOS_SUPER_MAGIC: FsType = 0x4d44;
pub const NCP_SUPER_MAGIC: FsType = 0x564c;
pub const NFS_SUPER_MAGIC: FsType = 0x6969;
pub const NILFS_SUPER_MAGIC: FsType = 0x3434;
pub const NSFS_MAGIC: FsType = 0x6e73_6673;
pub const NTFS_SB_MAGIC: FsType = 0x5346_544e;
pub const NTFS3_SUPER_MAGIC: FsType = 0x7366_746e;
pub const NULL_FS_MAGIC: FsType = 0x4e55_4c4c;
pub const OCFS2_SUPER_MAGIC: FsType = 0x7461_636f;
pub const OPENPROM_SUPER_MAGIC: FsType = 0x9fa1;
pub const ORANGEFS_DEVREQ_MAGIC: FsType = 0x2003_0529;
pub const OVERLAYFS_SUPER_MAGIC: FsType = 0x794c_7630;
pub const PID_FS_MAGIC: FsType = 0x5049_4446;
pub const PIPEFS_MAGIC: FsType = 0x5049_5045;
pub const PPC_CMM_MAGIC: FsType = 0xc757_1590;
pub const PROC_SUPER_MAGIC: FsType = 0x9fa0;
pub const PSTOREFS_MAGIC: FsType = 0x6165_676c;
pub const QNX4_SUPER_MAGIC: FsType = 0x2f;
pub const QNX6_SUPER_MAGIC: FsType = 0x6819_1122;
pub const RAMFS_MAGIC: FsType = 0x8584_58f6;
pub const RDTGROUP_SUPER_MAGIC: FsType = 0x765_5821;
pub const REISERFS_SUPER_MAGIC: FsType = 0x5265_4973;
pub const RPC_PIPEFS_SUPER_MAGIC: FsType = 0x6759_6969;
pub const SECRETMEM_MAGIC: FsType = 0x5345_434d;
pub const SECURITYFS_MAGIC: FsType = 0x7363_6673;
pub const SELINUX_MAGIC: FsType = 0xf97c_ff8c;
pub const SHIFTFS_MAGIC: FsType = 0x6a65_6a62;
pub const SMACK_MAGIC: FsType = 0x4341_5d53;
pub const SMB_SUPER_MAGIC: FsType = 0x517b;
pub const SOCKFS_MAGIC: FsType = 0x534f_434b;
pub const SQUASHFS_MAGIC: FsType = 0x7371_7368;
pub const SYSFS_MAGIC: FsType = 0x6265_6572;
pub const TRACEFS_MAGIC: FsType = 0x7472_6163;
pub const UDF_SUPER_MAGIC: FsType = 0x1501_3346;
pub const USBDEVICE_SUPER_MAGIC: FsType = 0x9fa2;
pub const VBOXSF_SUPER_MAGIC: FsType = 0x786f_4256;
pub const V9FS_MAGIC: FsType = 0x102_1997;
pub const XENFS_SUPER_MAGIC: FsType = 0xabba_1974;
pub const XFS_SUPER_MAGIC: FsType = 0x5846_5342;
pub const Z3FOLD_MAGIC: FsType = 0x33;
pub const ZONEFS_MAGIC: FsType = 0x5a4f_4653;
pub const ZSMALLOC_MAGIC: FsType = 0x5829_5829;

/// In the order of upstream's table, so that the first match wins.
const NAME_TO_MAGIC: &[(&str, &[FsType])] = &[
    ("apparmorfs", &[AAFS_MAGIC]),
    ("adfs", &[ADFS_SUPER_MAGIC]),
    ("affs", &[AFFS_SUPER_MAGIC]),
    ("afs", &[AFS_FS_MAGIC, AFS_SUPER_MAGIC]),
    ("anon_inodefs", &[ANON_INODE_FS_MAGIC]),
    ("autofs", &[AUTOFS_SUPER_MAGIC]),
    ("balloon-kvm", &[BALLOON_KVM_MAGIC]),
    ("bcachefs", &[BCACHEFS_SUPER_MAGIC]),
    ("bdev", &[BDEVFS_MAGIC]),
    ("binder", &[BINDERFS_SUPER_MAGIC]),
    ("binfmt_misc", &[BINFMTFS_MAGIC]),
    ("bpf", &[BPF_FS_MAGIC]),
    ("btrfs", &[BTRFS_SUPER_MAGIC]),
    ("btrfs_test_fs", &[BTRFS_TEST_MAGIC]),
    ("cpuset", &[CGROUP_SUPER_MAGIC]),
    ("ceph", &[CEPH_SUPER_MAGIC]),
    ("cgroup2", &[CGROUP2_SUPER_MAGIC]),
    ("cgroup", &[CGROUP_SUPER_MAGIC]),
    ("cifs", &[CIFS_SUPER_MAGIC, SMB2_SUPER_MAGIC]),
    ("coda", &[CODA_SUPER_MAGIC]),
    ("configfs", &[CONFIGFS_MAGIC]),
    ("cramfs", &[CRAMFS_MAGIC]),
    ("dax", &[DAXFS_MAGIC]),
    ("debugfs", &[DEBUGFS_MAGIC]),
    ("devmem", &[DEVMEM_MAGIC]),
    ("devpts", &[DEVPTS_SUPER_MAGIC]),
    ("devtmpfs", &[TMPFS_MAGIC]),
    ("dmabuf", &[DMA_BUF_MAGIC]),
    ("ecryptfs", &[ECRYPTFS_SUPER_MAGIC]),
    ("efivarfs", &[EFIVARFS_MAGIC]),
    ("efs", &[EFS_SUPER_MAGIC]),
    ("erofs", &[EROFS_SUPER_MAGIC_V1]),
    ("ext2", &[EXT2_SUPER_MAGIC]),
    ("ext3", &[EXT3_SUPER_MAGIC]),
    ("ext4", &[EXT4_SUPER_MAGIC]),
    ("exfat", &[EXFAT_SUPER_MAGIC]),
    ("f2fs", &[F2FS_SUPER_MAGIC]),
    ("failfs", &[FAIL_FS_MAGIC]),
    ("fuseblk", &[FUSE_SUPER_MAGIC]),
    ("fuse", &[FUSE_SUPER_MAGIC]),
    ("fusectl", &[FUSE_CTL_SUPER_MAGIC]),
    ("gfs", &[GFS2_MAGIC]),
    ("gfs2", &[GFS2_MAGIC]),
    ("gmem", &[GUEST_MEMFD_MAGIC]),
    ("hostfs", &[HOSTFS_SUPER_MAGIC]),
    ("hpfs", &[HPFS_SUPER_MAGIC]),
    ("hugetlbfs", &[HUGETLBFS_MAGIC]),
    ("iso9660", &[ISOFS_SUPER_MAGIC]),
    ("jffs2", &[JFFS2_SUPER_MAGIC]),
    (
        "minix",
        &[
            MINIX_SUPER_MAGIC,
            MINIX_SUPER_MAGIC2,
            MINIX2_SUPER_MAGIC,
            MINIX2_SUPER_MAGIC2,
            MINIX3_SUPER_MAGIC,
        ],
    ),
    ("mqueue", &[MQUEUE_MAGIC]),
    ("msdos", &[MSDOS_SUPER_MAGIC]),
    ("ncp", &[NCP_SUPER_MAGIC]),
    ("ncpfs", &[NCP_SUPER_MAGIC]),
    ("nfs", &[NFS_SUPER_MAGIC]),
    ("nfs4", &[NFS_SUPER_MAGIC]),
    ("nilfs2", &[NILFS_SUPER_MAGIC]),
    ("nsfs", &[NSFS_MAGIC]),
    ("ntfs", &[NTFS_SB_MAGIC]),
    ("ntfs3", &[NTFS3_SUPER_MAGIC]),
    ("nullfs", &[NULL_FS_MAGIC]),
    ("ocfs2", &[OCFS2_SUPER_MAGIC]),
    ("openpromfs", &[OPENPROM_SUPER_MAGIC]),
    ("orangefs", &[ORANGEFS_DEVREQ_MAGIC]),
    ("overlay", &[OVERLAYFS_SUPER_MAGIC]),
    ("pidfs", &[PID_FS_MAGIC]),
    ("pipefs", &[PIPEFS_MAGIC]),
    ("ppc-cmm", &[PPC_CMM_MAGIC]),
    ("proc", &[PROC_SUPER_MAGIC]),
    ("pstore", &[PSTOREFS_MAGIC]),
    ("pvfs2", &[ORANGEFS_DEVREQ_MAGIC]),
    ("qnx4", &[QNX4_SUPER_MAGIC]),
    ("qnx6", &[QNX6_SUPER_MAGIC]),
    ("ramfs", &[RAMFS_MAGIC]),
    ("resctrl", &[RDTGROUP_SUPER_MAGIC]),
    ("reiserfs", &[REISERFS_SUPER_MAGIC]),
    ("rpc_pipefs", &[RPC_PIPEFS_SUPER_MAGIC]),
    ("secretmem", &[SECRETMEM_MAGIC]),
    ("securityfs", &[SECURITYFS_MAGIC]),
    ("selinuxfs", &[SELINUX_MAGIC]),
    ("shiftfs", &[SHIFTFS_MAGIC]),
    ("smackfs", &[SMACK_MAGIC]),
    ("smb3", &[CIFS_SUPER_MAGIC]),
    ("smbfs", &[SMB_SUPER_MAGIC]),
    ("sockfs", &[SOCKFS_MAGIC]),
    ("squashfs", &[SQUASHFS_MAGIC]),
    ("sysfs", &[SYSFS_MAGIC]),
    ("tmpfs", &[TMPFS_MAGIC]),
    ("tracefs", &[TRACEFS_MAGIC]),
    ("udf", &[UDF_SUPER_MAGIC]),
    ("usbdevfs", &[USBDEVICE_SUPER_MAGIC]),
    ("vboxsf", &[VBOXSF_SUPER_MAGIC]),
    ("vfat", &[MSDOS_SUPER_MAGIC]),
    ("v9fs", &[V9FS_MAGIC]),
    ("xenfs", &[XENFS_SUPER_MAGIC]),
    ("xfs", &[XFS_SUPER_MAGIC]),
    ("z3fold", &[Z3FOLD_MAGIC]),
    ("zonefs", &[ZONEFS_MAGIC]),
    ("zsmalloc", &[ZSMALLOC_MAGIC]),
];

/// Names of older revisions whose magic belongs to a newer file system by now.
const OBSOLETE_NAMES: &[&str] = &[
    "cpuset", "devtmpfs", "ext2", "ext3", "fuseblk", "gfs", "msdos", "ncp", "nfs", "pvfs2", "smb3",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesystemGroup {
    BasicApi,
    Anonymous,
    Application,
    AuxiliaryApi,
    CommonBlock,
    HistoricalBlock,
    Network,
    PrivilegedApi,
    Security,
    Temporary,
    Known,
}

pub struct FilesystemSet {
    pub name: &'static str,
    pub help: &'static str,
    pub value: &'static [&'static str],
}

/// Indexed by [`FilesystemGroup`].
pub static FILESYSTEM_SETS: &[FilesystemSet] = &[
    FilesystemSet {
        name: "@basic-api",
        help: "Basic filesystem API",
        value: &[
            "cgroup", "cgroup2", "devpts", "devtmpfs", "mqueue", "proc", "sysfs",
        ],
    },
    FilesystemSet {
        name: "@anonymous",
        help: "Anonymous inodes",
        value: &["anon_inodefs", "pipefs", "sockfs"],
    },
    FilesystemSet {
        name: "@application",
        help: "Application virtual filesystems",
        value: &["autofs", "fuse", "overlay"],
    },
    FilesystemSet {
        name: "@auxiliary-api",
        help: "Auxiliary filesystem API",
        value: &[
            "binfmt_misc",
            "configfs",
            "efivarfs",
            "fusectl",
            "hugetlbfs",
            "rpc_pipefs",
            "securityfs",
        ],
    },
    FilesystemSet {
        name: "@common-block",
        help: "Common block device filesystems",
        value: &[
            "btrfs", "erofs", "exfat", "ext4", "f2fs", "iso9660", "ntfs3", "squashfs", "udf",
            "vfat", "xfs",
        ],
    },
    FilesystemSet {
        name: "@historical-block",
        help: "Historical block device filesystems",
        value: &["ext2", "ext3", "minix"],
    },
    FilesystemSet {
        name: "@network",
        help: "Well-known network filesystems",
        value: &[
            "afs", "ceph", "cifs", "gfs", "gfs2", "ncp", "ncpfs", "nfs", "nfs4", "ocfs2",
            "orangefs", "pvfs2", "smb3", "smbfs",
        ],
    },
    FilesystemSet {
        name: "@privileged-api",
        help: "Privileged filesystem API",
        value: &["bpf", "debugfs", "pstore", "tracefs"],
    },
    FilesystemSet {
        name: "@security",
        help: "Security/MAC API VFS",
        value: &["apparmorfs", "selinuxfs", "smackfs"],
    },
    FilesystemSet {
        name: "@temporary",
        help: "Temporary filesystems",
        value: &["ramfs", "tmpfs"],
    },
    FilesystemSet {
        name: "@known",
        help: "All known filesystems declared in the kernel",
        value: &[
            "apparmorfs",
            "adfs",
            "affs",
            "afs",
            "anon_inodefs",
            "autofs",
            "balloon-kvm",
            "bcachefs",
            "bdev",
            "binder",
            "binfmt_misc",
            "bpf",
            "btrfs",
            "btrfs_test_fs",
            "cpuset",
            "ceph",
            "cgroup2",
            "cgroup",
            "cifs",
            "coda",
            "configfs",
            "cramfs",
            "dax",
            "debugfs",
            "devmem",
            "devpts",
            "devtmpfs",
            "dmabuf",
            "ecryptfs",
            "efivarfs",
            "efs",
            "erofs",
            "ext2",
            "ext3",
            "ext4",
            "exfat",
            "f2fs",
            "failfs",
            "fuseblk",
            "fuse",
            "fusectl",
            "gfs",
            "gfs2",
            "gmem",
            "hostfs",
            "hpfs",
            "hugetlbfs",
            "iso9660",
            "jffs2",
            "minix",
            "mqueue",
            "msdos",
            "ncp",
            "ncpfs",
            "nfs",
            "nfs4",
            "nilfs2",
            "nsfs",
            "ntfs",
            "ntfs3",
            "nullfs",
            "ocfs2",
            "openpromfs",
            "orangefs",
            "overlay",
            "pidfs",
            "pipefs",
            "ppc-cmm",
            "proc",
            "pstore",
            "pvfs2",
            "qnx4",
            "qnx6",
            "ramfs",
            "resctrl",
            "reiserfs",
            "rpc_pipefs",
            "secretmem",
            "securityfs",
            "selinuxfs",
            "shiftfs",
            "smackfs",
            "smb3",
            "smbfs",
            "sockfs",
            "squashfs",
            "sysfs",
            "tmpfs",
            "tracefs",
            "udf",
            "usbdevfs",
            "vboxsf",
            "vfat",
            "v9fs",
            "xenfs",
            "xfs",
            "z3fold",
            "zonefs",
            "zsmalloc",
        ],
    },
];

pub fn fs_type_to_string(magic: FsType) -> Option<&'static str> {
    NAME_TO_MAGIC
        .iter()
        .find(|(name, magics)| magics.contains(&magic) && !OBSOLETE_NAMES.contains(name))
        .map(|(name, _)| *name)
}

pub fn fs_type_from_string(name: &str) -> Result<&'static [FsType]> {
    NAME_TO_MAGIC
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, magics)| *magics)
        .ok_or(Errno::EINVAL)
}

pub fn filesystem_set(group: FilesystemGroup) -> &'static FilesystemSet {
    &FILESYSTEM_SETS[group as usize]
}

pub fn filesystem_set_find(name: &str) -> Option<&'static FilesystemSet> {
    FILESYSTEM_SETS.iter().find(|s| s.name == name)
}

pub fn fs_in_group(s: &libc::statfs, group: FilesystemGroup) -> bool {
    filesystem_set(group)
        .value
        .iter()
        .any(|name| fs_type_from_string(name).is_ok_and(|m| m.contains(&s.f_type)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_sets_agree() {
        for set in FILESYSTEM_SETS {
            assert_eq!(filesystem_set_find(set.name).unwrap().help, set.help);
            for name in set.value {
                let magics = fs_type_from_string(name).unwrap();
                for m in magics {
                    let newest = fs_type_to_string(*m).unwrap();
                    assert!(
                        OBSOLETE_NAMES.contains(name) || newest == *name,
                        "{name} {newest}"
                    );
                }
            }
        }
        assert_eq!(
            filesystem_set(FilesystemGroup::Temporary).name,
            "@temporary"
        );
        assert_eq!(filesystem_set(FilesystemGroup::Known).name, "@known");
        assert_eq!(fs_type_from_string("nosuchfs"), Err(Errno::EINVAL));
        assert!(filesystem_set_find("basic-api").is_none());
    }
}
