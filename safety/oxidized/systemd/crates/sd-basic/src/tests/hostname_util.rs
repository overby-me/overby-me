use super::*;

#[test]
fn is_valid() {
    let valid = |s: &str, flags: Option<ValidHostnameFlags>| {
        hostname_is_valid(s, flags.unwrap_or_default())
    };
    const TRAILING_DOT: ValidHostnameFlags = ValidHostnameFlags::TRAILING_DOT;
    const QUESTION_MARK: ValidHostnameFlags = ValidHostnameFlags::QUESTION_MARK;
    assert!(valid("foobar", None));
    assert!(valid("foobar.com", None));
    assert!(!valid("foobar.com.", None));
    assert!(valid("fooBAR", None));
    assert!(valid("fooBAR.com", None));
    assert!(!valid("fooBAR.", None));
    assert!(!valid("fooBAR.com.", None));
    assert!(!valid("fööbar", None));
    assert!(!valid("", None));
    assert!(!valid(".", None));
    assert!(!valid("..", None));
    assert!(!valid("foobar.", None));
    assert!(!valid(".foobar", None));
    assert!(!valid("foo..bar", None));
    assert!(!valid("foo.bar..", None));
    assert!(!valid(
        "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        None
    ));
    assert!(!valid(
        "au-xph5-rvgrdsb5hcxc-47et3a5vvkrc-server-wyoz4elpdpe3.openstack.local",
        None
    ));
    assert!(valid("foobar", Some(TRAILING_DOT)));
    assert!(valid("foobar.com", Some(TRAILING_DOT)));
    assert!(valid("foobar.com.", Some(TRAILING_DOT)));
    assert!(valid("fooBAR", Some(TRAILING_DOT)));
    assert!(valid("fooBAR.com", Some(TRAILING_DOT)));
    assert!(!valid("fooBAR.", Some(TRAILING_DOT)));
    assert!(valid("fooBAR.com.", Some(TRAILING_DOT)));
    assert!(!valid("fööbar", Some(TRAILING_DOT)));
    assert!(!valid("", Some(TRAILING_DOT)));
    assert!(!valid(".", Some(TRAILING_DOT)));
    assert!(!valid("..", Some(TRAILING_DOT)));
    assert!(!valid("foobar.", Some(TRAILING_DOT)));
    assert!(!valid(".foobar", Some(TRAILING_DOT)));
    assert!(!valid("foo..bar", Some(TRAILING_DOT)));
    assert!(!valid("foo.bar..", Some(TRAILING_DOT)));
    assert!(!valid(
        "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        Some(TRAILING_DOT)
    ));
    assert!(!valid("foo??bar", None));
    assert!(valid("foo??bar", Some(QUESTION_MARK)));
    assert!(!valid(".host", None) && valid(".host", Some(ValidHostnameFlags::DOT_HOST)));
    assert!(!valid("foo-$", None) && valid("foo-$", Some(ValidHostnameFlags::WORD_TOKEN)));
}

#[test]
fn cleanup() {
    assert_eq!(hostname_cleanup("foobar"), "foobar");
    assert_eq!(hostname_cleanup("foobar.com"), "foobar.com");
    assert_eq!(hostname_cleanup("foobar.com."), "foobar.com");
    assert_eq!(hostname_cleanup("foo-bar.-com-."), "foo-bar.com");
    assert_eq!(hostname_cleanup("foo-bar-.-com-."), "foo-bar--com");
    assert_eq!(hostname_cleanup("--foo-bar.-com"), "foo-bar.com");
    assert_eq!(hostname_cleanup("fooBAR"), "fooBAR");
    assert_eq!(hostname_cleanup("fooBAR.com"), "fooBAR.com");
    assert_eq!(hostname_cleanup("fooBAR."), "fooBAR");
    assert_eq!(hostname_cleanup("fooBAR.com."), "fooBAR.com");
    assert_eq!(hostname_cleanup("fööbar"), "fbar");
    assert_eq!(hostname_cleanup(""), "");
    assert_eq!(hostname_cleanup("."), "");
    assert_eq!(hostname_cleanup(".."), "");
    assert_eq!(hostname_cleanup("foobar."), "foobar");
    assert_eq!(hostname_cleanup(".foobar"), "foobar");
    assert_eq!(hostname_cleanup("foo..bar"), "foo.bar");
    assert_eq!(hostname_cleanup("foo.bar.."), "foo.bar");
    assert_eq!(hostname_cleanup("foobar--"), "foobar");
    assert_eq!(hostname_cleanup("foobar-."), "foobar");
    assert_eq!(hostname_cleanup("foobar.-"), "foobar");
    assert_eq!(hostname_cleanup("foobar-.-"), "foobar");
    assert_eq!(
        hostname_cleanup(
            "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
        ),
        "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
    );
    assert_eq!(
        hostname_cleanup(
            "xxxx........xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
        ),
        "xxxx.xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
    );
}

#[test]
fn special_names() {
    for name in [
        "localhost",
        "LocalHost.",
        "foo.localhost",
        "foo.localhost.localdomain.",
    ] {
        assert!(is_localhost(name), "{name}");
    }
    assert!(!is_localhost("localhost.com") && !is_localhost("notlocalhost"));
    assert!(is_gateway_hostname("_GATEWAY.") && !is_gateway_hostname("gateway"));
}

#[test]
fn user_at_host() {
    assert_eq!(split_user_at_host(""), Err(Errno::EINVAL));
    assert_eq!(split_user_at_host("@"), Ok((None, None)));
    assert_eq!(split_user_at_host("a"), Ok((None, Some("a"))));
    assert_eq!(split_user_at_host("a@b"), Ok((Some("a"), Some("b"))));
    assert_eq!(split_user_at_host("@b"), Ok((None, Some("b"))));
    assert_eq!(split_user_at_host("a@"), Ok((Some("a"), None)));
    assert_eq!(
        split_user_at_host("aa@@@bb"),
        Ok((Some("aa"), Some("@@bb")))
    );
    assert!(
        machine_spec_valid("lennart@.host")
            && machine_spec_valid("1000@")
            && machine_spec_valid("foo")
    );
    assert!(
        !machine_spec_valid("") && !machine_spec_valid("a:b@foo") && !machine_spec_valid("a@b_c")
    );
}

#[test]
fn tag_is_valid() {
    assert!(machine_tag_is_valid("foo"));
    assert!(machine_tag_is_valid("foo-bar.baz"));
    assert!(machine_tag_is_valid("Webserver01"));
    assert!(machine_tag_is_valid("a"));
    assert!(machine_tag_is_valid("a="));
    assert!(machine_tag_is_valid("a=b"));
    assert!(machine_tag_is_valid("foo.bar="));
    assert!(machine_tag_is_valid("foo.bar-baz=zuziuziuz"));
    assert!(machine_tag_is_valid("foo=bar.baz"));
    assert!(machine_tag_is_valid("foo=bar-"));
    assert!(machine_tag_is_valid("foo=.bar"));
    assert!(machine_tag_is_valid("foo=bar="));
    assert!(machine_tag_is_valid("a=b=c"));
    assert!(!machine_tag_is_valid(""));
    assert!(!machine_tag_is_valid("foo:bar"));
    assert!(!machine_tag_is_valid("foo bar"));
    assert!(!machine_tag_is_valid("fööbar"));
    assert!(!machine_tag_is_valid("foo/bar"));
    assert!(!machine_tag_is_valid("foo_bar"));
    assert!(!machine_tag_is_valid("-foo"));
    assert!(!machine_tag_is_valid("foo-"));
    assert!(!machine_tag_is_valid(".foo"));
    assert!(!machine_tag_is_valid("foo."));
    assert!(!machine_tag_is_valid("=b"));
    assert!(!machine_tag_is_valid("="));
    assert!(!machine_tag_is_valid(".foo=asd"));
    assert!(!machine_tag_is_valid("foo.=asd"));
    assert!(!machine_tag_is_valid("foo-=asd"));
    assert!(!machine_tag_is_valid("_foo=asd"));
    assert!(!machine_tag_is_valid("foo_=sda"));
    assert!(!machine_tag_is_valid("foo=a_b"));
    assert!(!machine_tag_is_valid("foo=a:b"));
    assert!(machine_tag_is_valid(&"a".repeat(255)));
    assert!(!machine_tag_is_valid(&"a".repeat(256)));
}

#[test]
fn tag_list_is_valid() {
    assert!(machine_tag_list_is_valid::<&str>(&[]));
    assert!(machine_tag_list_is_valid(&["a"]));
    assert!(machine_tag_list_is_valid(&["foo", "bar", "c-d.e"]));
    assert!(machine_tag_list_is_valid(&["foo=uuu", "bar=qqqq", "c-d.e"]));
    assert!(machine_tag_list_is_valid(&["foo=aa", "foo=aa"]));
    assert!(machine_tag_list_is_valid(&["foo", "foo=aa"]));
    assert!(machine_tag_list_is_valid(&["foo=1", "foobar=2"]));
    assert!(machine_tag_list_is_valid(&["ab=1", "a=2"]));
    assert!(!machine_tag_list_is_valid(&["foo", "b:c"]));
    assert!(!machine_tag_list_is_valid(&["foo", ""]));
    assert!(!machine_tag_list_is_valid(&["foo=aa", "foo=b"]));
    assert!(!machine_tag_list_is_valid(&["a=1", "b=2", "a=3"]));
    assert!(!machine_tag_list_is_valid(&[
        "foo=aa", "bar", "foo=aa", "foo=b"
    ]));
    assert!(!machine_tag_list_is_valid(&["=aa"]));
}

#[test]
fn tags_from_string() {
    let one = |s: &str, graceful, expected: &[&str]| {
        assert_eq!(
            machine_tags_from_string(s, graceful).unwrap(),
            expected,
            "{s}"
        );
    };
    one("", false, &[]);
    one("foo:bar:foo:baz", false, &["bar", "baz", "foo"]);
    one("foo:in valid:bar:foo", true, &["bar", "foo"]);
    one("in valid:also invalid", true, &[]);
    one(
        "foo=aa:bar=aaa:foo2=x:baz",
        false,
        &["bar=aaa", "baz", "foo2=x", "foo=aa"],
    );
    // Of several values for a key the first one in alphabetical order stays.
    one("foo=zzz:foo=aaa:foo=mmm", true, &["foo=aaa"]);
    one("foo:foo=aaa", true, &["foo", "foo=aaa"]);
    one("foo=a_b:foo=good:foo=zzz", true, &["foo=good"]);
    assert_eq!(
        machine_tags_from_string("foo:in valid:bar", false),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        machine_tags_from_string("foo=a:foo=b", false),
        Err(Errno::EINVAL)
    );
}
