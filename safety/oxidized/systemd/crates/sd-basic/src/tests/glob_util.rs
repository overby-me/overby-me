use super::*;
use crate::rm_rf::RemoveOnDrop;
use crate::tmpfile_util::mkdtemp_malloc;

#[test]
fn matches_come_and_go_with_the_file() {
    let t = mkdtemp_malloc(Some("/tmp/test-glob-util.XXXXXX")).unwrap();
    let _cleanup = RemoveOnDrop(Some(t.clone()));
    let (name, pattern) = (
        format!("{t}/test-glob_first.x"),
        format!("{t}/test-glob_first*"),
    );
    assert_eq!(glob_first(&pattern), Ok(None));
    assert_eq!(glob_exists(&pattern), Ok(false));

    std::fs::write(&name, "").unwrap();
    assert_eq!(glob_first(&pattern), Ok(Some(name.clone())));
    assert_eq!(glob_exists(&pattern), Ok(true));
    assert_eq!(glob_exists(&format!("{t}/{{foo,test-glob*}}")), Ok(true));

    let mut l = vec![String::from("x")];
    glob_extend(&mut l, &pattern, 0).unwrap();
    assert_eq!(l, ["x", &name]);
    assert_eq!(
        glob_extend(&mut l, &format!("{t}/no*"), 0),
        Err(Errno::ENOENT)
    );
    assert_eq!(l.len(), 2);
}

#[test]
fn dot_and_dot_dot_never_match() {
    let t = mkdtemp_malloc(Some("/tmp/test-glob-util.XXXXXX")).unwrap();
    let _cleanup = RemoveOnDrop(Some(t.clone()));
    let (all, hidden) = (format!("{t}/*"), format!("{t}/.*"));
    assert_eq!(safe_glob(&all, 0), Err(Errno::ENOENT));
    assert_eq!(
        safe_glob(&hidden, GLOB_NOSORT | GLOB_BRACE),
        Err(Errno::ENOENT)
    );

    let name = format!("{t}/.foobar");
    std::fs::write(&name, "").unwrap();
    assert_eq!(safe_glob(&all, 0), Err(Errno::ENOENT));
    assert_eq!(safe_glob(&hidden, GLOB_NOSORT | GLOB_BRACE), Ok(vec![name]));
}

#[test]
fn the_prefix_ends_before_the_first_component_with_a_glob_character() {
    for (path, expected) in [
        ("/tmp/.X11-*", "/tmp/"),
        ("/tmp/*", "/tmp/"),
        ("/tmp*", "/"),
        ("/tmp/*/whatever", "/tmp/"),
        ("/tmp/*/whatever?", "/tmp/"),
        ("/?", "/"),
        ("/no/glob", "/no/glob"),
    ] {
        assert_eq!(glob_non_glob_prefix(path), Ok(expected));
    }
    assert_eq!(glob_non_glob_prefix("?"), Err(Errno::ENOENT));
}
