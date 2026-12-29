use super::*;
use crate::strv::strv_new;
use Ordering::{Equal, Greater, Less};
use std::os::unix::fs::PermissionsExt;

#[path = "alone.rs"]
mod alone;
use alone::alone;

#[test]
fn absolute_paths_start_with_a_slash() {
    for (p, expected) in [
        ("", false),
        ("/", true),
        ("//", true),
        ("./", false),
        ("foo/bar", false),
    ] {
        assert_eq!(path_is_absolute(p), expected);
    }
}

#[test]
fn path_in_set_vectors() {
    assert!(path_in_set("/bin", &["/", "/bin", "/foo"]));
    assert!(path_in_set("/bin", &["/bin"]));
    assert!(path_in_set("/bin", &["/foo/bar", "/bin"]));
    assert!(path_in_set("/", &["/", "/", "/foo/bar"]));
    assert!(!path_in_set("/", &["/abc", "/def"]));
}

#[test]
fn a_missing_path_equals_only_another_one() {
    assert!(path_equal_opt(None, None));
    assert!(path_equal_opt(Some("/a"), Some("/a")));
    assert!(!path_equal_opt(Some("/a"), Some("/b")));
    assert!(!path_equal_opt(Some("/a"), None));
    assert!(!path_equal_opt(None, Some("/a")));
}

#[test]
fn normalized_paths_have_nothing_redundant() {
    for p in ["/", "/usr/bin", "usr/bin"] {
        assert!(path_is_normalized(p), "{p}");
    }
    for p in [
        "",
        ".",
        "./usr/bin",
        "/usr//bin",
        "/usr/./bin",
        "/usr/bin/.",
        "../usr/bin",
        "/usr/../bin",
    ] {
        assert!(!path_is_normalized(p), "{p}");
    }
}

#[test]
fn everything_with_a_slash_is_a_path() {
    for p in [
        "/dir",
        "a/b",
        "a/b.ext",
        "/dev",
        "/./dev",
        "/./dev/.",
        "/./dev.",
        "//dev",
        "///dev",
        "/dev/",
        "///dev/",
        "/./dev/",
        "/../dev/",
        "/dev/sda",
        "/dev/sda5",
        "/dev/sda5b3",
        "/dev/sda5b3/idontexit",
        "/../dev/sda",
        "/../../dev/sda5",
        "/../../../dev/sda5b3",
        "/.././.././dev/sda5b3/idontexit",
        "/sys",
        "/sys/",
        "/./sys",
        "/./sys/.",
        "/./sys.",
        "/sys/what",
        "/sys/something/..",
        "/sys/something/../",
        "/sys////",
        "/sys////.",
        "/sys/..",
        "/sys/../",
        "/usr/../dev/sda",
    ] {
        assert!(is_path(p), "{p}");
    }
    for p in ["foo", "dos.ext", ".", "", ".."] {
        assert!(!is_path(p), "{p}");
    }
}

#[test]
fn device_paths_are_below_dev_and_sys() {
    for p in [
        "/./dev/foo",
        "/./dev/./foo",
        "/dev/sda",
        "/dev/sda5",
        "/dev/sda5b3",
        "/dev/sda5b3/idontexit",
        "/./sys/foo",
        "/./sys/./foo",
        "/sys/what",
        "/sys/something/..",
        "/sys/something/../",
        "/sys/..",
        "/sys/../",
    ] {
        assert!(is_device_path(p), "{p}");
    }
    for p in [
        "foo",
        "dos.ext",
        "/dir",
        "a/b",
        "a/b.ext",
        ".",
        "",
        "..",
        "/dev",
        "/./dev",
        "/./dev/.",
        "/./dev.",
        "/./dev./foo",
        "//dev",
        "///dev",
        "/dev/",
        "///dev/",
        "/./dev/",
        "/../dev/",
        "/../dev/sda",
        "/../../dev/sda5",
        "/../../../dev/sda5b3",
        "/.././.././dev/sda5b3/idontexit",
        "/sys",
        "/sys/",
        "/./sys",
        "/./sys/.",
        "/./sys.",
        "/./sys./foo",
        "/sys////",
        "/sys////.",
        "/usr/../dev/sda",
    ] {
        assert!(!is_device_path(p), "{p}");
    }
}

#[test]
fn path_simplify_vectors() {
    let one = |path: &str, expected: &str| assert_eq!(path_simplify(path), expected, "{path}");
    let keep =
        |path: &str, expected: &str| assert_eq!(path_simplify_full(path, true), expected, "{path}");
    one("", "");
    one("aaa/bbb////ccc", "aaa/bbb/ccc");
    one("//aaa/.////ccc", "/aaa/ccc");
    one("///", "/");
    keep("///", "/");
    one("///.//", "/");
    one("///.//.///", "/");
    one("////.././///../.", "/");
    one(".", ".");
    one("./", ".");
    keep("./", "./");
    one(".///.//./.", ".");
    one(".///.//././/", ".");
    one(
        "//./aaa///.//./.bbb/..///c.//d.dd///..eeee/.",
        "/aaa/.bbb/../c./d.dd/..eeee",
    );
    one(
        "//./aaa///.//./.bbb/..///c.//d.dd///..eeee/..",
        "/aaa/.bbb/../c./d.dd/..eeee/..",
    );
    one(
        ".//./aaa///.//./.bbb/..///c.//d.dd///..eeee/..",
        "aaa/.bbb/../c./d.dd/..eeee/..",
    );
    one(
        "..//./aaa///.//./.bbb/..///c.//d.dd///..eeee/..",
        "../aaa/.bbb/../c./d.dd/..eeee/..",
    );
    keep("abc///", "abc/");
    keep("/../abc", "/abc");
    keep("/../abc///", "/abc/");
    one("/../abc///", "/abc");
    keep("/../abc///..", "/abc/..");
    keep("/../abc///../", "/abc/../");
    one("/../abc///../", "/abc/..");
    keep("/../../abc", "/abc");
    keep("/../../abc///", "/abc/");
    one("/../../abc///", "/abc");
    keep("/../../abc///../..", "/abc/../..");
    keep("/../../abc///../../", "/abc/../../");
    one("/../../abc///../../", "/abc/../..");
    keep("/.././../abc", "/abc");
    keep("/.././../abc///", "/abc/");
    one("/.././../abc///", "/abc");
    keep("/.././../abc///../..", "/abc/../..");
    keep("/.././../abc///../../", "/abc/../../");
    one("/.././../abc///../../", "/abc/../..");
    keep("/./.././../abc", "/abc");
    keep("/./.././../abc///", "/abc/");
    one("/./.././../abc///", "/abc");
    keep("/./.././../abc///../..", "/abc/../..");
    keep("/./.././../abc///../../", "/abc/../../");
    one("/./.././../abc///../../", "/abc/../..");
    keep("/.../abc", "/.../abc");
    keep("/.../abc///", "/.../abc/");
    one("/.../abc///", "/.../abc");
    keep("/.../abc///...", "/.../abc/...");
    keep("/.../abc///.../", "/.../abc/.../");
    one("/.../abc///.../", "/.../abc/...");
}

#[test]
fn path_simplify_stops_at_a_name_that_is_too_long() {
    let long = "a".repeat(2 * NAME_MAX);
    let one = |path: &str, expected: &str| assert_eq!(path_simplify(path), expected, "{path}");
    one(&long, &long);
    one(&format!("/{long}"), &format!("/{long}"));
    one(
        &format!("a////.//././//./b///././/./c/////././//./{long}//.//////d/e/.//f/"),
        &format!("a/b/c/{long}//.//////d/e/.//f/"),
    );
    // Not even the parent directory of the root before it is dropped.
    one(&format!("/..//{long}"), &format!("/../{long}"));
}

#[test]
fn path_compare_vectors() {
    let one = |a: &str, b: &str, expected: Ordering| {
        for (a, b, expected) in [
            (a, a, Equal),
            (b, b, Equal),
            (a, b, expected),
            (b, a, expected.reverse()),
        ] {
            assert_eq!(path_compare(a, b), expected, "{a} {b}");
            assert_eq!(path_equal(a, b), expected.is_eq(), "{a} {b}");
        }
    };
    one("/goo", "/goo", Equal);
    one("//goo", "/goo", Equal);
    one("//goo/////", "/goo", Equal);
    one("goo/////", "goo", Equal);
    one("/goo/boo", "/goo//boo", Equal);
    one("//goo/boo", "/goo/boo//", Equal);
    one("//goo/././//./boo//././//", "/goo/boo//.", Equal);
    one("/.", "//.///", Equal);
    one("/x", "x/", Greater);
    one("x/", "/", Less);
    one("/x/./y", "x/y", Greater);
    one("/x/./y", "/x/y", Equal);
    one("/x/./././y", "/x/y/././.", Equal);
    one("./x/./././y", "./x/y/././.", Equal);
    one(".", "./.", Equal);
    one(".", "././.", Equal);
    one("./..", ".", Greater);
    one("x/.y", "x/y", Less);
    one("foo", "/foo", Less);
    one("/foo", "/foo/bar", Less);
    one("/foo/aaa", "/foo/b", Less);
    one("/foo/aaa", "/foo/b/a", Less);
    one("/foo/a", "/foo/aaa", Less);
    one("/foo/a/b", "/foo/aaa", Less);
}

#[test]
fn path_compare_filename_vectors() {
    let one = |a: &str, b: &str, expected: Ordering| {
        for (a, b, expected) in [
            (a, a, Equal),
            (b, b, Equal),
            (a, b, expected),
            (b, a, expected.reverse()),
        ] {
            assert_eq!(path_compare_filename(a, b), expected, "{a} {b}");
            assert_eq!(path_equal_filename(a, b), expected.is_eq(), "{a} {b}");
        }
    };
    one("/goo", "/goo", Equal);
    one("//goo", "/goo", Equal);
    one("//goo/////", "/goo", Equal);
    one("goo/////", "goo", Equal);
    one("/goo/boo", "/goo//boo", Equal);
    one("//goo/boo", "/goo/boo//", Equal);
    one("//goo/././//./boo//././//", "/goo/boo//.", Equal);
    one("/.", "//.///", Less);
    one("/x", "x/", Equal);
    one("x/", "/", Greater);
    one("/x/./y", "x/y", Equal);
    one("/x/./y", "/x/y", Equal);
    one("/x/./././y", "/x/y/././.", Equal);
    one("./x/./././y", "./x/y/././.", Equal);
    one(".", "./.", Less);
    one(".", "././.", Less);
    one("./..", ".", Greater);
    one("x/.y", "x/y", Less);
    one("foo", "/foo", Equal);
    one("/foo", "/foo/bar", Greater);
    one("/foo/aaa", "/foo/b", Less);
    one("/foo/aaa", "/foo/b/a", Greater);
    one("/foo/a", "/foo/aaa", Less);
    one("/foo/a/b", "/foo/aaa", Greater);
    one("/a/c", "/b/c", Equal);
    one("/a", "/a", Equal);
    one("/a/b", "/a/c", Less);
    one("/b", "/c", Less);
}

#[test]
fn the_root_directory_has_many_names() {
    for p in ["/", "//", "/./"] {
        assert!(path_equal("/", p));
    }
    // Only the file system knows about the first one.
    assert!(!path_equal("/", "/../"));
    assert!(!path_equal("/", "/.../"));
    for flags in [0, libc::AT_SYMLINK_NOFOLLOW] {
        for p in ["/", "//", "/./", "/../"] {
            assert!(path_equal_or_inode_same("/", p, flags));
        }
        assert!(!path_equal_or_inode_same("/", "/.../", flags));
    }
}

fn find(name: &str, dirs: Option<&[String]>, use_path_envvar: bool) -> Result<String> {
    find_executable_full(name, None, dirs, use_path_envvar).map(|(path, _)| path)
}

#[test]
fn executables_are_found_in_the_given_directories() {
    let t = crate::tmpfile_util::mkdtemp_malloc(Some("/tmp/test-path-util-XXXXXX")).unwrap();
    let _cleanup = crate::rm_rf::RemoveOnDrop(Some(t.clone()));
    let dirs = strv_new(["/doesnotexist", "relative", &t, "/bin"]);
    let file = format!("{t}/test-executable");
    std::fs::write(&file, "").unwrap();

    let chmod = |mode| std::fs::set_permissions(&file, PermissionsExt::from_mode(mode)).unwrap();
    chmod(0o755);
    assert_eq!(
        find("test-executable", Some(&dirs), false),
        Ok(file.clone())
    );
    chmod(0o644);
    if !nix::unistd::getuid().is_root() {
        assert_eq!(find(&file, None, false), Err(Errno::EACCES));
    }
    assert_eq!(
        find("test-executable", Some(&dirs), false),
        Err(Errno::ENOENT)
    );
    std::fs::remove_file(&file).unwrap();
    assert_eq!(
        find("test-executable", Some(&dirs), false),
        Err(Errno::ENOENT)
    );
    assert_eq!(find("test-path-util", Some(&[]), false), Err(Errno::ENOENT));
}

#[test]
fn executables_are_found_in_the_path_variable() {
    if !alone(module_path!(), "executables_are_found_in_the_path_variable") {
        return;
    }
    let sh = find_executable("sh").unwrap();
    assert!(path_is_absolute(&sh) && sh.ends_with("/sh"));
    assert_eq!(find_executable(&sh), Ok(sh.clone()));
    assert_eq!(find_executable("xxxx-xxxx"), Err(Errno::ENOENT));
    assert_eq!(find_executable("/some/dir/xxxx-xxxx"), Err(Errno::ENOENT));
    assert_eq!(find_executable("/proc/filesystems"), Err(Errno::EACCES));

    let sh = path_simplify(&sh);
    let dir = path_extract_directory(&sh).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    // The kernel does not know which symbolic links led here.
    let resolved = std::env::current_dir().unwrap();
    assert_eq!(
        find_executable("./sh").as_deref(),
        Ok(resolved.join("sh").to_str().unwrap())
    );

    // SAFETY: nobody else runs in this process.
    unsafe { std::env::set_var("PATH", format!("relative::/doesnotexist:{dir}")) };
    assert_eq!(find("sh", None, true), Ok(sh));
    unsafe { std::env::set_var("PATH", "/doesnotexist") };
    assert_eq!(find("sh", None, true), Err(Errno::ENOENT));
    unsafe { std::env::remove_var("PATH") };
    let default = find("sh", None, false);
    assert_eq!(find("sh", None, true), default);
    // Not every distribution has a shell there.
    assert!(
        default.is_ok_and(|p| p == "/usr/bin/sh") || !std::path::Path::new("/usr/bin/sh").exists()
    );

    assert!(fsck_exists_for_fstype("minix").is_ok());
    assert_eq!(fsck_exists_for_fstype("AbCdE"), Ok(false));
    assert_eq!(fsck_exists_for_fstype("/../bin/"), Ok(false));
    assert_eq!(fsck_exists_for_fstype("auto"), Err(Errno::EINVAL));
}

#[test]
fn prefixes_go_from_long_to_short() {
    let prefixes = ["/a/b/c/d", "/a/b/c", "/a/b", "/a", ""];
    for path in ["/a/b/c/d", "////a////b////c///d///////"] {
        assert_eq!(path_prefixes_more(path), prefixes);
        assert_eq!(path_prefixes(path), prefixes[1..]);
    }
    for path in ["////", ""] {
        assert_eq!(path_prefixes_more(path), [""]);
        assert!(path_prefixes(path).is_empty());
    }
    assert_eq!(path_prefixes("a/b/c"), ["a/b", "a"]);
}

#[test]
fn path_join_adds_missing_slashes_only() {
    let one = |items: &[&str], expected: &str| assert_eq!(path_join(items), expected, "{items:?}");
    one(&["/root", "/a/b", "/c"], "/root/a/b/c");
    one(&["/root", "a/b", "c"], "/root/a/b/c");
    one(&["/root", "/a/b", "c"], "/root/a/b/c");
    one(&["/root", "/", "c"], "/root/c");
    one(&["/root", "/"], "/root/");
    one(&["", "/a/b", "/c"], "/a/b/c");
    one(&["", "a/b", "c"], "a/b/c");
    one(&["", "/a/b", "c"], "/a/b/c");
    one(&["", "/", "c"], "/c");
    one(&["", "/"], "/");
    one(&["/a/b", "/c"], "/a/b/c");
    one(&["a/b", "c"], "a/b/c");
    one(&["/a/b", "c"], "/a/b/c");
    one(&["/", "c"], "/c");
    one(&["/"], "/");
    one(&[""], "");
    one(&["foo", "bar"], "foo/bar");
    one(&["", "foo", "bar"], "foo/bar");
    one(&["", "foo", "", "bar", ""], "foo/bar");
    one(
        &["", "", "", "", "foo", "", "", "", "bar", "", "", ""],
        "foo/bar",
    );
    one(
        &["", "/", "", "/foo/", "", "/", "", "/bar/", "", "/", ""],
        "//foo///bar//",
    );
    one(&["/", "foo", "/", "bar", "/"], "/foo/bar/");
    one(&["foo", "bar", "baz"], "foo/bar/baz");
    one(&["foo/", "bar", "/baz"], "foo/bar/baz");
    one(&["foo/", "/bar/", "/baz"], "foo//bar//baz");
    one(&["//foo/", "///bar/", "///baz//"], "//foo////bar////baz//");
    for (root, p, expected) in [
        ("/", "/foo", "/foo"),
        ("", "/foo", "/foo"),
        ("///", "/foo", "/foo"),
        ("/", "////foo", "/foo"),
        ("/", "foo", "/foo"),
        ("", "foo", "foo"),
        ("/foo", "/bar", "/foo/bar"),
        ("/foo", "bar", "/foo/bar"),
        ("foo", "bar", "foo/bar"),
        ("/foo/", "/bar", "/foo/bar"),
        ("/foo/", "//bar", "/foo/bar"),
        ("/foo///", "//bar", "/foo/bar"),
    ] {
        assert!(path_equal(&path_join(&[root, p]), expected), "{root} {p}");
    }
}

#[test]
fn path_extend_keeps_redundant_slashes() {
    let mut p = String::new();
    path_extend(&mut p, &["foo", "bar", "baz"]);
    assert_eq!(p, "foo/bar/baz");
    path_extend(&mut p, &["foo", "bar", "baz"]);
    assert_eq!(p, "foo/bar/baz/foo/bar/baz");

    p = "foo".into();
    for (add, expected) in [
        ("/foo", "foo/foo"),
        ("/waaaah/wahhh//", "foo/foo/waaaah/wahhh//"),
        ("/aaa/bbb/", "foo/foo/waaaah/wahhh///aaa/bbb/"),
    ] {
        path_extend(&mut p, &[add]);
        assert_eq!(p, expected);
    }
    p = "/".into();
    path_extend(&mut p, &["foo"]);
    assert_eq!(p, "/foo");
}

#[test]
fn path_make_relative_vectors() {
    let one = |from: &str, to: &str, expected: Option<&str>| {
        assert_eq!(
            path_make_relative(from, to).ok().as_deref(),
            expected,
            "{from} {to}"
        );
    };
    one("some/relative/path", "/some/path", None);
    one("/some/path", "some/relative/path", None);
    one("/some/dotdot/../path", "/some/path", None);
    one("/", "/", Some("."));
    one("/", "/some/path", Some("some/path"));
    one("/some/path", "/some/path", Some("."));
    one("/some/path", "/some/path/in/subdir", Some("in/subdir"));
    one("/some/path", "/", Some("../.."));
    one("/some/path", "/some/other/path", Some("../other/path"));
    one(
        "/some/path/./dot",
        "/some/further/path",
        Some("../../further/path"),
    );
    one(
        "//extra.//.//./.slashes//./won't////fo.ol///anybody//",
        "/././/extra././/.slashes////ar.e/.just/././.fine///",
        Some("../../../ar.e/.just/.fine"),
    );
}

#[test]
fn path_make_relative_parent_vectors() {
    let one = |from: &str, to: &str, expected: Option<&str>| {
        assert_eq!(
            path_make_relative_parent(from, to).ok().as_deref(),
            expected,
            "{from} {to}"
        );
    };
    one("some/relative/path/hoge", "/some/path", None);
    one("/some/path/hoge", "some/relative/path", None);
    one("/some/dotdot/../path/hoge", "/some/path", None);
    one("/", "/aaa", None);
    one("/hoge", "/", Some("."));
    one("/hoge", "/some/path", Some("some/path"));
    one("/some/path/hoge", "/some/path", Some("."));
    one("/some/path/hoge", "/some/path/in/subdir", Some("in/subdir"));
    one("/some/path/hoge", "/", Some("../.."));
    one("/some/path/hoge", "/some/other/path", Some("../other/path"));
    one(
        "/some/path/./dot/hoge",
        "/some/further/path",
        Some("../../further/path"),
    );
    one(
        "//extra.//.//./.slashes//./won't////fo.ol///anybody//hoge",
        "/././/extra././/.slashes////ar.e/.just/././.fine///",
        Some("../../../ar.e/.just/.fine"),
    );
}

#[test]
fn search_paths_are_resolved_below_the_root() {
    let t = crate::tmpfile_util::mkdtemp_malloc(Some("/tmp/test-path-util-XXXXXX")).unwrap();
    let _cleanup = crate::rm_rf::RemoveOnDrop(Some(t.clone()));
    for dir in ["dir1", "dir2"] {
        std::fs::create_dir(format!("{t}/{dir}")).unwrap();
    }
    std::os::unix::fs::symlink("dir2", format!("{t}/dir3")).unwrap();
    std::os::unix::fs::symlink("loop", format!("{t}/loop")).unwrap();

    let mut l = strv_new(["/dir1", "/dir2", "/dir3", "/missing", "/loop", "relative"]);
    path_strv_resolve(&mut l, Some(&t));
    assert_eq!(l, ["/dir1", "/dir2", "/dir2", "/missing"]);
    path_strv_resolve_uniq(&mut l, Some(&t));
    assert_eq!(l, ["/dir1", "/dir2", "/missing"]);
}

#[test]
fn path_startswith_returns_the_rest() {
    let one = |path: &str, prefix: &str, expected: Option<&str>| {
        assert_eq!(path_startswith(path, prefix), expected, "{path} {prefix}");
    };
    one("/foo/bar/barfoo/", "/foo", Some("bar/barfoo/"));
    one("/foo/bar/barfoo/", "/foo/", Some("bar/barfoo/"));
    one("/foo/bar/barfoo/", "/", Some("foo/bar/barfoo/"));
    one("/foo/bar/barfoo/", "////", Some("foo/bar/barfoo/"));
    one("/foo/bar/barfoo/", "/foo//bar/////barfoo///", Some(""));
    one("/foo/bar/barfoo/", "/foo/bar/barfoo////", Some(""));
    one("/foo/bar/barfoo/", "/foo/bar///barfoo/", Some(""));
    one("/foo/bar/barfoo/", "/foo////bar/barfoo/", Some(""));
    one("/foo/bar/barfoo/", "////foo/bar/barfoo/", Some(""));
    one("/foo/bar/barfoo/", "/foo/bar/barfoo", Some(""));
    one("/foo/./bar///barfoo/./.", "/foo", Some("bar///barfoo/./."));
    one("/foo/./bar///barfoo/./.", "/foo/", Some("bar///barfoo/./."));
    one(
        "/foo/./bar///barfoo/./.",
        "/",
        Some("foo/./bar///barfoo/./."),
    );
    one(
        "/foo/./bar///barfoo/./.",
        "////",
        Some("foo/./bar///barfoo/./."),
    );
    one(
        "/foo/./bar///barfoo/./.",
        "/foo//bar/////barfoo///",
        Some(""),
    );
    one("/foo/./bar///barfoo/./.", "/foo/bar/barfoo////", Some(""));
    one("/foo/./bar///barfoo/./.", "/foo/bar///barfoo/", Some(""));
    one("/foo/./bar///barfoo/./.", "/foo////bar/barfoo/", Some(""));
    one("/foo/./bar///barfoo/./.", "////foo/bar/barfoo/", Some(""));
    one("/foo/./bar///barfoo/./.", "/foo/bar/barfoo", Some(""));
    one("/foo/bar/barfoo/", "/foo/bar/barfooa/", None);
    one("/foo/bar/barfoo/", "/foo/bar/barfooa", None);
    one("/foo/bar/barfoo/", "", None);
    one("/foo/bar/barfoo/", "/bar/foo", None);
    one("/foo/bar/barfoo/", "/f/b/b/", None);
    one("/foo/bar/barfoo/", "/foo/bar/barfo", None);
    one("/foo/bar/barfoo/", "/foo/bar/bar", None);
    one("/foo/bar/barfoo/", "/fo", None);
    one("/usr/binary", "/usr/bin", None);
    one("/foo/barista", "/foo/bar", None);
    one("foo/barista", "foo/bar", None);

    let slash = |path, prefix| {
        path_startswith_full(path, prefix, PathStartsWithFlags::RETURN_LEADING_SLASH)
    };
    assert_eq!(slash("/foo/bar", "/"), Some("/foo/bar"));
    assert_eq!(slash("/foo/bar", "/foo"), Some("/bar"));
    assert_eq!(slash("/foo/bar", "/foo/bar"), None);
    assert_eq!(slash("/foo/bar/", "/foo/bar"), Some("/"));
}

#[test]
fn path_startswith_set_uses_the_first_match() {
    let one = |path: &str, prefixes: &[&str], expected: Option<&str>| {
        assert_eq!(
            path_startswith_set(path, prefixes),
            expected,
            "{path} {prefixes:?}"
        );
    };
    one("/foo/bar", &["/foo/quux", "/foo/bar", "/zzz"], Some(""));
    one("/foo/bar", &["/foo/quux", "/foo/", "/zzz"], Some("bar"));
    one("/foo/bar", &["/foo/quux", "/foo", "/zzz"], Some("bar"));
    one("/foo/bar", &["/foo/quux", "/", "/zzz"], Some("foo/bar"));
    one("/foo/bar", &["/foo/quux", "", "/zzz"], None);
    one("/foo/bar2", &["/foo/quux", "/foo/bar", "/zzz"], None);
    one("/foo/bar2", &["/foo/quux", "/foo/", "/zzz"], Some("bar2"));
    one("/foo/bar2", &["/foo/quux", "/foo", "/zzz"], Some("bar2"));
    one("/foo/bar2", &["/foo/quux", "/", "/zzz"], Some("foo/bar2"));
    one("/foo/bar2", &["/foo/quux", "", "/zzz"], None);
    one("/foo2/bar", &["/foo/quux", "/foo/bar", "/zzz"], None);
    one("/foo2/bar", &["/foo/quux", "/foo/", "/zzz"], None);
    one("/foo2/bar", &["/foo/quux", "/foo", "/zzz"], None);
    one("/foo2/bar", &["/foo/quux", "/", "/zzz"], Some("foo2/bar"));
    one("/foo2/bar", &["/foo/quux", "", "/zzz"], None);
}

#[test]
fn file_in_same_dir_replaces_the_filename() {
    let one = |path, filename, expected: Result<&str>| {
        assert_eq!(
            file_in_same_dir(path, filename),
            expected.map(String::from),
            "{path} {filename}"
        );
    };
    one("/", "a", Err(Errno::EADDRNOTAVAIL));
    one("/", "/a", Ok("/a"));
    one("", "a", Err(Errno::EINVAL));
    one("a/", "x", Ok("x"));
    one("bar/foo", "bar", Ok("bar/bar"));
}

/// Walks over the whole path, and expects the walk to end with an error unless `valid`.
fn first_components(path: &str, accept_dot_dot: bool, expected: &[&str], valid: bool) {
    let mut p = path;
    for name in expected {
        let c = path_find_first_component(&mut p, accept_dot_dot)
            .unwrap()
            .unwrap();
        assert_eq!(c.name, *name, "{path}");
        assert!(
            c.rest.starts_with(name) && path.ends_with(c.rest) && c.rest.ends_with(p),
            "{path}"
        );
    }
    let end = if valid { Ok(None) } else { Err(Errno::EINVAL) };
    assert_eq!(
        path_find_first_component(&mut p, accept_dot_dot),
        end,
        "{path}"
    );
    assert_eq!(p.is_empty(), valid, "{path}");
}

#[test]
fn path_find_first_component_vectors() {
    first_components("", false, &[], true);
    first_components("/", false, &[], true);
    first_components(".", false, &[], true);
    first_components("./", false, &[], true);
    first_components("./.", false, &[], true);
    first_components("..", false, &[], false);
    first_components("/..", false, &[], false);
    first_components("./..", false, &[], false);
    first_components("////./././//.", false, &[], true);
    first_components("a/b/c", false, &["a", "b", "c"], true);
    first_components(
        "././//.///aa/bbb//./ccc",
        false,
        &["aa", "bbb", "ccc"],
        true,
    );
    first_components(
        "././//.///aa/.../../bbb//./ccc/.",
        false,
        &["aa", "..."],
        false,
    );
    first_components(
        "//./aaa///.//./.bbb/..///c.//d.dd///..eeee/.",
        false,
        &["aaa", ".bbb"],
        false,
    );
    first_components("a/foo./b//././/", false, &["a", "foo.", "b"], true);
    first_components("", true, &[], true);
    first_components("/", true, &[], true);
    first_components(".", true, &[], true);
    first_components("./", true, &[], true);
    first_components("./.", true, &[], true);
    first_components("..", true, &[".."], true);
    first_components("/..", true, &[".."], true);
    first_components("./..", true, &[".."], true);
    first_components("////./././//.", true, &[], true);
    first_components("a/b/c", true, &["a", "b", "c"], true);
    first_components("././//.///aa/bbb//./ccc", true, &["aa", "bbb", "ccc"], true);
    first_components(
        "././//.///aa/.../../bbb//./ccc/.",
        true,
        &["aa", "...", "..", "bbb", "ccc"],
        true,
    );
    first_components(
        "//./aaa///.//./.bbb/..///c.//d.dd///..eeee/.",
        true,
        &["aaa", ".bbb", "..", "c.", "d.dd", "..eeee"],
        true,
    );
    first_components("a/foo./b//././/", true, &["a", "foo.", "b"], true);

    let long = "a".repeat(2 * NAME_MAX);
    for accept_dot_dot in [false, true] {
        first_components(&long, accept_dot_dot, &[], false);
        first_components(
            &format!("a/b/c/{long}//d/e/.//f/"),
            accept_dot_dot,
            &["a", "b", "c"],
            false,
        );
    }
}

fn last_components(path: &str, accept_dot_dot: bool, expected: &[&str], valid: bool) {
    let mut next = None;
    for name in expected {
        let c = path_find_last_component(path, accept_dot_dot, &mut next)
            .unwrap()
            .unwrap();
        assert_eq!(c.name, *name, "{path}");
        assert!(c.rest.starts_with(name) && path.ends_with(c.rest), "{path}");
    }
    let end = if valid { Ok(None) } else { Err(Errno::EINVAL) };
    assert_eq!(
        path_find_last_component(path, accept_dot_dot, &mut next),
        end,
        "{path}"
    );
    assert!(!valid || next == Some(0), "{path}");
}

#[test]
fn path_find_last_component_vectors() {
    last_components("", false, &[], true);
    last_components("/", false, &[], true);
    last_components(".", false, &[], true);
    last_components("./", false, &[], true);
    last_components("./.", false, &[], true);
    last_components("..", false, &[], false);
    last_components("/..", false, &[], false);
    last_components("./..", false, &[], false);
    last_components("////./././//.", false, &[], true);
    last_components("a/b/c", false, &["c", "b", "a"], true);
    last_components(
        "././//.///aa./.bbb//./ccc/././/",
        false,
        &["ccc", ".bbb", "aa."],
        true,
    );
    last_components(
        "././//.///aa/../.../bbb//./ccc/.",
        false,
        &["ccc", "bbb", "..."],
        false,
    );
    last_components(
        "//./aaa///.//./.bbb/..///c.//d.dd///..eeee/.",
        false,
        &["..eeee", "d.dd", "c."],
        false,
    );
    last_components("", true, &[], true);
    last_components("/", true, &[], true);
    last_components(".", true, &[], true);
    last_components("./", true, &[], true);
    last_components("./.", true, &[], true);
    last_components("..", true, &[".."], true);
    last_components("/..", true, &[".."], true);
    last_components("./..", true, &[".."], true);
    last_components("////./././//.", true, &[], true);
    last_components("a/b/c", true, &["c", "b", "a"], true);
    last_components(
        "././//.///aa./.bbb//./ccc/././/",
        true,
        &["ccc", ".bbb", "aa."],
        true,
    );
    last_components(
        "././//.///aa/../.../bbb//./ccc/.",
        true,
        &["ccc", "bbb", "...", "..", "aa"],
        true,
    );
    last_components(
        "//./aaa///.//./.bbb/..///c.//d.dd///..eeee/.",
        true,
        &["..eeee", "d.dd", "c.", "..", ".bbb", "aaa"],
        true,
    );

    let long = "a".repeat(2 * NAME_MAX);
    for accept_dot_dot in [false, true] {
        last_components(&long, accept_dot_dot, &[], false);
        last_components(
            &format!("{long}/a/b/c/"),
            accept_dot_dot,
            &["c", "b", "a"],
            false,
        );
    }
}

#[test]
fn last_path_component_keeps_trailing_slashes() {
    for (path, expected) in [
        ("a/b/c", "c"),
        ("a/b/c/", "c/"),
        ("/", "/"),
        ("//", "/"),
        ("///", "/"),
        (".", "."),
        ("./.", "."),
        ("././", "./"),
        ("././/", ".//"),
        ("/foo/a", "a"),
        ("/foo/a/", "a/"),
        ("", ""),
        ("a", "a"),
        ("a/", "a/"),
        ("/a", "a"),
        ("/a/", "a/"),
    ] {
        assert_eq!(last_path_component(path), expected, "{path}");
    }
}

#[test]
fn path_extract_filename_vectors() {
    let one = |path: &str, expected: Result<(&str, bool)>| {
        let expected = expected.map(|(name, directory)| (String::from(name), directory));
        assert_eq!(path_extract_filename_full(path), expected, "{path}");
        assert_eq!(path_extract_filename(path), expected.map(|e| e.0), "{path}");
    };
    one("a/b/c", Ok(("c", false)));
    one("a/b/c/", Ok(("c", true)));
    one("/", Err(Errno::EADDRNOTAVAIL));
    one("//", Err(Errno::EADDRNOTAVAIL));
    one("///", Err(Errno::EADDRNOTAVAIL));
    one("/.", Err(Errno::EADDRNOTAVAIL));
    one(".", Err(Errno::EADDRNOTAVAIL));
    one("./", Err(Errno::EADDRNOTAVAIL));
    one("./.", Err(Errno::EADDRNOTAVAIL));
    one("././", Err(Errno::EADDRNOTAVAIL));
    one("././/", Err(Errno::EADDRNOTAVAIL));
    one("/foo/a", Ok(("a", false)));
    one("/foo/a/", Ok(("a", true)));
    one("", Err(Errno::EINVAL));
    one("a", Ok(("a", false)));
    one("a/", Ok(("a", true)));
    one("a/././//.", Ok(("a", true)));
    one("/a", Ok(("a", false)));
    one("/a/", Ok(("a", true)));
    one("/a//./.", Ok(("a", true)));
    one("/////////////a/////////////", Ok(("a", true)));
    one("//./a/.///b./././.c//./d//.", Ok(("d", true)));
    one("xx/.", Ok(("xx", true)));
    one("xx/..", Err(Errno::EINVAL));
    one("..", Err(Errno::EINVAL));
    one("/..", Err(Errno::EINVAL));
    one("../", Err(Errno::EINVAL));
}

#[test]
fn path_extract_directory_vectors() {
    let one = |path: &str, expected: Result<&str>| {
        let expected = expected.map(String::from);
        assert_eq!(path_extract_directory(path), expected, "{path}");
        match path_split_prefix_filename(path) {
            Ok((dir, name, _)) => {
                assert_eq!(dir, expected.ok(), "{path}");
                assert!(
                    path_equal(&path_join(&[dir.as_deref().unwrap_or(""), &name]), path),
                    "{path}"
                );
            }
            Err(e) => assert_eq!(expected, Err(e), "{path}"),
        }
    };
    one("a/b/c", Ok("a/b"));
    one("a/b/c/", Ok("a/b"));
    one("/", Err(Errno::EADDRNOTAVAIL));
    one("//", Err(Errno::EADDRNOTAVAIL));
    one("///", Err(Errno::EADDRNOTAVAIL));
    one("/.", Err(Errno::EADDRNOTAVAIL));
    one(".", Err(Errno::EADDRNOTAVAIL));
    one("./", Err(Errno::EADDRNOTAVAIL));
    one("./.", Err(Errno::EADDRNOTAVAIL));
    one("././", Err(Errno::EADDRNOTAVAIL));
    one("././/", Err(Errno::EADDRNOTAVAIL));
    one("/foo/a", Ok("/foo"));
    one("/foo/a/", Ok("/foo"));
    one("", Err(Errno::EINVAL));
    one("a", Err(Errno::EDESTADDRREQ));
    one("a/", Err(Errno::EDESTADDRREQ));
    one("a/././//.", Err(Errno::EDESTADDRREQ));
    one("/a", Ok("/"));
    one("/a/", Ok("/"));
    one("/a//./.", Ok("/"));
    one("/////////////a/////////////", Ok("/"));
    one("//./a/.///b./././.c//./d//.", Ok("/a/b./.c"));
    one("xx/.", Err(Errno::EDESTADDRREQ));
    one("xx/..", Err(Errno::EINVAL));
    one("..", Err(Errno::EINVAL));
    one("/..", Err(Errno::EINVAL));
    one("../", Err(Errno::EINVAL));
}

#[test]
fn filename_is_valid_vectors() {
    for p in ["foo_bar-333", "o.o"] {
        assert!(filename_is_valid(p), "{p}");
    }
    for p in [
        "", "/bar/foo", "/", ".", "..", "bar/foo", "bar/foo/", "bar//",
    ] {
        assert!(!filename_is_valid(p), "{p}");
    }
    let long = "a".repeat(NAME_MAX + 1);
    assert!(!filename_is_valid(&long));
    assert!(filename_is_valid(&long[1..]));
}

#[test]
fn safe_paths_have_no_parent_directory() {
    let long = "a".repeat(PATH_MAX + 1);
    for p in [
        "",
        &long,
        &format!("/xxx/{long}/yyy"),
        &"/a".repeat(PATH_MAX / 2),
    ] {
        assert!(!path_is_valid(p));
        assert!(!path_is_safe(p));
    }
    assert!(path_is_valid(&"/a".repeat(PATH_MAX / 2 - 1)));
    for (p, safe) in [
        ("/bar/foo", true),
        ("/bar/foo/", true),
        ("//bar//foo//", true),
        ("/", true),
        ("/////", true),
        ("/////.///.////...///..//.", false),
        (".", true),
        ("..", false),
        ("bar/foo", true),
        ("bar/foo/", true),
        ("bar//", true),
        ("foo_bar-333", true),
        ("o.o", true),
        ("../a", false),
        ("a/../b", false),
        ("a/..", false),
    ] {
        assert!(path_is_valid(p), "{p}");
        assert_eq!(path_is_safe(p), safe, "{p}");
    }
}

#[test]
fn hidden_or_backup_file_vectors() {
    for p in [
        ".hidden",
        "..hidden",
        "backup~",
        ".backup~",
        "lost+found",
        "aquota.user",
        "aquota.group",
        "test.ignore",
        "test.rpmnew",
        "test.dpkg-old",
        "test.dpkg-remove",
        "test.swp",
    ] {
        assert!(hidden_or_backup_file(p), "{p}");
    }
    for p in ["hidden.", "test.rpmnew.", "test.dpkg-old.foo"] {
        assert!(!hidden_or_backup_file(p), "{p}");
    }
}

#[test]
fn skip_dev_prefix_vectors() {
    for (path, expected) in [
        ("/", "/"),
        ("/dev", ""),
        ("/dev/", ""),
        ("/dev/foo", "foo"),
        ("/dev/foo/bar", "foo/bar"),
        ("//dev", ""),
        ("//dev//", ""),
        ("/dev///foo", "foo"),
        ("///dev///foo///bar", "foo///bar"),
        ("//foo", "//foo"),
        ("foo", "foo"),
    ] {
        assert_eq!(skip_dev_prefix(path), expected, "{path}");
    }
}

#[test]
fn empty_or_root_vectors() {
    assert!(empty_or_root(None));
    for p in ["", "/", "//", "///", "/////////////////"] {
        assert!(empty_or_root(Some(p)), "{p}");
    }
    for p in ["xxx", "/xxx", "/xxx/", "//yy//"] {
        assert!(!empty_or_root(Some(p)), "{p}");
    }

    let harder = |p| empty_or_root_harder_to_null(p).unwrap();
    assert_eq!(harder(None), None);
    for p in ["/", "////////", "/../../././//", "/usr/../../../"] {
        assert_eq!(harder(Some(p)), None, "{p}");
    }
    for p in ["/usr", "/usr/", "///././/../../usr////"] {
        assert_eq!(harder(Some(p)), Some(p));
    }
}

#[test]
fn path_glob_can_match_fills_in_the_prefix() {
    let one = |pattern: &str, prefix: &str, expected: Option<&str>| {
        assert_eq!(
            path_glob_can_match(pattern, prefix),
            Ok(expected.map(String::from)),
            "{pattern} {prefix}"
        );
    };
    one("/foo/hoge/aaa", "/foo/hoge/aaa/bbb", None);
    one("/foo/hoge/aaa", "/foo/hoge/aaa", Some("/foo/hoge/aaa"));
    one("/foo/hoge/aaa", "/foo/hoge", Some("/foo/hoge/aaa"));
    one("/foo/hoge/aaa", "/foo", Some("/foo/hoge/aaa"));
    one("/foo/hoge/aaa", "/", Some("/foo/hoge/aaa"));
    one("/foo/*/aaa", "/foo/hoge/aaa/bbb", None);
    one("/foo/*/aaa", "/foo/hoge/aaa", Some("/foo/hoge/aaa"));
    one("/foo/*/aaa", "/foo/hoge", Some("/foo/hoge/aaa"));
    one("/foo/*/aaa", "/foo", Some("/foo/*/aaa"));
    one("/foo/*/aaa", "/", Some("/foo/*/aaa"));
    one("/foo/*/*/aaa", "/foo/xxx/yyy/aaa/bbb", None);
    one("/foo/*/*/aaa", "/foo/xxx/yyy/aaa", Some("/foo/xxx/yyy/aaa"));
    one("/foo/*/*/aaa", "/foo/xxx/yyy", Some("/foo/xxx/yyy/aaa"));
    one("/foo/*/*/aaa", "/foo/xxx", Some("/foo/xxx/*/aaa"));
    one("/foo/*/*/aaa", "/foo", Some("/foo/*/*/aaa"));
    one("/foo/*/*/aaa", "/", Some("/foo/*/*/aaa"));
    one("/foo/*/aaa/*", "/foo/xxx/aaa/bbb/ccc", None);
    one("/foo/*/aaa/*", "/foo/xxx/aaa/bbb", Some("/foo/xxx/aaa/bbb"));
    one("/foo/*/aaa/*", "/foo/xxx/ccc", None);
    one("/foo/*/aaa/*", "/foo/xxx/aaa", Some("/foo/xxx/aaa/*"));
    one("/foo/*/aaa/*", "/foo/xxx", Some("/foo/xxx/aaa/*"));
    one("/foo/*/aaa/*", "/foo", Some("/foo/*/aaa/*"));
    one("/foo/*/aaa/*", "/", Some("/foo/*/aaa/*"));
}

#[test]
fn paths_that_are_not_utf8() {
    let utf8 = "/ä/\u{10f8ff}\u{fffd}";
    assert_eq!(path_from_bytes(utf8.as_bytes()), utf8);
    let mut seen = std::collections::BTreeSet::new();
    for p in [
        b"/a\xff/b".as_slice(),
        b"/a\xfe/b",
        b"\x80\xc3",
        "/a\u{10f0ff}/b".as_bytes(),
        "\u{10f080}".as_bytes(),
        &[b"\xff", "\u{10f0ff}".as_bytes()].concat(),
    ] {
        let s = path_from_bytes(p).into_owned();
        assert_eq!(path_to_bytes(&s), p);
        assert_eq!(s.starts_with('/'), p.starts_with(b"/"));
        assert!(seen.insert(s));
    }
}

#[test]
fn path_implies_directory_vectors() {
    for p in [
        "/", "////", "////.///", "////./", "////.", ".", "./", "/.", "..", "../", "/..", "ab/",
        "ab/a/", "ab/a/..", "ab/a/.", "ab/a//",
    ] {
        assert!(path_implies_directory(p), "{p}");
    }
    for p in ["", "a", "ab", "ab/a"] {
        assert!(!path_implies_directory(p), "{p}");
    }
}
