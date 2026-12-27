//! `src/libsystemd/sd-device/test-sd-device-monitor.c`. Sending messages needs
//! privileges, which a user namespace with a network namespace gives us.

use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

use sd_basic::Errno;
use sd_basic::io_util::fd_wait_for_event;
use sd_basic::path_util::path_startswith;

use crate::{Device, DeviceEnumerator, DeviceMonitor, MonitorNetlinkGroup};

const INNER: &str = "SD_DEVICE_TEST_IN_NAMESPACE";

fn loopback() -> Device {
    let dev = Device::new_from_syspath("/sys/class/net/lo").unwrap();
    dev.add_property("ACTION", Some("add")).unwrap();
    dev.add_property("SEQNUM", Some("10")).unwrap();
    dev.add_tag("TEST_SD_DEVICE_MONITOR", true).unwrap();
    dev
}

/// Any block device will do, upstream's tests insist on sda.
fn block() -> Option<Device> {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_subsystem("block", true);
    e.add_nomatch_sysname("loop*");
    let dev = e.devices().into_iter().next()?;
    dev.add_property("ACTION", Some("change")).unwrap();
    dev.add_property("SEQNUM", Some("11")).unwrap();
    Some(dev)
}

struct Pair {
    server: DeviceMonitor,
    client: DeviceMonitor,
}

impl Pair {
    fn new() -> Self {
        let mut server = DeviceMonitor::new_full(MonitorNetlinkGroup::None, None).unwrap();
        server.set_description(Some("sender"));
        server.start().unwrap();
        let mut client = DeviceMonitor::new_full(MonitorNetlinkGroup::None, None).unwrap();
        client.set_description(Some("client"));
        client.allow_unicast_sender(&server);
        Self { server, client }
    }

    fn send(&self, device: &Device) {
        self.server
            .send(Some(self.client.address()), device)
            .unwrap();
    }

    /// Up to `n` of the devices, but none below the given path.
    fn send_all(&self, mut e: DeviceEnumerator, n: usize, except: Option<&str>) {
        let is_wanted =
            |d: &Device| except.is_none_or(|p| path_startswith(&d.syspath(), p).is_none());
        for d in e.devices().iter().filter(|d| is_wanted(d)).take(n) {
            d.add_property("ACTION", Some("add")).unwrap();
            d.add_property("SEQNUM", Some("10")).unwrap();
            self.send(d);
        }
    }

    /// All devices that get through.
    fn receive_all(&mut self) -> Vec<String> {
        let mut l = Vec::new();
        while fd_wait_for_event(self.client.fd(), libc::POLLIN, 0).unwrap() != 0 {
            match self.client.receive() {
                Ok(d) => l.extend(d.map(|d| d.syspath())),
                Err(e) => assert!(matches!(e, Errno::EAGAIN | Errno::EINVAL)),
            }
        }
        l
    }
}

fn start_stop() {
    let device = loopback();
    let syspath = device.syspath();
    let mut p = Pair::new();
    assert!(!p.client.is_running());
    p.client.start().unwrap();
    p.client.start().unwrap();
    assert!(p.client.is_running());
    p.client.stop().unwrap();
    p.client.stop().unwrap();
    assert!(!p.client.is_running());

    // What arrives while stopped is dropped.
    p.send_all(DeviceEnumerator::new(), 5, Some(&syspath));
    p.client.start().unwrap();
    p.send(&device);
    assert_eq!(p.receive_all(), [syspath]);
}

fn refuse_invalid_device() {
    // No sequence number, and an action that does not exist.
    let device = Device::new_from_syspath("/sys/class/net/lo").unwrap();
    device.add_property("ACTION", Some("hoge")).unwrap();
    let mut p = Pair::new();
    p.client.start().unwrap();
    p.send(&device);
    assert_eq!(p.client.receive().err(), Some(Errno::EINVAL));
}

fn send_receive() {
    for device in std::iter::once(loopback()).chain(block()) {
        for (subsystem_filter, tag_filter, use_bpf) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (true, false, true),
            (false, true, true),
            (true, true, true),
        ] {
            let mut p = Pair::new();
            if subsystem_filter {
                let devtype = device.devtype().ok();
                p.client.filter_add_match_subsystem_devtype(
                    &device.subsystem().unwrap(),
                    devtype.as_deref(),
                );
            }
            if tag_filter {
                for tag in device.tags() {
                    p.client.filter_add_match_tag(&tag);
                }
            }
            if use_bpf {
                p.client.start().unwrap();
            }
            p.send(&device);
            assert_eq!(
                p.receive_all(),
                [device.syspath()],
                "{subsystem_filter} {tag_filter} {use_bpf}"
            );
        }
    }
}

/// Whether the filter lets nothing but the loopback interface pass, both in
/// the kernel and here.
fn check_filter(
    n: usize,
    add_match: impl Fn(&mut DeviceMonitor),
    others: impl Fn() -> DeviceEnumerator,
) {
    let device = loopback();
    for use_bpf in [true, false] {
        let mut p = Pair::new();
        add_match(&mut p.client);
        if use_bpf {
            p.client.start().unwrap();
        }
        // Without the help of the kernel the buffer would run full.
        p.send_all(
            others(),
            if use_bpf { n } else { 5 },
            Some(&device.syspath()),
        );
        p.send(&device);
        assert_eq!(p.receive_all(), [device.syspath()]);
    }
}

fn filters() {
    let all = DeviceEnumerator::new;
    let not_net = || {
        let mut e = DeviceEnumerator::new();
        e.add_match_subsystem("net", false);
        e
    };
    check_filter(
        usize::MAX,
        |m| {
            m.filter_add_match_subsystem_devtype("net", None);
        },
        not_net,
    );
    check_filter(
        usize::MAX,
        |m| {
            m.filter_add_match_tag("TEST_SD_DEVICE_MONITOR");
        },
        all,
    );
    let two = |m: &mut DeviceMonitor| {
        m.filter_add_match_tag("some-other-tag");
        m.filter_add_match_tag("TEST_SD_DEVICE_MONITOR");
        m.filter_add_match_subsystem_devtype("hoge", Some("foo"));
        m.filter_add_match_subsystem_devtype("net", None);
    };
    check_filter(usize::MAX, two, all);
    check_filter(
        5,
        |m| {
            m.filter_add_match_sysattr("ifindex", Some("1"), true);
        },
        not_net,
    );
    let lo = loopback();
    check_filter(
        5,
        |m| {
            m.filter_add_match_parent(&lo, true);
        },
        not_net,
    );
}

fn filter_remove() {
    let device = loopback();
    let mut p = Pair::new();
    p.client.filter_add_match_subsystem_devtype("hoge", None);
    p.client.start().unwrap();
    p.send(&device);
    assert!(p.receive_all().is_empty());

    p.client.filter_remove().unwrap();
    p.send(&device);
    assert_eq!(p.receive_all(), [device.syspath()]);
}

fn receive_bad_messages() {
    let mut p = Pair::new();
    let send = |p: &Pair, message: &[u8]| {
        let address = p.client.address();
        // SAFETY: address and message are valid and of the sizes given.
        unsafe {
            let mut sa: libc::sockaddr_nl = std::mem::zeroed();
            sa.nl_family = libc::AF_NETLINK as u16;
            sa.nl_pid = address.pid;
            let n = libc::sendto(
                p.server.fd().as_raw_fd(),
                message.as_ptr().cast(),
                message.len(),
                0,
                (&raw const sa).cast(),
                size_of_val(&sa) as u32,
            );
            assert_eq!(n, message.len() as isize);
        }
    };

    let mut header = b"libudev\0".to_vec();
    header.extend(crate::UDEV_MONITOR_MAGIC.to_be_bytes());
    header.extend(40u32.to_ne_bytes());
    header.extend((u32::MAX - 10).to_ne_bytes());
    header.resize(crate::MONITOR_NETLINK_HEADER_SIZE, 0);
    send(&p, &header);
    assert_eq!(p.client.receive().err(), Some(Errno::EAGAIN));

    header[8] = 0;
    send(&p, &header);
    assert_eq!(p.client.receive().err(), Some(Errno::EAGAIN));

    send(&p, b"too short\0");
    assert_eq!(p.client.receive().err(), Some(Errno::EINVAL));

    send(&p, &[b'a'; 64]);
    assert_eq!(p.client.receive().err(), Some(Errno::EAGAIN));

    // Like the kernel's, though it does not come from there.
    let message = b"add@/devices/virtual/net/lo\0ACTION=add\0DEVPATH=/devices/virtual/net/lo\0SUBSYSTEM=net\0SEQNUM=7\0";
    send(&p, message);
    let device = p.client.receive().unwrap().unwrap();
    assert_eq!(device.syspath(), "/sys/devices/virtual/net/lo");
    assert_eq!(device.seqnum(), Ok(7));

    // Not from the one that is trusted.
    p.client
        .allow_unicast_sender(&DeviceMonitor::new_full(MonitorNetlinkGroup::None, None).unwrap());
    p.send(&loopback());
    assert_eq!(p.client.receive().err(), Some(Errno::EAGAIN));
    assert_eq!(p.client.receive().err(), Some(Errno::EAGAIN));
}

#[test]
fn messages() {
    if std::env::var_os(INNER).is_some() {
        start_stop();
        refuse_invalid_device();
        send_receive();
        filters();
        filter_remove();
        receive_bad_messages();
        return;
    }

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
    let enter = move || {
        // SAFETY: plain system calls with valid arguments, as is required between fork() and execve().
        unsafe {
            Errno::result(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET))?;
            for (path, map) in &maps {
                let fd = Errno::result(libc::open(path.as_ptr(), libc::O_WRONLY))?;
                Errno::result(libc::write(fd, map.as_ptr().cast(), map.len()))?;
                libc::close(fd);
            }
        }
        Ok(())
    };
    let mut command = Command::new("/proc/self/exe");
    command
        .args(["--exact", "tests::device_monitor::messages", "--nocapture"])
        .env(INNER, "1");
    // SAFETY: the closure only does what is allowed there.
    unsafe { command.pre_exec(enter) };
    match command.status() {
        Ok(status) => assert!(status.success()),
        Err(e) => eprintln!("SKIPPED: user namespaces are not available: {e}"),
    }
}

#[test]
fn filter_update_bounds() {
    let mut m = DeviceMonitor::new_full(MonitorNetlinkGroup::None, None).unwrap();
    // Each tag takes 6 of the 512 instructions.
    for i in 0..200 {
        assert!(m.filter_add_match_tag(&format!("tag{i}")));
    }
    assert_eq!(m.filter_update(), Err(Errno::E2BIG));
}
