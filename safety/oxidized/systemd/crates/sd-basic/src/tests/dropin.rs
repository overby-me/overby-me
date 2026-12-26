use super::*;
use helpers::TempDir;

#[path = "fs_helpers.rs"]
mod helpers;

fn dropin_names(name: &str) -> Vec<String> {
    let mut names = Vec::new();
    unit_file_expand_dropin_names(name, &mut names).unwrap();
    names
}

#[test]
fn names_whose_drop_ins_apply() {
    assert_eq!(dropin_names("foo.service"), ["foo.service"]);
    assert_eq!(
        dropin_names("foo-bar-waldo.service"),
        ["foo-bar-waldo.service", "foo-bar-.service", "foo-.service"]
    );
    assert_eq!(dropin_names("service"), ["service"]);
    // The template comes after the instance, as do the shorter names of both.
    let names = dropin_names("foo-bar@quux.service");
    assert_eq!(names[..2], ["foo-bar@quux.service", "foo-bar@.service"]);
    assert!(
        names.contains(&"foo-@quux.service".to_owned())
            && names.contains(&"foo-@.service".to_owned())
    );
}

#[test]
fn drop_ins_are_written_and_found() {
    let t = TempDir::new();
    let (lo, hi) = (t.p("/lo"), t.p("/hi"));
    write_drop_in(&lo, "a-b.service", Some(50), "x", "lo").unwrap();
    write_drop_in(&lo, "a-.service", Some(10), "y", "lo").unwrap();
    write_drop_in(&lo, "service", None, "every.one", "lo").unwrap();
    write_drop_in(&hi, "a-b.service", Some(50), "x", "hi").unwrap();
    write_drop_in(&lo, "alias.service", Some(60), "z", "lo").unwrap();
    assert_eq!(
        write_drop_in(&lo, "a-b.service", None, "", "x"),
        Err(Errno::EINVAL)
    );

    let dirs = [hi.clone(), lo.clone()];
    let find = |aliases: &[&'static str]| {
        let aliases = aliases.iter().copied();
        unit_file_find_dropin_paths(
            None,
            &dirs,
            None,
            ".d",
            Some(".conf"),
            Some("a-b.service"),
            aliases,
        )
        .unwrap()
    };
    // Sorted by the name of the file, of which the most specific one wins.
    let expected = [
        format!("{lo}/a-.service.d/10-y.conf"),
        format!("{hi}/a-b.service.d/50-x.conf"),
        format!("{lo}/service.d/every\\x2eone.conf"),
    ];
    assert_eq!(find(&[]), expected);
    assert!(find(&["alias.service"]).contains(&format!("{lo}/alias.service.d/60-z.conf")));
}
