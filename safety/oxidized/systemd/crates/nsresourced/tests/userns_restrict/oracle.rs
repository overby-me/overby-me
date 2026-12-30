//! Upstream's programs and ours are in effect at the same time, and each knows one of two user namespaces that are the
//! same. In both a process does the same random things on the same file systems, and each has to end the same way.

use std::fmt::Write as _;
use std::io::{Read, Seek, Write as _};
use std::os::unix::net::UnixListener;

use bpf_oracle::{Loaded, Object, Random, rounds};
use nix::sys::memfd::{MFdFlags, memfd_create};
use nix::sys::stat::{SFlag, makedev, mknodat};
use nix::unistd::{UnlinkatFlags, linkat, setresgid, setresuid, symlinkat, unlinkat};
use sd_basic::log::{LOG_EMERG, log_set_max_level};
use sd_bpf::bpf_program::{bpf_map_delete_element, bpf_map_update_element};

use super::*;

const OPERATIONS: usize = 60;
/// As in `userns_restrict_install()`
const USERNS_MAX: usize = 16 * 1024;

/// The first users outside: some of the system, of people, of services, of containers, and what is between them.
const BASES: [u32; 12] = [
    0,
    1000,
    60_578,
    61_184,
    65_510,
    65_534,
    65_536,
    524_278,
    524_288,
    1_879_048_180,
    2_147_352_576,
    2_147_483_000,
];

fn install_upstream() -> (Loaded, Vec<OwnedFd>) {
    let object = Object::open(
        "systemd-nsresourced",
        &["userns_restrict_path_chown", "userns_managed"],
    );
    for (map, n) in [
        ("userns_managed", USERNS_MAX),
        ("userns_setgroups_deny", USERNS_MAX),
        ("userns_ringbuf", USERNS_MAX * 4),
    ] {
        object.set_max_entries(map, n);
    }
    if !sd_bpf::bpf_util::bpf_kernel_has_kfunc("bpf_lsm_file_ioctl_compat") {
        object.leave_out("userns_restrict_file_ioctl_compat");
    }
    let object = object.load();
    let links = object.attach_all();
    (object, links)
}

fn inode(fd: &OwnedFd) -> u32 {
    fstat(fd).unwrap().st_ino.try_into().unwrap()
}

/// Lines of `uid_map`
#[derive(Clone, Debug)]
struct Map(Vec<(u32, u32, u32)>);

impl Map {
    /// All inside from 0 on, and outside in any order
    fn new(r: &mut Random) -> Self {
        let extents = r.one_of(&[1, 1, 1, 2, 4, 5, 6, 9, 40]);
        let size = r.one_of(&[1, 3, 100]);
        let [base, far] = [(); 2].map(|()| r.one_of(&BASES));
        let mut outside: Vec<u32> = (0..extents)
            .map(|i| if r.below(8) == 0 { far } else { base } + i * size)
            .collect();
        // The kernel does not take any that overlap.
        outside.sort_unstable();
        outside.dedup_by(|b, a| *b < *a + size);
        for i in (1..outside.len()).rev() {
            outside.swap(i, r.below(i + 1));
        }
        Self(
            (0..)
                .zip(outside)
                .map(|(i, o)| (i * size, o, size))
                .collect(),
        )
    }

    /// For a mount: what is in the map of the namespace becomes something else on the disk, or stays as it is.
    fn idmapping(&self, r: &mut Random, kept: usize) -> Self {
        let mut disk = 0;
        Self(
            self.0
                .iter()
                .map(|(_, outside, size)| {
                    disk += size;
                    (
                        if r.below(100) < kept {
                            *outside
                        } else {
                            10_000_000 + disk
                        },
                        *outside,
                        *size,
                    )
                })
                .collect(),
        )
    }

    fn text(&self) -> String {
        self.0
            .iter()
            .map(|(i, o, n)| format!("{i} {o} {n}\n"))
            .collect()
    }

    fn acquire(&self) -> OwnedFd {
        userns_acquire(&self.text(), &self.text(), false).unwrap()
    }

    fn size(&self) -> u32 {
        self.0.iter().map(|e| e.2).sum()
    }
}

/// What the process finds
struct World {
    userns: OwnedFd,
    _directories: [TempDir; 2],
    places: Vec<(&'static str, OwnedFd)>,
    paths: Vec<String>,
}

fn directory(path: &str) -> OwnedFd {
    open(path, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, Mode::empty()).unwrap()
}

/// Everybody may do everything in there, so that it is up to the programs. On the disk it belongs to the owner.
fn prepare(dir: &OwnedFd, owner: u32) {
    let (uid, gid) = (Some(Uid::from_raw(owner)), Some(Gid::from_raw(owner)));
    drop(create(dir.as_fd(), "white").unwrap());
    for name in ["upper", "work", "lower", "mapped"] {
        mkdirat(dir, name, mode(0o777)).unwrap();
        fchownat(dir, name, uid, gid, AtFlags::empty()).unwrap();
    }
    open_to_all(dir, owner);
}

fn open_to_all(dir: &OwnedFd, owner: u32) {
    let (uid, gid) = (Some(Uid::from_raw(owner)), Some(Gid::from_raw(owner)));
    // Some were opened with O_PATH.
    fchownat(dir, "", uid, gid, AtFlags::AT_EMPTY_PATH).unwrap();
    sd_basic::fs_util::fchmod_opath(dir.as_fd(), 0o777).unwrap();
}

impl World {
    fn new(r: &mut Random, map: &Map, name: &str) -> Self {
        let userns = map.acquire();
        let (first, owner, _) = map.0[0];
        let directories = ["/tmp", "/var/tmp"]
            .map(|d| TempDir::new(Some(&format!("{d}/test-userns-oracle.XXXXXX"))));
        let [tmp, var_tmp] = directories.each_ref().map(|d| directory(&d.0));
        assert!(
            fd_is_fs_type(var_tmp.as_fd(), BTRFS_SUPER_MAGIC).unwrap(),
            "/var/tmp is not on btrfs"
        );
        let detached = make_tmpfs_fsmount();
        for dir in [&tmp, &var_tmp, &detached] {
            prepare(dir, owner);
        }
        let flags = libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC | libc::AT_EMPTY_PATH as u32;
        let mapped = directory(&directories[1].join("mapped"));
        prepare(&mapped, first);
        let mapped = open_tree(mapped.as_fd(), "", flags).unwrap();
        idmap(&mapped, &userns);
        let mut places = vec![
            ("on /tmp", tmp),
            ("on btrfs", var_tmp),
            ("detached tmpfs", detached),
            ("btrfs, idmapped", mapped),
        ];

        let tmpfs = |owner: u32, userns: &OwnedFd| {
            let mount_fd = make_tmpfs_fsmount();
            prepare(&mount_fd, owner);
            idmap(&mount_fd, userns);
            mount_fd
        };
        places.push(("idmapped with the namespace", tmpfs(first, &userns)));
        for (what, kept) in [
            ("idmapped to others", 0),
            ("idmapped to the same", 100),
            ("idmapped to some others", 50),
        ] {
            let mapping = map.idmapping(r, kept);
            places.push((what, tmpfs(mapping.0[0].0, &mapping.acquire())));
        }

        let cgroup = format!("/test-userns-oracle-{name}");
        let _ = cg_trim(&cgroup, true);
        cg_create(&cgroup).unwrap();
        let cgroup = cg_path_open(&cgroup).unwrap();
        open_to_all(&cgroup, owner);
        places.push(("cgroup", cgroup));
        Self {
            userns,
            paths: directories.iter().map(|d| d.0.clone()).collect(),
            _directories: directories,
            places,
        }
    }
}

fn errno_name(r: Result) -> String {
    r.map_or_else(|e| format!("{e:?}"), |()| "ok".to_owned())
}

/// In the namespace. Gives a line for each operation.
fn live(world: &World, r: &mut Random, map: &Map, setgroups: bool) -> String {
    let mut report = String::new();
    let mut report_one =
        |what: String, result: Result| writeln!(report, "{what}: {}", errno_name(result)).unwrap();
    enter_userns(&world.userns);
    new_mount_namespace();
    let private = make_tmpfs_fsmount();
    let mut places: Vec<_> = world
        .places
        .iter()
        .map(|(name, fd)| (*name, fd.as_fd()))
        .collect();
    places.push(("tmpfs of its own", private.as_fd()));
    mkdirat(&private, "merged", mode(0o777)).unwrap();
    for name in ["upper", "work", "lower"] {
        mkdirat(&private, name, mode(0o777)).unwrap();
    }
    report_one(format!("setgroups, {setgroups}"), setgroups_none());
    let id = |r: &mut Random| match r.below(6) {
        0 => None,
        1 => Some(0),
        // One of these is not in the map.
        _ => Some(r.below(map.size() as usize + 1) as u32),
    };
    if r.below(4) == 0 {
        let user = r.below(map.size() as usize) as u32;
        let (uid, gid) = (Uid::from_raw(user), Gid::from_raw(user));
        report_one(
            format!("becomes {user}"),
            setresgid(gid, gid, gid).and_then(|()| setresuid(uid, uid, uid)),
        );
    }

    for _ in 0..OPERATIONS {
        let (place, dir) = &places[r.below(places.len())];
        let dir = *dir;
        let name = r.one_of(&["a", "b", "c", "white"]);
        let other = r.one_of(&["a", "b", "c", "d"]);
        let (what, result): (String, Result) = match r.below(27) {
            0 | 1 => ("create".into(), create(dir, name).map(drop)),
            2 => {
                let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC;
                (
                    "create new".into(),
                    openat(dir, name, flags, mode(0o600)).map(drop),
                )
            }
            3 | 4 => ("mkdir".into(), mkdirat(dir, name, mode(0o777))),
            5 => (
                "mkfifo".into(),
                mknodat(dir, name, SFlag::S_IFIFO, mode(0o666), 0),
            ),
            6 => (
                "mknod 0:0".into(),
                mknodat(dir, name, SFlag::S_IFCHR, mode(0o666), makedev(0, 0)),
            ),
            7 => ("symlink".into(), symlinkat("nowhere", dir, name)),
            8 => (
                format!("link to {other}"),
                linkat(dir, name, dir, other, AtFlags::empty()),
            ),
            9 => (
                format!("rename to {other}"),
                renameat2(dir, name, dir, other, RenameFlags::empty()),
            ),
            10 | 11 => (
                format!("rename to {other}, whiteout"),
                whiteout(dir, name, other),
            ),
            12 => (
                format!("exchange with {other}"),
                renameat2(dir, name, dir, other, RenameFlags::RENAME_EXCHANGE),
            ),
            13 => ("tmpfile".into(), tmpfile(dir, OFlag::empty()).map(drop)),
            14 => (
                "tmpfile, exclusive".into(),
                tmpfile(dir, OFlag::O_EXCL).map(drop),
            ),
            15 => (
                format!("tmpfile as {other}"),
                tmpfile(dir, OFlag::empty()).and_then(|f| link_fd(f.as_fd(), dir, other)),
            ),
            16 | 17 => {
                let (uid, gid) = (id(r), id(r));
                (
                    format!("chown to {uid:?}:{gid:?}"),
                    fchownat(
                        dir,
                        name,
                        uid.map(Uid::from_raw),
                        gid.map(Gid::from_raw),
                        AtFlags::AT_SYMLINK_NOFOLLOW,
                    ),
                )
            }
            18 => {
                let gid = id(r);
                (
                    format!("chgrp of the directory to {gid:?}"),
                    fchownat(
                        dir,
                        "",
                        None,
                        gid.map(Gid::from_raw),
                        AtFlags::AT_EMPTY_PATH,
                    ),
                )
            }
            19 => (
                "chmod".into(),
                nix::sys::stat::fchmodat(
                    dir,
                    name,
                    mode(0o640),
                    nix::sys::stat::FchmodatFlags::FollowSymlink,
                ),
            ),
            20 => (
                "unlink".into(),
                unlinkat(dir, name, UnlinkatFlags::NoRemoveDir),
            ),
            21 => (
                "rmdir".into(),
                unlinkat(dir, name, UnlinkatFlags::RemoveDir),
            ),
            22 => {
                let v2 = r.below(2) == 0;
                (format!("subvolume, v2 {v2}"), subvol_create(dir, name, v2))
            }
            23 => {
                // The mounts of the first namespace are found by path.
                let path = format!("{}/{name}", world.paths[r.below(world.paths.len())]);
                (
                    format!(
                        "create by path {}",
                        if path.starts_with("/var") {
                            "on btrfs"
                        } else {
                            "on tmpfs"
                        }
                    ),
                    create_path(&path).map(drop),
                )
            }
            24 => {
                let path = format!("/proc/self/fd/{}/{name}", dir.as_raw_fd());
                let result = UnixListener::bind(path).map(drop);
                (
                    "socket".into(),
                    result.map_err(|e| Errno::from_raw(e.raw_os_error().unwrap())),
                )
            }
            25 => {
                let (upper, private) = (dir.as_raw_fd(), private.as_raw_fd());
                let read_only = r.below(4) == 0;
                let options = format!(
                    "lowerdir=/proc/self/fd/{private}/lower,upperdir=/proc/self/fd/{upper}/upper,workdir=/proc/self/fd/{upper}/work"
                );
                let flags = if read_only {
                    MsFlags::MS_RDONLY
                } else {
                    MsFlags::empty()
                };
                let merged = format!("/proc/self/fd/{private}/merged");
                (
                    format!("overlay, read-only {read_only}"),
                    mount_overlay(&merged, flags, &options).and_then(|()| umount(merged.as_str())),
                )
            }
            _ => match r.below(3) {
                0 => (
                    "another user namespace".into(),
                    unshare(CloneFlags::CLONE_NEWUSER),
                ),
                1 => (
                    "another mount namespace".into(),
                    unshare(CloneFlags::CLONE_NEWNS),
                ),
                _ => ("setgroups".into(), setgroups_none()),
            },
        };
        report_one(format!("{place}: {name}: {what}"), result);
    }
    report
}

/// The program says so in the ring buffer. The kernel takes its time.
fn wait_until_gone(rb: &RingBuffer<BorrowedFd<'_>>, inode: u32) {
    let end = Instant::now() + Duration::from_secs(60);
    let mut gone = false;
    while !gone {
        assert!(
            Instant::now() < end,
            "nobody was told that the namespace is gone"
        );
        std::thread::sleep(Duration::from_millis(5));
        rb.consume(|data| {
            gone |= u32::from_ne_bytes(data.try_into().unwrap()) == inode;
            Ok(())
        })
        .unwrap();
    }
}

#[test]
#[ignore = "needs root, a kernel of its own, /var/tmp on btrfs, $PRISTINE and $LIBBPF"]
fn decides_as_upstream() {
    let ours = install();
    let (theirs, _links) = install_upstream();
    log_set_max_level(LOG_EMERG);
    nix::sys::stat::umask(Mode::empty());
    let rings = [ours.userns_ringbuf(), theirs.map_fd("userns_ringbuf")]
        .map(|m| RingBuffer::new(m).unwrap());
    let mut n_registered = 0;
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    let mut differences = String::new();
    let mut r = Random::default();
    let n = rounds(200);
    for round in 0..n {
        let map = Map::new(&mut r);
        // Some are in one of the maps only, or in none.
        let (managed, setgroups) = (r.below(10) != 0, r.below(3) == 0);
        let seed = r.below(usize::MAX);
        let reports = [0, 1].map(|who| {
            let mut r = Random::new(seed as u64);
            let world = World::new(&mut r, &map, ["ours", "upstream"][who]);
            let ino = inode(&world.userns);
            if who == 0 {
                if managed {
                    ours.register_by_inode(ino.into()).unwrap();
                }
                if setgroups {
                    ours.setgroups_deny_by_inode(ino.into()).unwrap();
                }
            } else {
                for (map, yes) in [
                    ("userns_managed", managed),
                    ("userns_setgroups_deny", setgroups),
                ] {
                    if yes {
                        bpf_map_update_element(theirs.map_fd(map), &ino, &1u32).unwrap();
                    }
                }
            }
            let mut out =
                std::fs::File::from(memfd_create(c"report", MFdFlags::MFD_CLOEXEC).unwrap());
            let mut child_out = out.try_clone().unwrap();
            let pidref = child("(oracle)", || {
                let report = live(&world, &mut r, &map, setgroups);
                child_out.write_all(report.as_bytes()).unwrap();
            });
            wait("(oracle)", &pidref);
            drop(world);
            if managed || setgroups {
                n_registered += 1;
                wait_until_gone(&rings[who], ino);
            }
            // As nsresourced does after that, or the next one with that number would be registered as well.
            ours.reset_by_inode(ino.into()).unwrap();
            for map in ["userns_managed", "userns_setgroups_deny"] {
                let _ = bpf_map_delete_element(theirs.map_fd(map), &ino);
            }
            let mut report = String::new();
            out.rewind().unwrap();
            out.read_to_string(&mut report).unwrap();
            report
        });
        let [ours, theirs] = &reports;
        assert_eq!(ours.lines().count(), theirs.lines().count());
        for (ours, theirs) in ours.lines().zip(theirs.lines()) {
            let end = theirs.rsplit(": ").next().unwrap();
            *counts.entry(end.to_owned()).or_default() += 1;
            if ours != theirs {
                writeln!(
                    differences,
                    "round {round}: ours {ours}, upstream {theirs}, managed {managed}, {map:?}"
                )
                .unwrap();
                // What comes after that is about another state.
                break;
            }
        }
    }
    println!(
        "userns-restrict: {n} pairs of namespaces, {n_registered} in the maps, how operations end: {counts:?}, {} differ",
        differences.lines().count()
    );
    assert_eq!(differences, "");
    assert!(counts["EPERM"] > 100 && counts["ok"] > 100);
}
