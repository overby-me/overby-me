use super::*;
use crate::env_util::set_unset_env;

/// Runs the test again in a process of its own, where it can change the environment without any
/// other test noticing. Returns true in that process.
fn alone(name: &str) -> bool {
    const MARKER: &str = "SD_BASIC_TEST_ALONE";
    if std::env::var_os(MARKER).is_some() {
        return true;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    let out = command
        .args(["--exact", &format!("path_lookup::tests::{name}")])
        .env(MARKER, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
    false
}

/// Runs `f` with these variables changed, for tests that are [`alone`].
fn with_env<T>(vars: &[(&str, Option<&str>)], f: impl FnOnce() -> T) -> T {
    let saved: Vec<_> = vars.iter().map(|(name, _)| (*name, getenv(name))).collect();
    for (name, value) in vars {
        set_unset_env(name, *value, true).unwrap();
    }
    let r = f();
    for (name, value) in saved {
        set_unset_env(name, value.as_deref(), true).unwrap();
    }
    r
}

const USER: &[(&str, Option<&str>)] = &[
    ("SYSTEMD_UNIT_PATH", None),
    ("HOME", Some("/home/u")),
    ("XDG_CONFIG_HOME", None),
    ("XDG_DATA_HOME", None),
    ("XDG_CONFIG_DIRS", None),
    ("XDG_DATA_DIRS", None),
    ("XDG_RUNTIME_DIR", Some("/run/user/1")),
];

fn search_path(scope: RuntimeScope, value: Option<&str>) -> Result<Vec<String>> {
    let mut env = USER.to_vec();
    env[0].1 = value;
    with_env(&env, || {
        Ok(lookup_paths_init(scope, LookupPathsFlags::empty(), None)?
            .search_path
            .clone())
    })
}

#[test]
fn the_environment_overrides_the_search_path() {
    if !alone("the_environment_overrides_the_search_path") {
        return;
    }
    for scope in RuntimeScope::ALL {
        let usual = search_path(*scope, None).unwrap();
        assert!(usual.len() > 5);
        assert_eq!(search_path(*scope, Some("/tmp/x")).unwrap(), ["/tmp/x"]);
        assert_eq!(search_path(*scope, Some("")).unwrap(), [""; 0]);
        assert_eq!(search_path(*scope, Some(":")).unwrap(), usual);
        assert_eq!(search_path(*scope, Some(":/tmp/x")), Err(Errno::EINVAL));
        assert_eq!(
            search_path(*scope, Some("/tmp/x::/run")),
            Err(Errno::EINVAL)
        );
        let extended = search_path(*scope, Some("/tmp/x:")).unwrap();
        assert_eq!(
            (extended[0].as_str(), &extended[1..]),
            ("/tmp/x", &usual[..])
        );
    }
}

/// As printed by upstream's `systemd-path` in the same environment.
#[test]
fn units_are_looked_for_where_upstream_does() {
    if !alone("units_are_looked_for_where_upstream_does") {
        return;
    }
    assert_eq!(
        strv_join(&search_path(RuntimeScope::System, None).unwrap(), ":"),
        "/etc/systemd/system.control:/run/systemd/system.control:/run/systemd/transient:\
         /run/systemd/generator.early:/etc/systemd/system:/etc/systemd/system.attached:/run/systemd/system:\
         /run/systemd/system.attached:/run/systemd/generator:/usr/local/lib/systemd/system:\
         /usr/lib/systemd/system:/run/systemd/generator.late"
    );
    assert_eq!(
        strv_join(&search_path(RuntimeScope::User, None).unwrap(), ":"),
        "/home/u/.config/systemd/user.control:/run/user/1/systemd/user.control:/run/user/1/systemd/transient:\
         /run/user/1/systemd/generator.early:/home/u/.config/systemd/user:/home/u/.config/systemd/user.attached:\
         /etc/systemd/user:/run/user/1/systemd/user:/run/user/1/systemd/user.attached:/run/systemd/user:\
         /run/user/1/systemd/generator:/home/u/.local/share/systemd/user:/usr/local/share/systemd/user:\
         /usr/share/systemd/user:/usr/local/lib/systemd/user:/usr/lib/systemd/user:\
         /run/user/1/systemd/generator.late"
    );
}

#[test]
fn the_user_search_path_contains_the_global_one_in_order() {
    if !alone("the_user_search_path_contains_the_global_one_in_order") {
        return;
    }
    let global = search_path(RuntimeScope::Global, None).unwrap();
    let user = search_path(RuntimeScope::User, None).unwrap();
    let mut u = user.iter();
    for p in &global {
        assert!(u.any(|q| q == p), "{p} is missing or out of order");
    }
}

#[test]
fn directories_can_be_missing() {
    if !alone("directories_can_be_missing") {
        return;
    }
    let mut env = USER.to_vec();
    env[6].1 = None;
    with_env(&env, || {
        let lp = lookup_paths_init(RuntimeScope::User, LookupPathsFlags::empty(), None).unwrap();
        assert_eq!(
            (&lp.runtime_config, &lp.generator, &lp.transient),
            (&None, &None, &None)
        );
        assert_eq!(
            lp.persistent_config.as_deref(),
            Some("/home/u/.config/systemd/user")
        );

        let lp = lookup_paths_init(
            RuntimeScope::System,
            LookupPathsFlags::EXCLUDE_GENERATED,
            Some("/"),
        )
        .unwrap();
        assert_eq!((&lp.root_dir, &lp.generator), (&None, &None));
        assert_eq!(lp.transient.as_deref(), Some("/run/systemd/transient"));

        let r = lookup_paths_init(
            RuntimeScope::System,
            LookupPathsFlags::empty(),
            Some("/nonexistent/root"),
        );
        assert_eq!(r.err(), Some(Errno::ENOENT));
        let r = lookup_paths_init(RuntimeScope::User, LookupPathsFlags::empty(), Some("/usr"));
        assert_eq!(r.err(), Some(Errno::EINVAL));
    });
}

#[test]
fn the_root_directory_is_part_of_all_paths() {
    if !alone("the_root_directory_is_part_of_all_paths") {
        return;
    }
    let root = mkdtemp_malloc(None).unwrap();
    with_env(USER, || {
        let lp = lookup_paths_init(
            RuntimeScope::System,
            LookupPathsFlags::SPLIT_USR,
            Some(&root),
        )
        .unwrap();
        assert!(lp.search_path.iter().all(|p| p.starts_with(&root)));
        assert!(
            lp.search_path
                .contains(&format!("{root}/lib/systemd/system"))
        );
        assert_eq!(
            lp.runtime_config,
            Some(format!("{root}/run/systemd/system"))
        );
    });
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn a_temporary_directory_for_generators_is_removed() {
    if !alone("a_temporary_directory_for_generators_is_removed") {
        return;
    }
    with_env(USER, || {
        let lp = lookup_paths_init(
            RuntimeScope::System,
            LookupPathsFlags::TEMPORARY_GENERATED,
            None,
        )
        .unwrap();
        let dir = lp.temporary_dir.clone().unwrap();
        assert_eq!(lp.generator_late, Some(format!("{dir}/generator.late")));
        assert!(std::path::Path::new(&dir).is_dir());
        drop(lp);
        assert!(!std::path::Path::new(&dir).exists());
    });
}

#[test]
fn generators_are_looked_for_in_run_first() {
    if !alone("generators_are_looked_for_in_run_first") {
        return;
    }
    let unset = [
        ("SYSTEMD_GENERATOR_PATH", None),
        ("SYSTEMD_ENVIRONMENT_GENERATOR_PATH", None),
    ];
    with_env(&unset, || {
        assert_eq!(
            generator_binary_paths(RuntimeScope::System).unwrap(),
            [
                "/run/systemd/system-generators",
                "/etc/systemd/system-generators",
                "/usr/local/lib/systemd/system-generators",
                "/usr/lib/systemd/system-generators"
            ]
        );
        assert_eq!(
            env_generator_binary_paths(RuntimeScope::User).unwrap()[3],
            "/usr/lib/systemd/user-environment-generators"
        );
    });
    let set = [
        ("SYSTEMD_GENERATOR_PATH", Some("/a")),
        ("SYSTEMD_ENVIRONMENT_GENERATOR_PATH", Some(":/b")),
    ];
    with_env(&set, || {
        assert_eq!(generator_binary_paths(RuntimeScope::User).unwrap(), ["/a"]);
        assert_eq!(
            env_generator_binary_paths(RuntimeScope::User),
            Err(Errno::EINVAL)
        );
    });
}
