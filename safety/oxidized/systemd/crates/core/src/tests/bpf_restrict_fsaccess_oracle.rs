//! Upstream's programs and ours decide about the same attempts to execute something, or to tamper with them. They
//! concern the whole system, so they take turns: while either is in effect nothing else of the machine can start a
//! program.
//!
//! Which devices are trusted is written into the maps here, so that there are many combinations. What PID 1 may do is
//! left out, as that is another process.

use std::ffi::{CString, c_void};
use std::io::Write as _;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use bpf_oracle::{Loaded, Object, Random, rounds};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sys::memfd::{MFdFlags, memfd_create};
use sd_basic::log::{LOG_EMERG, log_set_max_level};

use super::*;

/// In the order of the links
const PROGRAMS: [&str; N_LINKS] = [
    "restrict_fsaccess_bdev_setintegrity",
    "restrict_fsaccess_bdev_free",
    "restrict_fsaccess_bprm_check",
    "restrict_fsaccess_mmap_file",
    "restrict_fsaccess_file_mprotect",
    "restrict_fsaccess_ptrace_guard",
    "restrict_fsaccess_bpf_map_guard",
    "restrict_fsaccess_bpf_prog_guard",
    "restrict_fsaccess_bpf_guard",
];

fn upstream(have_real_data_inode: bool) -> Loaded {
    let object = Object::open("libsystemd-core-262.so", &["verity_devices", PROGRAMS[2]]);
    object.leave_out("restrict_fsaccess_bdev_setintegrity_compat");
    object.set_initial_value(".rodata", &[have_real_data_inode.into()]);
    object.set_max_entries("verity_devices", DMVERITY_DEVICES_MAX);
    object.load()
}

/// What either has in the kernel. The programs are in effect as long as the links are open.
struct Policy<'a> {
    _maps: [BorrowedFd<'a>; 2],
    _links: Vec<OwnedFd>,
    bss: Bss,
}

impl<'a> Policy<'a> {
    fn new(
        verity_devices: BorrowedFd<'a>,
        bss: BorrowedFd<'a>,
        s_dev: u32,
        devices: &[(u32, u8)],
        attach: impl FnOnce() -> Vec<OwnedFd>,
    ) -> Self {
        for (dev, valid) in devices {
            bpf_map_update_element(verity_devices, dev, valid).unwrap();
        }
        let mut variables = Bss {
            initramfs_s_dev: s_dev,
            ..Default::default()
        };
        bpf_map_update_element(bss, &0u32, &variables).unwrap();
        let links = attach();
        let map_id = |fd| bpf_obj_get_info_by_fd::<MapInfo>(fd).unwrap().id;
        variables.protected_map_id_verity = map_id(verity_devices);
        variables.protected_map_id_bss = map_id(bss);
        for (i, link) in links.iter().enumerate() {
            let info: LinkInfo = bpf_obj_get_info_by_fd(link.as_fd()).unwrap();
            variables.protected_link_ids[i] = info.id;
            variables.protected_prog_ids[i] = info.prog_id;
        }
        bpf_map_update_element(bss, &0u32, &variables).unwrap();
        Self {
            _maps: [verity_devices, bss],
            _links: links,
            bss: variables,
        }
    }
}

/// A program for x86-64 that does nothing but exit, at an address, with an interpreter or without
fn program(address: u64, interpreter: Option<&Path>) -> Vec<u8> {
    #[cfg(not(target_arch = "x86_64"))]
    panic!("these programs are for x86-64");
    const CODE: [u8; 9] = [0x31, 0xff, 0xb8, 60, 0, 0, 0, 0x0f, 0x05];
    let interpreter = interpreter.map(|p| [p.as_os_str().as_bytes(), &[0]].concat());
    let segments = 1 + interpreter.iter().len() as u64;
    let start = 64 + 56 * segments;
    let path = start + CODE.len() as u64;
    let size = path + interpreter.as_ref().map_or(0, Vec::len) as u64;
    let mut b = b"\x7fELF\x02\x01\x01".to_vec();
    b.resize(16, 0);
    for n in [2_u16, 62] {
        b.extend(n.to_le_bytes());
    }
    b.extend(1_u32.to_le_bytes());
    for n in [address + start, 64, 0] {
        b.extend(n.to_le_bytes());
    }
    b.extend(0_u32.to_le_bytes());
    for n in [64_u16, 56, segments as u16, 64, 0, 0] {
        b.extend(n.to_le_bytes());
    }
    let mut segment = |kind: u32, flags: u32, offset: u64, size: u64| {
        b.extend(kind.to_le_bytes());
        b.extend(flags.to_le_bytes());
        for n in [
            offset,
            address + offset,
            address + offset,
            size,
            size,
            0x1000,
        ] {
            b.extend(n.to_le_bytes());
        }
    };
    if let Some(i) = &interpreter {
        segment(3, 4, path, i.len() as u64);
    }
    segment(1, 5, 0, size);
    b.extend(CODE);
    b.extend(interpreter.unwrap_or_default());
    b
}

struct Place {
    name: &'static str,
    directory: PathBuf,
    s_dev: u32,
}

struct Mounts(Vec<PathBuf>);

impl Drop for Mounts {
    fn drop(&mut self) {
        for m in self.0.iter().rev() {
            let _ = umount2(m, MntFlags::MNT_DETACH);
        }
    }
}

const FILES: [&str; 7] = [
    "elf",
    "script-a",
    "script-b",
    "script-overlay",
    "dynamic-a",
    "dynamic-b",
    "dynamic-overlay",
];

/// Three file systems, and two that put them on top of each other
fn places(root: &Path) -> (Vec<Place>, Mounts) {
    let mut mounts = Mounts(Vec::new());
    let mut places = Vec::new();
    let [a, b, c] = ["a", "b", "c"].map(|n| root.join(n));
    let interpreter = |name: &str| root.join(name).join("interpreter");
    let mut add = |name: &'static str, directory: &Path, kind: &str, options: &str| {
        std::fs::create_dir(directory).unwrap();
        mount(
            Some(kind),
            directory,
            Some(kind),
            MsFlags::empty(),
            Some(options),
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        mounts.0.push(directory.to_owned());
        places.push(Place {
            name,
            directory: directory.to_owned(),
            s_dev: 0,
        });
    };
    let write = |path: PathBuf, contents: &[u8]| {
        std::fs::write(&path, contents).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    };
    for (name, directory) in [("a", &a), ("b", &b), ("c", &c)] {
        add(name, directory, "tmpfs", "");
        // For what is on the overlays of this one
        for sub in ["upper", "work", "files"] {
            std::fs::create_dir(directory.join(sub)).unwrap();
        }
        let files = directory.join("files");
        write(directory.join("interpreter"), &program(0x50_0000, None));
        write(files.join("interpreter"), &program(0x50_0000, None));
        write(files.join("elf"), &program(0x40_0000, None));
        for i in ["a", "b", "overlay"] {
            write(
                files.join(format!("script-{i}")),
                format!("#!{}\n", interpreter(i).display()).as_bytes(),
            );
            write(
                files.join(format!("dynamic-{i}")),
                &program(0x40_0000, Some(&interpreter(i))),
            );
        }
    }
    let layers = |lower: &Path, upper: &Path, more: &str| {
        format!(
            "lowerdir={},upperdir={},workdir={}{more}",
            lower.join("files").display(),
            upper.join("upper").display(),
            upper.join("work").display()
        )
    };
    let overlay = root.join("overlay");
    add(
        "overlay, a below b",
        &overlay,
        "overlay",
        &layers(&a, &b, ",metacopy=on"),
    );
    add(
        "overlay, b below c",
        &root.join("other-overlay"),
        "overlay",
        &layers(&b, &c, ""),
    );
    // Some with nothing but a new mode in the upper layer, some whose contents are there, and the rest is only below.
    for (o, file) in [(&overlay, "elf"), (&overlay, "dynamic-a")] {
        std::fs::set_permissions(o.join(file), PermissionsExt::from_mode(0o700)).unwrap();
    }
    for o in [&overlay, &root.join("other-overlay")] {
        let mut f = std::fs::File::options()
            .append(true)
            .open(o.join("script-b"))
            .unwrap();
        f.write_all(b"# another\n").unwrap();
    }
    let btrfs = PathBuf::from("/var/tmp").join(root.file_name().unwrap());
    std::fs::create_dir(&btrfs).unwrap();
    for file in FILES {
        std::fs::copy(a.join("files").join(file), btrfs.join(file)).unwrap();
    }
    places.push(Place {
        name: "/var/tmp",
        directory: btrfs,
        s_dev: 0,
    });
    for p in &mut places {
        if p.name.len() == 1 {
            p.directory.push("files");
        }
        // Where a volume has a number of its own, this is another one than what the kernel compares, which is the same
        // for both.
        p.s_dev = stat_dev_to_kernel(std::fs::metadata(&p.directory).unwrap().dev());
    }
    (places, mounts)
}

fn end(r: i64) -> String {
    if r < 0 {
        format!("{:?}", Errno::last())
    } else {
        "ok".to_owned()
    }
}

/// Executes the file in a child. The exit status 0 comes from the program itself, others are errors.
fn execute(fd: RawFd, path: &CString, flags: i32) -> String {
    // SAFETY: the child only makes system calls, on memory that was made before.
    unsafe {
        let arguments = [path.as_ptr(), null()];
        let pid = libc::fork();
        if pid == 0 {
            libc::syscall(
                libc::SYS_execveat,
                fd,
                path.as_ptr(),
                arguments.as_ptr(),
                arguments[1..].as_ptr(),
                flags,
            );
            libc::_exit(*libc::__errno_location());
        }
        let mut status = 0;
        assert_eq!(libc::waitpid(pid, &raw mut status, 0), pid);
        if libc::WIFSIGNALED(status) {
            format!("signal {}", libc::WTERMSIG(status))
        } else {
            match libc::WEXITSTATUS(status) {
                0 => "ok".to_owned(),
                e => format!("{:?}", Errno::from_raw(e)),
            }
        }
    }
}

/// Not in our code, that never asks for one
const BPF_PROG_GET_FD_BY_ID: i32 = 13;

const PAGE: usize = 4096;

fn map(fd: Option<RawFd>, prot: i32, flags: i32) -> *mut c_void {
    let anonymous = if fd.is_none() { libc::MAP_ANONYMOUS } else { 0 };
    // SAFETY: at an address that the kernel chooses.
    unsafe {
        libc::mmap(
            null_mut(),
            PAGE,
            prot,
            flags | anonymous,
            fd.unwrap_or(-1),
            0,
        )
    }
}

const PROTECTIONS: [(&str, i32); 6] = [
    ("---", 0),
    ("r--", 1),
    ("rw-", 3),
    ("r-x", 5),
    ("--x", 4),
    ("rwx", 7),
];

/// Mappings of a file, or of nothing, and changes of what they allow
fn mappings(report: &mut Vec<(String, String)>, what: &str, fd: Option<RawFd>) {
    for (kind, flags) in [("private", libc::MAP_PRIVATE), ("shared", libc::MAP_SHARED)] {
        for (name, prot) in PROTECTIONS {
            let p = map(fd, prot, flags);
            let failed = p == libc::MAP_FAILED;
            report.push((
                format!("{what}: {kind} mapping {name}"),
                end(if failed { -1 } else { 0 }),
            ));
            if failed {
                continue;
            }
            // SAFETY: the mapping made above, which nothing refers to.
            unsafe { libc::munmap(p, PAGE) };
            for (new_name, new) in PROTECTIONS {
                for poke in [false, true] {
                    if poke && prot & libc::PROT_WRITE == 0 {
                        continue;
                    }
                    let p = map(fd, prot, flags);
                    // SAFETY: as above, and only writable ones are written to, with what is there.
                    let r = unsafe {
                        if poke {
                            let b = p.cast::<u8>();
                            b.write_volatile(b.read_volatile());
                        }
                        let r = end(libc::mprotect(p, PAGE, new).into());
                        libc::munmap(p, PAGE);
                        r
                    };
                    report.push((
                        format!(
                            "{what}: {kind} mapping {name}, written to {poke}, then {new_name}"
                        ),
                        r,
                    ));
                }
            }
        }
        // Old programs may execute what they can read.
        // SAFETY: only numbers, and it is undone.
        unsafe {
            const READ_IMPLIES_EXEC: u64 = 0x40_0000;
            libc::personality(READ_IMPLIES_EXEC);
            let p = map(fd, libc::PROT_READ, flags);
            let r = end(if p == libc::MAP_FAILED { -1 } else { 0 });
            libc::personality(0);
            report.push((format!("{what}: {kind} mapping of an old program"), r));
            libc::munmap(p, PAGE);
        }
    }
}

fn get_by_id(command: i32, id: u32) -> String {
    /// The first members of `union bpf_attr`: an ID, the next one, and flags
    #[repr(C)]
    struct ById([u32; 3]);
    // SAFETY: the structure for these commands, which has no address.
    match unsafe { bpf_fd(command, &mut ById([id, 0, 0])) } {
        Ok(_) => "ok".to_owned(),
        Err(e) => format!("{e:?}"),
    }
}

/// Everything that the policy is about
fn attempts(places: &[Place], policy: &Policy<'_>, others: &[OwnedFd; 3]) -> Vec<(String, String)> {
    let mut report = Vec::new();
    for place in places {
        for file in FILES {
            let path = CString::new(place.directory.join(file).as_os_str().as_bytes()).unwrap();
            let what = format!("{}/{file}", place.name);
            report.push((format!("{what}: execve"), execute(libc::AT_FDCWD, &path, 0)));
            let f = std::fs::File::open(place.directory.join(file)).unwrap();
            report.push((
                format!("{what}: fexecve"),
                execute(f.as_raw_fd(), &c"".to_owned(), libc::AT_EMPTY_PATH),
            ));
            if file == "elf" || file == "script-b" {
                mappings(&mut report, &what, Some(f.as_raw_fd()));
                // That would get the contents of "elf" into the upper layer, for whoever comes after us.
                if file == "script-b" || !place.name.starts_with("overlay") {
                    let f = std::fs::File::options()
                        .read(true)
                        .write(true)
                        .open(place.directory.join(file))
                        .unwrap();
                    mappings(
                        &mut report,
                        &format!("{what}, writable"),
                        Some(f.as_raw_fd()),
                    );
                }
            }
        }
    }
    mappings(&mut report, "nothing", None);
    let mut memfd = std::fs::File::from(memfd_create(c"oracle", MFdFlags::empty()).unwrap());
    memfd.write_all(&program(0x40_0000, None)).unwrap();
    mappings(&mut report, "memfd", Some(memfd.as_raw_fd()));
    report.push((
        "memfd: fexecve".to_owned(),
        execute(memfd.as_raw_fd(), &c"".to_owned(), libc::AT_EMPTY_PATH),
    ));

    // SAFETY: a segment that is gone after this.
    unsafe {
        let id = libc::shmget(libc::IPC_PRIVATE, PAGE, 0o700);
        for (name, flags) in [
            ("rw-", 0),
            ("r--", libc::SHM_RDONLY),
            ("rwx", libc::SHM_EXEC),
            ("r-x", libc::SHM_EXEC | libc::SHM_RDONLY),
        ] {
            let p = libc::shmat(id, null(), flags);
            report.push((format!("shmat {name}"), end(p as i64)));
            libc::shmdt(p);
        }
        libc::shmctl(id, libc::IPC_RMID, null_mut());
    }

    for (name, pid) in [
        ("PID 1", 1),
        ("this", std::process::id() as i32),
        ("another", victim()),
    ] {
        for file in ["mem", "maps", "environ", "status", "auxv"] {
            let r = std::fs::File::open(format!("/proc/{pid}/{file}"));
            report.push((
                format!("{name}: {file}"),
                r.map_or_else(|e| format!("{:?}", errno_of(&e)), |_| "ok".to_owned()),
            ));
        }
        let r = std::fs::read_link(format!("/proc/{pid}/ns/mnt")).is_ok();
        report.push((format!("{name}: namespace"), r.to_string()));
        let mut local = [0u8; 8];
        let local = libc::iovec {
            iov_base: local.as_mut_ptr().cast(),
            iov_len: 8,
        };
        let remote = libc::iovec {
            iov_base: null_mut(),
            iov_len: 8,
        };
        // SAFETY: into the array. Nothing is at the address in the other process.
        unsafe {
            report.push((
                format!("{name}: process_vm_readv"),
                end(
                    libc::process_vm_readv(pid, &raw const local, 1, &raw const remote, 1, 0)
                        as i64,
                ),
            ));
            let pidfd = libc::syscall(libc::SYS_pidfd_open, pid, 0);
            let fd = libc::syscall(libc::SYS_pidfd_getfd, pidfd, 0, 0);
            report.push((format!("{name}: pidfd_getfd"), end(fd)));
            libc::close(fd as i32);
            libc::close(pidfd as i32);
            let r = libc::ptrace(libc::PTRACE_SEIZE, pid, 0, 0);
            report.push((format!("{name}: ptrace"), end(r)));
        }
        if pid != 1 && pid != std::process::id() as i32 {
            // SAFETY: the child of victim().
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, null_mut(), 0);
            }
        }
    }

    let bss = &policy.bss;
    let [map, prog, link] = [
        BPF_MAP_GET_FD_BY_ID,
        BPF_PROG_GET_FD_BY_ID,
        BPF_LINK_GET_FD_BY_ID,
    ];
    let other_map = bpf_obj_get_info_by_fd::<MapInfo>(others[0].as_fd())
        .unwrap()
        .id;
    let other_link: LinkInfo = bpf_obj_get_info_by_fd(others[2].as_fd()).unwrap();
    let mut ids = vec![
        ("verity_devices".to_owned(), bss.protected_map_id_verity),
        (".bss".to_owned(), bss.protected_map_id_bss),
        ("another map".to_owned(), other_map),
        ("another program".to_owned(), other_link.prog_id),
        ("another link".to_owned(), other_link.id),
        ("0".to_owned(), 0),
        ("the last one".to_owned(), u32::MAX),
    ];
    for i in 0..N_LINKS {
        ids.push((format!("program {i}"), bss.protected_prog_ids[i]));
        ids.push((format!("link {i}"), bss.protected_link_ids[i]));
    }
    for (name, id) in &ids {
        // An ID of one kind may by chance be one of another kind, which is no matter of the policy.
        let kinds: &[_] = match name.as_str() {
            n if n.starts_with("program") || n == "another program" => &[("program", prog)],
            n if n.starts_with("link") || n == "another link" => &[("link", link)],
            "0" | "the last one" => &[("map", map), ("program", prog), ("link", link)],
            _ => &[("map", map)],
        };
        for (kind, command) in kinds {
            report.push((
                format!("bpf: {kind} by the ID of {name}"),
                get_by_id(*command, *id),
            ));
        }
    }
    report.push((
        "bpf: new map".to_owned(),
        bpf_map_new("new", BPF_MAP_TYPE_HASH, 4, 4, 1, 0)
            .map_or_else(|e| format!("{e:?}"), |_| "ok".to_owned()),
    ));
    report
}

/// A process that waits to be killed
fn victim() -> i32 {
    // SAFETY: the child only waits.
    unsafe {
        let pid = libc::fork();
        if pid == 0 {
            loop {
                libc::pause();
            }
        }
        pid
    }
}

#[test]
#[ignore = "needs root, a kernel of its own, $PRISTINE and $LIBBPF"]
fn decides_as_upstream() {
    log_set_max_level(LOG_EMERG);
    let have_real_data_inode = bpf_restrict_fsaccess_prepare()
        .unwrap()
        .have_real_data_inode;
    let root = PathBuf::from(format!("/run/fsaccess-oracle-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let (places, mounts) = places(&root);
    let trivial = bpf_map_new("other", BPF_MAP_TYPE_HASH, 4, 4, 1, 0).unwrap();
    let btf = Btf::load_vmlinux().unwrap();
    let spec = ProgramSpec {
        prog_type: BPF_PROG_TYPE_LSM,
        name: "other",
        expected_attach_type: BPF_LSM_MAC,
        attach_btf_id: btf.function("bpf_lsm_file_open").unwrap(),
        ..Default::default()
    };
    let other = bpf_prog_load(&spec, &[BpfInsn::mov64_imm(BPF_REG_0, 0), BpfInsn::exit()]).unwrap();
    let other_link = bpf_program_attach_lsm(other.as_fd()).unwrap();
    let others = [trivial, other, other_link];

    let mut r = Random::default();
    let (mut n, mut denied) = (0, 0);
    let mut differences = Vec::new();
    let n_rounds = rounds(24);
    for round in 0..n_rounds {
        // Some trusted, some with a device whose signature is not valid, and some unknown
        let devices: Vec<(u32, u8)> = places
            .iter()
            .filter_map(|p| [None, Some(0), Some(1), Some(1)][r.below(4)].map(|v| (p.s_dev, v)))
            .collect();
        let initramfs = if r.below(3) == 0 {
            places[r.below(places.len())].s_dev
        } else {
            0
        };
        let ours = {
            let programs = bpf_restrict_fsaccess_prepare().unwrap();
            let policy = Policy::new(
                programs.verity_devices.as_fd(),
                programs.bss.as_fd(),
                initramfs,
                &devices,
                || programs.attach().unwrap(),
            );
            attempts(&places, &policy, &others)
        };
        let theirs = {
            let programs = upstream(have_real_data_inode);
            let policy = Policy::new(
                programs.map_fd("verity_devices"),
                programs.map_fd(".bss"),
                initramfs,
                &devices,
                || PROGRAMS.iter().map(|p| programs.attach(p)).collect(),
            );
            attempts(&places, &policy, &others)
        };
        assert_eq!(ours.len(), theirs.len());
        for ((what, ours), (_, theirs)) in ours.iter().zip(&theirs) {
            n += 1;
            denied += usize::from(theirs == "EPERM");
            if ours != theirs {
                differences.push(format!("round {round}: {what}: upstream {theirs}, ours {ours}, devices {devices:?}, initramfs {initramfs}"));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&places.last().unwrap().directory);
    drop(mounts);
    let _ = std::fs::remove_dir_all(&root);
    println!(
        "restrict-fsaccess: {n_rounds} policies, {n} attempts, {denied} denied, {} differ, union file systems: {have_real_data_inode}",
        differences.len()
    );
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    assert!(denied > n / 10 && denied < n * 9 / 10);
}
