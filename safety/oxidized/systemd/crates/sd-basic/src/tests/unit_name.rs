use super::*;
use crate::path_util::path_equal;

const PLAIN: UnitNameFlags = UnitNameFlags::PLAIN;
const TEMPLATE: UnitNameFlags = UnitNameFlags::TEMPLATE;
const INSTANCE: UnitNameFlags = UnitNameFlags::INSTANCE;
const ANY: UnitNameFlags = UnitNameFlags::ANY;

fn owned(r: Result<&str>) -> Result<String> {
    r.map(str::to_owned)
}

#[test]
fn name_is_valid() {
    let one = |name: &str, flags, expected| {
        assert_eq!(unit_name_is_valid(name, flags), expected, "{name}")
    };
    one("foo.service", ANY, true);
    one("foo.service", PLAIN, true);
    one("foo.service", INSTANCE, false);
    one("foo.service", TEMPLATE, false);
    one("foo.service", INSTANCE | TEMPLATE, false);
    one("foo@bar.service", ANY, true);
    one("foo@bar.service", PLAIN, false);
    one("foo@bar.service", INSTANCE, true);
    one("foo@bar.service", TEMPLATE, false);
    one("foo@bar.service", INSTANCE | TEMPLATE, true);
    one("foo@bar@bar.service", ANY, true);
    one("foo@bar@bar.service", PLAIN, false);
    one("foo@bar@bar.service", INSTANCE, true);
    one("foo@bar@bar.service", TEMPLATE, false);
    one("foo@bar@bar.service", INSTANCE | TEMPLATE, true);
    one("foo@.service", ANY, true);
    one("foo@.service", PLAIN, false);
    one("foo@.service", INSTANCE, false);
    one("foo@.service", TEMPLATE, true);
    one("foo@.service", INSTANCE | TEMPLATE, true);
    one(".test.service", PLAIN, true);
    one(".test@.service", TEMPLATE, true);
    one("_strange::::.service", ANY, true);
    one(".service", ANY, false);
    one("", ANY, false);
    one("foo.waldo", ANY, false);
    one("@.service", ANY, false);
    one("@piep.service", ANY, false);
    one("user@1000.slice", ANY, true);
    one("user@1000.slice", INSTANCE, true);
    one("user@1000.slice", TEMPLATE, false);
    one("foo@%i.service", ANY, false);
    one("foo@%i.service", INSTANCE, false);
    one("foo@%%i.service", INSTANCE, false);
    one("foo@%%i%f.service", INSTANCE, false);
    one("foo@%F.service", INSTANCE, false);
    one("foo.target.wants/plain.service", ANY, false);
    one("foo.target.conf/foo.conf", ANY, false);
    one("foo.target.requires/plain.socket", ANY, false);
    one(crate::special::FALLBACK_DEFAULT_TARGET, PLAIN, true);
}

#[test]
fn replace_instance() {
    let one = |pattern: &str, instance: &str, expected| {
        assert_eq!(
            unit_name_replace_instance(pattern, instance),
            owned(expected),
            "{pattern}"
        );
    };
    one("foo@.service", "waldo", Ok("foo@waldo.service"));
    one("foo@xyz.service", "waldo", Ok("foo@waldo.service"));
    one("xyz", "waldo", Err(Errno::EINVAL));
    one("", "waldo", Err(Errno::EINVAL));
    one("foo.service", "waldo", Err(Errno::EINVAL));
    one(".service", "waldo", Err(Errno::EINVAL));
    one("foo@", "waldo", Err(Errno::EINVAL));
    one("@bar", "waldo", Err(Errno::EINVAL));
    assert_eq!(
        unit_name_replace_instance_full("foo@.service", "a*", true).as_deref(),
        Ok("foo@a*.service")
    );
}

/// A name with `count` letters in a row, as long as those that get cut and hashed.
fn waldo(count: usize, tail: &str) -> String {
    format!("waldo{}{tail}", "a".repeat(count))
}

#[test]
fn is_hashed() {
    assert!(!unit_name_is_hashed(""));
    assert!(!unit_name_is_hashed("foo@bar.service"));
    assert!(!unit_name_is_hashed("foo@.service"));
    assert!(unit_name_is_hashed(&waldo(227, "_7736d9ed33c2ec55.mount")));
    assert!(!unit_name_is_hashed(&waldo(227, "_7736D9ED33C2EC55.mount")));
    assert!(!unit_name_is_hashed(&waldo(227, "!7736d9ed33c2ec55.mount")));
    assert!(!unit_name_is_hashed(&waldo(227, "_7736d9gd33c2ec55.mount")));
    assert!(!unit_name_is_hashed(&waldo(227, "_.mount")));
    assert!(!unit_name_is_hashed(&waldo(
        221,
        "_2103e1466b87f7f7@waldo.mount"
    )));
    assert!(!unit_name_is_hashed(&waldo(
        221,
        "_2103e1466b87f7f7@.mount"
    )));
}

#[test]
fn from_path() {
    let one = |path: &str, suffix: &str, expected| {
        let t = unit_name_from_path(path, suffix);
        assert_eq!(t, owned(expected), "{path}");
        if let Ok(t) = t {
            match unit_name_to_path(&t) {
                Err(e) => assert_eq!(e, Errno::ENAMETOOLONG),
                Ok(k) => assert!(path_equal(&k, if path.is_empty() { "/" } else { path })),
            }
        }
    };
    one("/waldo", ".mount", Ok("waldo.mount"));
    one("/waldo/quuix", ".mount", Ok("waldo-quuix.mount"));
    one("/waldo/quuix/", ".mount", Ok("waldo-quuix.mount"));
    one("", ".mount", Ok("-.mount"));
    one("/", ".mount", Ok("-.mount"));
    one("///", ".mount", Ok("-.mount"));
    one("/foo/../bar", ".mount", Err(Errno::EINVAL));
    one("/foo/./bar", ".mount", Ok("foo-bar.mount"));
    one(
        "/waldoaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ".mount",
        Ok(&waldo(227, "_7736d9ed33c2ec55.mount")),
    );
}

#[test]
fn from_path_instance() {
    let one = |pattern: &str, path: &str, suffix: &str, expected| {
        let t = unit_name_from_path_instance(pattern, path, suffix);
        assert_eq!(t, owned(expected), "{path}");
        if let Ok(t) = t {
            let (flags, instance) = unit_name_to_instance(&t).unwrap();
            assert_eq!(flags, INSTANCE);
            let v = unit_name_path_unescape(&instance.unwrap()).unwrap();
            assert!(path_equal(&v, if path.is_empty() { "/" } else { path }));
        }
    };
    one("waldo", "/waldo", ".mount", Ok("waldo@waldo.mount"));
    one(
        "waldo",
        "/waldo////quuix////",
        ".mount",
        Ok("waldo@waldo-quuix.mount"),
    );
    one("waldo", "/", ".mount", Ok("waldo@-.mount"));
    one("waldo", "", ".mount", Ok("waldo@-.mount"));
    one("waldo", "///", ".mount", Ok("waldo@-.mount"));
    one("waldo", "..", ".mount", Err(Errno::EINVAL));
    one("waldo", "/foo", ".waldi", Err(Errno::EINVAL));
    one("wa--ldo", "/--", ".mount", Ok("wa--ldo@\\x2d\\x2d.mount"));
}

#[test]
fn to_path() {
    let one = |unit: &str, expected| assert_eq!(unit_name_to_path(unit), owned(expected), "{unit}");
    one("home.mount", Ok("/home"));
    one("home-lennart.mount", Ok("/home/lennart"));
    one("home-lennart-.mount", Err(Errno::EINVAL));
    one("-home-lennart.mount", Err(Errno::EINVAL));
    one("-home--lennart.mount", Err(Errno::EINVAL));
    one("home-..-lennart.mount", Err(Errno::EINVAL));
    one("", Err(Errno::EINVAL));
    one("home/foo", Err(Errno::EINVAL));
}

#[test]
fn mangle() {
    let one = |globs: bool, pattern: &str, expected| {
        let flags = if globs {
            UnitNameMangle::GLOB
        } else {
            UnitNameMangle::empty()
        };
        let t = unit_name_mangle(pattern, flags);
        assert_eq!(t, owned(expected), "{pattern}");
        if let Ok(t) = t {
            assert!(unit_name_is_valid(&t, ANY) || (globs && crate::glob_util::string_is_glob(&t)));
            assert_eq!(unit_name_mangle(&t, flags), Ok(t));
        }
    };
    one(false, "foo.service", Ok("foo.service"));
    one(false, "/home", Ok("home.mount"));
    one(false, "/dev/sda", Ok("dev-sda.device"));
    one(
        false,
        "üxknürz.service",
        Ok("\\xc3\\xbcxkn\\xc3\\xbcrz.service"),
    );
    one(
        false,
        "foobar-meh...waldi.service",
        Ok("foobar-meh...waldi.service"),
    );
    one(
        false,
        "_____####----.....service",
        Ok("_____\\x23\\x23\\x23\\x23----.....service"),
    );
    one(
        false,
        "_____##@;;;,,,##----.....service",
        Ok("_____\\x23\\x23@\\x3b\\x3b\\x3b\\x2c\\x2c\\x2c\\x23\\x23----.....service"),
    );
    one(
        false,
        "xxx@@@@/////\\\\\\\\\\yyy.service",
        Ok("xxx@@@@-----\\\\\\\\\\yyy.service"),
    );
    one(false, "", Err(Errno::EINVAL));
    one(true, "foo.service", Ok("foo.service"));
    one(true, "foo", Ok("foo.service"));
    one(true, "foo*", Ok("foo*"));
    one(true, "ü*", Ok("\\xc3\\xbc*"));
}

#[test]
fn mangle_with_suffix() {
    let one = |name: &str, expected| {
        let r = unit_name_mangle_with_suffix(name, None, UnitNameMangle::empty(), ".service");
        assert_eq!(r, owned(expected), "{name}");
    };
    one("", Err(Errno::EINVAL));
    one("/dev", Ok("dev.mount"));
    one("/../dev", Ok("dev.mount"));
    one("/../dev/.", Ok("dev.mount"));
    one("/.././dev/..", Ok("-..-.-dev-...service"));
    one("/.././dev", Ok("dev.mount"));
    one("/./.././../dev/", Ok("dev.mount"));
    one("/dev/sda", Ok("dev-sda.device"));
    one("/dev/sda5", Ok("dev-sda5.device"));
    one("/sys", Ok("sys.mount"));
    one("/../sys", Ok("sys.mount"));
    one("/../sys/.", Ok("sys.mount"));
    one("/.././sys/..", Ok("-..-.-sys-...service"));
    one("/.././sys", Ok("sys.mount"));
    one("/./.././../sys/", Ok("sys.mount"));
    one("/proc", Ok("proc.mount"));
    one("/../proc", Ok("proc.mount"));
    one("/../proc/.", Ok("proc.mount"));
    one("/.././proc/..", Ok("-..-.-proc-...service"));
    one("/.././proc", Ok("proc.mount"));
    one("/./.././../proc/", Ok("proc.mount"));
}

#[test]
fn mangle_with_suffix_strict() {
    let one = |name: &str, suffix: &str, expected| {
        let r = unit_name_mangle_with_suffix(name, None, UnitNameMangle::STRICT, suffix);
        assert_eq!(r, owned(expected), "{name}");
    };
    one("foo.service", ".service", Ok("foo.service"));
    one("foo.mount", ".mount", Ok("foo.mount"));
    one("/home", ".mount", Ok("home.mount"));
    one("/dev/sda", ".device", Ok("dev-sda.device"));
    one("foo@bar.service", ".service", Ok("foo@bar.service"));
    one("a.timer.service", ".service", Ok("a.timer.service"));
    one("foo.mount", ".service", Err(Errno::EINVAL));
    one("foo.service", ".scope", Err(Errno::EINVAL));
    one("/home", ".service", Err(Errno::EINVAL));
    one("/dev/sda", ".service", Err(Errno::EINVAL));
    one("foo.automount", ".mount", Err(Errno::EINVAL));
    one("foo.mount", ".automount", Err(Errno::EINVAL));
    one("foo@bar.timer", ".service", Err(Errno::EINVAL));
    one("foo", ".service", Ok("foo.service"));
}

#[test]
fn parts_are_valid() {
    assert!(unit_instance_is_valid("fooBar"));
    assert!(unit_instance_is_valid("foo-bar"));
    assert!(unit_instance_is_valid("foo.stUff"));
    assert!(unit_instance_is_valid("fOo123.stuff"));
    assert!(unit_instance_is_valid("@f_oo123.Stuff"));
    assert!(!unit_instance_is_valid("$¢£"));
    assert!(!unit_instance_is_valid(""));
    assert!(!unit_instance_is_valid("foo bar"));
    assert!(!unit_instance_is_valid("foo/bar"));
    assert!(unit_prefix_is_valid("fooBar"));
    assert!(unit_prefix_is_valid("foo-bar"));
    assert!(unit_prefix_is_valid("foo.stUff"));
    assert!(unit_prefix_is_valid("fOo123.stuff"));
    assert!(unit_prefix_is_valid("foo123.Stuff"));
    assert!(!unit_prefix_is_valid("$¢£"));
    assert!(!unit_prefix_is_valid(""));
    assert!(!unit_prefix_is_valid("foo bar"));
    assert!(!unit_prefix_is_valid("foo/bar"));
    assert!(!unit_prefix_is_valid("@foo-bar"));
    assert!(slice_name_is_valid(SPECIAL_ROOT_SLICE));
    assert!(slice_name_is_valid("foo.slice"));
    assert!(slice_name_is_valid("foo-bar.slice"));
    assert!(slice_name_is_valid("foo-bar-baz.slice"));
    assert!(!slice_name_is_valid("-foo-bar-baz.slice"));
    assert!(!slice_name_is_valid("foo-bar-baz-.slice"));
    assert!(!slice_name_is_valid("-foo-bar-baz-.slice"));
    assert!(!slice_name_is_valid("foo-bar--baz.slice"));
    assert!(!slice_name_is_valid("foo--bar--baz.slice"));
    assert!(!slice_name_is_valid(".slice"));
    assert!(!slice_name_is_valid(""));
    assert!(!slice_name_is_valid("foo.service"));
    assert!(!slice_name_is_valid("foo@.slice"));
    assert!(!slice_name_is_valid("foo@bar.slice"));
    assert!(!slice_name_is_valid("foo-bar@baz.slice"));
    assert!(!slice_name_is_valid("foo@bar@baz.slice"));
    assert!(!slice_name_is_valid("foo@bar-baz.slice"));
    assert!(!slice_name_is_valid("-foo-bar-baz@.slice"));
    assert!(!slice_name_is_valid("foo-bar-baz@-.slice"));
    assert!(!slice_name_is_valid("foo-bar-baz@a--b.slice"));
    assert!(!slice_name_is_valid("-foo-bar-baz@-.slice"));
    assert!(!slice_name_is_valid("foo-bar--baz@.slice"));
    assert!(!slice_name_is_valid("foo--bar--baz@.slice"));
    assert!(!slice_name_is_valid("@.slice"));
    assert!(!slice_name_is_valid("foo@bar.service"));
}

#[test]
fn change_suffix_and_build() {
    let ok = |r: Result<String>, s: &str| assert_eq!(r.as_deref(), Ok(s));
    ok(
        unit_name_change_suffix("foo.mount", ".service"),
        "foo.service",
    );
    ok(
        unit_name_change_suffix("foo@stuff.service", ".socket"),
        "foo@stuff.socket",
    );
    ok(
        unit_name_build("foo", Some("bar"), ".service"),
        "foo@bar.service",
    );
    ok(
        unit_name_build("fo0-stUff_b", Some("bar"), ".mount"),
        "fo0-stUff_b@bar.mount",
    );
    ok(unit_name_build("foo", None, ".service"), "foo.service");
}

#[test]
fn build_subslice() {
    let a = slice_build_subslice(SPECIAL_ROOT_SLICE, "foo").unwrap();
    let b = slice_build_subslice(&a, "bar").unwrap();
    let a = slice_build_subslice(&b, "barfoo").unwrap();
    assert_eq!(
        slice_build_subslice(&a, "foobar").as_deref(),
        Ok("foo-bar-barfoo-foobar.slice")
    );
    assert!(slice_build_subslice("foo.service", "bar").is_err());
    assert!(slice_build_subslice("foo", "bar").is_err());
}

#[test]
fn build_parent_slice() {
    let one = |name: &str, expected: Result<&str>| {
        assert_eq!(
            slice_build_parent_slice(name),
            owned(expected).map(Some),
            "{name}"
        );
    };
    assert_eq!(slice_build_parent_slice(SPECIAL_ROOT_SLICE), Ok(None));
    one("foo.slice", Ok(SPECIAL_ROOT_SLICE));
    one("foo-bar.slice", Ok("foo.slice"));
    one("foo-bar-baz.slice", Ok("foo-bar.slice"));
    one("foo-bar--baz.slice", Err(Errno::EINVAL));
    one("-foo-bar.slice", Err(Errno::EINVAL));
    one("foo-bar-.slice", Err(Errno::EINVAL));
    one("foo-bar.service", Err(Errno::EINVAL));
    one(".slice", Err(Errno::EINVAL));
    one("foo@bar.slice", Err(Errno::EINVAL));
    one("foo-bar@baz.slice", Err(Errno::EINVAL));
    one("foo-bar--@baz.slice", Err(Errno::EINVAL));
    one("-foo-bar@bar.slice", Err(Errno::EINVAL));
    one("foo-bar@-.slice", Err(Errno::EINVAL));
    one("foo@bar.service", Err(Errno::EINVAL));
    one("@.slice", Err(Errno::EINVAL));
}

#[test]
fn to_instance() {
    let one = |name: &str, flags, instance: Option<&str>| {
        assert_eq!(
            unit_name_to_instance(name),
            Ok((flags, instance.map(str::to_owned)))
        );
    };
    one("foo@bar.service", INSTANCE, Some("bar"));
    one("foo@.service", TEMPLATE, Some(""));
    one("fo0-stUff_b@b.service", INSTANCE, Some("b"));
    one("foo.service", PLAIN, None);
    assert!(unit_name_to_instance("fooj@unk").is_err());
    assert!(unit_name_to_instance("foo@").is_err());
}

#[test]
fn escape() {
    assert_eq!(
        unit_name_escape("ab+-c.a/bc@foo.service"),
        "ab\\x2b\\x2dc.a-bc\\x40foo.service"
    );
}

#[test]
fn template() {
    assert_eq!(
        unit_name_template("foo@bar.service").as_deref(),
        Ok("foo@.service")
    );
    assert_eq!(unit_name_template("foo.mount"), Err(Errno::EINVAL));
}

#[test]
fn path_unescape() {
    let one =
        |name: &str, expected| assert_eq!(unit_name_path_unescape(name), owned(expected), "{name}");
    one("foo", Ok("/foo"));
    one("foo-bar", Ok("/foo/bar"));
    one("foo-.bar", Ok("/foo/.bar"));
    one("foo-bar-baz", Ok("/foo/bar/baz"));
    one("-", Ok("/"));
    one("--", Err(Errno::EINVAL));
    one("-foo-bar", Err(Errno::EINVAL));
    one("foo--bar", Err(Errno::EINVAL));
    one("foo-bar-", Err(Errno::EINVAL));
    one(".-bar", Err(Errno::EINVAL));
    one("foo-..", Err(Errno::EINVAL));
    one("", Err(Errno::EINVAL));
}

#[test]
fn to_prefix() {
    let one =
        |name: &str, expected| assert_eq!(unit_name_to_prefix(name), owned(expected), "{name}");
    one("foobar.service", Ok("foobar"));
    one("", Err(Errno::EINVAL));
    one("foobar", Err(Errno::EINVAL));
    one(".service", Err(Errno::EINVAL));
    one("quux.quux", Err(Errno::EINVAL));
    one("quux.mount", Ok("quux"));
    one("quux-quux.mount", Ok("quux-quux"));
    one("quux@bar.mount", Ok("quux"));
    one("quux-@.mount", Ok("quux-"));
    one("@.mount", Err(Errno::EINVAL));
}
