//! The cases of p11-kit's test-conf.c and test-lexer.c. What is different: no file of these has certificates or sections, so the lexer does not
//! return them.

use std::path::{Path, PathBuf};

use sd_basic::Errno;

use crate::config::*;

/// A directory that is removed at the end.
pub struct Temporary(pub PathBuf);

impl Temporary {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("sd-pkcs11-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn write(&self, name: &str, contents: impl AsRef<[u8]>) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    pub fn directories(&self) -> Directories {
        Directories {
            system: self.0.join("system"),
            user: self.0.join("user"),
            package_modules: self.0.join("package"),
            libraries: vec![self.0.join("libraries")],
        }
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn get(s: &Settings, name: &str) -> Option<String> {
    s.get(name.as_bytes())
        .map(|v| String::from_utf8(v.clone()).unwrap())
}

fn pairs(s: &str) -> Vec<(String, String)> {
    let text = |v: Vec<u8>| String::from_utf8(v).unwrap();
    parse(s.as_bytes(), "test")
        .unwrap()
        .into_iter()
        .map(|(k, v)| (text(k), text(v)))
        .collect()
}

#[test]
fn lexer() {
    let corners = "\r\n  field: value  \r\nnumber:    2\nnumber    :3\n\n # A comment \nnot-a-comment: # value\n\
                   embedded-comment: this is # not a comment\nwith:a:colon\nempty:\n\u{b}x\t:\u{c}y\nnul:a\0b\nlast  :  4";
    let expected = [
        ("embedded-comment", "this is # not a comment"),
        ("empty", ""),
        ("field", "value"),
        ("last", "4"),
        ("not-a-comment", "# value"),
        ("nul", "a"),
        ("number", "3"),
        ("with", "a:colon"),
        ("x", "y"),
    ];
    let expected = expected.map(|(a, b)| (a.to_owned(), b.to_owned()));
    assert_eq!(pairs(corners), expected);
    assert_eq!(pairs(""), []);
    for bad in [
        "field: value\n[section\nbad]\n",
        "[section]\n",
        "field_value\n",
        "field: value\n-----BEGIN BLOCK1-----\naYNN\n",
        "-----BEGIN BLOCK1-----\naYNN\n-----END BLOCK1-----\n",
    ] {
        assert_eq!(parse(bad.as_bytes(), "test"), Err(Errno::EINVAL), "{bad}");
    }
}

#[test]
fn merging() {
    let settings = |s: &str| parse(s.as_bytes(), "test").unwrap();
    let mut values = settings("one: real1\ntwo: real2");
    merge_defaults(&mut values, settings("two: default2\nthree: default3"));
    assert_eq!(values, settings("one: real1\ntwo: real2\nthree: default3"));
}

const SYSTEM: &str = "key1: system1\nkey2: system2\nkey3: system3";

#[test]
fn globals() {
    let t = Temporary::new("globals");
    let d = t.directories();
    let load = |system: &str, user: Option<&str>, allow: bool| {
        t.write("system/pkcs11.conf", format!("{system}\n{SYSTEM}"));
        let _ = std::fs::remove_file(t.0.join("user/pkcs11.conf"));
        if let Some(user) = user {
            t.write("user/pkcs11.conf", user);
        }
        load_globals(&d, || allow).map(|(s, mode)| {
            let keys = ["key1", "key2", "key3"].map(|k| get(&s, k).unwrap_or_default());
            (mode, keys.join(" "))
        })
    };
    let user = "key2: user2\nkey3: user3";
    let only = "user-config: only\nkey2: user2\nkey3: user3";
    let ok = |mode, s: &str| Ok((mode, s.to_owned()));
    assert_eq!(
        load("user-config: merge", Some(user), true),
        ok(UserConfig::Merge, "system1 user2 user3")
    );
    assert_eq!(
        load("", Some(user), true),
        ok(UserConfig::Merge, "system1 user2 user3")
    );
    assert_eq!(
        load("user-config: none", Some(user), true),
        ok(UserConfig::None, "system1 system2 system3")
    );
    assert_eq!(
        load("user-config: merge", Some(only), true),
        ok(UserConfig::Only, " user2 user3")
    );
    for word in ["only", "override"] {
        assert_eq!(
            load(&format!("user-config: {word}"), Some(user), true),
            ok(UserConfig::Only, " user2 user3")
        );
    }
    assert_eq!(
        load("user-config: merge", Some("user-config: none"), true),
        ok(UserConfig::None, "system1 system2 system3")
    );
    assert_eq!(load("user-config: bad", None, true), Err(Errno::EINVAL));
    assert_eq!(
        load("user-config: merge", Some("user-config: bad"), true),
        Err(Errno::EINVAL)
    );
    // With privileges
    assert_eq!(
        load("user-config: merge", Some("user-config: bad"), false),
        ok(UserConfig::None, "system1 system2 system3")
    );
}

#[test]
fn missing_files() {
    let t = Temporary::new("missing");
    let d = t.directories();
    let (settings, mode) = load_globals(&d, || true).unwrap();
    assert!(settings.is_empty());
    assert!(load_modules(&d, mode).unwrap().is_empty());
    // A directory is no file.
    std::fs::create_dir_all(t.0.join("system/pkcs11.conf")).unwrap();
    assert_eq!(load_globals(&d, || true).err(), Some(Errno::EISDIR));
    // A link that leads nowhere is an error for all modules.
    std::fs::create_dir_all(t.0.join("package")).unwrap();
    std::os::unix::fs::symlink("nowhere", t.0.join("package/x.module")).unwrap();
    assert_eq!(load_modules(&d, mode).err(), Some(Errno::ENOENT));
}

/// The files of p11-kit's tests
pub fn fixtures(t: &Temporary) {
    t.write(
        "system/pkcs11.conf",
        "\n# Merge in user config\nuser-config: merge\n\n# Another option\nnew: world",
    );
    for (name, contents) in [
        (
            "system/modules/one.module",
            "\nmodule: mock-one.so\nsetting: system1\ntrust-policy: yes\nnumber: 18\n",
        ),
        (
            "system/modules/seven.module",
            "\nmodule: mock-seven.so\ncritical: yes\nenable-in: test-modules\n",
        ),
        (
            "system/modules/two-duplicate.module",
            "\n# This is a duplicate of the 'two' module\nmodule: mock-two.so\n",
        ),
        (
            "system/modules/two.badname",
            "\nmodule: mock-two.so\nsetting: system2\n# no priority, use name",
        ),
        (
            "user/modules/one.module",
            "\nsetting: user1\nmanaged: yes\nnumber: 33\n",
        ),
        (
            "user/modules/three.module",
            "\nmodule: mock-three.so\nsetting: user3\n\nenable-in: test-enable\npriority: 3",
        ),
        (
            "package/four.module",
            "\nmodule: mock-four.so\ndisable-in: test-disable, test-other, test-proxy3, test-log3, test-rpc\npriority: 4\ntrust-policy: no\n",
        ),
    ] {
        t.write(name, contents);
    }
}

#[test]
fn modules() {
    let t = Temporary::new("load-modules");
    fixtures(&t);
    let d = t.directories();
    let load = |mode, names: &[&str]| {
        let modules = load_modules(&d, mode).unwrap();
        let found: Vec<_> = modules
            .keys()
            .map(|k| std::str::from_utf8(k).unwrap())
            .collect();
        assert_eq!(found, names);
        move |name: &str, key: &str| get(&modules[name.as_bytes()], key)
    };
    let some = |s: &str| Some(s.to_owned());

    let all = [
        "four",
        "one",
        "seven",
        "three",
        "two-duplicate",
        "two.badname",
    ];
    let merged = load(UserConfig::Merge, &all);
    assert_eq!(merged("one", "module"), some("mock-one.so"));
    assert_eq!(merged("one", "setting"), some("user1"));
    assert_eq!(merged("two.badname", "setting"), some("system2"));
    assert_eq!(merged("three", "setting"), some("user3"));
    let system = ["four", "one", "seven", "two-duplicate", "two.badname"];
    assert_eq!(
        load(UserConfig::None, &system)("one", "setting"),
        some("system1")
    );
    let user = load(UserConfig::Only, &["one", "three"]);
    assert_eq!(user("one", "module"), None);
    assert_eq!(user("one", "setting"), some("user1"));
}

#[test]
fn booleans() {
    for (s, default, expected) in [
        ("yes", false, true),
        ("no", true, false),
        ("!!!", true, true),
        ("true", false, false),
    ] {
        assert_eq!(parse_boolean(Some(&s.into()), default), expected, "{s}");
    }
    assert!(parse_boolean(None, true));
}

#[test]
fn names() {
    for (file, name) in [
        ("one.module", Some("one")),
        ("a_b-c.d.module", Some("a_b-c.d")),
        ("1.module", Some("1")),
        (".module", None),
        ("_x.module", None),
        ("two.badname", None),
        ("a b.module", None),
        ("x.module~", None),
        ("", None),
    ] {
        assert_eq!(module_name(file.as_bytes()), name.map(str::as_bytes));
    }
}

#[test]
fn programs() {
    let settings = |s: &str| parse(s.as_bytes(), "test").unwrap();
    for (s, enabled) in [
        ("", true),
        ("enable-in: test", true),
        ("enable-in: other, test", true),
        ("enable-in: other test third", true),
        ("enable-in: testing", false),
        ("enable-in: my-test", false),
        ("enable-in:", false),
        ("disable-in: test", false),
        ("disable-in: testing", true),
        ("disable-in:", true),
        // Both: the first one counts.
        ("enable-in: test\ndisable-in: test", true),
        ("enable-in: my-test,test", true),
        ("enable-in: xtest test", true),
    ] {
        assert_eq!(is_enabled(&settings(s), b"test"), enabled, "{s}");
    }
    assert!(!is_enabled(&settings("enable-in: x"), b""));
    assert!(is_enabled(&settings("disable-in: x"), b""));
}

#[test]
fn default_directories() {
    let d = Directories::default();
    assert_eq!(d.system, Path::new("/etc/pkcs11"));
    assert!(!d.libraries.is_empty());
}
