use super::*;
use crate::tmpfile_util::mkdtemp_malloc;

#[path = "in_child.rs"]
mod in_child;
use in_child::in_child;

struct Tree(String);

impl Tree {
    fn new(files: &[(&str, &str)]) -> Self {
        let t = Self(mkdtemp_malloc(None).unwrap());
        for (path, contents) in files {
            let path = format!("{}/{path}", t.0);
            std::fs::create_dir_all(std::path::Path::new(&path).parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        t
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn strv(l: &[&str]) -> Vec<String> {
    l.iter().map(|s| (*s).to_owned()).collect()
}

fn extension(image_class: ImageClass, name: &str) -> Option<Extension<'_>> {
    Some(Extension {
        image_class,
        name,
        relax_extension_release_check: false,
    })
}

#[test]
fn image_names() {
    for (path, name) in [
        ("/foo/bar.raw", "bar"),
        ("bar_1.2+3-1.sysext.raw", "bar"),
        ("bar.confext.raw", "bar"),
        ("/foo/bar.raw/", "bar.raw"),
        ("bar_7", "bar"),
    ] {
        assert_eq!(path_extract_image_name(path).as_deref(), Ok(name), "{path}");
    }
    assert_eq!(path_extract_image_name("_7"), Err(Errno::EINVAL));
    assert!(
        !image_name_is_valid(".#foo") && !image_name_is_valid("a\nb") && image_name_is_valid("a b")
    );
}

#[test]
fn os_tree() {
    let t = Tree::new(&[("usr/lib/os-release", "ID=foo\n"), ("etc/hostname", "")]);
    assert_eq!(path_is_os_tree(&t.0), Ok(true));
    assert_eq!(path_is_os_tree("/etc"), Ok(false));
    assert_eq!(path_is_os_tree("/idontexist"), Err(Errno::ENOENT));
    let fd = std::fs::File::open(&t.0).unwrap();
    assert_eq!(fd_is_os_tree(fd.as_fd()), Ok(true));
    assert_eq!(
        open_os_release(Some(&t.0)).unwrap().0,
        format!("{}/usr/lib/os-release", t.0)
    );
}

#[test]
fn os_release() {
    let t = Tree::new(&[
        ("a", "ID=the-id  \nNAME=the-name"),
        (
            "b",
            "ID=\"ignored\"  \nID=\"the-id\"  \nNAME='the-name'\nVERSION_ID=1\nVARIANT_ID='x y'",
        ),
    ]);
    in_child(std::panic::AssertUnwindSafe(|| {
        for (file, fields) in [("a", &["ID", "the-id", "NAME", "the-name"][..]), ("b", &[])] {
            // SAFETY: this process has no other thread.
            unsafe { std::env::set_var("SYSTEMD_OS_RELEASE", format!("{}/{file}", t.0)) };
            let values = parse_os_release(None, ["ID", "NAME", "FOOBAR"]).unwrap();
            assert_eq!(
                values.each_ref().map(Option::as_deref),
                [Some("the-id"), Some("the-name"), None]
            );
            if !fields.is_empty() {
                assert_eq!(load_os_release_pairs(None), Ok(strv(fields)));
            }
        }
        let prefixed = ["OS_id=the-id", "OS_version_id=1", "OS_variant_id=x y"];
        assert_eq!(
            load_os_release_pairs_with_prefix(None, "OS_"),
            Ok(strv(&prefixed))
        );
        unsafe { std::env::set_var("SYSTEMD_OS_RELEASE", "/dev/null") };
        assert_eq!(parse_os_release(None, ["ID"]), Ok([None]));
    }));
}

#[test]
fn extension_release() {
    let t = Tree::new(&[
        (
            "usr/lib/extension-release.d/extension-release.test",
            "ID=the-id  \n VERSION_ID=the-version-id",
        ),
        (
            "etc/extension-release.d/extension-release.tester",
            "ID=\"ignored\" \n ID=\"the-id\" \n VERSION_ID='the-version-id'",
        ),
    ]);
    let keys = ["ID", "VERSION_ID", "FOOBAR"];
    for extension in [
        extension(ImageClass::Sysext, "test"),
        extension(ImageClass::Confext, "tester"),
    ] {
        let values = parse_extension_release(Some(&t.0), extension, keys).unwrap();
        assert_eq!(
            values.each_ref().map(Option::as_deref),
            [Some("the-id"), Some("the-version-id"), None]
        );
        assert_eq!(path_is_extension_tree(&t.0, extension), Ok(true));
    }

    // The file insists on its name, unless told otherwise, or if the image is another version of it.
    let other = Extension {
        image_class: ImageClass::Sysext,
        name: "other",
        relax_extension_release_check: true,
    };
    let open = |e: Extension<'_>| open_extension_release(Some(&t.0), Some(e)).map(|(p, _)| p);
    let path = format!("{}/usr/lib/extension-release.d/extension-release.test", t.0);
    assert_eq!(open(other).as_ref(), Ok(&path));
    assert_eq!(
        open(Extension {
            relax_extension_release_check: false,
            ..other
        }),
        Err(Errno::ENOENT)
    );
    let version = Extension {
        name: "test_1.2",
        relax_extension_release_check: false,
        ..other
    };
    assert_eq!(open(version).as_ref(), Ok(&path));
    std::fs::write(format!("{path}2"), "").unwrap();
    assert_eq!(open(other), Err(Errno::ENOTUNIQ));
    assert_eq!(
        open(Extension {
            image_class: ImageClass::Portable,
            ..other
        }),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        open(Extension {
            name: "a/b",
            ..other
        }),
        Err(Errno::EINVAL)
    );
}

#[test]
fn support_ended() {
    assert!(
        os_release_support_ended(Some("1999-01-01"), false)
            .unwrap()
            .0
    );
    assert!(
        !os_release_support_ended(Some("9999-12-30"), false)
            .unwrap()
            .0
    );
    assert_eq!(
        os_release_support_ended(Some("1-1-1"), true),
        Err(Errno::ERANGE)
    );
    assert_eq!(
        os_release_support_ended(Some("2020-01-01x"), true),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        os_release_support_ended(Some(""), true),
        Ok((false, USEC_INFINITY))
    );
    assert_eq!(
        os_release_support_ended(Some("1970-01-02"), true),
        Ok((true, 86_400_000_000))
    );
}

#[test]
fn names() {
    assert_eq!(os_release_pretty_name(Some("Foo 1"), Some("Foo")), "Foo 1");
    assert_eq!(os_release_pretty_name(Some(""), Some("Foo")), "Foo");
    assert_eq!(os_release_pretty_name(None, None), "Linux");
    assert_eq!(
        unescape_fancy_name("a\\x20\\033[1mb").as_deref(),
        Some("a \x1b[1mb")
    );
    assert_eq!(unescape_fancy_name("\\xff"), None);
    assert_eq!(unescape_fancy_name(""), None);
}

/// Rust takes these characters for valid UTF-8, upstream does not.
#[test]
fn noncharacters_are_refused() {
    assert!(image_name_is_valid("a\u{fffd}b"));
    assert!(!image_name_is_valid("a\u{fffe}b"));
    assert_eq!(unescape_fancy_name("a\\ufffeb"), None);
}
