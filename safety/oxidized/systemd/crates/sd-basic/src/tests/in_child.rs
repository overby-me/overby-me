//! For tests that change state of the whole process, like its environment.

const MARKER: &str = "SD_BASIC_TEST_CHILD";

/// Runs the test that contains the closure again in a process of its own, and there the closure.
/// Merely forking would leave the locks of other threads locked forever.
#[allow(
    dead_code,
    reason = "some of the modules with this file only want the other one"
)]
pub fn in_child<F: FnOnce()>(f: F) {
    in_child_of(std::any::type_name::<F>(), f);
}

/// The same for helpers around [`in_child`], with the type name of a closure in the test itself.
pub fn in_child_of(closure: &str, f: impl FnOnce()) {
    if std::env::var_os(MARKER).is_some() {
        return f();
    }
    // A wrapper like AssertUnwindSafe<...> does not matter.
    let closure = closure.rsplit('<').next().unwrap();
    let (path, _) = closure.split_once("::{{closure}}").unwrap();
    let (_, test) = path.split_once("::").unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(MARKER, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("1 passed"), "there is no test {test}");
}
