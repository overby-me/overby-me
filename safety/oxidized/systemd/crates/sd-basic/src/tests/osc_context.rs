//! From `src/test/test-osc-context.c`.

use super::*;

/// The fields that depend on who and where we are, between the ID and what the test is about.
fn check(seq: &str, id: Id128, tail: &str) {
    let rest = seq.strip_prefix(&format!("\x1b]3008;start={id};")).unwrap();
    let rest = rest.strip_suffix(&format!("{tail}\x1b\\")).unwrap();
    let keys: Vec<_> = rest
        .trim_end_matches(';')
        .split(';')
        .map(|f| f.split('=').next().unwrap())
        .collect();
    assert_eq!(keys.first(), Some(&"user"));
    assert!(keys.contains(&"hostname") && keys.contains(&"pid"));
    assert_eq!(keys.last(), Some(&"comm"));
    assert!(!seq[2..seq.len() - 2].contains('\x1b'));
}

#[test]
fn test_osc() {
    let id = osc_context_default_id();
    assert_eq!(id, osc_context_default_id());
    check(&osc_context_open_boot(), id, ";type=boot");
    assert_eq!(
        osc_context_close(Id128::ALLF),
        Some(format!("\x1b]3008;end={id}\x1b\\"))
    );
    assert_eq!(osc_context_close(Id128::NULL), None);

    let me = getusername_malloc();
    for ((seq, id), tail) in [
        (
            osc_context_open_container(Some("foobar")),
            ";container=foobar;type=container".to_owned(),
        ),
        (osc_context_open_container(None), ";type=container".into()),
        (
            osc_context_open_vm("foo;bar"),
            ";vm=foo\\x3bbar;type=vm".into(),
        ),
        (
            osc_context_open_chpriv("userxyz"),
            ";targetuser=userxyz;type=chpriv".into(),
        ),
        (osc_context_open_chpriv(&me), ";type=subcontext".into()),
        (
            osc_context_open_session(Some("foobaruser"), Some("session1")),
            ";targetuser=foobaruser;sessionid=session1;type=session".into(),
        ),
    ] {
        check(&seq, id, &tail);
        assert_eq!(
            osc_context_close(id),
            Some(format!("\x1b]3008;end={id}\x1b\\"))
        );
    }
    if is_this_me("root") != Ok(true) {
        let (seq, id) = osc_context_open_chpriv("root");
        check(&seq, id, ";type=elevate");
    }

    let invocation_id = sd_id128_randomize();
    let id = osc_context_id_from_invocation_id(invocation_id).unwrap();
    assert_ne!(id, invocation_id);
    let seq = osc_context_open_service(Some("getty@tty1.service"), invocation_id).unwrap();
    check(
        &seq,
        id,
        &format!(";servicename=getty@tty1.service;invocationid={invocation_id};type=service"),
    );
}
