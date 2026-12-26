/// For tests that change the whole process or fork. True in a process that runs nothing but the
/// given test; everybody else starts such a process, checks that it succeeded and gets false.
pub fn alone(module: &str, test: &str) -> bool {
    const MARK: &str = "SD_BASIC_TEST_ALONE";
    let name = format!(
        "{}::{test}",
        module.split_once("::").map_or(module, |(_crate, m)| m)
    );
    if std::env::var(MARK).is_ok_and(|m| m == name) {
        return true;
    }
    let o = std::process::Command::new("/proc/self/exe")
        .args([&name, "--exact", "--test-threads=1", "--nocapture"])
        .env(MARK, &name)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&o.stdout);
    // The filter matches nothing if the name is misspelt, which would be a success too.
    assert!(
        o.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&o.stderr)
    );
    false
}

/// Runs `f` in a child that has no other thread and whose descriptors nobody else uses, unlike the
/// process of [`alone`], where the test harness still waits in the main thread.
#[allow(dead_code)]
pub fn forked(f: impl FnOnce()) {
    use nix::sys::wait::{WaitStatus, waitpid};
    use nix::unistd::{ForkResult, fork};

    // SAFETY: the child runs only `f`, and leaves without unwinding into the test harness.
    match unsafe { fork() }.unwrap() {
        ForkResult::Child => {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            unsafe { libc::_exit(r.is_err().into()) }
        }
        ForkResult::Parent { child } => {
            assert_eq!(waitpid(child, None), Ok(WaitStatus::Exited(child, 0)))
        }
    }
}
