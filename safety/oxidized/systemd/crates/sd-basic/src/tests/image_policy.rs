use super::*;

fn from(s: &str) -> ImagePolicy {
    image_policy_from_string(s, false).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn round_trip(p: Option<&ImagePolicy>) {
    let as_string = image_policy_to_string(p, false);
    let simplified = image_policy_to_string(p, true);
    let parsed = from(&as_string);
    assert_eq!(image_policy_default(p), parsed.default_flags);
    assert_eq!(p.map_or(&[][..], |p| &p.policies), &*parsed.policies);
    assert!(
        image_policy_equivalent(p, Some(&from(&simplified))),
        "{as_string} {simplified}"
    );
}

#[test]
fn policies_round_trip() {
    for p in [
        IMAGE_POLICY_ALLOW,
        IMAGE_POLICY_DENY,
        IMAGE_POLICY_IGNORE,
        IMAGE_POLICY_SYSEXT,
        IMAGE_POLICY_SYSEXT_STRICT,
        IMAGE_POLICY_CONFEXT,
        IMAGE_POLICY_CONFEXT_STRICT,
        IMAGE_POLICY_CONTAINER,
        IMAGE_POLICY_HOST,
        IMAGE_POLICY_SERVICE,
    ] {
        round_trip(Some(&p));
        assert!(p.policies.is_sorted_by_key(|p| p.designator));
    }
    round_trip(None);
    for s in [
        "",
        "-",
        "*",
        "~",
        "swap=open",
        "swap=open:root=signed",
        "swap=open:root=signed+read-only-on+growfs-off:=absent",
        "=-",
        "=",
        "root=ext4+squashfs+verity",
        "usr=encrypted+erofs+read-only-off",
        "home=unprotected+btrfs",
        "=vfat+erofs",
    ] {
        round_trip(Some(&from(s)));
    }
}

#[test]
fn special_policies_are_recognized() {
    for (s, ignore, allow, deny) in [
        ("", true, false, false),
        ("-", true, false, false),
        ("*", false, true, false),
        ("~", false, false, true),
        ("=absent", false, false, true),
        ("=open", false, true, false),
        (
            "=verity+signed+encrypted+encryptedwithintegrity+unprotected+unused+absent",
            false,
            true,
            false,
        ),
        (
            "=signed+verity+encrypted+encryptedwithintegrity+unused+unprotected+absent",
            false,
            true,
            false,
        ),
        ("=ignore", true, false, false),
        ("=absent+unused", true, false, false),
        ("=unused+absent", true, false, false),
        ("root=ignore:=ignore", true, false, false),
    ] {
        let p = from(s);
        assert_eq!(image_policy_equiv_ignore(Some(&p)), ignore, "{s}");
        assert_eq!(image_policy_equiv_allow(Some(&p)), allow, "{s}");
        assert_eq!(image_policy_equiv_deny(Some(&p)), deny, "{s}");
    }
}

#[test]
fn errors_tell_what_is_unknown() {
    use Errno::*;
    for (s, strict, graceful) in [
        ("pfft", Some(EINVAL), Some(EINVAL)),
        ("öäüß", Some(EINVAL), Some(EINVAL)),
        (":", Some(EINVAL), Some(EINVAL)),
        ("a=", Some(EBADSLT), None),
        ("=a", Some(EBADRQC), None),
        ("==", Some(EBADRQC), None),
        ("root=verity:root=encrypted", Some(ENOTUNIQ), Some(ENOTUNIQ)),
        ("root=grbl", Some(EBADRQC), None),
        ("wowza=grbl", Some(EBADSLT), None),
    ] {
        assert_eq!(image_policy_from_string(s, false).err(), strict, "{s}");
        assert_eq!(image_policy_from_string(s, true).err(), graceful, "{s}");
    }
    let mut p = Some(IMAGE_POLICY_ALLOW);
    assert_eq!(
        config_parse_image_policy(SyntaxLocation::default(), "pfft", &mut p),
        Err(EINVAL)
    );
    assert_eq!(p, Some(IMAGE_POLICY_ALLOW));
    config_parse_image_policy(SyntaxLocation::default(), "", &mut p).unwrap();
    assert_eq!(p, None);
}

#[test]
fn extending_fills_in_unspecified_groups() {
    let e = partition_policy_flags_extend;
    assert_eq!(e(F::empty()), F::MASK);
    assert_eq!(e(F::MASK), F::MASK);
    assert_eq!(e(F::UNPROTECTED), F::UNPROTECTED | F::PFLAGS_MASK);
    assert_eq!(
        e(F::UNPROTECTED | F::READ_ONLY_ON),
        F::UNPROTECTED | F::READ_ONLY_ON | F::GROWFS_MASK
    );
    let full = F::UNPROTECTED | F::READ_ONLY_ON | F::GROWFS_OFF;
    assert_eq!(e(full), full);
    assert_eq!(
        e(F::GROWFS_ON),
        F::GROWFS_ON | F::USE_MASK | F::READ_ONLY_MASK
    );
}

#[test]
fn intersections_and_unions() {
    let check =
        |a, b, c, op: fn(Option<&ImagePolicy>, Option<&ImagePolicy>) -> Result<ImagePolicy>| {
            let t = op(Some(&from(a)), Some(&from(b))).unwrap();
            assert!(
                image_policy_equivalent(Some(&t), Some(&from(c))),
                "{a} {b} {c}"
            );
        };
    for (a, b, c) in [
        ("", "", ""),
        ("-", "-", "-"),
        ("*", "*", "*"),
        ("~", "~", "~"),
        (
            "root=verity+signed",
            "root=signed+verity",
            "root=verity+signed",
        ),
        ("root=verity+signed", "root=signed", "root=signed"),
        ("root=verity+signed", "root=verity", "root=verity"),
        ("root=open", "root=verity", "root=verity"),
        ("root=open", "=verity+ignore", "root=verity+ignore:=ignore"),
    ] {
        check(a, b, c, image_policy_intersect);
    }
    for (a, b, c) in [
        (
            "root=verity+signed",
            "root=signed+verity",
            "root=verity+signed",
        ),
        ("root=verity+signed", "root=signed", "root=verity+signed"),
        ("root=verity+signed", "root=verity", "root=verity+signed"),
        ("root=signed", "root=verity", "root=verity+signed"),
        (
            "root=signed:=absent",
            "root=verity:=unused",
            "root=verity+signed",
        ),
        ("root=open", "root=verity", "root=open"),
        ("root=open", "=verity+ignore", "root=open:=verity+ignore"),
        (
            "root=open:usr=absent",
            "root=open:usr=absent",
            "root=open:usr=absent",
        ),
    ] {
        check(a, b, c, image_policy_union);
    }
    let r = image_policy_intersect(Some(&from("root=signed")), Some(&from("root=absent")));
    assert_eq!(r, Err(Errno::ENAVAIL));
}

#[test]
fn designators_can_be_ignored() {
    for (a, table, b) in [
        ("-", &[][..], "-"),
        ("-", &[P::Root], "-"),
        ("*", &[P::Root], "root=ignore:=open"),
        ("*", &[P::Root, P::Usr], "root=ignore:usr=ignore:=open"),
        (
            "~",
            &[P::Var, P::Esp, P::Var],
            "var=ignore:esp=ignore:=absent",
        ),
    ] {
        let t = image_policy_ignore_designators(&from(a), table);
        assert!(image_policy_equivalent(Some(&t), Some(&from(b))), "{a} {b}");
    }
}

#[test]
fn file_system_types_that_the_policy_determines() {
    let fstype = |s, d| partition_policy_determine_fstype(Some(&from(s)), d);
    assert_eq!(fstype("root=ext4+encrypted", P::Root), Some(("ext4", true)));
    assert_eq!(fstype("usr=verity+erofs", P::Usr), Some(("erofs", false)));
    assert_eq!(fstype("usr=verity+erofs", P::Root), None);
    assert_eq!(fstype("root=ext4+erofs", P::Root), None);
    assert_eq!(fstype("root=encrypted", P::Root), None);
    assert_eq!(fstype("", P::Root), None);
    assert_eq!(partition_policy_determine_fstype(None, P::Root), None);
    assert_eq!(
        fstype("root=encrypted+signed+btrfs", P::Root),
        Some(("btrfs", false))
    );
}
