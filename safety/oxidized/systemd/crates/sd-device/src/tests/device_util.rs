//! `src/libsystemd/sd-device/test-device-util.c`

use sd_basic::Errno;

use crate::{Device, DeviceEnumerator};

#[test]
fn log_device_full() {
    let dev = Device::new_from_subsystem_sysname("net", "lo").ok();
    for level in sd_basic::log::LOG_ERR..=sd_basic::log::LOG_DEBUG {
        log_device_full!(dev.as_ref(), level, "test level={level}");
        let e = log_device_full_errno!(
            dev.as_ref(),
            level,
            Errno::EUCLEAN,
            "test level={level} errno=EUCLEAN"
        );
        assert_eq!(e, Errno::EUCLEAN);
    }
}

#[test]
fn in_subsystem_devtype_sysname_startswith() {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_subsystem("block", true);
    for d in e.devices() {
        for (subsystems, expected) in [
            (&["net"][..], false),
            (&["block"], true),
            (&["subsystem"], false),
            (&["", "net"], false),
            (&["net", "block"], true),
            (&["block", "subsystem"], true),
            (&[""], false),
            (&[], false),
        ] {
            assert_eq!(
                d.in_subsystem(subsystems),
                Ok(expected),
                "{d:?} {subsystems:?}"
            );
        }

        let t = d.devtype().unwrap();
        for (devtype, expected) in [
            (Some(t.as_str()), true),
            (Some("hoge"), false),
            (Some(""), false),
            (None, false),
        ] {
            assert_eq!(d.is_devtype(devtype), Ok(expected));
        }
        for (subsystem, devtype, expected) in [
            (Some("block"), Some(t.as_str()), true),
            (Some("block"), Some("hoge"), false),
            (Some("block"), None, true),
            (Some("net"), Some(&t), false),
            (Some("net"), None, false),
            (None, Some(&t), false),
            (None, None, false),
        ] {
            assert_eq!(d.is_subsystem_devtype(subsystem, devtype), Ok(expected));
        }

        let s = d.sysname().unwrap();
        for (prefix, expected) in [
            (s.as_str(), true),
            (&s[..1], true),
            ("", true),
            ("00", false),
        ] {
            assert_eq!(d.sysname_startswith(&[prefix]).unwrap().is_some(), expected);
        }
    }

    if let Ok(dev) = Device::new_from_subsystem_sysname("net", "lo") {
        for (subsystems, expected) in [
            (&["net"][..], true),
            (&["block"], false),
            (&["subsystem"], false),
            (&["", "net"], true),
            (&["net", "block"], true),
            (&["block", ""], false),
            (&[], false),
        ] {
            assert_eq!(dev.in_subsystem(subsystems), Ok(expected));
        }
        assert_eq!(dev.is_devtype(Some("hoge")), Ok(false));
        assert_eq!(dev.is_devtype(Some("")), Ok(false));
        assert_eq!(dev.is_devtype(None), Ok(true));
        assert_eq!(dev.is_subsystem_devtype(Some("net"), None), Ok(true));
        assert_eq!(
            dev.is_subsystem_devtype(Some("net"), Some("hoge")),
            Ok(false)
        );
        assert_eq!(dev.sysname_startswith(&["l"]), Ok(Some("o".to_owned())));
    }

    let dev = Device::new_from_syspath("/sys/class/net").unwrap();
    assert_eq!(dev.in_subsystem(&["net"]), Ok(false));
    assert_eq!(dev.in_subsystem(&["block", "subsystem"]), Ok(true));
    assert_eq!(dev.in_subsystem(&[]), Ok(false));
    assert_eq!(dev.is_devtype(None), Ok(true));
    assert_eq!(dev.is_subsystem_devtype(Some("subsystem"), None), Ok(true));
    assert_eq!(dev.is_subsystem_devtype(None, None), Ok(false));
    assert_eq!(dev.sysname_startswith(&["net"]), Ok(Some(String::new())));

    let dev = Device::new_from_syspath("/sys/class").unwrap();
    assert_eq!(dev.in_subsystem(&["subsystem"]), Ok(false));
    assert_eq!(dev.in_subsystem(&[""]), Ok(false));
    assert_eq!(dev.in_subsystem(&[]), Ok(true));
    assert_eq!(dev.is_subsystem_devtype(Some("subsystem"), None), Ok(false));
    assert_eq!(dev.is_subsystem_devtype(None, Some("hoge")), Ok(false));
    assert_eq!(dev.is_subsystem_devtype(None, None), Ok(true));
}
