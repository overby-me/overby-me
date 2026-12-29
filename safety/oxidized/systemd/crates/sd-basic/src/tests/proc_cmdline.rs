use super::*;
use std::os::unix::ffi::OsStrExt;

use crate::initrd_util::in_initrd_force;
#[path = "in_child.rs"]
mod in_child;
use in_child::in_child_of;

const NO: ProcCmdlineFlags = ProcCmdlineFlags::empty();
const OPTIONAL: ProcCmdlineFlags = ProcCmdlineFlags::VALUE_OPTIONAL;

fn with_cmdline<F: FnOnce()>(s: impl AsRef<std::ffi::OsStr>, f: F) {
    in_child_of(std::any::type_name::<F>(), || {
        // SAFETY: this process has no other thread.
        unsafe { std::env::set_var("SYSTEMD_PROC_CMDLINE", s) };
        f();
    });
}

fn strv(l: &[&str]) -> Vec<String> {
    l.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn parse() {
    proc_cmdline_parse(|_, _| Ok(()), ProcCmdlineFlags::STRIP_RD_PREFIX).unwrap();
    let mut n = 0;
    let r = proc_cmdline_parse(
        |_, _| {
            n += 1;
            Err(Errno::ENOANO)
        },
        NO,
    );
    assert!(n == 0 || (n == 1 && r == Err(Errno::ENOANO)));
}

#[test]
fn overridden() {
    let line =
        "foo_bar=quux wuff-piep=tuet zumm some_arg_with_space='foo bar' and_one_more=\"zzz aaa\"";
    with_cmdline(line, move || {
        assert_eq!(proc_cmdline().as_deref(), Ok(line));
        let args = [
            "foo_bar=quux",
            "wuff-piep=tuet",
            "zumm",
            "some_arg_with_space=foo bar",
            "and_one_more=zzz aaa",
        ];
        assert_eq!(proc_cmdline_strv(), Ok(strv(&args)));
        let get = |key| proc_cmdline_get_key(key, NO).unwrap();
        assert_eq!(get("foo_bar").as_deref(), Some("quux"));
        assert_eq!(get("some_arg_with_space").as_deref(), Some("foo bar"));
        assert_eq!(get("and_one_more").as_deref(), Some("zzz aaa"));
    });
    with_cmdline("hoge", || {
        assert_eq!(proc_cmdline().as_deref(), Ok("hoge"));
        assert_eq!(proc_cmdline_strv(), Ok(strv(&["hoge"])));
    });
    let raw = b"a=\xff b";
    with_cmdline(std::ffi::OsStr::from_bytes(raw), move || {
        assert_eq!(proc_cmdline_bytes().as_deref(), Ok(raw.as_slice()));
        assert_eq!(proc_cmdline().as_deref(), Ok("a=\u{fffd} b"));
    });
}

#[test]
fn initrd_options() {
    with_cmdline(
        "foo_bar=quux wuff-piep=\"tuet \" rd.zumm space='x y z' miepf=\"uuu\"",
        || {
            let parse = |flags| {
                let mut items = Vec::new();
                proc_cmdline_parse(
                    |key, value| {
                        items.push(match value {
                            Some(v) => format!("{key}={v}"),
                            None => key.to_owned(),
                        });
                        Ok(())
                    },
                    flags,
                )
                .unwrap();
                items
            };
            in_initrd_force(false);
            let host = [
                "foo_bar=quux",
                "wuff-piep=tuet ",
                "space=x y z",
                "miepf=uuu",
            ];
            for flags in [
                NO,
                ProcCmdlineFlags::STRIP_RD_PREFIX,
                ProcCmdlineFlags::RD_STRICT,
            ] {
                assert_eq!(parse(flags), host);
            }
            in_initrd_force(true);
            assert_eq!(
                parse(NO),
                [
                    "foo_bar=quux",
                    "wuff-piep=tuet ",
                    "rd.zumm",
                    "space=x y z",
                    "miepf=uuu"
                ]
            );
            assert_eq!(
                parse(ProcCmdlineFlags::STRIP_RD_PREFIX),
                [
                    "foo_bar=quux",
                    "wuff-piep=tuet ",
                    "zumm",
                    "space=x y z",
                    "miepf=uuu"
                ]
            );
            assert_eq!(parse(ProcCmdlineFlags::RD_STRICT), ["rd.zumm"]);
            assert_eq!(
                parse(ProcCmdlineFlags::RD_STRICT | ProcCmdlineFlags::STRIP_RD_PREFIX),
                ["zumm"]
            );
        },
    );
}

#[test]
fn get_key() {
    let line = "foo_bar=quux wuff-piep=tuet zumm-ghh spaaace='ö ü ß' ticks=\"''\"\n\nkkk=uuu\n\n\n";
    with_cmdline(line, || {
        let get = |key| proc_cmdline_get_key(key, NO).unwrap();
        let get_optional = |key| proc_cmdline_get_key_optional(key, NO).unwrap();
        let has = |key| proc_cmdline_has_key(key, NO).unwrap();
        let some = |s: &str| Some(s.to_owned());

        assert_eq!(proc_cmdline_get_key("", NO), Err(Errno::EINVAL));
        assert_eq!(
            proc_cmdline_has_key("foo-bar", OPTIONAL),
            Err(Errno::EINVAL)
        );
        assert!(!has("abc"));
        assert_eq!(get("abc"), None);
        assert_eq!(get_optional("abc"), None);

        for (key, value) in [
            ("foo_bar", "quux"),
            ("foo-bar", "quux"),
            ("wuff-piep", "tuet"),
            ("wuff_piep", "tuet"),
        ] {
            assert_eq!(get(key), some(value));
            assert_eq!(get_optional(key), Some(some(value)));
            assert!(!has(key));
        }
        for key in ["zumm-ghh", "zumm_ghh"] {
            assert_eq!(get(key), None);
            assert_eq!(get_optional(key), Some(None));
            assert!(has(key));
        }
        assert_eq!(get("spaaace"), some("ö ü ß"));
        assert_eq!(get("ticks"), some("''"));
        assert_eq!(get("kkk"), some("uuu"));
    });
}

#[test]
fn get_bool() {
    with_cmdline(
        "foo_bar bar-waldo=1 x_y-z=0 quux=miep\nda=yes\nthe=1",
        || {
            let get = |key| proc_cmdline_get_bool(key, NO);
            assert_eq!(get(""), Err(Errno::EINVAL));
            assert_eq!(get("abc"), Ok(None));
            assert_eq!(
                proc_cmdline_get_bool("unspecified", ProcCmdlineFlags::TRUE_WHEN_MISSING),
                Ok(Some(true))
            );
            for key in ["foo_bar", "foo-bar", "bar-waldo", "bar_waldo", "da", "the"] {
                assert_eq!(get(key), Ok(Some(true)), "{key}");
            }
            for key in ["x_y-z", "x-y-z", "x-y_z", "x_y_z"] {
                assert_eq!(get(key), Ok(Some(false)), "{key}");
            }
            assert_eq!(get("quux"), Err(Errno::EINVAL));
        },
    );
}

#[test]
fn get_key_many() {
    let line = "foo_bar=quux wuff-piep=tuet zumm SPACE='one two' doubleticks=\" aaa aaa \"\n\nzummm='\n'\n";
    with_cmdline(line, || {
        let keys = [
            "wuff-piep",
            "foo_bar",
            "idontexist",
            "zumm",
            "SPACE",
            "doubleticks",
            "zummm",
        ];
        let values = proc_cmdline_get_key_many(NO, &keys).unwrap();
        assert_eq!(
            values.each_ref().map(Option::as_deref),
            [
                Some("tuet"),
                Some("quux"),
                None,
                None,
                Some("one two"),
                Some(" aaa aaa "),
                Some("\n")
            ]
        );
    });
}

#[test]
fn key_comparison() {
    assert!(proc_cmdline_key_streq("", ""));
    assert!(proc_cmdline_key_streq("a", "a"));
    assert!(!proc_cmdline_key_streq("", "a"));
    assert!(!proc_cmdline_key_streq("a", ""));
    assert!(proc_cmdline_key_streq("a", "a"));
    assert!(!proc_cmdline_key_streq("a", "b"));
    assert!(proc_cmdline_key_streq("x-y-z", "x-y-z"));
    assert!(proc_cmdline_key_streq("x-y-z", "x_y_z"));
    assert!(proc_cmdline_key_streq("x-y-z", "x-y_z"));
    assert!(proc_cmdline_key_streq("x-y-z", "x_y-z"));
    assert!(proc_cmdline_key_streq("x_y-z", "x-y_z"));
    assert!(!proc_cmdline_key_streq("x_y-z", "x-z_z"));
    assert!(proc_cmdline_key_startswith("", "").is_some());
    assert!(proc_cmdline_key_startswith("x", "").is_some());
    assert!(proc_cmdline_key_startswith("", "x").is_none());
    assert!(proc_cmdline_key_startswith("x", "x").is_some());
    assert!(proc_cmdline_key_startswith("x", "y").is_none());
    assert!(proc_cmdline_key_startswith("foo-bar", "quux").is_none());
    assert!(proc_cmdline_key_startswith("foo-bar", "foo").is_some());
    assert!(proc_cmdline_key_startswith("foo-bar", "foo-bar").is_some());
    assert!(proc_cmdline_key_startswith("foo-bar", "foo_bar").is_some());
    assert!(proc_cmdline_key_startswith("foo-bar", "foo_").is_some());
    assert!(proc_cmdline_key_startswith("foo-bar", "foo_xx").is_none());
    assert_eq!(proc_cmdline_key_startswith("foo-bar", "foo_"), Some("bar"));
}

#[test]
fn filter_pid1_args() {
    // Like pid_get_cmdline_strv() splits it, i.e. without trailing NUL bytes.
    let one = |cmdline: &str, expected: &[&str]| {
        let argv: Vec<String> = cmdline
            .trim_end_matches('\0')
            .split('\0')
            .map(str::to_owned)
            .collect();
        assert_eq!(proc_cmdline_filter_pid1_args(&argv), expected);
    };

    one("systemd\0", &[]);
    one(
        concat!(
            "systemd\0",
            "-a\0",
            "-abc\0",
            "-h\0",
            "-hDbs\0",
            "-hsx\0",
            "-z\0drop1\0",
            "-z\0-z\0accept1\0",
            "-az\0drop2\0",
            "-za\0accept2\0",
            "-z\0--\0-x\0",
        ),
        &["accept1", "accept2"],
    );
    one(
        concat!(
            "systemd\0",
            "--unknown\0accept1\0",
            "--system\0accept2\0",
            "--log-level\0drop1\0",
            "--log-level=drop2\0accept3\0",
            "--log-level\0--log-level\0accept4\0",
            "--log-level\0--\0-x\0",
            "--log-color\0--log-level\0drop3\0",
            "--log-color\0accept5\0",
            "--log-color=drop4\0accept6\0",
            "--introspect-cli\0accept7\0",
            "--log-color\0--\0",
            "remaining\0-x\0--foo\0",
        ),
        &[
            "accept1",
            "accept2",
            "accept3",
            "accept4",
            "accept5",
            "accept6",
            "accept7",
            "remaining",
            "-x",
            "--foo",
        ],
    );
    one(
        "systemd\0-a\0--dropped\0--\0-x\0-abc\0--hoge\0accepted\0",
        &["-x", "-abc", "--hoge", "accepted"],
    );
    one(
        concat!(
            "/usr/lib/systemd/systemd\0",
            "--switched-root\0",
            "--system\0",
            "--deserialize\x0230\0",
            "--deserialize=31\0",
            "--exit-code=42\0",
            "\0\0\0",
            "systemd.log_level=debug\0",
            "--unit\0foo.target\0",
            "  '  quoted '\0",
            "systemd.log_target=console\0",
            "\t\0",
            "  arg   with   space \0",
            "3\0",
            "\0\0\0",
        ),
        &[
            "",
            "",
            "",
            "systemd.log_level=debug",
            "  '  quoted '",
            "systemd.log_target=console",
            "\t",
            "  arg   with   space ",
            "3",
        ],
    );
}
