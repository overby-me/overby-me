//! What takes privileges: loop devices, the device mapper, mounting, and the services that do it for others.
//!
//! These tests want to be root on a system that is not in use for anything else, with udev, systemd-mountfsd and
//! systemd-nsresourced running, and with sfdisk, mkfs.vfat, mkfs.ext4, mksquashfs, cryptsetup, veritysetup, dmsetup,
//! keyctl and openssl installed:
//! `cargo test -p sd-dissect --test privileged -- --include-ignored --test-threads=1` in a virtual machine.

use std::fs;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use nix::fcntl::OFlag;
use nix::mount::{MntFlags, umount2};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::gpt::PartitionDesignator as P;
use sd_basic::image_policy::{ImagePolicy, image_policy_from_string};
use sd_basic::mount_util::umount_recursive;
use sd_basic::namespace_util::userns_acquire_self_root;
use sd_basic::os_util::ImageClass;
use sd_basic::pidref::{PidRef, WaitStatus, pidref_wait_for_terminate};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::user_util::UID_INVALID;
use sd_basic::{Errno, Result};
use sd_dissect::blockdev_util::{blockdev_get_device_size, partition_node_of};
use sd_dissect::dissect_image::*;
use sd_dissect::loop_util::*;
use sd_dissect::mstack::{MStackFlags, mstack_apply};
use sd_dissect::nsresource::*;
use sd_dissect::reread_partition_table::{RereadPartitionTableFlags, reread_partition_table_fd};

const TABLE: &str = "label: gpt
size=32M, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B
size=32M, type=BC13C2FF-59E6-4262-A352-B275FD6F7172
size=32M, type=0657FD6D-A4AB-43C4-84E5-0933C84B4F4F
size=32M, type=4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709
size=32M, type=933AC7E1-2EB4-4F13-B844-0E14E2AEF915
";

fn setup_log() {
    sd_basic::log::log_parse_environment();
    let _ = sd_basic::log::log_open();
}

/// A directory that is removed in the end, with whatever is mounted in it.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path =
            Path::new("/var/tmp").join(format!("test-sd-dissect-{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self, sub: &str) -> String {
        self.0.join(sub).to_str().unwrap().to_owned()
    }

    fn mount_point(&self, sub: &str) -> String {
        let p = self.path(sub);
        fs::create_dir_all(&p).unwrap();
        p
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = umount_recursive(self.0.to_str().unwrap(), MntFlags::MNT_DETACH);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(cmd: &str, args: &[&str]) {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{cmd}: {e}"));
    assert!(
        out.status.success(),
        "{cmd} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn sfdisk(path: &str, table: &str) {
    fs::write(format!("{path}.table"), table).unwrap();
    run("sh", &["-c", "sfdisk --quiet \"$0\" <\"$0.table\"", path]);
}

fn found(m: &DissectedImage) -> Vec<P> {
    P::ALL
        .iter()
        .copied()
        .filter(|d| m.partition(*d).found)
        .collect()
}

const LAYOUT: [P; 5] = [P::Root, P::Home, P::Esp, P::Xbootldr, P::Swap];

fn fstypes(m: &DissectedImage) -> Vec<Option<&str>> {
    [P::Esp, P::Xbootldr, P::Root, P::Home]
        .iter()
        .map(|d| m.partition(*d).fstype.as_deref())
        .collect()
}

fn dissect(l: &Rc<LoopDevice>, flags: DissectImageFlags) -> DissectedImage {
    dissect_loop_device(l, None, None, None, None, flags).unwrap()
}

fn attach(
    fd: BorrowedFd,
    mode: OFlag,
    sector_size: u32,
    loop_flags: u32,
    lock: i32,
) -> Result<Rc<LoopDevice>> {
    loop_device_make(fd, Some(mode), 0, u64::MAX, sector_size, loop_flags, lock)
}

/// `loop_block` of upstream's test-loop-util
#[test]
#[ignore = "needs privileges"]
fn loop_devices_and_partitions() {
    setup_log();
    let dir = Dir::new("loop");
    let image = dir.path("image.raw");
    fs::File::create(&image)
        .unwrap()
        .set_len(256 * 1024 * 1024)
        .unwrap();
    sfdisk(&image, TABLE);
    let m = dissect_image_file(&image, None, None, None, None, DissectImageFlags::empty()).unwrap();
    assert_eq!(found(&m), LAYOUT);

    let file = fs::File::options()
        .read(true)
        .write(true)
        .open(&image)
        .unwrap();
    let l = attach(
        file.as_fd(),
        OFlag::O_RDWR,
        0,
        LO_FLAGS_PARTSCAN,
        libc::LOCK_EX,
    )
    .unwrap();
    assert!(!l.is_foreign() && l.created && l.diskseq != 0 && l.sector_size == 512);
    assert_eq!(
        (l.device_size, l.backing_file.as_deref()),
        (256 * 1024 * 1024, Some(image.as_str()))
    );
    let pinned =
        DissectImageFlags::ADD_PARTITION_DEVICES | DissectImageFlags::PIN_PARTITION_DEVICES;
    let m = dissect(&l, pinned);
    assert_eq!(found(&m), LAYOUT);
    let node = |d: P| m.partition(d).node.clone().unwrap();
    for (d, fs) in [
        (P::Esp, "vfat"),
        (P::Xbootldr, "vfat"),
        (P::Root, "ext4"),
        (P::Home, "ext4"),
    ] {
        run(&format!("mkfs.{fs}"), &[&node(d)]);
    }
    drop(m);

    let expected = [Some("vfat"), Some("vfat"), Some("ext4"), Some("ext4")];
    assert_eq!(fstypes(&dissect(&l, DissectImageFlags::empty())), expected);
    let mut m = dissect(&l, pinned);
    assert_eq!(fstypes(&m), expected);
    loop_device_flock(&l, libc::LOCK_SH).unwrap();

    // The first mount is writable and creates the mount points for the others.
    let target = dir.mount_point("mounted");
    dissected_image_mount(
        &mut m,
        Some(&target),
        UID_INVALID,
        UID_INVALID,
        None,
        DissectImageFlags::empty(),
    )
    .unwrap();
    for (sub, there) in [
        ("lost+found", true),
        ("home/lost+found", true),
        ("boot", true),
        ("srv", false),
    ] {
        assert_eq!(Path::new(&target).join(sub).exists(), there, "{sub}");
    }
    loop_device_flock(&l, libc::LOCK_UN).unwrap();
    umount_recursive(&target, MntFlags::empty()).unwrap();
    drop(m);
    let node = l.node.clone();
    drop(l);
    assert!(!Path::new(&format!("{node}p1")).exists());

    std::thread::scope(|s| {
        for i in 0..5 {
            let (file, dir) = (&file, &dir);
            s.spawn(move || {
                let target = dir.mount_point(&format!("thread{i}"));
                for _ in 0..3 {
                    let l = attach(
                        file.as_fd(),
                        OFlag::O_RDONLY,
                        0,
                        LO_FLAGS_PARTSCAN,
                        libc::LOCK_SH,
                    )
                    .unwrap();
                    let flags = DissectImageFlags::READ_ONLY
                        | DissectImageFlags::ADD_PARTITION_DEVICES
                        | DissectImageFlags::PIN_PARTITION_DEVICES;
                    let mut m = dissect(&l, flags);
                    assert_eq!(found(&m), LAYOUT);
                    let ro = DissectImageFlags::READ_ONLY;
                    dissected_image_mount(
                        &mut m,
                        Some(&target),
                        UID_INVALID,
                        UID_INVALID,
                        None,
                        ro,
                    )
                    .unwrap();
                    loop_device_flock(&l, libc::LOCK_UN).unwrap();
                    umount_recursive(&target, MntFlags::empty()).unwrap();
                }
            });
        }
    });
}

/// `sector_size_*` of upstream's test-loop-util
#[test]
#[ignore = "needs privileges"]
fn sector_sizes_and_shortcuts() {
    setup_log();
    let dir = Dir::new("sectors");
    let image = dir.path("image.raw");
    fs::File::create(&image)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    sfdisk(
        &image,
        "label: gpt\nsize=32M, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B\n",
    );
    let file = fs::File::options()
        .read(true)
        .write(true)
        .open(&image)
        .unwrap();
    for (sector_size, expected) in [(0, 512), (u32::MAX, 512), (512, 512), (4096, 4096)] {
        let l = attach(file.as_fd(), OFlag::O_RDWR, sector_size, 0, libc::LOCK_EX).unwrap();
        assert_eq!(l.sector_size, expected);
    }

    // On top of a block device another loop device is only used where that makes a difference.
    let lower = attach(
        file.as_fd(),
        OFlag::O_RDWR,
        4096,
        LO_FLAGS_PARTSCAN,
        libc::LOCK_UN,
    )
    .unwrap();
    let upper = |sector_size, flags| {
        attach(lower.fd(), OFlag::O_RDWR, sector_size, flags, libc::LOCK_UN).unwrap()
    };
    for (sector_size, node_is_same, expected) in
        [(0, true, 4096), (4096, true, 4096), (u32::MAX, false, 512)]
    {
        let l = upper(sector_size, LO_FLAGS_PARTSCAN);
        assert_eq!(
            (l.node == lower.node, l.sector_size),
            (node_is_same, expected),
            "{sector_size}"
        );
        assert_eq!(l.created, !node_is_same);
    }

    assert_eq!(loop_device_set_autoclear(&lower, true), Ok(false));
    assert_eq!(
        loop_device_set_filename(&lower, Some("something")),
        Ok(true)
    );
    assert_eq!(
        loop_device_set_filename(&lower, Some("something")),
        Ok(false)
    );
    assert_eq!(
        loop_device_set_filename(&lower, Some(&"x".repeat(64))),
        Err(Errno::ENOBUFS)
    );
    loop_device_refresh_size(&lower, u64::MAX, 32 * 1024 * 1024).unwrap();
    loop_device_sync(&lower).unwrap();
    let again = loop_device_open_from_path(&lower.node, OFlag::O_RDONLY, libc::LOCK_UN).unwrap();
    assert_eq!(
        (again.device_size, again.nr, again.created),
        (32 * 1024 * 1024, lower.nr, false)
    );
    let memory =
        loop_device_make_by_path_memory(&image, None, u32::MAX, LO_FLAGS_PARTSCAN, libc::LOCK_UN)
            .unwrap();
    assert_eq!(memory.device_size, 64 * 1024 * 1024);
}

fn image(dir: &Dir, name: &str, table: Option<&str>) -> fs::File {
    let path = dir.path(name);
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    file.set_len(256 << 20).unwrap();
    if let Some(table) = table {
        sfdisk(&path, table);
    }
    file
}

/// `partscan_*` of upstream's test-loop-util: a second loop device only for a partition table that the kernel does not look at
#[test]
#[ignore = "needs privileges"]
fn partition_scanning() {
    setup_log();
    let dir = Dir::new("partscan");
    let esp = "label: gpt\nsize=32M, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B\n";
    let populate = LO_FLAGS_PARTSCAN | LOOP_DEVICE_MAY_POPULATE_PARTITION_TABLE;
    for (table, flags, created) in [
        (Some(esp), 0, false),
        (Some(esp), LO_FLAGS_PARTSCAN, true),
        (None, LO_FLAGS_PARTSCAN, false),
        (None, populate, true),
    ] {
        let name = format!("{}-{flags}", table.is_some());
        let lower = image(&dir, &name, table);
        let lower = attach(lower.as_fd(), OFlag::O_RDWR, 0, 0, libc::LOCK_EX).unwrap();
        assert!(lower.created);
        loop_device_flock(&lower, libc::LOCK_SH).unwrap();
        let upper = attach(lower.fd(), OFlag::O_RDWR, 0, flags, libc::LOCK_SH).unwrap();
        assert_eq!(upper.created, created, "{name}");
    }

    // In a partition of another table
    for (name, nested) in [
        (
            "gpt",
            "label: gpt\nsize=1MiB, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4\n",
        ),
        ("dos", "label: dos\nsize=1MiB, type=83\n"),
    ] {
        let root = "label: gpt\ntype=4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709\n";
        let outer = image(&dir, name, Some(root));
        let outer = attach(
            outer.as_fd(),
            OFlag::O_RDWR,
            0,
            LO_FLAGS_PARTSCAN,
            libc::LOCK_EX,
        )
        .unwrap();
        let flags =
            DissectImageFlags::ADD_PARTITION_DEVICES | DissectImageFlags::PIN_PARTITION_DEVICES;
        let m = dissect(&outer, flags);
        let node = m.partition(P::Root).node.clone().unwrap();
        let nested_table = dir.path(&format!("{name}.nested"));
        fs::write(&nested_table, nested).unwrap();
        run(
            "sh",
            &[
                "-c",
                "sfdisk --quiet --no-reread --no-tell-kernel \"$0\" <\"$1\"",
                &node,
                &nested_table,
            ],
        );
        let partition = fs::File::options()
            .read(true)
            .write(true)
            .open(&node)
            .unwrap();
        let inner = attach(
            partition.as_fd(),
            OFlag::O_RDWR,
            0,
            LO_FLAGS_PARTSCAN,
            libc::LOCK_SH,
        )
        .unwrap();
        assert!(inner.created, "{name}");
    }
}

/// `src/test/test-reread-partition-table.c`
#[test]
#[ignore = "needs privileges"]
fn partitions_follow_the_table() {
    setup_log();
    let dir = Dir::new("rereadpt");
    let file = image(&dir, "disk", None);
    file.set_len(100 << 20).unwrap();
    let disk = attach(
        file.as_fd(),
        OFlag::O_RDWR,
        512,
        LO_FLAGS_PARTSCAN,
        libc::LOCK_EX,
    )
    .unwrap();
    let node = partition_node_of(&disk.node, 1).unwrap();
    let exists = || Path::new(&node).exists();
    let none = RereadPartitionTableFlags::empty();
    let reread = |flags| reread_partition_table_fd(disk.fd(), flags);
    let size_mb = || {
        let partition = fs::File::open(&node).unwrap();
        (
            blockdev_get_device_size(partition.as_fd()).unwrap() >> 20,
            partition,
        )
    };
    // Tells the kernel nothing.
    let write = |partition: &str| {
        let table = dir.path("table");
        fs::write(&table, format!("label: gpt\n{partition}")).unwrap();
        run(
            "sh",
            &[
                "-c",
                "sfdisk --quiet --no-tell-kernel --no-reread \"$0\" <\"$1\"",
                &disk.node,
                &table,
            ],
        );
    };
    const TYPE: &str = "type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";

    assert!(!exists());
    reread(none).unwrap();
    assert!(!exists());

    write(&format!("start=, size=20M, {TYPE}\n"));
    assert!(!exists());
    reread(none).unwrap();
    assert_eq!(size_mb().0, 20);
    reread(none).unwrap();
    reread(RereadPartitionTableFlags::FORCE_UEVENT).unwrap();
    assert!(exists());

    write(&format!("start=, size=30M, {TYPE}\n"));
    reread(none).unwrap();
    assert_eq!(size_mb().0, 30);

    // Not while somebody uses it.
    let (_, partition) = size_mb();
    reread(none).unwrap();
    write(&format!("start=50M, size=15M, {TYPE}\n"));
    assert_eq!(reread(none), Err(Errno::EBUSY));
    drop(partition);
    assert!(exists());
    reread(none).unwrap();
    assert_eq!(size_mb().0, 15);

    let (_, partition) = size_mb();
    write("");
    assert_eq!(reread(none), Err(Errno::EBUSY));
    drop(partition);
    assert!(exists());
    reread(none).unwrap();
    assert!(!exists());
}

/// An extension as squashfs with its hashes next to it. Returns the root hash.
fn make_extension(dir: &Dir, name: &str) -> String {
    let tree = dir.path(&format!("{name}.tree"));
    let release = Path::new(&tree).join("usr/lib/extension-release.d");
    fs::create_dir_all(&release).unwrap();
    fs::write(
        release.join(format!("extension-release.{name}")),
        "ID=foo\nVERSION_ID=7\n",
    )
    .unwrap();
    fs::create_dir_all(Path::new(&tree).join("etc")).unwrap();
    fs::write(Path::new(&tree).join("etc/hostname"), "wonderland\n").unwrap();
    fs::write(
        Path::new(&tree).join("etc/machine-id"),
        format!("{}\n", "a".repeat(32)),
    )
    .unwrap();
    fs::write(
        Path::new(&tree).join("etc/os-release"),
        "ID=foo\nPORTABLE_PREFIXES=x\n",
    )
    .unwrap();
    run(
        "mksquashfs",
        &[
            &tree,
            &dir.path(&format!("{name}.raw")),
            "-noappend",
            "-quiet",
            "-no-progress",
        ],
    );
    let [image, hashes, root_hash] =
        [".raw", ".verity", ".roothash"].map(|s| dir.path(&format!("{name}{s}")));
    run(
        "veritysetup",
        &["format", "--root-hash-file", &root_hash, &image, &hashes],
    );
    fs::read_to_string(root_hash).unwrap().trim().to_owned()
}

fn sign(dir: &Dir, name: &str) {
    let [key, cert] = ["key", "crt"].map(|s| dir.path(&format!("test.{s}")));
    if !Path::new(&key).exists() {
        let args = [
            "req", "-batch", "-new", "-x509", "-sha256", "-newkey", "rsa:2048", "-nodes",
        ];
        run(
            "openssl",
            &[
                &args[..],
                &[
                    "-out", &cert, "-keyout", &key, "-days", "10", "-subj", "/CN=test",
                ],
            ]
            .concat(),
        );
    }
    let hash = dir.path(&format!("{name}.roothash"));
    // The signature is of the hash without a newline.
    fs::write(&hash, fs::read_to_string(&hash).unwrap().trim()).unwrap();
    let args = [
        "smime", "-sign", "-nocerts", "-noattr", "-binary", "-outform", "der", "-in", &hash,
    ];
    run(
        "openssl",
        &[
            &args[..],
            &[
                "-inkey",
                &key,
                "-signer",
                &cert,
                "-out",
                &format!("{hash}.p7s"),
            ],
        ]
        .concat(),
    );
}

fn dissect_and_mount(
    image: &str,
    dest: &str,
    policy: Option<&ImagePolicy>,
    class: Option<ImageClass>,
) -> Result<DissectedImage> {
    let host = ExtensionReleaseData {
        os_release_id: Some("foo".into()),
        os_release_version_id: Some("7".into()),
        ..Default::default()
    };
    let scope = RuntimeScope::System;
    verity_dissect_and_mount(
        None,
        image,
        Some(dest),
        None,
        policy,
        None,
        Some(&host),
        class,
        None,
        scope,
    )
}

fn dm_devices() -> Vec<String> {
    dm_devices_with_suffix("-verity")
}

fn dm_devices_with_suffix(suffix: &str) -> Vec<String> {
    let mut l: Vec<String> = fs::read_dir("/dev/mapper")
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    l.retain(|n| n.ends_with(suffix));
    l
}

/// Devices go away by themselves, but that takes a moment.
fn wait_until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..100 {
        if f() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("timeout: {what}");
}

#[test]
#[ignore = "needs privileges"]
fn verity_with_hashes_next_to_the_image() {
    setup_log();
    let dir = Dir::new("verity");
    let hash = make_extension(&dir, "ext");
    let (image, a, b) = (
        dir.path("ext.raw"),
        dir.mount_point("a"),
        dir.mount_point("b"),
    );

    let m = dissect_and_mount(&image, &a, None, Some(ImageClass::Sysext)).unwrap();
    assert!(m.verity_ready && m.single_file_system);
    let node = format!("/dev/mapper/{hash}-verity");
    assert_eq!(
        m.partition(P::Root).decrypted_node.as_deref(),
        Some(node.as_str())
    );
    assert!(
        Path::new(&a)
            .join("usr/lib/extension-release.d/extension-release.ext")
            .exists()
    );
    // The next one shares the device, by looking into it or by the policy that says what is in there.
    drop(dissect_and_mount(&image, &b, None, None).unwrap());
    let policy = image_policy_from_string("root=verity+signed+squashfs:=ignore", false).unwrap();
    drop(dissect_and_mount(&image, &b, Some(&policy), None).unwrap());
    assert_eq!(dm_devices(), [format!("{hash}-verity")]);
    drop(m);
    assert_eq!(dm_devices().len(), 1);

    assert_eq!(
        dissect_and_mount(&image, &b, None, Some(ImageClass::Confext)).err(),
        Some(Errno::ENOCSI)
    );
    let policy = image_policy_from_string("root=unprotected:=ignore", false).unwrap();
    assert_eq!(
        dissect_and_mount(&image, &b, Some(&policy), None).err(),
        Some(Errno::ERFKILL)
    );
    umount_recursive(&a, MntFlags::empty()).unwrap();
    umount_recursive(&b, MntFlags::empty()).unwrap();
    wait_until("no verity devices", || dm_devices().is_empty());

    // Hashes that belong to something else
    let mut wrong = VeritySettings::default();
    verity_settings_load(&mut wrong, &image, None, None).unwrap();
    wrong.root_hash[3] ^= 1;
    let scope = RuntimeScope::System;
    let r = verity_dissect_and_mount(
        None,
        &image,
        Some(&b),
        None,
        None,
        None,
        None,
        None,
        Some(&mut wrong),
        scope,
    );
    assert!(r.is_err());
    wait_until("no verity devices", || dm_devices().is_empty());
}

#[test]
#[ignore = "needs privileges"]
fn verity_with_a_signature() {
    setup_log();
    let dir = Dir::new("signed");
    make_extension(&dir, "ext");
    sign(&dir, "ext");
    let (image, a) = (dir.path("ext.raw"), dir.mount_point("a"));
    let signed = image_policy_from_string("root=signed:=ignore", false).unwrap();
    let either = image_policy_from_string("root=signed+verity:=ignore", false).unwrap();

    // Nobody trusts it yet, which is fine as long as nobody asks.
    assert!(dissect_and_mount(&image, &a, Some(&signed), None).is_err());
    drop(dissect_and_mount(&image, &a, Some(&either), None).unwrap());
    umount_recursive(&a, MntFlags::empty()).unwrap();
    wait_until("no verity devices", || dm_devices().is_empty());

    fs::create_dir_all("/run/verity.d").unwrap();
    fs::copy(dir.path("test.crt"), "/run/verity.d/test.crt").unwrap();
    let r = dissect_and_mount(&image, &a, Some(&signed), None);
    fs::remove_file("/run/verity.d/test.crt").unwrap();
    assert!(r.unwrap().verity_sig_ready);
    umount_recursive(&a, MntFlags::empty()).unwrap();
    wait_until("no verity devices", || dm_devices().is_empty());
}

/// Mounts and releases the image over and over in as many processes, each in a mount namespace of its own like
/// services. The device comes and goes all the time, and nobody waits for anybody else. Returns how often it failed.
fn mount_in_processes(dir: &Dir, processes: u64, policy: Option<&ImagePolicy>) -> i32 {
    const ROUNDS: u64 = 200;
    let pause = |ms: u64| std::thread::sleep(std::time::Duration::from_millis(ms));
    let (image, mount) = (dir.path("ext.raw"), dir.mount_point("mount"));
    let flags = ForkFlags::DEATHSIG_SIGKILL | ForkFlags::NEW_MOUNTNS | ForkFlags::MOUNTNS_SLAVE;
    let children: Vec<PidRef> = (0..processes)
        .map(|n| match pidref_safe_fork("(mount)", flags).unwrap() {
            ForkResult::Parent(child) => child,
            ForkResult::Child(_) => {
                let failed = (0..ROUNDS).filter(|round| {
                    let r = dissect_and_mount(&image, &mount, policy, None);
                    if let Err(e) = &r {
                        eprintln!("process {n} of {processes}, round {round}: {e}");
                        return true;
                    }
                    // Different in each process, so that they meet at all stages.
                    pause((round * (n + 3)) % 5);
                    drop(r);
                    umount_recursive(&mount, MntFlags::empty()).unwrap();
                    pause((round * (n + 1)) % 7);
                    false
                });
                // SAFETY: always succeeds. The test goes on in the parent only.
                unsafe { libc::_exit(failed.count() as i32) }
            }
        })
        .collect();
    children
        .iter()
        .map(|child| match pidref_wait_for_terminate(child).unwrap() {
            WaitStatus {
                code: libc::CLD_EXITED,
                status,
                ..
            } => status,
            other => panic!("ended with {} {}", other.code, other.status),
        })
        .sum()
}

/// Has the kernel trust the certificate, if it has a keyring for that. There is no way back until the next boot.
fn trust_in_kernel(cert: &str) -> bool {
    let script = "id=$(openssl x509 -in \"$0\" -outform DER | keyctl padd asymmetric '' %:.dm-verity) && \
        keyctl restrict_keyring %:.dm-verity";
    let out = Command::new("sh").args(["-c", script, cert]).output();
    out.is_ok_and(|out| out.status.success())
}

/// Two services that start at the same time from the same image: the device mapper has errors for that which do not
/// mean what they say, see `_dm_create_device()` in libcryptsetup.
#[test]
#[ignore = "needs privileges"]
fn verity_devices_are_shared_by_processes() {
    setup_log();
    let dir = Dir::new("shared");
    let hash = make_extension(&dir, "ext");
    let run_all = |what: &str, policy: Option<&ImagePolicy>| {
        for processes in [2, 12] {
            let failed = mount_in_processes(&dir, processes, policy);
            assert_eq!(failed, 0, "with {processes} processes, {what}");
            wait_until("no verity devices", || dm_devices().is_empty());
        }
    };
    let _ = Command::new("modprobe").arg("dm_verity").status();
    let kernel_requires_signatures =
        fs::read_to_string("/sys/module/dm_verity/parameters/require_signatures")
            .is_ok_and(|s| s.trim() == "Y");
    if !kernel_requires_signatures {
        run_all("without a signature", None);
    }

    // Tried with the kernel first, so that there are two devices of the same name one after the other.
    sign(&dir, "ext");
    let signed = image_policy_from_string("root=signed:=ignore", false).unwrap();
    if !kernel_requires_signatures {
        fs::create_dir_all("/run/verity.d").unwrap();
        fs::copy(dir.path("test.crt"), "/run/verity.d/test.crt").unwrap();
        run_all("signature checked by us", Some(&signed));
        fs::remove_file("/run/verity.d/test.crt").unwrap();
    }

    // Takes dm_verity.keyring_unsealed=1 on the kernel command line.
    if !trust_in_kernel(&dir.path("test.crt")) {
        eprintln!("The kernel does not let us add a key, not testing what it verifies.");
        return;
    }
    let mount = dir.mount_point("a");
    let m = dissect_and_mount(&dir.path("ext.raw"), &mount, Some(&signed), None).unwrap();
    assert_eq!(dm_devices(), [format!("{hash}-verity")]);
    let table = Command::new("dmsetup")
        .arg("table")
        .output()
        .unwrap()
        .stdout;
    assert!(String::from_utf8_lossy(&table).contains("root_hash_sig_key_desc"));
    drop(m);
    umount_recursive(&mount, MntFlags::empty()).unwrap();
    wait_until("no verity devices", || dm_devices().is_empty());
    run_all("signature checked by the kernel", Some(&signed));
}

/// Makes a LUKS volume with an ext4 of it, for the passphrase "geheim".
fn make_luks(dir: &Dir, node: &str) {
    let key = dir.path("key");
    fs::write(&key, "geheim").unwrap();
    let name = "test-sd-dissect-luks";
    let format =
        "luksFormat --batch-mode --type=luks2 --pbkdf=pbkdf2 --pbkdf-force-iterations=1000";
    let mut args: Vec<&str> = format.split(' ').collect();
    args.extend(["--key-file", &key, node]);
    run("cryptsetup", &args);
    run("cryptsetup", &["open", "--key-file", &key, node, name]);
    run("mkfs.ext4", &["-q", &format!("/dev/mapper/{name}")]);
    run("cryptsetup", &["close", name]);
}

fn luks_devices() -> Vec<String> {
    dm_devices_with_suffix("-decrypted")
}

#[test]
#[ignore = "needs privileges"]
fn luks() {
    setup_log();
    let dir = Dir::new("luks");
    let image = dir.path("luks.raw");
    let mib = 1024 * 1024;
    fs::File::create(&image).unwrap().set_len(66 * mib).unwrap();
    let root_type = "4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709";
    sfdisk(&image, &format!("label: gpt\nsize=64M, type={root_type}\n"));
    let (flags, sector_size) = (LO_FLAGS_PARTSCAN, u32::MAX);
    let l = loop_device_make_by_path(&image, None, sector_size, flags, libc::LOCK_SH).unwrap();
    let pinned =
        DissectImageFlags::ADD_PARTITION_DEVICES | DissectImageFlags::PIN_PARTITION_DEVICES;
    let node = dissect(&l, pinned).partition(P::Root).node.clone().unwrap();
    make_luks(&dir, &node);

    let decrypt = |m: &mut _, passphrase, policy: &str| {
        let policy = image_policy_from_string(policy, false).unwrap();
        dissected_image_decrypt(m, None, passphrase, None, Some(&policy), pinned)
    };
    let mut m = dissect(&l, pinned);
    assert!(m.encrypted);
    assert_eq!(decrypt(&mut m, None, "*"), Err(Errno::ENOKEY));
    assert_eq!(decrypt(&mut m, Some("x"), "*"), Err(Errno::EKEYREJECTED));
    let other = decrypt(&mut m, Some("geheim"), "root=unprotected");
    assert_eq!(other, Err(Errno::ERFKILL));
    assert!(luks_devices().is_empty() && m.partition(P::Root).decrypted_node.is_none());

    // The device goes away with the image, ...
    assert_eq!(decrypt(&mut m, Some("geheim"), "*"), Ok(true));
    let p = m.partition(P::Root);
    assert_eq!(p.decrypted_fstype.as_deref(), Some("ext4"));
    assert_eq!(luks_devices().len(), 1);
    drop(m);
    wait_until("no LUKS devices", || luks_devices().is_empty());

    // ... unless it was handed over to whoever uses it.
    let mut m = dissect(&l, pinned);
    assert_eq!(decrypt(&mut m, Some("geheim"), "root=encrypted"), Ok(true));
    let target = dir.mount_point("mounted");
    let none = UID_INVALID;
    dissected_image_mount(&mut m, Some(&target), none, none, None, pinned).unwrap();
    dissected_image_relinquish(&mut m).unwrap();
    drop(m);
    assert!(Path::new(&target).join("lost+found").exists());
    assert_eq!(luks_devices().len(), 1);
    umount_recursive(&target, MntFlags::empty()).unwrap();
    wait_until("no LUKS devices", || luks_devices().is_empty());
}

/// Both at once: the hashes are those of the encrypted data.
#[test]
#[ignore = "needs privileges"]
fn luks_on_verity() {
    setup_log();
    let dir = Dir::new("luksverity");
    let (image, hashes, hash) = (
        dir.path("i.raw"),
        dir.path("i.verity"),
        dir.path("i.roothash"),
    );
    let mib = 1024 * 1024;
    fs::File::create(&image).unwrap().set_len(64 * mib).unwrap();
    let l = loop_device_make_by_path(&image, None, u32::MAX, 0, libc::LOCK_SH).unwrap();
    make_luks(&dir, &l.node);
    loop_device_sync(&l).unwrap();
    drop(l);
    let hash_arg = format!("--root-hash-file={hash}");
    run("veritysetup", &["format", &image, &hashes, &hash_arg]);

    let mut verity = VeritySettings::default();
    verity_settings_load(&mut verity, &image, None, None).unwrap();
    let ro = Some(OFlag::O_RDONLY);
    let l = loop_device_make_by_path(&image, ro, u32::MAX, 0, libc::LOCK_SH).unwrap();
    let flags = DissectImageFlags::NO_PARTITION_TABLE
        | DissectImageFlags::GENERIC_ROOT
        | DissectImageFlags::PIN_PARTITION_DEVICES;
    let mut m = dissect_loop_device(&l, Some(&verity), None, None, None, flags).unwrap();
    assert!(m.verity_ready && m.encrypted);
    let passphrase = Some("geheim");
    // Without DEVICE_READ_ONLY, but what is verified is read-only anyway.
    dissected_image_decrypt(&mut m, None, passphrase, Some(&verity), None, flags).unwrap();
    assert_eq!((dm_devices().len(), luks_devices().len()), (1, 1));
    let p = m.partition(P::Root);
    assert_eq!(p.decrypted_fstype.as_deref(), Some("ext4"));
    assert!(p.decrypted_node.as_deref().unwrap().ends_with("-decrypted"));
    drop(m);
    wait_until("no devices", || {
        dm_devices().is_empty() && luks_devices().is_empty()
    });
}

#[test]
#[ignore = "needs privileges"]
fn metadata() {
    setup_log();
    let dir = Dir::new("metadata");
    make_extension(&dir, "ext");
    let l = loop_device_make_by_path(
        &dir.path("ext.raw"),
        Some(OFlag::O_RDONLY),
        0,
        0,
        libc::LOCK_SH,
    )
    .unwrap();
    let mut m = dissect(
        &l,
        DissectImageFlags::GENERIC_ROOT | DissectImageFlags::PIN_PARTITION_DEVICES,
    );
    dissected_image_acquire_metadata(&mut m, None, DissectImageFlags::empty()).unwrap();
    assert_eq!(m.hostname.as_deref(), Some("wonderland"));
    assert_eq!(m.machine_id.to_string(), "a".repeat(32));
    assert_eq!(m.os_release, ["ID", "foo", "PORTABLE_PREFIXES", "x"]);
    assert_eq!(m.sysext_release, ["ID", "foo", "VERSION_ID", "7"]);
    assert!(
        m.confext_release.is_empty() && m.initrd_release.is_empty() && m.machine_info.is_empty()
    );
    assert_eq!(m.has_init_system, Some(false));
    assert!(dissected_image_is_portable(&m) && !dissected_image_is_initrd(&m));
}

#[test]
#[ignore = "needs privileges"]
fn mountfsd() {
    setup_log();
    let dir = Dir::new("mountfsd");
    make_extension(&dir, "ext");
    let a = dir.mount_point("a");
    let mut verity = VeritySettings::default();
    verity_settings_load(&mut verity, &dir.path("ext.raw"), None, None).unwrap();
    let flags = DissectImageFlags::READ_ONLY;
    let mut vl = mountfsd_connect().unwrap();
    for _ in 0..2 {
        let image = dir.path("ext.raw");
        let mut m = mountfsd_mount_image(
            Some(&mut vl),
            &image,
            None,
            None,
            None,
            Some(&verity),
            flags,
        )
        .unwrap();
        assert_eq!(
            (m.image_name.as_deref(), found(&m)),
            (Some("ext"), vec![P::Root])
        );
        assert!(m.partition(P::Root).fsmount_fd.is_some());
        dissected_image_mount(&mut m, Some(&a), UID_INVALID, UID_INVALID, None, flags).unwrap();
        assert_eq!(
            fs::read_to_string(format!("{a}/etc/hostname")).unwrap(),
            "wonderland\n"
        );
        // The descriptor keeps the mount busy, and the service closes its own only after the reply.
        drop(m);
        wait_until("mount in use", || {
            umount2(a.as_str(), MntFlags::empty()).is_ok()
        });
    }

    // With a user namespace of its own a directory of the foreign UID range can be used by anybody.
    let userns = nsresource_allocate_userns(None, None, NSRESOURCE_UIDS_64K).unwrap();
    let made =
        mountfsd_make_directory(None, &dir.path("foreign"), None, DissectImageFlags::empty())
            .unwrap();
    drop(
        mountfsd_mount_directory_fd(
            None,
            made.as_fd(),
            Some(userns.as_fd()),
            DissectImageFlags::FOREIGN_UID,
        )
        .unwrap(),
    );
    let source = dir.mount_point("tree");
    fs::write(format!("{source}/file"), "x").unwrap();
    std::os::unix::fs::chown(&source, Some(0x7ffe_0000), Some(0x7ffe_0000)).unwrap();
    std::os::unix::fs::chown(
        format!("{source}/file"),
        Some(0x7ffe_0000),
        Some(0x7ffe_0000),
    )
    .unwrap();
    let mapped = |path: &str| {
        mountfsd_mount_directory(
            None,
            path,
            Some(userns.as_fd()),
            DissectImageFlags::FOREIGN_UID,
        )
        .unwrap()
    };
    let (from, to) = (mapped(&source), mapped(&dir.path("foreign")));
    copy_tree_at_foreign(from.as_fd(), to.as_fd(), userns.as_fd()).unwrap();
    assert_eq!(fs::read_to_string(dir.path("foreign/file")).unwrap(), "x");
    remove_tree_foreign(&dir.path("foreign"), userns.as_fd()).unwrap();
    assert_eq!(fs::read_dir(dir.path("foreign")).unwrap().count(), 0);
}

/// `delegatetap` of upstream's test-nsresource
#[test]
#[ignore = "needs privileges"]
fn nsresourced() {
    setup_log();
    let userns = userns_acquire_self_root().unwrap();
    let mut link = nsresource_connect().unwrap();
    nsresource_register_userns(Some(&mut link), Some("foobar"), Some(userns.as_fd())).unwrap();
    let (_tap, ifname) = nsresource_add_netif_tap(Some(&mut link), Some(userns.as_fd())).unwrap();
    assert!(Path::new("/sys/class/net").join(ifname).exists());
}

#[test]
#[ignore = "needs privileges"]
fn mstack_with_images() {
    setup_log();
    let dir = Dir::new("mstack");
    make_extension(&dir, "ext");
    let stack = dir.mount_point("x.mstack");
    fs::copy(dir.path("ext.raw"), format!("{stack}/layer@0.raw")).unwrap();
    fs::create_dir_all(format!("{stack}/layer@1/etc")).unwrap();
    fs::write(format!("{stack}/layer@1/etc/hostname"), "above\n").unwrap();
    fs::create_dir(format!("{stack}/rw")).unwrap();
    let target = dir.mount_point("target");
    let run = |flags| {
        mstack_apply(
            Some(&stack),
            AT_FDCWD,
            Some(&target),
            None,
            None,
            None,
            None,
            None,
            flags,
        )
    };
    drop(run(MStackFlags::empty()).unwrap());
    let read = |f: &str| fs::read_to_string(format!("{target}/{f}")).unwrap();
    assert_eq!(read("etc/hostname"), "above\n");
    assert!(read("etc/os-release").contains("PORTABLE_PREFIXES"));
    fs::write(format!("{target}/etc/new"), "new").unwrap();
    umount_recursive(&target, MntFlags::empty()).unwrap();
    // Read-only the same is there, but nothing can be added.
    drop(run(MStackFlags::RDONLY).unwrap());
    assert_eq!(read("etc/new"), "new");
    assert!(fs::write(format!("{target}/etc/newer"), "").is_err());
    umount_recursive(&target, MntFlags::empty()).unwrap();
}
