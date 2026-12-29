use std::cell::RefCell;
use std::path::Path;

use sd_basic::Errno;
use sd_basic::tmpfile_util::mkdtemp_malloc;

use crate::cases::{CHANGES, NAMES, write};
use crate::{Names, Paths, check_names};

pub fn paths(root: &Path) -> Paths {
    Paths {
        root: root.into(),
        extra: "/there/is/none".into(),
        versioned_extensions: "".into(),
        unversioned_extensions: "".into(),
    }
}

fn check(names: &Names<'_>, paths: Paths) -> (Result<(), Errno>, Vec<String>) {
    let messages = RefCell::new(Vec::new());
    let r = check_names(names, paths, &|m| messages.borrow_mut().push(m));
    (r, messages.into_inner())
}

fn expect(names: &Names<'_>, root: &Path, message: Option<&str>, case: &str) {
    let (r, messages) = check(names, paths(root));
    let expected = if message.is_some() {
        Err(Errno::EINVAL)
    } else {
        Ok(())
    };
    assert_eq!(r, expected, "{case}: {messages:#?}");
    if let Some(message) = message {
        assert!(
            messages.iter().any(|m| m.contains(message)),
            "{case}: {messages:#?}"
        );
    }
}

#[test]
fn names() {
    let dir = mkdtemp_malloc(None).unwrap();
    let dir = Path::new(&dir);
    write(dir, &[]);
    for (layout, variant, options, message) in NAMES {
        let names = Names {
            layout,
            variant,
            options,
            ..Names::default()
        };
        expect(&names, dir, *message, &format!("{names:?}"));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn files() {
    let dir = mkdtemp_malloc(None).unwrap();
    let dir = Path::new(&dir);
    let names = Names {
        layout: "de",
        ..Names::default()
    };
    for (name, text, message) in CHANGES {
        write(dir, &[(name, text)]);
        expect(&names, dir, *message, &format!("{name}: {text}"));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn no_files_at_all() {
    let (r, _) = check(&Names::default(), paths(Path::new("/there/is/none")));
    // Unless the computer has some in the old place.
    if !Path::new("/usr/share/X11/xkb").exists() {
        assert_eq!(r, Err(Errno::EOPNOTSUPP));
    }
}

/// The administrator's files come first, and those of other packages before the ones of xkeyboard-config.
#[test]
fn order_of_directories() {
    let dir = mkdtemp_malloc(None).unwrap();
    let dir = Path::new(&dir);
    write(&dir.join("root"), &[]);
    let paths = || Paths {
        root: dir.join("root").into(),
        extra: dir.join("etc").into(),
        versioned_extensions: dir.join("new.d").into(),
        unversioned_extensions: dir.join("old.d").into(),
    };
    let names = Names {
        layout: "de",
        ..Names::default()
    };
    let bad = "default xkb_symbols { foo; };";
    let good = "default xkb_symbols { };";
    for (path, text, is_good) in [
        ("old.d/b/symbols/de", bad, false),
        ("old.d/a/symbols/de", good, true),
        ("new.d/x/symbols/de", bad, false),
        // The one in the other directory with the same name is not used.
        ("old.d/x/symbols/de", good, false),
        ("etc/symbols/de", good, true),
        ("etc/rules/evdev.post", "! foo", false),
    ] {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        let (r, messages) = check(&names, paths());
        assert_eq!(r.is_ok(), is_good, "{path:?}: {messages:#?}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
