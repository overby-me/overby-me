use super::*;
use crate::strv::{strv_env_pairs_get, strv_new};
use ReplaceEnvFlags as F;

#[path = "alone.rs"]
mod alone;
use alone::alone;

#[test]
fn strv_env_delete_matches_names_and_assignments() {
    let a = strv_new(["FOO=BAR", "WALDO=WALDO", "WALDO=", "PIEP", "SCHLUMPF=SMURF"]);
    assert_eq!(
        strv_env_delete(&a, &[&strv_new(["PIEP", "FOO"]), &strv_new(["SCHLUMPF"])]),
        ["WALDO=WALDO", "WALDO="],
    );
    assert_eq!(
        strv_env_delete(&a, &[&strv_new(["WALDO=", "FOO=XXX"])]),
        ["FOO=BAR", "WALDO=WALDO", "PIEP", "SCHLUMPF=SMURF"],
    );

    let mut l = strv_new(["PIEP", "SCHLUMPF=SMURFF", "NANANANA=YES"]);
    strv_env_unset(&mut l, "SCHLUMPF");
    assert_eq!(l, ["PIEP", "NANANANA=YES"]);
    strv_env_unset_many(&mut l, &["PIEP", "X", "NANANANA"]);
    assert!(l.is_empty());
}

#[test]
fn the_last_assignment_wins() {
    let l = ["ONE_OR_TWO=1", "THREE=3", "ONE_OR_TWO=2", "FOUR=4"];
    assert_eq!(strv_env_get(&l, "ONE_OR_TWO"), Some("2"));
    assert_eq!(strv_env_get(&l, "THREE"), Some("3"));
    assert_eq!(strv_env_get(&l, "FOUR"), Some("4"));
    assert_eq!(strv_env_get(&l, "FOU"), None);

    let l = [
        "ONE_OR_TWO",
        "1",
        "THREE",
        "3",
        "ONE_OR_TWO",
        "2",
        "FOUR",
        "4",
        "FIVE",
        "5",
        "SIX",
        "FIVE",
        "SEVEN",
        "7",
    ];
    assert_eq!(strv_env_pairs_get(&l, "ONE_OR_TWO"), Some("2"));
    assert_eq!(strv_env_pairs_get(&l, "THREE"), Some("3"));
    assert_eq!(strv_env_pairs_get(&l, "FIVE"), Some("5"));
}

#[test]
fn merged_assignments_replace_earlier_ones_in_place() {
    let a = strv_new([
        "FOO=BAR",
        "WALDO=WALDO",
        "WALDO=",
        "PIEP",
        "SCHLUMPF=SMURF",
        "EQ===",
    ]);
    let b = strv_new([
        "FOO=KKK",
        "FOO=",
        "PIEP=",
        "SCHLUMPF=SMURFF",
        "NANANANA=YES",
    ]);
    let mut r = strv_env_merge(&[&[], &a, &[], &b, &[], &a, &b, &b, &[]]);
    assert_eq!(
        r,
        [
            "FOO=",
            "WALDO=",
            "PIEP",
            "SCHLUMPF=SMURFF",
            "EQ===",
            "PIEP=",
            "NANANANA=YES"
        ]
    );
    strv_env_clean(&mut r);
    assert_eq!(
        r,
        [
            "FOO=",
            "WALDO=",
            "SCHLUMPF=SMURFF",
            "EQ===",
            "PIEP=",
            "NANANANA=YES"
        ]
    );
}

#[test]
fn strv_env_replace_tells_new_from_replaced() {
    let mut a = Vec::new();
    assert_eq!(strv_env_replace(&mut a, "a=a"), Ok(true));
    assert_eq!(strv_env_replace(&mut a, "b=b"), Ok(true));
    assert_eq!(strv_env_replace(&mut a, "a=A"), Ok(false));
    assert_eq!(strv_env_replace(&mut a, "c"), Err(Errno::EINVAL));
    assert_eq!(a, ["a=A", "b=b"]);
}

#[test]
fn strv_env_assign_without_value_removes() {
    let mut a = Vec::new();
    assert_eq!(strv_env_assign(&mut a, "a", Some("a")), Ok(true));
    assert_eq!(strv_env_assign(&mut a, "b", Some("b")), Ok(true));
    assert_eq!(strv_env_assign(&mut a, "a", Some("A")), Ok(false));
    assert_eq!(strv_env_assign(&mut a, "b", None), Ok(false));
    assert_eq!(strv_env_assign(&mut a, "a=", Some("B")), Err(Errno::EINVAL));
    assert_eq!(a, ["a=A"]);
}

#[test]
fn variables_are_taken_from_our_own_environment() {
    if !alone(
        module_path!(),
        "variables_are_taken_from_our_own_environment",
    ) {
        return;
    }
    set_unset_env("a", Some("a"), true).unwrap();
    set_unset_env("b", Some(""), true).unwrap();
    set_unset_env("c", None, true).unwrap();

    let mut a = Vec::new();
    assert_eq!(strv_env_replace_passthrough(&mut a, "a"), Ok(true));
    assert_eq!(strv_env_replace_passthrough(&mut a, "b"), Ok(true));
    assert_eq!(strv_env_replace_passthrough(&mut a, "c"), Ok(true));
    assert_eq!(strv_env_replace_passthrough(&mut a, "a"), Ok(false));
    assert_eq!(
        strv_env_replace_passthrough(&mut a, "$a"),
        Err(Errno::EINVAL)
    );
    assert_eq!(a, ["a=a", "b=", "c="]);

    let env = strv_new(["b=ours"]);
    let get = |flags| replace_env_full("${a} ${b} ${c}", &env, flags).unwrap();
    let r = get(F::empty());
    assert_eq!(
        (r.value.as_str(), r.unset),
        (" ours ", strv_new(["a", "c"]))
    );
    let r = get(F::USE_ENVIRONMENT);
    assert_eq!((r.value.as_str(), r.unset), ("a ours ", strv_new(["c"])));
}

#[test]
fn replace_env_braces_are_optional_on_request() {
    let env = strv_new(["FOO=BAR BAR", "BAR=waldo"]);
    for (format, braceless, braces) in [
        ("FOO=$FOO=${FOO}", "FOO=BAR BAR=BAR BAR", "FOO=$FOO=BAR BAR"),
        ("BAR=$BAR=${BAR}", "BAR=waldo=waldo", "BAR=$BAR=waldo"),
        ("BARBAR=$BARBAR=${BARBAR}", "BARBAR==", "BARBAR=$BARBAR="),
        (
            "BAR=$BAR$BAR${BAR}${BAR}",
            "BAR=waldowaldowaldowaldo",
            "BAR=$BAR$BARwaldowaldo",
        ),
        ("${BAR}$BAR$BAR", "waldowaldowaldo", "waldo$BAR$BAR"),
    ] {
        assert_eq!(
            replace_env(format, &env, F::ALLOW_BRACELESS).unwrap(),
            braceless
        );
        assert_eq!(replace_env(format, &env, F::empty()).unwrap(), braces);
    }
}

#[test]
fn replace_env_defaults_and_alternatives_are_an_extension() {
    let env = strv_new(["FOO=foo", "BAR=bar"]);
    for (format, extended, plain) in [
        ("FOO=${FOO:-${BAR}}", "FOO=foo", "FOO=${FOO:-bar}"),
        ("BAR=${XXX:-${BAR}}", "BAR=bar", "BAR=${XXX:-bar}"),
        ("XXX=${XXX:+${BAR}}", "XXX=", "XXX=${XXX:+bar}"),
        ("FOO=${FOO:+${BAR}}", "FOO=bar", "FOO=${FOO:+bar}"),
        ("FOO=${FOO:-${BAR}post}", "FOO=foo", "FOO=${FOO:-barpost}"),
        ("XXX=${XXX:+${BAR}post}", "XXX=", "XXX=${XXX:+barpost}"),
        (
            "FOO=${FOO}between${BAR:-baz}",
            "FOO=foobetweenbar",
            "FOO=foobetween${BAR:-baz}",
        ),
    ] {
        assert_eq!(
            replace_env(format, &env, F::ALLOW_EXTENDED).unwrap(),
            extended
        );
        assert_eq!(replace_env(format, &env, F::empty()).unwrap(), plain);
    }
}

#[test]
fn replace_env_argv_splits_words_without_braces() {
    let env = strv_new(["FOO=BAR BAR", "BAR=waldo"]);
    let one = |word: &str, expected: &[&str]| {
        assert_eq!(
            replace_env_argv(&strv_new([word]), &env).unwrap().value,
            expected,
            "{word}"
        );
    };
    one("FOO$FOO", &["FOO$FOO"]);
    one("FOO$FOOFOO", &["FOO$FOOFOO"]);
    one("FOO${FOO}$FOO", &["FOOBAR BAR$FOO"]);
    one("FOO${FOO}", &["FOOBAR BAR"]);
    one("${FOO}", &["BAR BAR"]);
    one("$FOO", &["BAR", "BAR"]);
    one("$FOO$FOO", &[]);
    one("${FOO}${BAR}", &["BAR BARwaldo"]);
    one("${FOO", &["${FOO"]);
    one("FOO$$${FOO}", &["FOO$BAR BAR"]);
    one("$$FOO${FOO}", &["$FOOBAR BAR"]);
    one("${FOO:-${BAR}}", &["${FOO:-waldo}"]);
    one("${QUUX:-${FOO}}", &["${QUUX:-BAR BAR}"]);
    one("${FOO:+${BAR}}", &["${FOO:+waldo}"]);
    one("${QUUX:+${BAR}}", &["${QUUX:+waldo}"]);
    one("${FOO:+|${BAR}|}}", &["${FOO:+|waldo|}}"]);
    one("${FOO:+|${BAR}{|}", &["${FOO:+|waldo{|}"]);
}

#[test]
fn replace_env_argv_reports_unset_and_invalid_names() {
    let env = strv_new(["FOO=BAR BAR", "BAR=waldo"]);
    let argv = [
        "$FOO",
        "A${FOO}B",
        "a${~}${%}b",
        "x${}y",
        "$UNSET2",
        "z${UNSET3}z${UNSET1}z",
        "piff${UNSET2}piff",
    ];
    let r = replace_env_argv(&strv_new(argv), &env).unwrap();
    assert_eq!(
        r.value,
        ["BAR", "BAR", "ABAR BARB", "ab", "xy", "zzz", "piffpiff"]
    );
    assert_eq!(r.unset, ["UNSET1", "UNSET2", "UNSET3"]);
    assert_eq!(r.bad, ["", "%", "~"]);

    let one = |argv: &[&str]| {
        replace_env_argv(&strv_new(argv.iter().copied()), &strv_new(["FOO=BAR"]))
            .unwrap()
            .value
    };
    assert!(one(&["$THIS_IS_UNSET", "$ALSO_UNSET"]).is_empty());
    assert_eq!(one(&["$FOO", "$THIS_IS_UNSET"]), ["BAR"]);
    assert_eq!(one(&["hello", "$THIS_IS_UNSET"]), ["hello"]);
}

#[test]
fn strv_env_clean_keeps_the_last_valid_assignment() {
    let mut e = strv_new([
        "FOOBAR=WALDO",
        "FOOBAR=WALDO",
        "FOOBAR",
        "F",
        "X=",
        "F=F",
        "=",
        "=F",
        "",
        "0000=000",
        "äöüß=abcd",
        "abcd=äöüß",
        "xyz\n=xyz",
        "xyz=xyz\n",
        "another=one",
        "another=final one",
        "CRLF=\r\n",
        "LESS_TERMCAP_mb=\x1b[01;31m",
        "BASH_FUNC_foo%%=() {  echo foo\n}",
    ]);
    assert!(!strv_env_is_valid(&e));
    let mut invalid = Vec::new();
    strv_env_clean_with_callback(&mut e, |p| invalid.push(p.to_string()));
    assert_eq!(invalid[..4], ["FOOBAR", "F", "=", "=F"]);
    assert!(strv_env_is_valid(&e));
    assert_eq!(
        e,
        [
            "FOOBAR=WALDO",
            "X=",
            "F=F",
            "abcd=äöüß",
            "xyz=xyz\n",
            "another=final one",
            "CRLF=\r\n",
            "LESS_TERMCAP_mb=\x1b[01;31m",
        ]
    );
}

#[test]
fn names_are_letters_digits_and_underscores() {
    assert!(env_name_is_valid("test"));
    for name in [
        "",
        "xxx\x07",
        "xxx\x07b",
        "\x07\x009",
        "5_starting_with_a_number_is_wrong",
        "#¤%&?_only_numbers_letters",
    ] {
        assert!(!env_name_is_valid(name), "{name:?}");
    }
    assert!(strv_env_name_is_valid(&["HOME", "USER", "SHELL", "PATH"]));
    assert!(!strv_env_name_is_valid(&[
        "", "PATH", "home", "user", "SHELL"
    ]));
    assert!(!strv_env_name_is_valid(&["HOME", "USER", "SHELL", "USER"]));
    assert!(strv_env_name_or_assignment_is_valid(&["HOME", "USER=x"]));
}

#[test]
fn values_may_contain_control_characters() {
    for value in [
        "",
        "głąb kapuściany",
        "printf \"\\x1b]0;<mock-chroot>\\x07<mock-chroot>\"",
        "tab\tcharacter",
        "new\nline",
        "Show this?\rNope. Show that!",
        "new DOS\r\nline",
    ] {
        assert!(env_value_is_valid(value), "{value:?}");
    }
    for assignment in [
        "a=",
        "b=głąb kapuściany",
        "c=\\007\\009\\011",
        "e=printf \"\\x1b]0;<mock-chroot>\\x07<mock-chroot>\"",
        "f=tab\tcharacter",
        "g=new\nline",
    ] {
        assert!(env_assignment_is_valid(assignment), "{assignment:?}");
    }
    for assignment in [
        "=",
        "a b=",
        "a =",
        " b=",
        "a.b=",
        "a-b=",
        "\x07=głąb kapuściany",
        "głąb=printf \"\x1b]0;<mock-chroot>\x07<mock-chroot>\"",
    ] {
        assert!(!env_assignment_is_valid(assignment), "{assignment:?}");
    }
}

#[test]
fn strv_env_get_merged_joins_pairs() {
    let l = ["ONE", "1", "TWO", "2", "THREE", "3"];
    assert_eq!(strv_env_get_merged(&l), ["ONE=1", "TWO=2", "THREE=3"]);
    assert!(strv_env_get_merged(&l[..0]).is_empty());
}

#[test]
fn our_own_environment_can_be_changed() {
    if !alone(module_path!(), "our_own_environment_can_be_changed") {
        return;
    }
    for (assignment, overwrite, expected) in [
        ("A=a1", true, "a1"),
        ("A=a1", true, "a1"),
        ("A=a2", false, "a1"),
        ("A=a2", true, "a2"),
    ] {
        putenv_dup(assignment, overwrite).unwrap();
        assert_eq!(getenv("A").as_deref(), Some(expected));
    }
    assert_eq!(putenv_dup("A", true), Err(Errno::EINVAL));
    assert_eq!(set_unset_env("A=B", Some("x"), true), Err(Errno::EINVAL));

    let pid = Some(std::process::id().to_string());
    for (value, update_only, set, expected) in [
        (None, true, false, None),
        (Some("*"), true, false, Some("*".into())),
        (Some("123abc"), true, true, pid.clone()),
        (None, false, true, pid.clone()),
    ] {
        set_unset_env("SYSTEMD_EXEC_PID", value, true).unwrap();
        assert_eq!(setenv_systemd_exec_pid(update_only), Ok(set));
        assert_eq!(getenv("SYSTEMD_EXEC_PID"), expected);
    }

    assert_eq!(getenv_bool("A_BOOLEAN"), Err(Errno::ENXIO));
    set_unset_env("A_BOOLEAN", Some("yes"), true).unwrap();
    assert_eq!(getenv_bool("A_BOOLEAN"), Ok(true));
    set_unset_env("A_NUMBER", Some("4711"), true).unwrap();
    assert_eq!(secure_getenv_uint64("A_NUMBER"), Ok(4711));
}

#[test]
fn getenv_steal_erase_overwrites_the_value() {
    if !alone(module_path!(), "getenv_steal_erase_overwrites_the_value") {
        return;
    }
    assert_eq!(
        getenv_steal_erase("thisenvvardefinitelywontexist"),
        Ok(None)
    );
    for (name, value) in [("FOO", "BAR"), ("QUUX", "PIFF"), ("ONE", "TWO"), ("A", "B")] {
        set_unset_env(name, Some(value), true).unwrap();
        // SAFETY: nobody else runs in this process, and the entry stays allocated when it is removed.
        unsafe {
            let p = libc::getenv(CString::new(name).unwrap().as_ptr());
            assert_eq!(CStr::from_ptr(p).to_str(), Ok(value));
            assert_eq!(getenv_steal_erase(name), Ok(Some(value.into())));
            assert_eq!(*p, 0);
        }
        assert_eq!(getenv(name), None);
    }
}

#[test]
fn getenv_path_list_wants_absolute_normalized_paths() {
    if !alone(
        module_path!(),
        "getenv_path_list_wants_absolute_normalized_paths",
    ) {
        return;
    }
    let get = |value| {
        set_unset_env("TEST_GETENV_PATH_LIST", value, true).unwrap();
        getenv_path_list("TEST_GETENV_PATH_LIST")
    };
    for s in [
        "",
        ":",
        ":::::",
        " : ::: :: :",
        ".",
        "..",
        "/../",
        "/",
        "/foo/bar/baz/../foo",
        "foo/bar/baz",
    ] {
        assert_eq!(get(Some(s)), Err(Errno::EINVAL), "{s}");
    }
    assert_eq!(get(Some("/foo:/bar/baz:/../:/hello")), Err(Errno::EINVAL));
    assert_eq!(
        get(Some("/foo:/bar/baz:/hello/world:/path with spaces:/final")).unwrap(),
        [
            "/foo",
            "/bar/baz",
            "/hello/world",
            "/path with spaces",
            "/final"
        ]
    );
    assert_eq!(get(None), Err(Errno::ENXIO));
}
