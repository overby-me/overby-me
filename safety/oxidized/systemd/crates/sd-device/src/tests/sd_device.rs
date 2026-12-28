//! `src/libsystemd/sd-device/test-sd-device.c`, except for `mdio_bus`, which
//! mounts over /sys.

use std::collections::{HashMap, HashSet};

use nix::fcntl::OFlag;
use sd_basic::Errno;
use sd_basic::errno::{errno_is_device_absent, errno_is_privilege};
use sd_basic::path_util::{path_equal, path_startswith};
use sd_basic::string_util::{DIGITS, in_charset};

use super::is_refused;
use crate::{Device, DeviceEnumerator, devname_from_devnum, devname_from_stat_rdev};

fn test_one(d: &Device) {
    let syspath = d.syspath();
    assert!(path_startswith(&syspath, "/sys").is_some());
    let sysname = d.sysname().unwrap();

    match Device::new_from_syspath(&syspath) {
        // Unplugged meanwhile.
        Err(e) if errno_is_device_absent(e) => return,
        dev => assert_eq!(dev.unwrap().syspath(), syspath),
    }
    assert_eq!(Device::new_from_path(&syspath).unwrap().syspath(), syspath);

    let ifindex = d.ifindex();
    match ifindex {
        Err(e) => assert_eq!(e, Errno::ENOENT),
        Ok(ifindex) => {
            assert!(ifindex > 0);
            let ifname = d.ifname().unwrap();
            assert!(syspath.ends_with(&ifname));
            assert_eq!(ifname == sysname, !sysname.contains('/'));
            match Device::new_from_ifindex(ifindex) {
                Err(e) => assert_eq!(e, Errno::ENODEV),
                Ok(dev) => assert_eq!(dev.syspath(), syspath),
            }
            assert_eq!(
                Device::new_from_ifname(&sysname).unwrap().syspath(),
                syspath
            );

            assert_eq!(d.sysattr_int("ifindex"), Ok(ifindex));
            assert_eq!(d.sysattr_unsigned("ifindex"), Ok(ifindex as u32));
            assert_eq!(d.sysattr_u64("ifindex"), Ok(ifindex as u64));
            if let Ok(i) = ifindex.try_into() {
                assert_eq!(d.sysattr_u16("ifindex", 0), Ok(i));
            }
            if let Ok(i) = ifindex.try_into() {
                assert_eq!(d.sysattr_u8("ifindex", 0), Ok(i));
            }
            let s = d.sysattr_value("ifindex").unwrap();
            assert_eq!(d.sysattr_streq("ifindex", &s), Ok(true));
            assert_eq!(d.sysattr_streq("ifindex", "hoge"), Ok(false));
        }
    }

    let subsystem = d.subsystem();
    match &subsystem {
        Err(e) => assert_eq!(*e, Errno::ENOENT),
        Ok(subsystem) => {
            let name = match subsystem.as_str() {
                "drivers" => format!("{}:{sysname}", d.driver_subsystem().unwrap()),
                _ => sysname.clone(),
            };
            match Device::new_from_subsystem_sysname(subsystem, &name) {
                Err(e) => assert_eq!(e, Errno::ETOOMANYREFS, "{syspath}"),
                Ok(dev) => assert_eq!(dev.syspath(), syspath),
            }

            let id = d.device_id().unwrap();
            match Device::new_from_device_id(&id) {
                Err(Errno::ENODEV) if ifindex.is_ok() => {}
                Err(e) => assert_eq!(e, Errno::ETOOMANYREFS, "{id}"),
                Ok(dev) => assert_eq!(dev.syspath(), syspath),
            }

            if d.is_initialized().unwrap() {
                match d.usec_since_initialized() {
                    Err(e) => assert_eq!(e, Errno::ENODATA),
                    Ok(usec) => assert!(usec > 0),
                }
            }
            if let Err(e) = d.property_value("ID_NET_DRIVER") {
                assert_eq!(e, Errno::ENOENT);
            }
        }
    }

    if subsystem.as_deref() == Ok("drm") {
        match d.sysattr_value_with_size("edid") {
            Err(e) => assert_eq!(e, Errno::ENOENT),
            // At least 128 if a monitor is connected.
            Ok(edid) => assert!(edid.is_empty() || edid.len() >= 128),
        }
    }
    let is_block = subsystem.as_deref() == Ok("block");

    match d.devname() {
        Err(e) => assert_eq!(e, Errno::ENOENT),
        Ok(devname) => {
            match Device::new_from_devname(&devname) {
                Err(e) => assert!(is_refused(e)),
                Ok(dev) => assert_eq!(dev.syspath(), syspath),
            }
            match Device::new_from_path(&devname) {
                Err(e) => assert!(is_refused(e)),
                Ok(dev) => {
                    assert_eq!(dev.syspath(), syspath);
                    let flags = if is_block {
                        OFlag::O_RDONLY
                    } else {
                        OFlag::O_NOCTTY | OFlag::O_PATH
                    };
                    if let Err(e) = d.open(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | flags) {
                        // The medium of a drive is not always there.
                        assert!(
                            errno_is_privilege(e) || e == Errno::ENOMEDIUM,
                            "{devname}: {e}"
                        );
                    }
                }
            }
        }
    }

    match d.devnum() {
        Err(e) => assert_eq!(e, Errno::ENOENT),
        Ok(devnum) => {
            let (major, minor) = (libc::major(devnum), libc::minor(devnum));
            assert!(major > 0);
            let t = if is_block { 'b' } else { 'c' };
            assert_eq!(
                Device::new_from_devnum(t, devnum).unwrap().syspath(),
                syspath
            );
            let p = format!(
                "/dev/{}/{major}:{minor}",
                if is_block { "block" } else { "char" }
            );
            assert_eq!(Device::new_from_devname(&p).unwrap().syspath(), syspath);
            assert_eq!(Device::new_from_path(&p).unwrap().syspath(), syspath);
        }
    }

    assert!(syspath.ends_with(&d.devpath()));
    for r in [d.devtype(), d.driver()] {
        if let Err(e) = r {
            assert_eq!(e, Errno::ENOENT);
        }
    }

    match d.sysnum() {
        Err(e) => assert_eq!(e, Errno::ENOENT),
        Ok(sysnum) => {
            let rest = sysname.strip_suffix(&sysnum).unwrap();
            assert!(!rest.is_empty() && !rest.ends_with(|c: char| c.is_ascii_digit()));
            assert!(in_charset(&sysnum, DIGITS));
            if let Err(e) = d.sysnum_unsigned() {
                assert_eq!(e, Errno::ERANGE);
            }
        }
    }

    match d.sysattr_value("nsid") {
        Err(e) => assert!(errno_is_privilege(e) || matches!(e, Errno::ENOENT | Errno::EINVAL)),
        Ok(_) => assert!(d.sysattr_unsigned("nsid").is_ok()),
    }
    if let Ok(uevent) = d.sysattr_value("uevent") {
        assert_eq!(d.sysattr_safe_string("uevent"), Ok(uevent));
    }
}

/// Devices that other programs, and other tests, create and remove at any time.
fn exclude_problematic_devices(e: &mut DeviceEnumerator) {
    e.add_match_subsystem("bdi", false);
    e.add_nomatch_sysname("loop*");
    e.add_nomatch_sysname("dm-*");
    e.add_match_subsystem("net", false);
}

fn enumerator() -> DeviceEnumerator {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e
}

#[test]
#[ignore = "reads files of every device, which wakes hardware such as graphics cards: for a VM"]
fn enumerator_devices() {
    let mut e = enumerator();
    exclude_problematic_devices(&mut e);
    let devices = e.devices();
    assert!(!devices.is_empty());
    devices.iter().for_each(test_one);
}

#[test]
#[ignore = "reads files of every device, which wakes hardware such as graphics cards: for a VM"]
fn enumerator_subsystems() {
    let subsystems = enumerator().subsystems();
    assert!(!subsystems.is_empty());
    subsystems.iter().for_each(test_one);
}

#[test]
fn loopback() {
    test_one(&Device::new_from_syspath("/sys/class/net/lo").unwrap());
}

fn filter_subsystem_trial() -> bool {
    let mut e = DeviceEnumerator::new();
    exclude_problematic_devices(&mut e);
    let mut subsystems: HashMap<String, HashSet<String>> = HashMap::new();
    for d in e.devices() {
        if let Ok(subsystem) = d.subsystem() {
            subsystems.entry(subsystem).or_default().insert(d.syspath());
        }
    }
    assert!(!subsystems.is_empty());
    subsystems.into_iter().all(|(subsystem, expected)| {
        let mut e = DeviceEnumerator::new();
        e.add_match_subsystem(&subsystem, true);
        exclude_problematic_devices(&mut e);
        e.devices()
            .iter()
            .map(Device::syspath)
            .collect::<HashSet<_>>()
            == expected
    })
}

#[test]
#[ignore = "reads files of every device, which wakes hardware such as graphics cards: for a VM"]
fn enumerator_filter_subsystem() {
    // Devices may come and go in between.
    assert!((0..20).any(|_| filter_subsystem_trial()));
}

fn net_enumerator() -> DeviceEnumerator {
    let mut e = enumerator();
    e.add_match_subsystem("net", true);
    e.add_match_sysattr("ifindex", Some("1"), true);
    e
}

fn ifindices(e: &mut DeviceEnumerator) -> Vec<i32> {
    e.devices().iter().map(|d| d.ifindex().unwrap()).collect()
}

#[test]
fn enumerator_add_match_sysattr() {
    let mut e = net_enumerator();
    e.add_match_sysattr("ifindex", Some("hoge"), true);
    e.add_match_sysattr("ifindex", Some("foo"), true);
    e.add_match_sysattr("ifindex", Some("bar"), false);
    e.add_match_sysattr("ifindex", Some("baz"), false);
    assert_eq!(ifindices(&mut e), [1]);
}

#[test]
fn enumerator_add_match_property() {
    let mut e = net_enumerator();
    assert!(e.add_match_property("IFINDE*", Some("1*")));
    assert!(e.add_match_property("IFINDE*", Some("hoge")));
    assert!(!e.add_match_property("IFINDE*", None));
    assert!(e.add_match_property("AAAAA", Some("BBBB")));
    assert!(e.add_match_property("FOOOO", None));
    assert_eq!(ifindices(&mut e), [1]);
}

#[test]
fn enumerator_add_match_property_required() {
    let mut e = net_enumerator();
    e.add_match_property_required("IFINDE*", Some("1*"));
    assert_eq!(ifindices(&mut e), [1]);

    e.add_match_property_required("IFINDE*", Some("hoge"));
    e.add_match_property_required("IFINDE*", None);
    e.add_match_property_required("AAAAA", Some("BBBB"));
    e.add_match_property_required("FOOOO", None);
    assert_eq!(ifindices(&mut e), [0i32; 0]);
}

#[test]
fn enumerator_add_match_parent() {
    let mut e = enumerator();
    exclude_problematic_devices(&mut e);
    e.add_match_subsystem("block", true);
    for dev in e.devices().iter().take(200) {
        let parent = match dev.parent() {
            Err(e) => {
                assert!(errno_is_device_absent(e));
                continue;
            }
            Ok(parent) => parent,
        };
        let mut p = enumerator();
        p.add_match_parent(&parent);
        let found: HashSet<String> = p.devices().iter().map(Device::syspath).collect();
        let is_there =
            |d: &Device| found.contains(&d.syspath()) || !std::fs::exists(d.syspath()).unwrap();
        assert!(is_there(dev), "{dev:?}");
        // One without a subsystem is not enumerated.
        if parent.subsystem().is_ok() {
            assert!(is_there(&parent), "{parent:?}");
        }
    }
}

#[test]
fn enumerator_add_all_parents() {
    let mut e = enumerator();
    exclude_problematic_devices(&mut e);
    e.add_match_subsystem("block", true);
    e.add_match_property("DEVTYPE", Some("partition"));
    let is_partition = |d: &Device| {
        d.is_subsystem_devtype(Some("block"), Some("partition"))
            .unwrap()
    };
    let without_parents = e.devices();
    assert!(without_parents.iter().all(is_partition));

    e.add_all_parents();
    let with_parents = e.devices();
    assert_eq!(
        with_parents.iter().filter(|d| is_partition(d)).count(),
        without_parents.len()
    );
    assert_eq!(
        with_parents.len() > without_parents.len(),
        !without_parents.is_empty()
    );
}

#[test]
#[ignore = "reads files of every device, which wakes hardware such as graphics cards: for a VM"]
fn enumerator_prioritized_subsystem() {
    let mut e = enumerator();
    exclude_problematic_devices(&mut e);
    e.add_prioritized_subsystem("tty");
    let devices = e.devices();
    let last = devices
        .iter()
        .rposition(|d| d.in_subsystem(&["tty"]).unwrap())
        .unwrap();
    // Only parents are in between.
    for d in &devices[..last] {
        let is_parent = || {
            devices[..=last]
                .iter()
                .any(|c| path_startswith(&c.syspath(), &d.syspath()).is_some())
        };
        assert!(d.in_subsystem(&["tty"]).unwrap() || is_parent(), "{d:?}");
    }
}

#[test]
fn get_child() {
    let mut e = enumerator();
    exclude_problematic_devices(&mut e);
    e.add_match_subsystem("block", true);
    for dev in e.devices() {
        let Ok(parent) = dev.parent() else { continue };
        let syspath = dev.syspath();
        let suffix = path_startswith(&syspath, &parent.syspath())
            .unwrap()
            .to_owned();
        let children = parent.children().unwrap();
        let (_, child) = children.iter().find(|(s, _)| *s == suffix).unwrap();
        assert_eq!(child.syspath(), syspath);
        assert_eq!(parent.new_child(&suffix).unwrap().syspath(), syspath);
    }
}

#[test]
fn new_from_nulstr() {
    let devlinks = [
        "/dev/disk/by-partuuid/1290d63a-42cc-4c71-b87c-xxxxxxxxxxxx",
        "/dev/disk/by-path/pci-0000:00:0f.0-scsi-0:0:0:0-part3",
        "/dev/disk/by-label/Arch\\x20Linux",
        "/dev/disk/by-uuid/a07b87e5-4af5-4a59-bde9-yyyyyyyyyyyy",
        "/dev/disk/by-partlabel/Arch\\x20Linux",
    ];
    let device = Device::new_from_syspath("/sys/class/net/lo").unwrap();
    for devlink in devlinks {
        assert_eq!(device.add_devlink(devlink), Ok(true));
        assert!(device.has_devlink(devlink));
    }
    device.add_tag("tag1", false).unwrap();
    device.add_tag("tag2", false).unwrap();
    device.add_tag("current-tag1", true).unwrap();
    device.add_tag("current-tag2", true).unwrap();
    // The two that cannot be missing.
    device.add_property_internal("SEQNUM", Some("1")).unwrap();
    device
        .add_property_internal("ACTION", Some("change"))
        .unwrap();

    let copy = Device::new_from_nulstr(&device.properties_nulstr()).unwrap();
    for (tag, is_current) in [
        ("tag1", false),
        ("tag2", false),
        ("current-tag1", true),
        ("current-tag2", true),
    ] {
        assert!(copy.has_tag(tag));
        assert_eq!(copy.has_current_tag(tag), is_current);
    }
    assert!(devlinks.iter().all(|devlink| copy.has_devlink(devlink)));
    assert_eq!(copy.syspath(), device.syspath());

    let copy = Device::new_from_strv(&device.properties_strv()).unwrap();
    assert_eq!(
        copy.properties_nulstr(),
        Device::new_from_nulstr(&copy.properties_nulstr())
            .unwrap()
            .properties_nulstr()
    );
}

const MMC: &str =
    "DEVPATH=/devices/pci0000:00/80860F14:00/mmc_host/mmc0/mmc0:0001\0SUBSYSTEM=mmc\0";

#[test]
fn new_from_nulstr_invalid_property() {
    let mut nulstr = format!("ACTION=add\0{MMC}MMC_NAME=H8G4a").into_bytes();
    nulstr.extend(b"\x92\0MODALIAS=mmc:block\0SEQNUM=1\0");
    let device = Device::new_from_nulstr(&nulstr).unwrap();
    assert_eq!(device.property_value("MMC_NAME"), Err(Errno::ENOENT));
    assert_eq!(
        device.property_value("MODALIAS").as_deref(),
        Ok("mmc:block")
    );
}

#[test]
fn new_from_nulstr_invalid() {
    let new = |s: String| Device::new_from_nulstr(s.as_bytes());
    let device = new(format!("ACTION=add\0{MMC}INVALID-KEY=value\0SEQNUM=1\0")).unwrap(); // pragma: allowlist secret
    assert_eq!(device.property_value("INVALID-KEY"), Err(Errno::ENOENT));

    assert_eq!(
        new(format!("ACTION=invalid\0{MMC}SEQNUM=1\0")).err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(
        new(format!("ACTION=add\0{MMC}IFINDEX=invalid\0SEQNUM=1\0")).err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(new(format!("ACTION=add\0{MMC}")).err(), Some(Errno::EINVAL));
    assert_eq!(
        new(format!("ACTION=add\0{MMC}SEQNUM=1")).err(),
        Some(Errno::EINVAL)
    );

    // Everything after a newline is dropped.
    let device = new(format!("ACTION=add\0{MMC}FOO=bar\nbaz\0SEQNUM=1\0")).unwrap();
    assert_eq!(device.property_value("FOO").as_deref(), Ok("bar"));
}

#[test]
fn new_from_path() {
    let tmpdir = std::env::temp_dir().join(format!("test-sd-device.{}", std::process::id()));
    std::fs::create_dir(&tmpdir).unwrap();
    let mut e = enumerator();
    exclude_problematic_devices(&mut e);
    e.add_match_subsystem("block", true);
    e.add_match_property("DEVNAME", Some("*"));
    for dev in e.devices() {
        let syspath = dev.syspath();
        let path = tmpdir.join(dev.sysname().unwrap());
        std::os::unix::fs::symlink(&syspath, &path).unwrap();
        assert_eq!(
            Device::new_from_path(path.to_str().unwrap())
                .unwrap()
                .syspath(),
            syspath
        );
    }
    std::fs::remove_dir_all(&tmpdir).unwrap();
}

#[test]
fn devname() {
    for path in [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
    ] {
        let Ok(st) = nix::sys::stat::stat(path) else {
            continue;
        };
        assert!(path_equal(
            path,
            &devname_from_devnum(st.st_mode, st.st_rdev).unwrap()
        ));
        assert!(path_equal(path, &devname_from_stat_rdev(&st).unwrap()));
    }
    assert_eq!(
        devname_from_devnum(libc::S_IFCHR, 0).as_deref(),
        Ok("/run/systemd/inaccessible/chr")
    );
}

#[test]
fn add_property() {
    let dev = Device::new_from_syspath("/sys/class/net/lo").unwrap();
    let get = |key| dev.property_value(key);

    dev.add_property("hoge", Some("foo")).unwrap();
    assert_eq!(get("hoge").as_deref(), Ok("foo"));
    dev.add_property("hoge", Some("bar")).unwrap();
    assert_eq!(get("hoge").as_deref(), Ok("bar"));
    dev.add_property("hoge", None).unwrap();
    assert_eq!(get("hoge"), Err(Errno::ENOENT));
    dev.add_property("hoge", Some("foo")).unwrap();
    dev.add_property("hoge", Some("")).unwrap();
    assert_eq!(get("hoge"), Err(Errno::ENOENT));

    // Not for the database.
    dev.add_property(".hoge", Some("baz")).unwrap();
    assert_eq!(get(".hoge").as_deref(), Ok("baz"));

    for key in [
        "hoge-hoge",
        "hoge=hoge",
        "hoge hoge",
        "hoge\nhoge",
        "hoge\rhoge",
        "hoge\thoge",
    ] {
        assert_eq!(dev.add_property(key, Some("aaa")), Err(Errno::EINVAL));
    }
    for value in ["aaa\naaa", "aaa\raaa", "aaa\taaa"] {
        assert_eq!(dev.add_property("hoge", Some(value)), Err(Errno::EINVAL));
    }
}

#[test]
fn read_db() {
    let path = std::env::temp_dir().join(format!("test-sd-device-db.{}", std::process::id()));
    std::fs::write(
        &path,
        "S:disk/by-id/foo\nL:-5\nI:12345\n\nE:ID_FOO=b=r\nE:ID_EMPTY=\nX:unknown\nbroken\nskipped with it\n\
         G:systemd\nG:old\nQ:systemd\nW:7\nV:1\nE:ID_CUT=no newline",
    )
    .unwrap();
    let device = Device::new_from_syspath("/sys/class/net/lo").unwrap();
    device
        .read_db_internal_filename(path.to_str().unwrap())
        .unwrap();
    std::fs::remove_file(&path).unwrap();

    assert_eq!(device.is_initialized(), Ok(true));
    assert_eq!(device.devlinks(), ["/dev/disk/by-id/foo"]);
    assert_eq!(device.devlink_priority(), Ok(-5));
    assert_eq!(device.usec_initialized(), Ok(12345));
    assert_eq!(device.property_value("ID_FOO").as_deref(), Ok("b=r"));
    assert_eq!(device.property_value("ID_EMPTY"), Err(Errno::ENOENT));
    assert_eq!(device.property_value("ID_CUT"), Err(Errno::ENOENT));
    assert_eq!(device.tags(), ["systemd", "old"]);
    assert_eq!(device.current_tags(), ["systemd"]);
    assert_eq!(
        device.property_value("TAGS").as_deref(),
        Ok(":systemd:old:")
    );
    assert_eq!(
        device.property_value("CURRENT_TAGS").as_deref(),
        Ok(":systemd:")
    );

    let clone = device.clone_with_db().unwrap();
    assert_eq!(clone.tags(), ["systemd", "old"]);
    assert_eq!(clone.ifindex(), Ok(1));
}
