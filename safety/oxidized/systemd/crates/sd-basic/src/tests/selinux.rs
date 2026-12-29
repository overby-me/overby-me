use super::*;

#[test]
fn contexts() {
    let c = Context::new("system_u:object_r:etc_t:s0-s0:c0.c1023").unwrap();
    assert_eq!(c.range(), Some("s0-s0:c0.c1023"));
    let mut c = Context::new("u:r:t").unwrap();
    assert_eq!((c.range(), c.to_string()), (None, "u:r:t".into()));
    c.set_range(Some("s0:c1"));
    assert_eq!(c.to_string(), "u:r:t:s0:c1");
    assert_eq!(Context::new("u:r:t:").unwrap().to_string(), "u:r:t");
    for bad in [
        "",
        "u:r",
        "a:b:c:d:e:f:g",
        "u:r:t\n",
        "u: r:t",
        "u:r:t:s0\t",
    ] {
        assert_eq!(Context::new(bad).err(), Some(Errno::EINVAL), "{bad:?}");
    }
    assert!(Context::new("u:r:t:SystemLow - SystemHigh").is_ok());
}

#[test]
fn the_configuration() {
    let config = b"# SELINUX=disabled\nSELINUX= Permissive\nSELINUX=enforcing\n\
        SELINUXTYPE=strict\n  selinuxtype= targeted \t\n#SELINUXTYPE=mls\n";
    assert_eq!(enforce_mode_of(config), Some(Some(false)));
    assert_eq!(policy_type_of(config).as_deref(), Some("targeted"));
    assert_eq!(
        enforce_mode_of(b"SELINUX=x\nSELINUX=disabled # x"),
        Some(None)
    );
    assert_eq!(enforce_mode_of(b" SELINUX=enforcing\n"), None);
    assert_eq!(policy_type_of(b"SELINUXTYPE"), None);
    assert_eq!(policy_type_of(b"SELINUXTYPE=").as_deref(), Some(""));
}

#[test]
fn numbers() {
    assert_eq!(first_number(b"1"), Some(1));
    assert_eq!(first_number(b" 42\n"), Some(42));
    assert_eq!(first_number(b"-1x"), Some(-1));
    assert_eq!(first_number(b""), None);
    assert_eq!(first_number(b"x1"), None);
}

/// On a system without SELinux, everything that asks the kernel says so.
#[test]
fn without_the_interface() {
    if is_selinux_enabled() {
        println!("SELinux is in use, skipping");
        return;
    }
    assert_eq!(security_getenforce(), Err(Errno::ENOENT));
    assert_eq!(selinux_status_open(true), Err(Errno::ENOENT));
    assert_eq!(selinux_status_policyload(), Err(Errno::EINVAL));
    assert_eq!(
        security_compute_create("a:b:c", "a:b:c", "process"),
        Err(Errno::EINVAL)
    );
    assert_eq!(avc_open(), Err(Errno::ENOENT));
    let audit = || unreachable!();
    assert_eq!(
        selinux_check_access("a:b:c", "a:b:c", "service", "start", &audit),
        Ok(())
    );
    assert_eq!(getfilecon("/there/is/no/such/file"), Err(Errno::ENOENT));
}
