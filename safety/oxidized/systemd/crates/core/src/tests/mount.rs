//! Mounts and devices as the kernel and udev report them, seen by a manager in
//! a mount namespace of its own. Nothing of this is tested upstream without a
//! virtual machine.

use std::ffi::CString;
use std::os::unix::process::CommandExt;
use std::process::Command;

use nix::mount::{MntFlags, MsFlags, mount, umount2};
use sd_basic::Errno;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC, now};
use sd_basic::unit_def::{DeviceState, MountState, UnitDependency, UnitLoadState};
use sd_basic::unit_name::unit_name_from_path;

use super::*;
use crate::device::{Device, UdevDevice, device_dispatch_io};
use crate::manager::{
    ManagerObjective, ManagerTestRunFlags, manager_new, manager_reload, manager_startup,
};
use crate::unit::{unit_free, unit_start};

const INNER: &str = "MOUNT_TEST_IN_NAMESPACE";

struct Test {
    m: Box<Manager>,
    dir: String,
}

impl Test {
    /// Handles events until nothing happens for a while, though not only because of the rate limit.
    fn settle(&mut self) {
        while sd_event::run(&mut *self.m, 100 * USEC_PER_MSEC).unwrap()
            || mount_subsystem_ratelimited(&self.m)
        {}
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.dir)
    }

    fn unit(&self, name: &str) -> Option<UnitIdx> {
        self.m
            .unit(&unit_name_from_path(&self.path(name), ".mount").unwrap())
    }

    fn mount(&self, name: &str, flags: MsFlags) {
        mount(
            Some("tmpfs"),
            self.path(name).as_str(),
            Some("tmpfs"),
            flags,
            None::<&str>,
        )
        .unwrap();
    }

    fn umount(&self, name: &str) {
        umount2(self.path(name).as_str(), MntFlags::empty()).unwrap();
    }

    fn state(&self, name: &str) -> MountState {
        self.m[self.unit(name).unwrap()].mount().state
    }

    fn options(&self, name: &str) -> String {
        mount_get_options_escaped(self.m[self.unit(name).unwrap()].mount())
    }
}

/// Tells us what mount(8) would after it has mounted something.
fn write_utab(dir: &str, lines: &str) {
    std::fs::write(format!("{dir}/utab"), lines).unwrap();
    std::fs::write(format!("{dir}/utab.event"), "").unwrap();
}

fn mounts_come_and_go(t: &mut Test) {
    // What was there before us.
    let root = t.m.unit(SPECIAL_ROOT_MOUNT).unwrap();
    assert_eq!(t.m[root].mount().state, MountState::Mounted);
    assert!(t.m[root].perpetual);
    assert_eq!(t.state("before"), MountState::Mounted);
    // These units may exist, since something else can refer to them, but not because of the mount.
    let api = [
        "proc.mount",
        "sys.mount",
        "dev.mount",
        "sys-fs-cgroup.mount",
    ];
    assert!(
        api.iter()
            .filter_map(|name| t.m.unit(name))
            .all(|u| !t.m[u].mount().from_proc_self_mountinfo)
    );

    assert!(t.unit("a").is_none());
    t.mount("a", MsFlags::MS_NODEV);
    t.settle();
    let a = t.unit("a").unwrap();
    assert_eq!(t.m[a].load_state, UnitLoadState::Loaded);
    assert_eq!(t.m[a].source_path.as_deref(), Some("/proc/self/mountinfo"));
    assert_eq!(t.state("a"), MountState::Mounted);
    let id = t.m[a].invocation_id;
    assert!(!id.is_null());
    let mount = t.m[a].mount();
    assert!(mount.from_proc_self_mountinfo && !mount.from_fragment);
    assert_eq!(mount.proc_flags, MountProcFlags::empty());
    assert_eq!(mount_get_what_escaped(mount), "tmpfs");
    assert_eq!(mount_get_fstype(mount), Some("tmpfs"));
    assert!(t.options("a").starts_with("rw,") && t.options("a").contains("nodev"));

    // A remount changes the unit in place.
    t.mount("a", MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY);
    t.settle();
    assert!(t.options("a").starts_with("ro,"), "{}", t.options("a"));
    assert_eq!(t.state("a"), MountState::Mounted);
    assert_eq!(t.m[a].invocation_id, id);

    // Of two mounts on top of each other one is left.
    t.mount("a", MsFlags::empty());
    t.settle();
    t.umount("a");
    t.settle();
    assert_eq!(t.state("a"), MountState::Mounted);
    t.umount("a");
    t.settle();
    // Nothing refers to the unit, so it may be collected.
    if let Some(a) = t.unit("a") {
        let mount = t.m[a].mount();
        assert_eq!(mount.state, MountState::Dead);
        assert!(!mount.from_proc_self_mountinfo);
        assert_eq!(
            mount.parameters_proc_self_mountinfo,
            MountParameters::default()
        );
    }
}

/// Between start and end of a mount process, for which there is none here.
fn mounting_states(t: &mut Test) {
    t.mount("a", MsFlags::empty());
    t.settle();
    let a = t.unit("a").unwrap();

    // The mount shows up while the process still runs, and disappears again.
    t.m[a].mount_mut().state = MountState::Mounting;
    t.mount("a", MsFlags::MS_REMOUNT | MsFlags::MS_NOEXEC);
    t.settle();
    assert_eq!(t.state("a"), MountState::MountingDone);
    t.umount("a");
    t.settle();
    assert_eq!(t.state("a"), MountState::Mounting);
    mount_enter_dead(&mut t.m, a, MountResult::Success, false);
}

fn ignored_mounts(t: &mut Test) {
    t.m.prefix[ExecDirectoryType::Runtime as usize] = Some(t.path("run"));
    std::fs::create_dir_all(t.path("run/credentials/foo.service")).unwrap();
    t.mount("run/credentials/foo.service", MsFlags::empty());
    t.settle();
    assert!(t.unit("run/credentials/foo.service").is_none());
    t.umount("run/credentials/foo.service");
    t.settle();
}

fn options_from_utab(t: &mut Test) {
    if sd_basic::libmount_util::dlopen_libmount(sd_basic::log::LOG_DEBUG).is_err() {
        eprintln!("SKIPPED: libmount is not available");
        return;
    }
    let dir = t.path("utab.d");
    std::fs::create_dir(&dir).unwrap();
    t.mount("a", MsFlags::empty());
    t.settle();
    assert!(!t.options("a").contains("_netdev"));

    let target = t.path("a");
    write_utab(
        &dir,
        &format!("SRC=tmpfs TARGET={target} ROOT=/ OPTS=_netdev,x-foo=a\\040b\n"),
    );
    t.settle();
    assert!(
        t.options("a").ends_with(",_netdev,x-foo=a b"),
        "{}",
        t.options("a")
    );
    t.umount("a");
    t.settle();
}

fn rate_limit(t: &mut Test) {
    // The limit of the events so far may still be in effect.
    std::thread::sleep(std::time::Duration::from_secs(1));
    t.settle();
    assert!(!mount_subsystem_ratelimited(&t.m));

    let start = now(libc::CLOCK_MONOTONIC);
    let mut n = 0;
    while !mount_subsystem_ratelimited(&t.m) {
        t.mount("a", MsFlags::empty());
        t.umount("a");
        sd_event::run(&mut *t.m, 10 * USEC_PER_MSEC).unwrap();
        n += 1;
        assert!(n < 100);
    }
    assert!(n > 5, "{n}");

    // Start jobs wait for the end of the limit, but not for a unit that is gone.
    let there = unit_new_for_name(&mut t.m, "there.mount").unwrap();
    t.m[there].load_state = UnitLoadState::Loaded;
    let gone = unit_new_for_name(&mut t.m, "gone.mount").unwrap();
    t.m[gone].load_state = UnitLoadState::NotFound;
    assert!(mount_subsystem_ratelimited(&t.m));
    assert_eq!(unit_start(&mut t.m, there, None), Err(Errno::EAGAIN));
    assert_eq!(unit_start(&mut t.m, gone, None), Err(Errno::EINVAL));
    unit_free(&mut t.m, there);
    unit_free(&mut t.m, gone);

    // Nobody looks at this one until the limit is over, but then it is there.
    t.mount("b", MsFlags::empty());
    sd_event::run(&mut *t.m, 10 * USEC_PER_MSEC).unwrap();
    assert!(t.unit("b").is_none() || !mount_subsystem_ratelimited(&t.m));
    while t.unit("b").is_none() {
        sd_event::run(&mut *t.m, USEC_PER_SEC).unwrap();
        assert!(now(libc::CLOCK_MONOTONIC) - start < 60 * USEC_PER_SEC);
    }
    assert_eq!(t.state("b"), MountState::Mounted);
}

/// The loop has ended because of this objective when the manager is reloaded, i.e. it is not running.
fn reload_as_main_loop(m: &mut Manager) {
    m.objective = ManagerObjective::Reload;
    manager_reload(m).unwrap();
    assert!(m.is_running());
}

/// Units keep their state, and what changed meanwhile is noticed.
fn reload(t: &mut Test) {
    t.settle();
    let id = t.m[t.unit("b").unwrap()].invocation_id;
    t.mount("a", MsFlags::empty());
    reload_as_main_loop(&mut t.m);
    assert_eq!(t.state("b"), MountState::Mounted);
    assert_eq!(t.m[t.unit("b").unwrap()].invocation_id, id);
    assert_eq!(t.state("a"), MountState::Mounted);
    assert_eq!(t.state("before"), MountState::Mounted);

    t.umount("b");
    reload_as_main_loop(&mut t.m);
    assert!(t.unit("b").is_none() || t.state("b") == MountState::Dead);
}

fn uevent(action: &str, extra: &str) -> UdevDevice {
    let message = format!(
        "ACTION={action}\0DEVPATH=/devices/virtual/net/lo\0SUBSYSTEM=net\0SEQNUM=1\0TAGS=:systemd:\0\
         CURRENT_TAGS=:systemd:\0SYSTEMD_ALIAS=/sys/subsystem/net/devices/lo relative\0ID_MODEL=Loop\0{extra}"
    );
    UdevDevice::new_from_nulstr(message.as_bytes()).unwrap()
}

fn devices(m: &mut Manager) {
    let state = |m: &Manager, name: &str| m.unit(name).map(|u| m[u].device().state);
    let main = "sys-devices-virtual-net-lo.device";
    let alias = "sys-subsystem-net-devices-lo.device";

    // Before udevd is done there is an event nobody can do anything with.
    device_dispatch_io(
        m,
        &uevent("add", "UDEV_WORKER_FAILED=1\0UDEV_WORKER_ERRNO=5\0"),
    );
    assert_eq!(state(m, main), None);

    device_dispatch_io(m, &uevent("add", "SYSTEMD_USER_WANTS=foo@.service\0"));
    assert_eq!(state(m, main), Some(DeviceState::Plugged));
    assert_eq!(state(m, alias), Some(DeviceState::Plugged));
    let (u, other) = (m.unit(main).unwrap(), m.unit(alias).unwrap());
    assert_eq!(m[u].description.as_deref(), Some("Loop"));
    assert_eq!(
        m[u].device().wants_property,
        ["foo@sys-devices-virtual-net-lo.service"]
    );
    let wanted = m.unit("foo@sys-devices-virtual-net-lo.service").unwrap();
    assert!(m[u].dependencies[&UnitDependency::Wants].contains_key(&wanted));
    assert!(!m[other].dependencies.contains_key(&UnitDependency::Wants));
    assert_eq!(
        m.devices_by_sysfs["/sys/devices/virtual/net/lo"],
        [other, u]
    );
    assert_eq!(crate::unit::unit_following_set(m, u), [other]);

    // Not ready, though it is still there; and ready again.
    device_dispatch_io(m, &uevent("change", "SYSTEMD_READY=0\0"));
    assert_eq!(
        (state(m, main), state(m, alias)),
        (Some(DeviceState::Dead), Some(DeviceState::Dead))
    );
    assert!(
        !m.devices_by_sysfs
            .contains_key("/sys/devices/virtual/net/lo")
    );
    device_dispatch_io(m, &uevent("change", "SYSTEMD_READY=1\0"));
    assert_eq!(
        (state(m, main), state(m, alias)),
        (Some(DeviceState::Plugged), Some(DeviceState::Plugged))
    );

    device_dispatch_io(m, &uevent("remove", ""));
    assert_eq!(
        (state(m, main), state(m, alias)),
        (Some(DeviceState::Dead), Some(DeviceState::Dead))
    );
    assert!(m[u].device().found.is_empty());

    // A source of a mount that udev has not mentioned.
    let node = "/dev/does-not-exist";
    let name = "dev-does\\x2dnot\\x2dexist.device";
    device_found_node(m, node, DeviceFound::MOUNT, DeviceFound::MOUNT);
    assert_eq!(state(m, name), Some(DeviceState::Tentative));
    device_found_node(m, node, DeviceFound::SWAP, DeviceFound::SWAP);
    device_found_node(m, node, DeviceFound::empty(), DeviceFound::MOUNT);
    assert_eq!(state(m, name), Some(DeviceState::Tentative));
    device_found_node(m, node, DeviceFound::empty(), DeviceFound::SWAP);
    assert_eq!(state(m, name), Some(DeviceState::Dead));
}

/// The state of a device from before the root directory was switched.
fn devices_and_switch_root(m: &mut Manager) {
    let coldplug = |m: &mut Manager, name: &str, sysfs: &str, enumerated_found: DeviceFound| {
        let u = unit_new_for_name(m, name).unwrap();
        *m[u].device_mut() = Device {
            deserialized_state: Some(DeviceState::Plugged),
            deserialized_found: DeviceFound::UDEV | DeviceFound::MOUNT,
            deserialized_sysfs: Some(sysfs.to_owned()),
            enumerated_found,
            ..Device::default()
        };
        crate::device::DEVICE_VTABLE.coldplug.unwrap()(m, u).unwrap();
        (m[u].device().state, m[u].device().found)
    };
    let both = DeviceFound::UDEV | DeviceFound::MOUNT;
    let lo = "/sys/devices/virtual/net/lo";
    assert_eq!(
        coldplug(m, "dev-c1.device", lo, DeviceFound::empty()),
        (DeviceState::Plugged, both)
    );
    m.switching_root = true;
    assert_eq!(
        coldplug(m, "dev-c2.device", lo, DeviceFound::empty()),
        (DeviceState::Tentative, DeviceFound::MOUNT)
    );
    assert_eq!(
        coldplug(m, "dev-c3.device", lo, DeviceFound::UDEV),
        (DeviceState::Plugged, both)
    );
    let gone = "/sys/devices/virtual/net/gone";
    assert_eq!(
        coldplug(m, "dev-c4.device", gone, DeviceFound::empty()),
        (DeviceState::Dead, DeviceFound::MOUNT)
    );
    m.switching_root = false;
}

fn mount_commands(m: &mut Manager) {
    let u = unit_new_for_name(m, "mnt-x.mount").unwrap();
    let mount = m[u].mount_mut();
    mount.mount_where = Some("/mnt/x".to_owned());
    mount.from_fragment = true;
    mount.parameters_fragment = MountParameters {
        what: Some("/dev/sda1".to_owned()),
        options: Some("nofail,x-systemd.device-timeout=5,noauto,ro".to_owned()),
        fstype: Some("ext4".to_owned()),
    };
    let argv = |m: &mut Manager, id: MountExecCommand| {
        let p = m[u].mount().parameters_fragment.clone();
        mount_set_mount_command(m, u, id, &p).unwrap();
        m[u].mount().exec_command[id as usize].argv.join(" ")
    };
    assert_eq!(
        argv(m, MountExecCommand::Mount),
        "/usr/bin/mount /dev/sda1 /mnt/x -t ext4 -o x-systemd.device-timeout=5,ro"
    );
    let mount = m[u].mount_mut();
    (mount.sloppy_options, mount.read_write_only) = (true, true);
    mount.parameters_fragment.options = Some("nofail".to_owned());
    mount.parameters_fragment.fstype = None;
    assert_eq!(
        argv(m, MountExecCommand::Mount),
        "/usr/bin/mount /dev/sda1 /mnt/x -s -w"
    );
    assert_eq!(
        argv(m, MountExecCommand::Remount),
        "/usr/bin/mount /dev/sda1 /mnt/x -s -w -o remount"
    );

    let mount = m[u].mount_mut();
    (mount.lazy_unmount, mount.force_unmount) = (true, true);
    mount_set_umount_command(mount);
    assert_eq!(
        mount.exec_command[MountExecCommand::Unmount as usize]
            .argv
            .join(" "),
        "/usr/bin/umount /mnt/x -c -l -f"
    );

    for (options, expected) in [
        ("x-systemd.device-bound", Ok(true)),
        ("x-systemd.device-bound=no", Ok(false)),
        ("ro", Err(Errno::EIDRM)),
    ] {
        mount.parameters_fragment.options = Some(options.to_owned());
        assert_eq!(mount.is_bound_to_device(), expected);
        assert_eq!(mount.propagates_stop(), expected.is_err());
    }
}

fn run_in_namespace(dir: &str) {
    sd_basic::log::log_parse_environment();
    for name in ["before", "a", "b"] {
        std::fs::create_dir(format!("{dir}/{name}")).unwrap();
    }
    mount(
        Some("tmpfs"),
        format!("{dir}/before").as_str(),
        Some("tmpfs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .unwrap();

    let flags = ManagerTestRunFlags::BASIC | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
    let mut m = manager_new(RuntimeScope::User, flags).unwrap();
    manager_startup(&mut m, None, None, Default::default(), None).unwrap();
    let mut t = Test {
        m,
        dir: dir.to_owned(),
    };
    mounts_come_and_go(&mut t);
    mounting_states(&mut t);
    ignored_mounts(&mut t);
    options_from_utab(&mut t);
    rate_limit(&mut t);
    reload(&mut t);
    mount_commands(&mut t.m);
    if sd_device::udev_available() {
        devices(&mut t.m);
        devices_and_switch_root(&mut t.m);
    } else {
        eprintln!("SKIPPED: devices, since /sys is read-only");
    }
}

#[test]
fn in_namespace() {
    if let Ok(dir) = std::env::var(INNER) {
        run_in_namespace(&dir);
        return;
    }

    let dir = std::env::temp_dir().join(format!("test-mount.{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let maps = [
        (c"/proc/self/setgroups", "deny".to_owned()),
        (
            c"/proc/self/uid_map",
            format!("0 {} 1", nix::unistd::getuid()),
        ),
        (
            c"/proc/self/gid_map",
            format!("0 {} 1", nix::unistd::getgid()),
        ),
    ];
    let slash = CString::from(c"/");
    let enter = move || {
        // SAFETY: plain system calls with valid arguments, as is required between fork() and execve().
        unsafe {
            Errno::result(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS))?;
            for (path, map) in &maps {
                let fd = Errno::result(libc::open(path.as_ptr(), libc::O_WRONLY))?;
                Errno::result(libc::write(fd, map.as_ptr().cast(), map.len()))?;
                libc::close(fd);
            }
            let flags = libc::MS_REC | libc::MS_PRIVATE;
            let (none, path) = (std::ptr::null(), slash.as_ptr());
            Errno::result(libc::mount(none, path, none, flags, std::ptr::null()))?;
        }
        Ok(())
    };
    let mut command = Command::new("/proc/self/exe");
    command
        .args(["--exact", "mount::tests::in_namespace", "--nocapture"])
        .env(INNER, &dir)
        .env("LIBMOUNT_UTAB", dir.join("utab.d/utab"))
        .env("XDG_RUNTIME_DIR", &dir)
        .env_remove("DBUS_SESSION_BUS_ADDRESS");
    // SAFETY: the closure only does what is allowed there.
    unsafe { command.pre_exec(enter) };
    match command.status() {
        Ok(status) => assert!(status.success()),
        Err(e) => eprintln!("SKIPPED: user namespaces are not available: {e}"),
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
