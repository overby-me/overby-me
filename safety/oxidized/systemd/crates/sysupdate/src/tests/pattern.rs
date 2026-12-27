use super::*;

fn fields(pattern: &str, s: &str) -> InstanceMetadata {
    match pattern_match(pattern, s) {
        Ok(PatternMatch::Yes(m)) => m,
        r => panic!("{pattern} does not match {s}: {r:?}"),
    }
}

fn version(m: &InstanceMetadata) -> &str {
    m.version.as_deref().unwrap()
}

#[test]
fn every_marker_is_parsed_and_formatted() {
    let sum = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let pattern = "foo@@_@v_@u_@f_@t_@m_@s_@d_@l_@a_@r_@g_@h.raw";
    let name = format!(
        "foo@_1.2.3_f5e1d1c6b1ff4e0cb4e3a5e2a53e4a5a_1000000000000000_1500000000000000_644_4096_1_2_1_0_1_{sum}.raw"
    );
    let m = fields(pattern, &name);
    assert_eq!(version(&m), "1.2.3");
    assert_eq!(m.partition_flags, Some(1 << 60));
    assert_eq!(m.mtime, 1_500_000_000_000_000);
    assert_eq!(m.mode, Some(0o644));
    assert_eq!((m.size, m.tries_done, m.tries_left), (4096, 1, 2));
    assert_eq!(
        (m.no_auto, m.read_only, m.growfs),
        (Some(true), Some(false), Some(true))
    );
    assert_eq!(m.sha256sum.map(hexmem).as_deref(), Some(sum));
    assert_eq!(pattern_format(pattern, &m), Ok(name));
}

#[test]
fn a_literal_ends_the_field_at_its_first_occurrence() {
    assert_eq!(version(&fields("@v_@s", "1.0_5")), "1.0");
    assert_eq!(pattern_match("@v_@s", "1_0_5"), Ok(PatternMatch::No));
    assert_eq!(version(&fields("foo_@v.raw", "foo_1.raw")), "1");
    assert_eq!(
        pattern_match("foo_@v.raw", "foo_1.raw.xz"),
        Ok(PatternMatch::No)
    );
    assert_eq!(
        pattern_match("foo_@v.raw", "foo_.raw"),
        Ok(PatternMatch::No)
    );
}

#[test]
fn values_that_are_refused() {
    let no = Ok(PatternMatch::No);
    assert_eq!(pattern_match("@v+@m", "1+4755"), no);
    assert_eq!(pattern_match("@v:@m", "1:4755"), no);
    assert_eq!(pattern_match("@v:@m", "1:666"), no);
    assert_eq!(pattern_match("@v:@s", "1:18446744073709551615"), no);
    assert_eq!(pattern_match("@v:@t", "1:18446744073709551615"), no);
    assert_eq!(pattern_match("@v:@a", "1:maybe"), no);
    assert_eq!(pattern_match("@v:@h", "1:abcd"), no);
    assert_eq!(pattern_match("@v:@u", "1:abcd"), no);
}

#[test]
fn slashes_descend_into_directories() {
    assert_eq!(pattern_match("a@v/b@s", "a1"), Ok(PatternMatch::Retry));
    assert_eq!(pattern_match("a@v/b@s", "x1"), Ok(PatternMatch::No));
    let m = fields("a@v/b@s", "a1/b2");
    assert_eq!((version(&m), m.size), ("1", 2));
    assert_eq!(pattern_match("a@v/b@s", "a1/b2/c"), Ok(PatternMatch::No));
}

#[test]
fn several_patterns_are_combined() {
    let l = |l: &[&str]| l.iter().map(ToString::to_string).collect::<Vec<_>>();
    let m = pattern_match_many(&l(&["x@v", "a@v", "@v"]), "a1").unwrap();
    assert!(matches!(&m, PatternMatch::Yes(m) if version(m) == "1"));
    assert!(matches!(
        pattern_match_many(&l(&["a@v/x", "a@v"]), "a1").unwrap(),
        PatternMatch::YesAndRetry(m) if version(&m) == "1"
    ));
    assert_eq!(
        pattern_match_many(&l(&["a@v/x", "b@v"]), "a1"),
        Ok(PatternMatch::Retry)
    );
    // Only the last component counts with this prefix.
    assert!(matches!(
        pattern_match_many(&l(&["**/a@v"]), "some/where/a1").unwrap(),
        PatternMatch::Yes(_)
    ));
    assert_eq!(pattern_match_many(&[], "a1"), Ok(PatternMatch::No));
}

#[test]
fn invalid_patterns() {
    for valid in ["@v", "@@@v", "foo_@v_ä.raw", "@v/@s", "a/@v"] {
        assert_eq!(pattern_valid(valid), Ok(true), "{valid}");
    }
    for invalid in ["", "foo", "@v@", "@v@s", "@v_@v", "@v_@x", "@@v", "@v_@/"] {
        assert_eq!(pattern_valid(invalid), Ok(false), "{invalid}");
    }
    for refused in ["@v*", "**/@v", "@v\t", "@v[a]", "a|@v", "\\@v"] {
        assert_eq!(pattern_valid(refused), Err(Errno::EBADRQC), "{refused}");
    }
}

#[test]
fn formatting_needs_all_fields() {
    let m = InstanceMetadata {
        version: Some("7".to_string()),
        mode: Some(0o44),
        ..InstanceMetadata::default()
    };
    assert_eq!(pattern_format("a@@/@v.@m", &m).as_deref(), Ok("a@/7.044"));
    for pattern in [
        "@v.@u", "@v.@f", "@v.@t", "@v.@s", "@v.@d", "@v.@l", "@v.@a", "@v.@r", "@v.@g", "@v.@h",
    ] {
        assert_eq!(pattern_format(pattern, &m), Err(Errno::ENXIO), "{pattern}");
    }
}
