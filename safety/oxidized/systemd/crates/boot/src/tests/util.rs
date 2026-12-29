use super::*;

fn u(s: &str) -> CString16 {
    xstr8_to_16(s.as_bytes())
}

#[test]
fn paths() {
    for (path, expected) in [
        ("", ""),
        ("/", "\\"),
        ("//a///b\\\\/c/", "\\a\\b\\c\\"),
        ("a b", "a b"),
    ] {
        assert_eq!(xstr8_to_path(path.as_bytes()), u(expected), "{path}");
    }
}

#[test]
fn cmdline() {
    for (cmdline, expected) in [
        ("", ""),
        (" \t\n", ""),
        ("a", "a"),
        ("  a\tb \x7f\x01 c\n\n", "a b    c"),
    ] {
        assert_eq!(mangle_stub_cmdline(&u(cmdline)), u(expected), "{cmdline:?}");
    }
}

#[test]
fn boot_count() {
    for (path, expected) in [
        ("\\a.efi", "\\a.efi"),
        ("\\a+3.efi", "\\a.efi"),
        ("\\a+3-1.efi", "\\a.efi"),
        ("\\a+3", "\\a"),
        // Not a counter. Only the first plus is looked at.
        ("\\a+.efi", "\\a+.efi"),
        ("\\a+3-.efi", "\\a+3-.efi"),
        ("\\a+3x.efi", "\\a+3x.efi"),
        ("\\a+x+3.efi", "\\a+x+3.efi"),
        (
            "\\a+99999999999999999999.efi",
            "\\a+99999999999999999999.efi",
        ),
    ] {
        assert_eq!(remove_boot_count(&u(path)), u(expected), "{path}");
    }
}

#[test]
fn url() {
    for (url, expected) in [
        ("http://host/foo/bar.img", Some("http://host/foo//x")),
        ("http://host/bar.img?a=/b#c", Some("http://host//x")),
        ("http://host/foo/bar///", Some("http://host/foo//x")),
        ("http:/host/bar", Some("http:/host//x")),
        ("http://host/", None),
        ("http://host", None),
        ("http://", None),
        ("http", None),
        ("://host/a", None),
        ("", None),
    ] {
        assert_eq!(
            url_replace_last_component(&u(url), u!("x")),
            expected.map(u),
            "{url}"
        );
    }
}

#[test]
fn sort() {
    let mut v = [(3, 'a'), (1, 'a'), (3, 'b'), (2, 'a'), (1, 'b')];
    sort_pointer_array(&mut v, |a, b| a.0.cmp(&b.0));
    assert_eq!(v, [(1, 'a'), (1, 'b'), (2, 'a'), (3, 'a'), (3, 'b')]);
    // An order that is none
    let mut v = [1, 2, 3, 4, 5];
    sort_pointer_array(&mut v, |_, _| Ordering::Greater);
    assert_eq!(v, [5, 4, 3, 2, 1]);
}
