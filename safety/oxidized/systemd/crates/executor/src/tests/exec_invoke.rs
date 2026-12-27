use super::*;

fn strings(l: &[&str]) -> Vec<String> {
    l.iter().map(|s| (*s).to_owned()).collect()
}

fn item(path: &str, flags: ExecDirectoryFlags) -> ExecDirectoryItem {
    ExecDirectoryItem {
        path: path.into(),
        flags,
        ..Default::default()
    }
}

/// A service with a state directory `foo`, one below it, and a runtime directory.
fn with_directories(dynamic_user: bool) -> (ExecContext, ExecParameters) {
    let mut c = ExecContext {
        dynamic_user,
        ..Default::default()
    };
    c.directories[ExecDirectoryType::State as usize].items = vec![
        item("foo", ExecDirectoryFlags::empty()),
        item("foo/bar", ExecDirectoryFlags::ONLY_CREATE),
    ];
    let mut runtime = item("run", ExecDirectoryFlags::READ_ONLY);
    runtime.symlinks = strings(&["alias"]);
    c.directories[ExecDirectoryType::Runtime as usize].items = vec![runtime];
    let mut p = ExecParameters::default();
    p.prefix[ExecDirectoryType::State as usize] = Some("/var/lib".into());
    p.prefix[ExecDirectoryType::Runtime as usize] = Some("/run".into());
    (c, p)
}

#[test]
fn directories_become_bind_mounts() {
    let pairs = |c: &ExecContext, p: &ExecParameters| {
        let (mounts, empty) = compile_bind_mounts(c, p, (1, 2));
        let mounts: Vec<_> = mounts
            .into_iter()
            .map(|m| (m.source, m.destination, m.read_only, m.nosuid))
            .collect();
        (mounts, empty)
    };
    let mount = |s: &str, d: &str, ro, nosuid| (s.to_owned(), d.to_owned(), ro, nosuid);

    let (c, p) = with_directories(false);
    let expected = vec![
        mount("/run/run", "/run/run", true, false),
        mount("/var/lib/foo", "/var/lib/foo", false, false),
    ];
    assert_eq!(pairs(&c, &p), (expected, vec![]));

    // The directory of a dynamic user is somewhere else, which has to become accessible.
    let (mut c, p) = with_directories(true);
    let expected = vec![
        mount("/run/run", "/run/run", true, true),
        mount("/var/lib/private/foo", "/var/lib/private/foo", false, true),
    ];
    assert_eq!(pairs(&c, &p), (expected, strings(&["/var/lib/private"])));

    // With a root directory there is no symlink to it.
    c.root_directory = Some("/root".into());
    let expected = vec![
        mount("/run/run", "/run/run", true, true),
        mount("/var/lib/private/foo", "/var/lib/foo", false, true),
    ];
    assert_eq!(pairs(&c, &p), (expected, vec![]));
}

#[test]
fn symlinks_of_directories() {
    let (c, p) = with_directories(true);
    assert_eq!(
        compile_symlinks(&c, &p, false),
        strings(&[
            "/run/run",
            "/run/alias",
            "/var/lib/private/foo",
            "/var/lib/foo"
        ])
    );
    let (c, p) = with_directories(false);
    let os_release = [
        "/run/host/.os-release-stage/os-release",
        "/run/host/os-release",
    ];
    assert_eq!(
        compile_symlinks(&c, &p, true),
        strings(&["/run/run", "/run/alias", os_release[0], os_release[1]])
    );
}

#[test]
fn command_lines() {
    let env = strings(&["FOO=a b", "EMPTY="]);
    let line = |argv: &[&str], flags, shell: Option<&str>| {
        let command = ExecCommand {
            path: "/bin/x".into(),
            argv: strings(argv),
            flags,
            ..Default::default()
        };
        build_command_line(&command, &env, shell).unwrap()
    };
    let none = ExecCommandFlags::empty();
    assert_eq!(
        line(&["x", "${FOO}", "$FOO", "$EMPTY"], none, None),
        ["x", "a b", "a", "b"]
    );
    assert_eq!(
        line(&["x", "$FOO"], ExecCommandFlags::NO_ENV_EXPAND, None),
        ["x", "$FOO"]
    );
    // The shell takes the place of argv[0], and keeps its dash.
    assert_eq!(
        line(&["-sh", "echo", "${FOO}"], none, Some("/bin/zsh")),
        ["-/bin/zsh", "-c", "echo a b"]
    );
    assert_eq!(line(&["sh"], none, Some("/bin/zsh")), ["/bin/zsh"]);
}

#[test]
fn named_descriptors() {
    let mut c = ExecContext {
        std_input: ExecInput::NamedFd,
        std_output: ExecOutput::NamedFd,
        std_error: ExecOutput::NamedFd,
        ..Default::default()
    };
    c.stdio_fdname = [Some("in".into()), Some("out".into()), Some("out".into())];
    let mut p = ExecParameters {
        fds: vec![5, 6, 7],
        fd_names: strings(&["out", "in", "stored"]),
        n_socket_fds: 2,
        n_stashed_fds: 1,
        ..Default::default()
    };
    assert_eq!(
        exec_context_named_iofds(&c, &p),
        Ok([Some(6), Some(5), Some(5)])
    );
    // Stored descriptors do not count.
    p.fd_names = strings(&["out", "x", "in"]);
    assert_eq!(exec_context_named_iofds(&c, &p), Err(Errno::ENOENT));
}

#[test]
fn delegated_namespaces() {
    use libc::{CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWUTS};
    let system = ExecParameters {
        runtime_scope: Some(RuntimeScope::System),
        ..Default::default()
    };
    let user = ExecParameters {
        runtime_scope: Some(RuntimeScope::User),
        ..Default::default()
    };
    let mut c = ExecContext::default();
    assert!(!exec_namespace_is_delegated(&c, &system, true, CLONE_NEWNS));
    assert!(exec_namespace_is_delegated(&c, &user, true, CLONE_NEWNS));

    c.delegate_namespaces = CLONE_NEWNET as u64;
    assert!(exec_namespace_is_delegated(&c, &system, true, CLONE_NEWNET));
    assert!(exec_namespace_is_delegated(&c, &system, true, CLONE_NEWNS));
    assert!(!exec_namespace_is_delegated(
        &c,
        &system,
        true,
        CLONE_NEWUTS
    ));
    // The user namespace comes first then, and nothing is left to be delegated.
    assert!(!exec_namespace_is_delegated(&c, &user, false, CLONE_NEWNET));
    assert_eq!(
        exec_context_get_effective_private_users(&c),
        PrivateUsers::OnlySelf
    );
}
