use super::*;

fn instance(version: &str, path: &str) -> Rc<Instance> {
    let rr = Resource::new(ResourceSide::Target, ResourceType::RegularFile);
    Rc::new(rr.instance(
        path.to_string(),
        InstanceMetadata {
            version: Some(version.to_string()),
            ..InstanceMetadata::default()
        },
    ))
}

const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

#[test]
fn manifest_lines() {
    let two = format!("{EMPTY}  a.raw\n{EMPTY} *sub/b.raw\n");
    let (h, name, rest) = parse_manifest_line(&two, 1).unwrap();
    assert_eq!((h, name), (EXPECTED_HASH, "a.raw"));
    let (_, name, rest) = parse_manifest_line(rest, 2).unwrap();
    assert_eq!((name, rest), ("sub/b.raw", ""));

    for (line, e) in [
        (format!("{EMPTY}  \n"), Errno::EINVAL),
        (format!("\\{EMPTY}  a\n"), Errno::EOPNOTSUPP),
        (format!("{EMPTY}-- a\n"), Errno::EINVAL),
        (format!("{EMPTY} -a\n"), Errno::EINVAL),
        (format!("{EMPTY}  \nfoo"), Errno::EINVAL),
        (format!("{EMPTY}  foo bar"), Errno::EINVAL),
        (format!("{EMPTY}  /foo\n"), Errno::EINVAL),
        (format!("{EMPTY}  ../foo\n"), Errno::EINVAL),
        (format!("{EMPTY}  foo%2f\n"), Errno::EINVAL),
        (format!("{EMPTY}  fo\to\n"), Errno::EINVAL),
        // Blanks are skipped, so these are only 31 bytes, and then half a byte.
        (format!("  {}  foo\n", &EMPTY[2..]), Errno::EINVAL),
        (format!(" {}  foo\n", &EMPTY[1..]), Errno::EPIPE),
    ] {
        assert_eq!(parse_manifest_line(&line, 1).unwrap_err(), e, "{line:?}");
    }
}

#[test]
fn best_before_markers() {
    assert_eq!(process_magic_file("foo.raw", &EXPECTED_HASH), Ok(false));
    assert_eq!(
        process_magic_file("BEST-BEFORE-nonsense", &EXPECTED_HASH),
        Ok(false)
    );
    assert_eq!(
        process_magic_file("BEST-BEFORE-2199-01-01", &EXPECTED_HASH),
        Ok(true)
    );
    assert_eq!(
        process_magic_file("BEST-BEFORE-2001-01-01", &EXPECTED_HASH),
        Err(Errno::ESTALE)
    );
}

#[test]
fn instances_are_found_like_bsearch_does() {
    let mut rr = Resource::new(ResourceSide::Target, ResourceType::RegularFile);
    rr.instances = ["5", "4", "4", "4", "2"]
        .iter()
        .enumerate()
        .map(|(i, v)| instance(v, &format!("/{i}")))
        .collect();
    assert_eq!(resource_find_instance(&rr, "4").unwrap().path, "/2");
    assert_eq!(resource_find_instance(&rr, "5").unwrap().path, "/0");
    assert_eq!(resource_find_instance(&rr, "2").unwrap().path, "/4");
    assert!(resource_find_instance(&rr, "3").is_none());
}

#[test]
fn directories_are_searched() {
    let dir = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
    for d in ["foo_3", "sub", ".sysupdate.pending.v_4"] {
        std::fs::create_dir(format!("{dir}/{d}")).unwrap();
    }
    for f in [
        "foo_1",
        ".sysupdate.partial.foo_2",
        ".sysupdate.pending.v_4/foo",
        "sub/foo_9",
        "bar",
    ] {
        std::fs::write(format!("{dir}/{f}"), f).unwrap();
    }
    let load = |patterns: &[&str], t| {
        let mut rr = Resource::new(ResourceSide::Target, t);
        rr.path = Some(dir.clone());
        rr.patterns = patterns.iter().map(ToString::to_string).collect();
        resource_load_instances(&mut rr, false, None).unwrap();
        rr.instances
            .iter()
            .map(|i| {
                let path = i.path.strip_prefix(&dir).unwrap().to_string();
                (i.version().to_string(), path, i.is_partial, i.is_pending)
            })
            .collect::<Vec<_>>()
    };
    let row = |v: &str, p: &str, partial, pending| (v.to_string(), p.to_string(), partial, pending);
    assert_eq!(
        load(&["foo_@v", "v_@v/foo"], ResourceType::RegularFile),
        [
            row("4", "/.sysupdate.pending.v_4/foo", false, true),
            row("2", "/.sysupdate.partial.foo_2", true, false),
            row("1", "/foo_1", false, false),
        ]
    );
    assert_eq!(
        load(&["**/foo_@v"], ResourceType::Tar),
        [
            row("9", "/sub/foo_9", false, false),
            row("2", "/.sysupdate.partial.foo_2", true, false),
            row("1", "/foo_1", false, false),
        ]
    );
    assert_eq!(
        load(&["foo_@v"], ResourceType::Directory),
        [row("3", "/foo_3", false, false)]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
