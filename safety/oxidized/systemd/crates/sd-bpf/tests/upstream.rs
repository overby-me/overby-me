//! Three of the kernel's selftests for BPF, unchanged: `$LIBBPF_TESTS` is what `unit-tests/libbpf.nix` builds. They run with libbpf alone, and with the
//! functions of `examples/libbpf_interface.rs` before it. They need root, and a kernel that nobody minds about.

use std::path::PathBuf;
use std::process::{Command, Stdio};

/// The program, one of its parts, and whether that is about more than the kernel
const TESTS: &[(&str, Option<&str>, bool)] = &[
    ("ringbuf", Some("ringbuf"), true),
    ("ringbuf", Some("ringbuf_n"), true),
    ("ringbuf", Some("ringbuf_map_key"), true),
    // Only opens the ring buffer
    ("ringbuf", Some("ringbuf_write"), true),
    // Does not read from it
    ("ringbuf", Some("ringbuf_overwrite_mode"), false),
    ("ringbuf_multi", None, true),
    ("cgroup_link", None, true),
];

fn run(program: &str, part: Option<&str>, preload: Option<&PathBuf>) {
    let tests = PathBuf::from(std::env::var_os("LIBBPF_TESTS").expect("$LIBBPF_TESTS is not set"));
    let mut c = Command::new("timeout");
    c.arg("60").arg(tests.join("bin").join(program)).args(part);
    c.env_remove("LD_LIBRARY_PATH");
    c.envs(preload.map(|p| ("LD_PRELOAD", p)));
    let output = c.stdin(Stdio::null()).output().unwrap();
    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(
        output.status.success() && text.contains(":PASS:") && !text.contains(":FAIL:"),
        "{program} {part:?} with {preload:?}: {}\n{text}",
        output.status
    );
}

/// `cgroup_link` counts all programs for its cgroups, also those that the service manager has for the root.
fn no_other_programs() {
    let mut c = Command::new("systemctl");
    c.args(["set-property", "--runtime", "--"]);
    c.args(["-.slice", "IPAccounting=no"]);
    assert!(c.status().unwrap().success());
}

#[test]
#[ignore = "needs $LIBBPF_TESTS, root and BPF"]
fn libbpf() {
    no_other_programs();
    for (program, part, _) in TESTS {
        run(program, *part, None);
    }
}

#[test]
#[ignore = "needs $LIBBPF_TESTS, root and BPF"]
fn ours() {
    no_other_programs();
    let exe = std::env::current_exe().unwrap();
    let library = "examples/liblibbpf_interface.so";
    let library = exe
        .ancestors()
        .map(|d| d.join(library))
        .find(|p| p.exists());
    let library = library.expect("build the example first");
    for (program, part, _) in TESTS.iter().filter(|(_, _, applies)| *applies) {
        run(program, *part, Some(&library));
    }
}
