use super::*;

const ETC: &str = "/etc/systemd/network/a.network";
const RUN: &str = "/run/systemd/network/a.network";
const USR: &str = "/usr/lib/systemd/network/a.network";

fn target(runtime: bool, drop_in: Option<&str>, path: &str, dropins: &[&str]) -> Result<EditFile> {
    let c = Context {
        runtime,
        drop_in: drop_in.map(Into::into),
        ..Context::default()
    };
    let config = ConfigFiles {
        path: path.into(),
        dropins: dropins.iter().map(ToString::to_string).collect(),
    };
    get_file_to_edit(&c, &config)
}

#[test]
fn main_files() {
    let file = |path: &str, original: &str| {
        Ok(EditFile {
            path: path.into(),
            original_path: Some(original.into()),
            comment_paths: None,
        })
    };
    assert_eq!(target(false, None, ETC, &[]), file(ETC, ETC));
    assert_eq!(target(false, None, RUN, &[]), file(ETC, RUN));
    assert_eq!(target(false, None, USR, &[]), file(ETC, USR));
    assert_eq!(target(true, None, ETC, &[]), Err(Errno::EEXIST));
    assert_eq!(target(true, None, RUN, &[]), file(RUN, RUN));
    assert_eq!(target(true, None, USR, &[]), file(RUN, USR));
}

#[test]
fn dropins() {
    let check = |runtime,
                 path: &str,
                 dropins: &[&str],
                 expected: std::result::Result<(&str, Option<&str>), Errno>| {
        let comment_paths = std::iter::once(path)
            .chain(dropins.iter().copied())
            .map(Into::into)
            .collect();
        let expected = expected.map(|(path, original)| EditFile {
            path: path.into(),
            original_path: original.map(Into::into),
            comment_paths: Some(comment_paths),
        });
        assert_eq!(target(runtime, Some("x.conf"), path, dropins), expected);
    };
    let [etc, run, usr] = [ETC, RUN, USR].map(|f| format!("{f}.d/x.conf"));
    let other = format!("{USR}.d/other.conf");

    // A new one goes next to where the file itself would be edited.
    check(false, ETC, &[&other], Ok((&etc, None)));
    check(false, USR, &[], Ok((&etc, None)));
    check(true, ETC, &[], Ok((&format!("{RUN}.d/x.conf"), None)));
    check(true, USR, &[], Ok((&run, None)));

    // One in the right scope is edited where it is, others are copied.
    check(false, USR, &[&other, &etc], Ok((&etc, None)));
    check(false, ETC, &[&run], Ok((&etc, Some(&run))));
    check(false, ETC, &[&usr], Ok((&etc, Some(&usr))));
    check(true, USR, &[&run], Ok((&run, None)));
    check(true, USR, &[&usr], Ok((&run, Some(&usr))));
    check(true, USR, &[&etc], Err(Errno::EEXIST));
}

#[test]
fn link_configs() {
    let parse =
        |s: &str| parse_link_config(s).map(|(ifname, t)| (ifname, t.map(LinkConfigType::as_str)));
    assert_eq!(parse("eth0"), Ok(("eth0".into(), Some("network"))));
    assert_eq!(parse("eth0:"), Ok(("eth0".into(), Some("network"))));
    assert_eq!(parse("2:link"), Ok(("2".into(), Some("link"))));
    assert_eq!(
        parse("an-alternative-name:netdev"),
        Ok(("an-alternative-name".into(), Some("netdev")))
    );
    assert_eq!(parse("eth0:all"), Ok(("eth0".into(), None)));
    for invalid in ["", ":link", "a/b", "eth0:foo", "eth0:link:x"] {
        assert_eq!(parse(invalid), Err(Errno::EINVAL), "{invalid}");
    }
}
