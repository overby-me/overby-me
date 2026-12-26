use super::*;

#[path = "in_child.rs"]
mod in_child;
use in_child::in_child;

fn owned(r: Result<&str>) -> Result<String> {
    r.map(str::to_owned)
}

fn booted() -> bool {
    std::fs::symlink_metadata("/run/systemd/system/").is_ok()
}

fn unified() -> bool {
    cg_is_available() == Ok(true)
}

#[test]
fn path_decode_unit() {
    let one =
        |path: &str, expected| assert_eq!(cg_path_decode_unit(path), owned(expected), "{path}");
    one("getty@tty2.service", Ok("getty@tty2.service"));
    one("getty@tty2.service/", Ok("getty@tty2.service"));
    one("getty@tty2.service/xxx", Ok("getty@tty2.service"));
    one("getty@.service/", Err(Errno::ENXIO));
    one("getty@.service", Err(Errno::ENXIO));
    one("getty.service", Ok("getty.service"));
    one("getty", Err(Errno::ENXIO));
    one("getty/waldo", Err(Errno::ENXIO));
    one("_cpu.service", Ok("cpu.service"));
}

#[test]
fn path_get_unit() {
    let one = |path: &str, expected| assert_eq!(cg_path_get_unit(path), owned(expected), "{path}");
    one("/system.slice/foobar.service/sdfdsaf", Ok("foobar.service"));
    one("/system.slice/getty@tty5.service", Ok("getty@tty5.service"));
    one(
        "/system.slice/getty@tty5.service/aaa/bbb",
        Ok("getty@tty5.service"),
    );
    one(
        "/system.slice/getty@tty5.service/",
        Ok("getty@tty5.service"),
    );
    one(
        "/system.slice/getty@tty6.service/tty5",
        Ok("getty@tty6.service"),
    );
    one("sadfdsafsda", Err(Errno::ENXIO));
    one(
        "/system.slice/getty####@tty6.service/xxx",
        Err(Errno::ENXIO),
    );
    one(
        "/system.slice/system-waldo.slice/foobar.service/sdfdsaf",
        Ok("foobar.service"),
    );
    one(
        "/system.slice/system-waldo.slice/_cpu.service/sdfdsaf",
        Ok("cpu.service"),
    );
    one(
        "/user.slice/user-1000.slice/user@1000.service/server.service",
        Ok("user@1000.service"),
    );
    one(
        "/user.slice/user-1000.slice/user@.service/server.service",
        Err(Errno::ENXIO),
    );
}

#[test]
fn path_get_unit_full() {
    let one = |path: &str, expected: Result<(&str, Option<&str>)>| {
        let expected = expected.map(|(u, s)| (u.to_owned(), s.map(str::to_owned)));
        assert_eq!(cg_path_get_unit_full(path), expected, "{path}");
    };
    one(
        "/system.slice/foobar.service/sdfdsaf",
        Ok(("foobar.service", Some("sdfdsaf"))),
    );
    one(
        "/system.slice/foobar.service//sdfdsaf",
        Ok(("foobar.service", Some("sdfdsaf"))),
    );
    one(
        "/system.slice/foobar.service/sdfdsaf/",
        Ok(("foobar.service", Some("sdfdsaf"))),
    );
    one(
        "/system.slice/foobar.service//sdfdsaf/",
        Ok(("foobar.service", Some("sdfdsaf"))),
    );
    one(
        "/system.slice/foobar.service//sdfdsaf//",
        Ok(("foobar.service", Some("sdfdsaf"))),
    );
    one(
        "/system.slice/foobar.service/sdfdsaf/urks",
        Ok(("foobar.service", Some("sdfdsaf/urks"))),
    );
    one(
        "/system.slice/foobar.service//sdfdsaf//urks",
        Ok(("foobar.service", Some("sdfdsaf/urks"))),
    );
    one(
        "/system.slice/foobar.service/sdfdsaf/urks/",
        Ok(("foobar.service", Some("sdfdsaf/urks"))),
    );
    one(
        "/system.slice/foobar.service//sdfdsaf//urks//",
        Ok(("foobar.service", Some("sdfdsaf/urks"))),
    );
    one("/system.slice/foobar.service", Ok(("foobar.service", None)));
    one(
        "/system.slice/foobar.service/",
        Ok(("foobar.service", None)),
    );
    one(
        "/system.slice/foobar.service//",
        Ok(("foobar.service", None)),
    );
    one("/system.slice/", Err(Errno::ENXIO));
    one("/system.slice/piff", Err(Errno::ENXIO));
    one("/system.service/piff", Ok(("system.service", Some("piff"))));
    one(
        "//system.service//piff",
        Ok(("system.service", Some("piff"))),
    );
}

#[test]
fn path_get_unit_path() {
    let one =
        |path: &str, expected| assert_eq!(cg_path_get_unit_path(path), owned(expected), "{path}");
    one(
        "/system.slice/foobar.service/sdfdsaf",
        Ok("/system.slice/foobar.service"),
    );
    one(
        "/system.slice/getty@tty5.service",
        Ok("/system.slice/getty@tty5.service"),
    );
    one(
        "/system.slice/getty@tty5.service/aaa/bbb",
        Ok("/system.slice/getty@tty5.service"),
    );
    one(
        "/system.slice/getty@tty5.service/",
        Ok("/system.slice/getty@tty5.service"),
    );
    one(
        "/system.slice/getty@tty6.service/tty5",
        Ok("/system.slice/getty@tty6.service"),
    );
    one("sadfdsafsda", Err(Errno::ENXIO));
    one(
        "/system.slice/getty####@tty6.service/xxx",
        Err(Errno::ENXIO),
    );
    one(
        "/system.slice/system-waldo.slice/foobar.service/sdfdsaf",
        Ok("/system.slice/system-waldo.slice/foobar.service"),
    );
    one(
        "/system.slice/system-waldo.slice/_cpu.service/sdfdsaf",
        Ok("/system.slice/system-waldo.slice/_cpu.service"),
    );
    one(
        "/system.slice/system-waldo.slice/_cpu.service",
        Ok("/system.slice/system-waldo.slice/_cpu.service"),
    );
    one(
        "/user.slice/user-1000.slice/user@1000.service/server.service",
        Ok("/user.slice/user-1000.slice/user@1000.service"),
    );
    one(
        "/user.slice/user-1000.slice/user@.service/server.service",
        Err(Errno::ENXIO),
    );
    one(
        "/user.slice/_user-1000.slice/user@1000.service/foobar.slice/foobar@pie.service",
        Ok("/user.slice/_user-1000.slice/user@1000.service"),
    );
    one(
        "/_session-2.scope/_foobar@pie.service/pa/po",
        Ok("/_session-2.scope"),
    );
}

#[test]
fn path_get_user_unit() {
    let one =
        |path: &str, expected| assert_eq!(cg_path_get_user_unit(path), owned(expected), "{path}");
    one(
        "/user.slice/user-1000.slice/session-2.scope/foobar.service",
        Ok("foobar.service"),
    );
    one(
        "/user.slice/user-1000.slice/session-2.scope/waldo.slice/foobar.service",
        Ok("foobar.service"),
    );
    one(
        "/user.slice/user-1002.slice/session-2.scope/foobar.service/waldo",
        Ok("foobar.service"),
    );
    one(
        "/user.slice/user-1000.slice/session-2.scope/foobar.service/waldo/uuuux",
        Ok("foobar.service"),
    );
    one(
        "/user.slice/user-1000.slice/session-2.scope/waldo/waldo/uuuux",
        Err(Errno::ENXIO),
    );
    one(
        "/user.slice/user-1000.slice/session-2.scope/foobar@pie.service/pa/po",
        Ok("foobar@pie.service"),
    );
    one(
        "/session-2.scope/foobar@pie.service/pa/po",
        Ok("foobar@pie.service"),
    );
    one(
        "/xyz.slice/xyz-waldo.slice/session-77.scope/foobar@pie.service/pa/po",
        Ok("foobar@pie.service"),
    );
    one("/meh.service", Err(Errno::ENXIO));
    one("/session-3.scope/_cpu.service", Ok("cpu.service"));
    one(
        "/user.slice/user-1000.slice/user@1000.service/server.service",
        Ok("server.service"),
    );
    one(
        "/user.slice/user-1000.slice/user@1000.service/foobar.slice/foobar@pie.service",
        Ok("foobar@pie.service"),
    );
    one(
        "/user.slice/user-1000.slice/user@.service/server.service",
        Err(Errno::ENXIO),
    );
    one(
        "/capsule.slice/capsule@test.service/app.slice/run-p9-i1.service",
        Ok("run-p9-i1.service"),
    );
    one(
        "/capsule.slice/capsule@usr-joe.service/foo.slice/foo-bar.slice/run-p9-i1.service",
        Ok("run-p9-i1.service"),
    );
    one(
        "/capsule.slice/capsule@#.service/foo.slice/foo-bar.slice/run-p9-i1.service",
        Err(Errno::ENXIO),
    );
}

#[test]
fn path_get_session() {
    let one =
        |path: &str, expected| assert_eq!(cg_path_get_session(path), owned(expected), "{path}");
    one(
        "/user.slice/user-1000.slice/session-2.scope/foobar.service",
        Ok("2"),
    );
    one("/session-3.scope", Ok("3"));
    one("/session-.scope", Err(Errno::ENXIO));
    one("", Err(Errno::ENXIO));
}

#[test]
fn path_get_slice() {
    let one = |path: &str, expected| assert_eq!(cg_path_get_slice(path), owned(expected), "{path}");
    one("/user.slice", Ok("user.slice"));
    one("/foobar", Ok(SPECIAL_ROOT_SLICE));
    one("/user.slice/user-waldo.slice", Ok("user-waldo.slice"));
    one("", Ok(SPECIAL_ROOT_SLICE));
    one("foobar", Ok(SPECIAL_ROOT_SLICE));
    one("foobar.slice", Ok("foobar.slice"));
    one("foo.slice/foo-bar.slice/waldo.service", Ok("foo-bar.slice"));
    one(
        "/capsule.slice/capsule@test.service/app.slice/run-p9-i1.service",
        Ok("capsule.slice"),
    );
}

#[test]
fn path_get_user_slice() {
    let one =
        |path: &str, expected| assert_eq!(cg_path_get_user_slice(path), owned(expected), "{path}");
    one("/user.slice", Err(Errno::ENXIO));
    one("/foobar", Err(Errno::ENXIO));
    one("/user.slice/user-waldo.slice", Err(Errno::ENXIO));
    one("", Err(Errno::ENXIO));
    one("foobar", Err(Errno::ENXIO));
    one("foobar.slice", Err(Errno::ENXIO));
    one("foo.slice/foo-bar.slice/waldo.service", Err(Errno::ENXIO));
    one(
        "foo.slice/foo-bar.slice/user@1000.service",
        Ok(SPECIAL_ROOT_SLICE),
    );
    one(
        "foo.slice/foo-bar.slice/user@1000.service/",
        Ok(SPECIAL_ROOT_SLICE),
    );
    one(
        "foo.slice/foo-bar.slice/user@1000.service///",
        Ok(SPECIAL_ROOT_SLICE),
    );
    one(
        "foo.slice/foo-bar.slice/user@1000.service/waldo.service",
        Ok(SPECIAL_ROOT_SLICE),
    );
    one(
        "foo.slice/foo-bar.slice/user@1000.service/piep.slice/foo.service",
        Ok("piep.slice"),
    );
    one(
        "/foo.slice//foo-bar.slice/user@1000.service/piep.slice//piep-pap.slice//foo.service",
        Ok("piep-pap.slice"),
    );
    one(
        "/capsule.slice/capsule@test.service/app.slice/run-p9-i1.service",
        Ok("app.slice"),
    );
    one(
        "/capsule.slice/capsule@usr-joe.service/app.slice/run-p9-i1.service",
        Ok("app.slice"),
    );
    one(
        "/capsule.slice/capsule@usr-joe.service/foo.slice/foo-bar.slice/run-p9-i1.service",
        Ok("foo-bar.slice"),
    );
}

#[test]
fn slice_to_path() {
    let one = |path: &str, expected| assert_eq!(cg_slice_to_path(path), owned(expected), "{path}");
    one("foobar.slice", Ok("foobar.slice"));
    one("foobar-waldo.slice", Ok("foobar.slice/foobar-waldo.slice"));
    one("foobar-waldo.service", Err(Errno::EINVAL));
    one(SPECIAL_ROOT_SLICE, Ok(""));
    one("--.slice", Err(Errno::EINVAL));
    one("-", Err(Errno::EINVAL));
    one("-foo-.slice", Err(Errno::EINVAL));
    one("-foo.slice", Err(Errno::EINVAL));
    one("foo-.slice", Err(Errno::EINVAL));
    one("foo--bar.slice", Err(Errno::EINVAL));
    one("foo.slice/foo--bar.slice", Err(Errno::EINVAL));
    one("a-b.slice", Ok("a.slice/a-b.slice"));
    one(
        "a-b-c-d-e.slice",
        Ok("a.slice/a-b.slice/a-b-c.slice/a-b-c-d.slice/a-b-c-d-e.slice"),
    );
    one("foobar@.slice", Err(Errno::EINVAL));
    one("foobar@waldo.slice", Err(Errno::EINVAL));
    one("foobar@waldo.service", Err(Errno::EINVAL));
    one("-foo@-.slice", Err(Errno::EINVAL));
    one("-foo@.slice", Err(Errno::EINVAL));
    one("foo@-.slice", Err(Errno::EINVAL));
    one("foo@@bar.slice", Err(Errno::EINVAL));
    one("foo.slice/foo@@bar.slice", Err(Errno::EINVAL));
}

#[test]
fn path_get_owner_uid() {
    assert_eq!(
        cg_path_get_owner_uid("/user.slice/user-1000.slice/session-2.scope/foobar.service"),
        Ok(1000)
    );
    assert_eq!(
        cg_path_get_owner_uid("/user.slice/user-1006.slice"),
        Ok(1006)
    );
    assert_eq!(cg_path_get_owner_uid(""), Err(Errno::ENXIO));
}

#[test]
fn all_processes() {
    if !booted() {
        return;
    }
    cg_get_root_path().unwrap();
    for de in std::fs::read_dir("/proc").unwrap() {
        let Some(pid) = de
            .unwrap()
            .file_name()
            .to_str()
            .and_then(|n| n.parse().ok())
        else {
            continue;
        };
        let Ok(pid) = pidref_set_pid(pid) else {
            continue;
        };
        if pidref_is_kernel_thread(&pid) != Ok(false) {
            continue;
        }
        let path = match cg_pidref_get_path(&pid) {
            Err(Errno::ESRCH) => continue,
            r => r.unwrap(),
        };
        if path.trim_start_matches('/').starts_with('.') {
            continue;
        }
        fn check<T>(r: Result<T>, allowed: &[Errno]) {
            if let Err(e) = r {
                assert!(e == Errno::ESRCH || allowed.contains(&e), "{e}");
            }
        }
        check(cg_pid_get_path_shifted(pid.pid, None), &[]);
        check(cg_pidref_get_unit(&pid), &[Errno::ENXIO]);
        check(cg_pid_get_slice(pid.pid), &[Errno::ENXIO]);
        check(cg_pidref_get_owner_uid(&pid), &[Errno::ENXIO]);
        check(cg_pidref_get_session(&pid), &[Errno::ENXIO]);
        check(cg_pid_get_user_unit(pid.pid), &[Errno::ENXIO]);
        check(
            cg_pid_get_machine_name(pid.pid),
            &[Errno::ENXIO, Errno::ENOENT],
        );
    }
}

#[test]
fn escape() {
    let one = |s: &str, expected: &str| {
        let b = cg_escape(s).unwrap();
        assert_eq!(b, expected);
        assert_eq!(cg_unescape(&b), s);
        assert!(filename_is_valid(&b));
        assert!(!cg_needs_escape(s) || b.starts_with('_'));
    };
    one("foobar", "foobar");
    one(".foobar", "_.foobar");
    one("foobar.service", "foobar.service");
    one("cgroup.service", "_cgroup.service");
    one("tasks", "_tasks");
    one("cpu.service", "_cpu.service");
    one("_foobar", "__foobar");
    one("", "_");
    one("_", "__");
    one(".", "_.");
    assert_eq!(cg_escape("foo/bar"), Err(Errno::EINVAL));
}

#[test]
fn split_spec() {
    let one = |spec: &str, controller: Option<&str>, path: Option<&str>| {
        assert_eq!(
            cg_split_spec(spec),
            Ok((controller.map(str::to_owned), path.map(str::to_owned))),
            "{spec}"
        );
    };
    one("foobar:/", Some("foobar"), Some("/"));
    one("foobar:", Some("foobar"), None);
    one("foobar", Some("foobar"), None);
    one(":///", Some(""), Some("/"));
    one(":", Some(""), None);
    one("", None, None);
    one("fo/obar:/", Some("fo/obar"), Some("/"));
    one("/", None, Some("/"));
    assert_eq!(cg_split_spec("foobar:asdfd"), Err(Errno::EINVAL));
    assert_eq!(cg_split_spec("foobar:///../"), Err(Errno::EINVAL));
}

#[test]
fn shift_path() {
    let one = |raw: &str, root: &str, shifted: &str| {
        assert_eq!(cg_shift_path(raw, Some(root)), Ok(shifted))
    };
    one("/foobar/waldo", "/", "/foobar/waldo");
    one("/foobar/waldo", "", "/foobar/waldo");
    one("/foobar/waldo", "/foobar", "/waldo");
    one("/foobar/waldo", "/hogehoge", "/foobar/waldo");
}

#[test]
fn mask() {
    let all = "cpu cpuacct cpuset io blkio memory devices pids bpf-firewall bpf-devices bpf-foreign \
               bpf-socket-bind bpf-restrict-network-interfaces bpf-bind-network-interface";
    assert_eq!(cg_mask_to_string(CGroupMask::all()).as_deref(), Some(all));
    assert_eq!(cg_mask_from_string(all), Ok(CGroupMask::all()));
    assert_eq!(cg_mask_to_string(CGroupMask::empty()), None);
    assert_eq!(
        cg_mask_from_string(" cpu  hugetlb pids "),
        Ok(CGroupMask::CPU | CGroupMask::PIDS)
    );
    for c in CGroupController::ALL {
        assert_eq!(cg_mask_from_string(c.as_str()), Ok(c.mask()));
        assert!(
            CGroupMask::from_name(&c.as_str().to_uppercase().replace('-', "_")) == Some(c.mask())
        );
    }
    if booted() && unified() {
        assert!(CGroupMask::V2.contains(cg_mask_supported().unwrap()));
    }
}

#[test]
fn get_keyed_attribute() {
    if !unified() {
        return;
    }
    let get = |keys: &[&str; 1]| cg_get_keyed_attribute("/init.scope", "cpu.stat", keys);
    match cg_get_keyed_attribute("/init.scope", "no_such_file", &["no_such_attr"]) {
        Err(Errno::EACCES | Errno::EPERM) => return,
        r => assert_eq!(r, Err(Errno::ENOENT)),
    }
    if access("/sys/fs/cgroup/init.scope/cpu.stat", AccessFlags::R_OK).is_err() {
        return;
    }
    assert_eq!(get(&["no_such_attr"]), Err(Errno::ENXIO));
    let [usage] = get(&["usage_usec"]).unwrap();
    assert!(usage.parse::<u64>().unwrap() > 0);
    let get2 = cg_get_keyed_attribute("/init.scope", "cpu.stat", &["usage_usec", "no_such_attr"]);
    assert_eq!(get2, Err(Errno::ENXIO));
    cg_get_keyed_attribute(
        "/init.scope",
        "cpu.stat",
        &["usage_usec", "user_usec", "system_usec"],
    )
    .unwrap();
    cg_get_keyed_attribute(
        "/init.scope",
        "cpu.stat",
        &["system_usec", "user_usec", "usage_usec"],
    )
    .unwrap();
    assert_eq!(cg_is_empty("/init.scope"), Ok(false));
    assert_eq!(cg_is_empty("/no.such.scope"), Ok(true));
    assert_eq!(cg_get_owner("/init.scope"), Ok(0));
    assert_eq!(cg_is_threaded("/init.scope"), Ok(false));
    assert_eq!(cg_is_delegated("/init.scope"), Ok(false));
    let one_of_them = cg_get_attribute_as_uint64("/init.scope", "no_such_file");
    assert_eq!(one_of_them, Err(Errno::ENODATA));
}

#[test]
fn processes_of_a_cgroup() {
    if !unified() {
        return;
    }
    let mut f = cg_enumerate_processes("/init.scope").unwrap();
    let mut pids = Vec::new();
    while let Some(pid) = cg_read_pid(&mut f, CGroupFlags::DONT_SKIP_UNMAPPED).unwrap() {
        pids.push(pid);
    }
    assert!(!booted() || pids.contains(&1));
    let mut d = cg_enumerate_subgroups("/").unwrap();
    let mut names = Vec::new();
    while let Some(name) = cg_read_subgroup(&mut d).unwrap() {
        names.push(name);
    }
    assert!(names.iter().any(|n| n == "init.scope"));
}

#[test]
fn bfq_weight_conversion() {
    for (io, bfq) in [
        (1, 1),
        (50, 50),
        (100, 100),
        (500, 136),
        (5000, 545),
        (10000, 1000),
    ] {
        assert_eq!(bfq_weight(io), bfq);
    }
}

#[test]
fn weight_parse() {
    assert_eq!(cg_weight_parse(""), Ok(CGROUP_WEIGHT_INVALID));
    assert_eq!(cg_weight_parse("0"), Err(Errno::ERANGE));
    assert_eq!(cg_weight_parse("10000"), Ok(10000));
    assert_eq!(cg_weight_parse("10001"), Err(Errno::ERANGE));
    assert_eq!(cg_weight_parse("idle"), Err(Errno::EINVAL));
    assert_eq!(cg_cpu_weight_parse("idle"), Ok(CGROUP_WEIGHT_IDLE));
}

#[test]
fn cgroupid() {
    use std::os::fd::AsFd;
    if !unified() {
        return;
    }
    let fd = cg_path_open("/").unwrap();
    assert_eq!(fd_get_path(fd.as_fd()).as_deref(), Ok("/sys/fs/cgroup"));
    // The inode number of a cgroup is its ID.
    let id = std::fs::metadata("/sys/fs/cgroup").unwrap().ino();
    match cg_cgroupid_open(Some(fd.as_fd()), id) {
        Ok(fd2) => assert_eq!(fd_get_path(fd2.as_fd()).as_deref(), Ok("/sys/fs/cgroup")),
        Err(e) => assert!(
            matches!(
                e,
                Errno::EPERM | Errno::EACCES | Errno::ESTALE | Errno::ENOSYS
            ),
            "{e}"
        ),
    }
}

/// Upstream's test-cgroup-setup.c.
#[test]
fn create_and_attach() {
    if !unified() {
        return;
    }
    in_child(|| {
        let here = cg_pid_get_path_shifted(0, None).unwrap();
        // Somebody else may be running these tests in the same cgroup.
        let pid = std::process::id();
        let test_a = path_simplify(&path_join(&[&here, &format!("/test-a-{pid}")]));
        let test_b = path_simplify(&path_join(&[&here, &format!("/test-b-{pid}")]));
        let test_c = path_join(&[&test_b, "/test-c"]);
        let test_d = path_join(&[&test_b, "/test-d"]);
        let own = || cg_pid_get_path(std::process::id() as i32).unwrap();

        let _ = cg_trim(&test_a, true);
        let _ = cg_trim(&test_b, true);

        match cg_create(&test_a) {
            Err(Errno::EACCES | Errno::EPERM | Errno::EROFS | Errno::ENOENT) => return,
            r => assert_eq!(r, Ok(true)),
        }
        assert_eq!(cg_create(&test_a), Ok(false));
        assert_eq!(cg_create(&test_b), Ok(true));
        assert_eq!(cg_create(&test_c), Ok(true));
        if let Err(e) = cg_attach(&test_b, 0) {
            // We may create cgroups here, but not move processes out of the one we are in.
            assert!(matches!(e, Errno::EACCES | Errno::EPERM), "{e}");
            cg_trim(&test_a, true).unwrap();
            cg_trim(&test_b, true).unwrap();
            return;
        }
        assert_eq!(cg_create_and_attach(&test_b, 0), Ok(false));
        assert_eq!(own(), test_b);
        cg_attach(&test_a, 0).unwrap();
        assert_eq!(own(), test_a);
        assert_eq!(cg_create_and_attach(&test_d, 0), Ok(true));
        assert_eq!(own(), test_d);
        assert_eq!(
            cg_get_path(&test_d, None),
            format!("/sys/fs/cgroup{test_d}")
        );

        assert_eq!(cg_is_empty(&test_a), Ok(true));
        assert_eq!(cg_is_empty(&test_b), Ok(false));
        let kill = |path: &str| cg_kill_recursive(path, 0, CGroupFlags::empty(), None, None);
        assert_eq!(kill(&test_a), Ok(false));
        assert_eq!(kill(&test_b), Ok(true));

        cg_trim(&test_a, true).unwrap();
        assert_eq!(cg_trim(&test_b, true), Err(Errno::EBUSY));
        cg_attach(&here, 0).unwrap();
        cg_trim(&test_b, true).unwrap();
    });
}
