use super::*;

/// The name, the last value, all values, and the other options (by default nothing is taken out).
type Expected<'a> = (
    Option<&'a str>,
    Option<&'a str>,
    &'a [&'a str],
    Option<&'a str>,
);

fn check(opts: Option<&str>, names: &[&str], (name, value, values, filtered): Expected) {
    let r = fstab_filter_options(opts, names).unwrap();
    assert_eq!((r.name, r.value()), (name, value), "{opts:?}");
    assert_eq!(
        r.filtered,
        filtered.or(opts).unwrap_or_default(),
        "{opts:?}"
    );
    let r = fstab_filter_options_values(opts, names).unwrap();
    assert_eq!(r.values, values, "{opts:?}");
    assert_eq!(r.name, name.filter(|_| !values.is_empty()), "{opts:?}");
    assert_eq!(fstab_find_option(opts, names), name, "{opts:?}");
}

#[test]
fn fstab_filter_options_test() {
    let opt = &["opt", "x-opt"][..];
    let xopt = &["x-opt", "opt"][..];
    let only = &["opt"][..];
    let noopt = &["opt", "noopt"][..];
    let four = &["x-opt", "opt", "noopt", "x-noopt"][..];
    let none: Expected = (None, None, &[], None);
    let found = |name, filtered| -> Expected { (Some(name), None, &[], Some(filtered)) };
    let zero = |filtered| -> Expected { (Some("opt"), Some("0"), &["0"], Some(filtered)) };
    for (opts, names, expected) in [
        ("opt=0", opt, zero("")),
        ("opt=0", xopt, zero("")),
        ("opt", opt, found("opt", "")),
        ("opt", xopt, found("opt", "")),
        ("x-opt", xopt, found("x-opt", "")),
        ("opt=0,other", opt, zero("other")),
        ("opt=0,other", xopt, zero("other")),
        ("opt,other", opt, found("opt", "other")),
        ("opt,other", xopt, found("opt", "other")),
        ("x-opt,other", opt, found("x-opt", "other")),
        (
            "opt=0\\,1,other",
            opt,
            (Some("opt"), Some("0,1"), &["0,1"], Some("other")),
        ),
        (
            "opt=0,other,x-opt\\,foobar",
            xopt,
            zero("other,x-opt\\,foobar"),
        ),
        (
            "opt,other,x-opt\\,part",
            opt,
            found("opt", "other,x-opt\\,part"),
        ),
        (
            "opt,other,part\\,x-opt",
            xopt,
            found("opt", "other,part\\,x-opt"),
        ),
        (
            "opt,other\\,\\,\\,opt,x-part",
            opt,
            found("opt", "other\\,\\,\\,opt,x-part"),
        ),
        ("opto=0,other", opt, none),
        ("opto,other", opt, none),
        ("x-opto,other", opt, none),
        ("first,opt=0", opt, zero("first")),
        ("first=1,opt=0", opt, zero("first=1")),
        (
            "first,opt=",
            opt,
            (Some("opt"), Some(""), &[""], Some("first")),
        ),
        ("first=1,opt", opt, found("opt", "first=1")),
        ("first=1,x-opt", opt, found("x-opt", "first=1")),
        ("first,opt=0,last=1", opt, zero("first,last=1")),
        ("first=1,opt=0,last=2", xopt, zero("first=1,last=2")),
        ("first,opt,last", only, found("opt", "first,last")),
        ("first=1,opt,last", xopt, found("opt", "first=1,last")),
        ("first=,opt,last", noopt, found("opt", "first=,last")),
        // Repeated options.
        (
            "first,opt=0,noopt=1,last=1",
            noopt,
            (Some("noopt"), Some("1"), &["0", "1"], Some("first,last=1")),
        ),
        (
            "first=1,opt=0,last=2,opt=1",
            only,
            (Some("opt"), Some("1"), &["0", "1"], Some("first=1,last=2")),
        ),
        (
            "x-opt=0,x-opt=1",
            opt,
            (Some("x-opt"), Some("1"), &["0", "1"], Some("")),
        ),
        (
            "opt=0,x-opt=1",
            opt,
            (Some("x-opt"), Some("1"), &["0", "1"], Some("")),
        ),
        (
            "opt=0,opt=1,opt=,opt=,opt=2",
            noopt,
            (Some("opt"), Some("2"), &["0", "1", "", "", "2"], Some("")),
        ),
        // Semicolons and spaces mean nothing.
        ("opt=0;", only, (Some("opt"), Some("0;"), &["0;"], Some(""))),
        ("opt;=0", four, none),
        ("opt;", opt, none),
        ("opt=0 ", only, (Some("opt"), Some("0 "), &["0 "], Some(""))),
        ("opt =0", four, none),
        (" opt ", opt, none),
        ("", only, none),
        // Commas without anything in between.
        (
            "opt=x,,,,",
            only,
            (Some("opt"), Some("x"), &["x"], Some("")),
        ),
        (
            ",,,opt=x,,,,",
            only,
            (Some("opt"), Some("x"), &["x"], Some("")),
        ),
        // Escaped characters.
        (
            "opt1=\\\\,opt2=\\xff",
            &["opt1"],
            (Some("opt1"), Some("\\"), &["\\"], Some("opt2=\\xff")),
        ),
        (
            "opt1=\\\\,opt2=\\xff",
            &["opt2"],
            (Some("opt2"), Some("\\xff"), &["\\xff"], Some("opt1=\\\\")),
        ),
    ] {
        check(Some(opts), names, expected);
    }
    check(None, only, none);
}

#[test]
fn fstab_find_pri_test() {
    for (opts, expected) in [
        ("pri", None),
        ("pri=11", Some(11)),
        ("pri=-2", Some(-2)),
        ("opt,pri=12,opt", Some(12)),
        ("opt,opt,pri=12,pri=13", Some(13)),
    ] {
        assert_eq!(fstab_find_pri(Some(opts)), Ok(expected), "{opts}");
    }
}

#[test]
fn fstab_yes_no_option() {
    for (opts, expected) in [
        ("nofail,fail,nofail", true),
        ("nofail,nofail,fail", false),
        ("abc,cde,afail", false),
        ("nofail,fail=0,nofail=0", true),
        ("nofail,nofail=0,fail=0", false),
    ] {
        assert_eq!(
            fstab_test_yes_no_option(Some(opts), "nofail", "fail"),
            expected,
            "{opts}"
        );
    }
}

#[test]
fn fstab_node_to_udev_node_test() {
    for (node, expected) in [
        ("LABEL=applé/jack", "/dev/disk/by-label/applé\\x2fjack"),
        (
            "PARTLABEL=pinkié pie",
            "/dev/disk/by-partlabel/pinkié\\x20pie",
        ),
        (
            "UUID=037b9d94-148e-4ee4-8d38-67bfe15bb535",
            "/dev/disk/by-uuid/037b9d94-148e-4ee4-8d38-67bfe15bb535",
        ),
        (
            "PARTUUID=037b9d94-148e-4ee4-8d38-67bfe15bb535",
            "/dev/disk/by-partuuid/037b9d94-148e-4ee4-8d38-67bfe15bb535",
        ),
        ("PONIES=awesome", "PONIES=awesome"),
        ("/dev/xda1", "/dev/xda1"),
    ] {
        assert_eq!(fstab_node_to_udev_node(node), expected);
    }
}
