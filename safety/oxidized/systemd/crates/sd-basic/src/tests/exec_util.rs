use super::*;
use crate::constants::DEFAULT_TIMEOUT_USEC;
use crate::env_util::strv_env_get;
use crate::fs_util::touch;
use alone::alone;
use helpers::TempDir;
use std::os::unix::fs::{PermissionsExt, symlink};

#[path = "alone.rs"]
mod alone;
#[path = "fs_helpers.rs"]
mod helpers;

const FLAGS: ExecDirFlags = ExecDirFlags::PARALLEL.union(ExecDirFlags::IGNORE_ERRORS);

/// Executable unless the text is empty.
fn script(p: &str, text: &str) {
    std::fs::write(p, format!("#!/bin/sh\n{text}")).unwrap();
    std::fs::set_permissions(p, PermissionsExt::from_mode(0o755)).unwrap();
}

/// Checks that everything is called with a descriptor.
struct IgnoreStdout {
    consumed: bool,
}

impl GatherStdout for IgnoreStdout {
    fn generate(&mut self, fd: OwnedFd) -> Result {
        nix::sys::stat::fstat(&fd).map(drop)
    }

    fn collect(&mut self, fd: BorrowedFd) -> Result {
        nix::sys::stat::fstat(fd).map(drop)
    }

    fn consume(&mut self, fd: OwnedFd) -> Result {
        self.consumed = true;
        nix::sys::stat::fstat(&fd).map(drop)
    }
}

fn check_execute_directory(callbacks: Option<&mut dyn GatherStdout>) {
    let (lo, hi) = (TempDir::new(), TempDir::new());
    script(
        &lo.p("/script"),
        "echo 'Executing '$0\ntouch $(dirname $0)/it_works\n",
    );
    script(
        &hi.p("/script2"),
        "echo 'Executing '$0\ntouch $(dirname $0)/it_works2\n",
    );
    script(&hi.p("/overridden"), "echo 'Executing '$0\n");
    for name in ["overridden", "masked", "masked2", "masked2e"] {
        script(
            &lo.p(&format!("/{name}")),
            "echo 'Executing '$0\ntouch $(dirname $0)/failed\n",
        );
    }
    // Masks: a symlink, an empty file, and an empty one that is executable.
    symlink("/dev/null", hi.p("/masked")).unwrap();
    touch(&hi.p("/masked2")).unwrap();
    touch(&hi.p("/masked2e")).unwrap();
    std::fs::set_permissions(hi.p("/masked2e"), PermissionsExt::from_mode(0o755)).unwrap();
    touch(&lo.p("/useless")).unwrap();

    let dirs = [&hi.path, &lo.path];
    assert_eq!(
        execute_directories(
            "test",
            &dirs,
            DEFAULT_TIMEOUT_USEC,
            callbacks,
            &[],
            &[],
            FLAGS
        ),
        Ok(0)
    );
    assert!(std::fs::exists(lo.p("/it_works")).unwrap());
    assert!(std::fs::exists(hi.p("/it_works2")).unwrap());
    for t in [&lo, &hi] {
        assert!(!std::fs::exists(t.p("/failed")).unwrap());
    }
}

#[test]
fn execute_directory() {
    if alone(module_path!(), "execute_directory") {
        let mut ignore = IgnoreStdout { consumed: false };
        check_execute_directory(Some(&mut ignore));
        assert!(ignore.consumed);
        check_execute_directory(None);
    }
}

#[test]
fn execution_order() {
    if !alone(module_path!(), "execution_order") {
        return;
    }
    let (lo, hi) = (TempDir::new(), TempDir::new());
    let output = hi.p("/output");
    let name = format!("echo $(basename $0) >>{output}\n");
    // In no particular order.
    script(&hi.p("/80-foo"), &name);
    script(&lo.p("/90-bar"), &name);
    script(&lo.p("/last"), &name);
    script(
        &lo.p("/30-override"),
        &format!("echo OVERRIDDEN >>{output}\n"),
    );
    script(&hi.p("/30-override"), &name);
    script(&lo.p("/10-masked"), &format!("echo MASKED >>{output}\n"));
    symlink("/dev/null", hi.p("/10-masked")).unwrap();

    // They only run one after the other with callbacks, whatever the flag says.
    let mut ignore = IgnoreStdout { consumed: false };
    let dirs = [&hi.path, &lo.path];
    let r = execute_directories(
        "test",
        &dirs,
        DEFAULT_TIMEOUT_USEC,
        Some(&mut ignore),
        &[],
        &[],
        FLAGS,
    );
    assert_eq!(r, Ok(0));
    assert_eq!(
        std::fs::read_to_string(output).unwrap(),
        "30-override\n80-foo\n90-bar\nlast\n"
    );
}

#[derive(Default)]
struct Gather {
    generated: Vec<String>,
    output: String,
}

impl GatherStdout for Gather {
    fn generate(&mut self, fd: OwnedFd) -> Result {
        let mut s = String::new();
        std::fs::File::from(fd).read_to_string(&mut s).unwrap();
        self.generated.push(s);
        Ok(())
    }

    fn collect(&mut self, fd: BorrowedFd) -> Result {
        loop_write(fd, self.generated.concat())
    }

    fn consume(&mut self, fd: OwnedFd) -> Result {
        std::fs::File::from(fd)
            .read_to_string(&mut self.output)
            .unwrap();
        Ok(())
    }
}

#[test]
fn stdout_gathering() {
    if !alone(module_path!(), "stdout_gathering") {
        return;
    }
    let t = TempDir::new();
    script(&t.p("/10-foo"), "echo a\necho b\necho c\n");
    script(&t.p("/20-bar"), "echo d\n");
    script(&t.p("/30-last"), "sleep 1");
    let mut gather = Gather::default();
    let r = execute_directories(
        "test",
        &[&t.path],
        DEFAULT_TIMEOUT_USEC,
        Some(&mut gather),
        &[],
        &[],
        FLAGS,
    );
    assert_eq!(r, Ok(0));
    assert_eq!(gather.output, "a\nb\nc\nd\n");
    // The other two were called in another process.
    assert!(gather.generated.is_empty());
}

#[test]
fn environment_gathering() {
    if !alone(module_path!(), "environment_gathering") {
        return;
    }
    let t = TempDir::new();
    script(&t.p("/10-foo"), "echo A=23\n");
    // With a substitution from the one before.
    script(&t.p("/20-bar"), "echo A=22:$A\n\n\n");
    // Overwrites a variable, has invalid entries, and no newline at the end.
    script(
        &t.p("/30-last"),
        "echo A=$A:24\necho B=12\necho C=000\necho C=001\necho unset A\necho unset A=\necho unset A=B\n\
        echo unset \necho A B=C\necho A\necho PATH=$PATH:/no/such/file",
    );
    // Without any PATH the shell would use one of its own.
    set_unset_env("PATH", Some("no-sh-built-in-path"), true).unwrap();
    let run = |env: Vec<String>| {
        let envp = env.clone();
        let mut gather = GatherEnvironment(env);
        let r = execute_directories(
            "test",
            &[&t.path],
            DEFAULT_TIMEOUT_USEC,
            Some(&mut gather),
            &[],
            &envp,
            FLAGS,
        );
        assert_eq!(r, Ok(0));
        ["A", "B", "C", "PATH"].map(|n| strv_env_get(&gather.0, n).unwrap().to_owned())
    };
    assert_eq!(
        run(Vec::new()),
        ["22:23:24", "12", "001", "no-sh-built-in-path:/no/such/file"]
    );
    let path = "/usr/local/bin:/usr/bin";
    assert_eq!(
        run(vec![format!("PATH={path}")]),
        ["22:23:24", "12", "001", &format!("{path}:/no/such/file")]
    );
}

#[test]
fn error_catching() {
    if !alone(module_path!(), "error_catching") {
        return;
    }
    let t = TempDir::new();
    script(&t.p("/10-foo"), "echo a\necho b\necho c\n");
    script(&t.p("/20-bar"), "exit 42\n");
    script(&t.p("/30-last"), "exit 12");
    let run = |flags| {
        execute_directories(
            "test",
            &[&t.path],
            DEFAULT_TIMEOUT_USEC,
            None,
            &[],
            &[],
            flags,
        )
    };
    // That of the first one that failed.
    assert_eq!(run(ExecDirFlags::empty()), Ok(42));
    assert_eq!(run(ExecDirFlags::IGNORE_ERRORS), Ok(0));
}

#[test]
fn exec_command_flags() {
    use ExecCommandFlags as F;
    let flags = F::NO_ENV_EXPAND | F::NO_SETUID | F::IGNORE_FAILURE;
    assert_eq!(
        exec_command_flags_from_strv(&["no-env-expand", "no-setuid", "ignore-failure"]),
        Ok(flags)
    );
    let invalid = [
        "no-env-expand",
        "no-setuid",
        "nonexistent-option",
        "ignore-failure",
    ];
    assert_eq!(exec_command_flags_from_strv(&invalid), Err(Errno::EINVAL));

    let names = exec_command_flags_to_strv(F::NO_ENV_EXPAND | F::IGNORE_FAILURE).unwrap();
    assert_eq!(names, ["ignore-failure", "no-env-expand"]);
    assert!(exec_command_flags_to_strv(F::empty()).unwrap().is_empty());
    assert_eq!(
        exec_command_flags_to_strv(F::from_bits_retain(1 << 20)),
        Err(Errno::EINVAL)
    );
}
