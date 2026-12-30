//! p11-kit's own tests, unchanged. `$P11KIT_TESTS` is what `unit-tests/p11-kit.nix` builds: the programs load `libp11-kit.so.0`, which is p11-kit's or the
//! one of `examples/p11_kit_interface.rs`. A process for each case, since one that wants a function that is not there ends the program.
//!
//! A case that does not apply is here with the reason, and has to fail: this way no list is longer than it should be.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const GROUPS: &[(&str, &[&str])] = &[
    ("functions of PKCS#11 that systemd does not call", FUNCTIONS),
    (
        "only slots with a token, which systemd does not ask for",
        &["test_get_slot_list"],
    ),
    (
        "mechanisms of the mock, where RSA and ECDH are all there is",
        &[
            "test_decrypt",
            "test_decrypt_digest",
            "test_decrypt_verify",
            "test_derive_key",
            "mechanism-unsupported",
        ],
    ),
    (
        "attributes that consist of attributes",
        &["test_get_wrap_template"],
    ),
    (
        "version 3 of PKCS#11",
        &[
            "test_login_user",
            "test_session_cancel",
            "test_message_encrypt",
            "test_message_decrypt",
            "test_message_sign",
            "test_message_verify",
        ],
    ),
];

const FUNCTIONS: &[&str] = &[
    "test_get_mechanism_list",
    "test_init_token",
    "test_wait_for_slot_event",
    "test_init_pin",
    "test_set_pin",
    "test_operation_state",
    "test_login_logout",
    "test_set_attribute_value",
    "test_set_wrap_template",
    "test_create_object",
    "test_create_object_private",
    "test_copy_object",
    "test_copy_object_private",
    "test_get_object_size",
    "test_encrypt",
    "test_digest",
    "test_sign",
    "test_sign_recover",
    "test_verify",
    "test_verify_recover",
    "test_digest_encrypt",
    "test_sign_encrypt",
    "test_generate_key",
    "test_generate_key_pair",
    "test_wrap_key",
    "test_unwrap_key",
    "test_random",
];

/// The client of p11-kit does these without the other side. Ours has none of them.
const ONLY_CLIENT: (&str, &[&str]) = (
    "functions that p11-kit's client has by itself",
    &[
        "test_close_all_sessions",
        "test_get_function_status",
        "test_cancel_function",
    ],
);
const FORK: (&str, &[&str]) = (
    "C_Initialize() in a child of the process",
    &["fork-and-reinitialize"],
);

const NOBODY: u32 = 65534;

struct Setup {
    root: PathBuf,
    tests: PathBuf,
}

fn find(what: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let path = exe.ancestors().map(|d| d.join(what)).find(|p| p.exists());
    path.unwrap_or_else(|| panic!("{what} is not there, build it first"))
}

fn last(case: &str) -> &str {
    case.rsplit('/').next().unwrap()
}

impl Setup {
    fn new(name: &str) -> Self {
        let tests =
            PathBuf::from(std::env::var_os("P11KIT_TESTS").expect("$P11KIT_TESTS is not set"));
        let root = std::env::temp_dir().join(format!("p11-kit-{name}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("lib")).unwrap();
        let ours = find("examples/libp11_kit_interface.so");
        std::os::unix::fs::symlink(ours, root.join("lib/libp11-kit.so.0")).unwrap();
        if nix::unistd::geteuid().is_root() {
            std::os::unix::fs::chown(&root, Some(NOBODY), Some(NOBODY)).unwrap();
        }
        Self { root, tests }
    }

    fn library(&self, ours: bool) -> (&'static str, OsString) {
        let d = if ours {
            self.root.join("lib")
        } else {
            self.tests.join("lib")
        };
        ("LD_LIBRARY_PATH", d.into())
    }

    fn command(&self, program: &str, environment: &[(&str, OsString)]) -> Command {
        let mut c = Command::new("timeout");
        c.arg("20").arg(self.tests.join("bin").join(program));
        // p11-kit reads no configuration of the user if that is root.
        if nix::unistd::geteuid().is_root() {
            c.uid(NOBODY).gid(NOBODY);
        }
        c.env("LC_ALL", "C")
            .env("TMPDIR", &self.root)
            .env(
                "P11_KIT_TEST_FIXTURES",
                self.tests.join("src/p11-kit/fixtures"),
            )
            .env("P11_KIT_TEST_MODULES", self.tests.join("build/p11-kit"))
            .envs(environment.iter().map(|(n, v)| (n, v)))
            .stdin(Stdio::null());
        c
    }

    /// All cases, as the program says with p11-kit's library
    fn cases(&self, program: &str) -> Vec<String> {
        let output = self
            .command(program, &[self.library(false)])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let name = |l: &str| {
            let l = l.strip_prefix("not ").unwrap_or(l).strip_prefix("ok ")?;
            Some(l.split_once(' ')?.1.to_owned())
        };
        let cases: Vec<_> = text.lines().filter_map(name).collect();
        assert!(!cases.is_empty(), "{program}: {text}");
        cases
    }

    /// The output if it has failed
    fn run(
        &self,
        program: &str,
        case: &str,
        environment: &[(&str, OsString)],
    ) -> Result<(), String> {
        let output = self
            .command(program, environment)
            .arg(case)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        if output.status.success() && text.lines().any(|l| l == format!("ok 1 {case}")) {
            return Ok(());
        }
        Err(format!("{text}{}", String::from_utf8_lossy(&output.stderr)))
    }

    /// Runs all cases of a program. `absent` are the reasons why some do not apply, in addition to [`GROUPS`]. If there is a file that a case leaves
    /// behind when it has called ours, those without it do not count. `expected` is how many cases there are, and how many apply.
    fn check(
        &self,
        what: &str,
        program: &str,
        environment: &[(&str, OsString)],
        absent: &[(&str, &[&str])],
        trace: Option<&Path>,
        expected: [usize; 2],
    ) {
        let cases = self.cases(program);
        let mut wrong = Vec::new();
        let (mut apply, mut never) = (0, 0);
        for case in &cases {
            let name = last(case);
            let reason = GROUPS
                .iter()
                .chain(absent)
                .find(|(_, names)| names.contains(&name));
            let result = self.run(program, case, environment);
            let called = trace.is_none_or(|t| std::fs::remove_file(t).is_ok());
            match (reason, result) {
                (Some((reason, _)), Ok(())) => {
                    wrong.push(format!("{case} passes, though it is about {reason}"));
                }
                (Some(_), Err(_)) => {}
                (None, Err(output)) => wrong.push(format!("{case}: {output}")),
                (None, Ok(())) if called => apply += 1,
                (None, Ok(())) => never += 1,
            }
        }
        println!(
            "{what}, {program}: {} cases, {apply} apply and pass, {never} never call it, {} wrong",
            cases.len(),
            wrong.len()
        );
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        assert_eq!([cases.len(), apply], expected, "{what}, {program}");
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// What this arrangement does to the programs. These fail for reasons of their own, two of them with the programs of p11-kit's build as well.
#[test]
#[ignore = "needs $P11KIT_TESTS"]
fn original() {
    /// They want what an earlier case in the same process has left behind.
    const NOT_ALONE: &[&str] = &["/modules/trust-flags", "/init/test_initalize_fail"];
    /// They look for the last message in the program, which has another copy of that variable than the library.
    const MESSAGES: &[&str] = &[
        "/conf/test_parse_fail_missing",
        "/conf/test_load_globals_system_sets_invalid",
        "/conf/test_load_globals_user_sets_invalid",
        "/conf/test_load_modules_merge",
        "/conf/test_load_modules_no_user",
        "/conf/test_load_modules_user_none",
    ];
    let s = Setup::new("original");
    let environment = [s.library(false)];
    let programs: BTreeSet<_> = std::fs::read_dir(s.tests.join("bin"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    let (mut n, mut failed) = (0, Vec::new());
    for program in programs {
        let cases = s.cases(&program);
        n += cases.len();
        failed.extend(
            cases
                .into_iter()
                .filter(|c| s.run(&program, c, &environment).is_err()),
        );
    }
    println!(
        "p11-kit with its own library: {n} cases, {} fail alone",
        failed.len()
    );
    assert_eq!(n, 682);
    failed.sort();
    let mut expected = [NOT_ALONE, MESSAGES].concat();
    expected.sort_unstable();
    assert_eq!(failed, expected);
}

#[test]
#[ignore = "needs $P11KIT_TESTS"]
fn uris() {
    let s = Setup::new("uris");
    let absent: &[(&str, &[&str])] = &[
        (
            "matching of modules, slots and objects",
            &[
                "test_uri_build_with_slot_info",
                "test_uri_match_module",
                "test_uri_match_version",
                "test_uri_match_attributes",
            ],
        ),
        (
            "changing a URI in ways that nobody does",
            &[
                "test_uri_get_set_attribute",
                "test_uri_get_set_attributes",
                "vendor-query",
            ],
        ),
    ];
    s.check(
        "ours",
        "test-uri",
        &[s.library(true)],
        absent,
        None,
        [55, 48],
    );
}

#[test]
#[ignore = "needs $P11KIT_TESTS"]
fn modules() {
    let s = Setup::new("modules");
    let absent: &[(&str, &[&str])] = &[
        (
            "asking for the file or the flags of a module",
            &[
                "test_filename",
                "test_module_flags",
                "trusted-only",
                "trust-flags",
            ],
        ),
        (
            "asking for the settings of all modules",
            &["test_config_option"],
        ),
        (
            "initializing modules of one's own",
            &["already-initialized"],
        ),
    ];
    s.check(
        "ours",
        "test-modules",
        &[s.library(true)],
        absent,
        None,
        [12, 6],
    );
}

/// The two ends of `remote:`, once with p11-kit's client or program, and once with both of ours.
#[test]
#[ignore = "needs $P11KIT_TESTS"]
fn transport() {
    let s = Setup::new("transport");
    let host =
        std::env::var_os("SYSTEMD_DRIVER_HOST_PATH").expect("$SYSTEMD_DRIVER_HOST_PATH is not set");
    let host = ("DRIVER_HOST", host);
    for (program, n, with_c, with_ours) in [
        ("test-transport", 51, 18, 14),
        ("test-transport3", 56, 17, 13),
    ] {
        s.check(
            "libp11-kit and systemd-driver-host",
            program,
            &[s.library(false), host.clone()],
            &[],
            None,
            [n, with_c],
        );
        s.check(
            "ours and p11-kit remote",
            program,
            &[s.library(true)],
            &[ONLY_CLIENT, FORK],
            None,
            [n, with_ours],
        );
        s.check(
            "ours and systemd-driver-host",
            program,
            &[s.library(true), host.clone()],
            &[ONLY_CLIENT, FORK],
            None,
            [n, with_ours],
        );
    }
}

/// Requests that p11-kit's client has made, given to our server directly
#[test]
#[ignore = "needs $P11KIT_TESTS"]
fn rpc() {
    let s = Setup::new("rpc");
    let trace = s.root.join("trace");
    let environment = [
        s.library(false),
        ("LD_PRELOAD", find("examples/libp11_rpc_server.so").into()),
        ("P11_RPC_SERVER_TRACE", trace.clone().into()),
    ];
    let absent: &[(&str, &[&str])] = &[(
        "a function that p11-kit does by itself elsewhere",
        &["test_close_all_sessions"],
    )];
    for (program, expected) in [("test-rpc", [82, 20]), ("test-rpc-message", [67, 12])] {
        s.check(
            "our server",
            program,
            &environment,
            absent,
            Some(&trace),
            expected,
        );
    }
}
