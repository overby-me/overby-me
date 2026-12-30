//! tpm2-tss' own tests, unchanged. `$TPM2TSS_TESTS` is what `unit-tests/tpm2-tss.nix` builds: the programs load tpm2-tss' libraries, or those of
//! `examples/`. A process for each case, since one that wants a function that is not there ends the program.
//!
//! A case that does not apply has to fail, or never call ours. The numbers are part of the tests: none stops to apply without being noticed.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// A TPM for one program, which wants it as new. `$SWTPM` is the program for it. Without that the TPM is in the process of the test.
struct Tpm(Option<Child>, OsString);

impl Tpm {
    fn new(root: &Path) -> Self {
        let Some(swtpm) = std::env::var_os("SWTPM") else {
            return Self(None, "libtpms".into());
        };
        let state = root.join("tpm");
        let _ = std::fs::remove_dir_all(&state);
        std::fs::create_dir(&state).unwrap();
        let state = state.to_str().unwrap();
        let child = Command::new(swtpm)
            .args(["socket", "--tpm2", "--flags", "not-need-init"])
            .arg("--tpmstate")
            .arg(format!("dir={state}"))
            .arg("--server")
            .arg(format!("type=unixio,path={state}/s"))
            .arg("--ctrl")
            .arg(format!("type=unixio,path={state}/s.ctrl"))
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        while !Path::new(&format!("{state}/s.ctrl")).exists() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Self(Some(child), format!("swtpm:path={state}/s").into())
    }
}

impl Drop for Tpm {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct Setup {
    root: PathBuf,
    tests: PathBuf,
}

fn find(what: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let path = exe.ancestors().map(|d| d.join(what)).find(|p| p.exists());
    path.unwrap_or_else(|| panic!("{what} is not there, build it first"))
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Passed,
    /// The TPM does not have it.
    Skipped,
    /// The first function that is not there
    Missing(String),
    Failed(String),
}

impl Setup {
    fn new(name: &str) -> Self {
        let tests = std::env::var_os("TPM2TSS_TESTS").expect("$TPM2TSS_TESTS is not set");
        let root = std::env::temp_dir().join(format!("tpm2-tss-{name}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("lib")).unwrap();
        let ours = find("examples/libesys_interface.so");
        std::os::unix::fs::symlink(ours, root.join("lib/libtss2-esys.so.0")).unwrap();
        Self {
            root,
            tests: tests.into(),
        }
    }

    /// Our ESYS instead of tpm2-tss'
    fn esys(&self) -> (&'static str, OsString) {
        ("LD_LIBRARY_PATH", self.root.join("lib").into())
    }

    fn programs(&self, suffix: &str) -> Vec<String> {
        let mut programs: Vec<_> = std::fs::read_dir(self.tests.join("tests"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("esys-") && n.ends_with(suffix))
            .collect();
        programs.sort();
        programs
    }

    fn run(&self, program: &str, environment: &[(&str, OsString)]) -> (Option<i32>, String) {
        let output = Command::new("timeout")
            .arg("60")
            .arg(self.tests.join("tests").join(program))
            .current_dir(&self.root)
            .env("TMPDIR", &self.root)
            .env("TSS2_LOG", "all+error")
            .env_remove("LD_LIBRARY_PATH")
            .envs(environment.iter().map(|(n, v)| (n, v)))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = [output.stdout, output.stderr].concat();
        (
            output.status.code(),
            String::from_utf8_lossy(&text).into_owned(),
        )
    }

    fn integration(&self, program: &str, environment: &[(&str, OsString)]) -> Outcome {
        let tpm = Tpm::new(&self.root);
        let environment = [environment, &[("TPM20TEST_TCTI", tpm.1.clone())]].concat();
        match self.run(program, &environment) {
            (Some(0), _) => Outcome::Passed,
            (Some(77), _) => Outcome::Skipped,
            (_, text) => failure(text),
        }
    }

    /// The cases of a program with cmocka, or only one
    fn unit(
        &self,
        program: &str,
        preload: Option<&Path>,
        only: Option<&str>,
        environment: &[(&str, OsString)],
    ) -> (Option<i32>, String) {
        let mut libraries = self.tests.join("lib/filter.so").into_os_string();
        if let Some(p) = preload {
            libraries.push(":");
            libraries.push(p);
        }
        let mut e = environment.to_vec();
        e.push(("LD_PRELOAD", libraries));
        e.push(("CMOCKA_MESSAGE_OUTPUT", "TAP".into()));
        e.extend(only.map(|c| ("CMOCKA_TEST_FILTER", c.into())));
        self.run(program, &e)
    }

    fn cases(&self, program: &str) -> Vec<String> {
        let (status, text) = self.unit(program, None, None, &[]);
        assert_eq!(status, Some(0), "{program} with tpm2-tss: {text}");
        let name = |l: &str| Some(l.strip_prefix("ok ")?.split_once(" - ")?.1.to_owned());
        text.lines().filter_map(name).collect()
    }

    fn case(
        &self,
        program: &str,
        preload: Option<&Path>,
        case: &str,
        environment: &[(&str, OsString)],
    ) -> Outcome {
        let (status, text) = self.unit(program, preload, Some(case), environment);
        if status == Some(0) && text.lines().any(|l| l == format!("ok 1 - {case}")) {
            Outcome::Passed
        } else {
            failure(text)
        }
    }
}

fn failure(text: String) -> Outcome {
    let symbol = text.split_once("undefined symbol: ").map(|(_, s)| s);
    symbol.map_or(Outcome::Failed(text.clone()), |s| {
        Outcome::Missing(s.lines().next().unwrap_or_default().to_owned())
    })
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// `test/integration/esys-*.int.c` with tpm2-tss' library
#[test]
#[ignore = "needs $TPM2TSS_TESTS"]
fn esys_original() {
    const NOT_IN_THIS_TPM: &[&str] = &[
        "esys-act-set-timeout.int",
        "esys-ecc-encrypt-decrypt.int",
        "esys-field-upgrade.int",
        "esys-firmware-read.int",
        "esys-pcr-auth-value.int",
        "esys-pp-commands.int",
    ];
    let s = Setup::new("original");
    let programs = s.programs(".int");
    for p in &programs {
        let expected = if NOT_IN_THIS_TPM.contains(&p.as_str()) {
            Outcome::Skipped
        } else {
            Outcome::Passed
        };
        assert_eq!(s.integration(p, &[]), expected, "{p}");
    }
    assert_eq!(programs.len(), 103);
}

/// The same with ours
#[test]
#[ignore = "needs $TPM2TSS_TESTS"]
fn esys() {
    const APPLY: &[&str] = &[
        "auto-session-flags",
        "create-password-auth",
        "create-primary-ecc-hmac",
        "create-primary-hmac",
        "create-session-auth",
        "create-session-auth-bound",
        "create-session-auth-ecc",
        "create-session-auth-long",
        "create-session-null-bind-no-tpm-key",
        "create-session-null-bind-tpm-key",
        "evict-control-serialization",
        "get-capability",
        "get-random",
        "nv-certify",
        "nv-ram-extend-index",
        "nv-ram-extend-index-session",
        "policy-authorize",
        "quote",
        "save-and-load-context",
        "testparms",
        "tr-fromTpmPublic-key",
        "tr-fromTpmPublic-nv",
        "tr-getName-hierarchy",
        "tr-getTpmHandle-key",
        "tr-getTpmHandle-nv",
        "unseal-password-auth",
    ];
    /// These have all functions they call.
    const OTHER: &[(&str, &str)] = &[
        ("create-fail", "NULL instead of a structure"),
        ("create-session-auth-xor", "TPM2_ALG_XOR"),
        ("session-attributes", "TPM2_ALG_XOR"),
        ("tr-fromTpmPublic-session", "a session for GetCapability"),
        ("audit", "a session for GetCapability"),
        ("get-capability-act", "TPM2_CAP_ACT"),
        ("tr-getName", "handles of attached components"),
    ];
    let s = Setup::new("esys");
    let (mut apply, mut missing, mut wrong) = (0, 0, Vec::new());
    for p in s.programs(".int") {
        let name = p.trim_start_matches("esys-").trim_end_matches(".int");
        let applies = APPLY.contains(&name);
        let reason = OTHER.iter().find(|(n, _)| *n == name);
        match (s.integration(&p, &[s.esys()]), reason) {
            (Outcome::Passed, None) if applies => apply += 1,
            (Outcome::Missing(_), None) if !applies => missing += 1,
            (Outcome::Failed(_), Some(_)) => {}
            (outcome, _) => wrong.push(format!("{p}: {outcome:?}")),
        }
    }
    println!(
        "ESYS on a TPM: {apply} apply and pass, {missing} need a function that systemd does not call, {} something else",
        OTHER.len()
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(apply, APPLY.len());
}

/// `test/unit/esys-*.c`: every function with a transport that loses the connection, a TPM that is busy, and one that says no.
#[test]
#[ignore = "needs $TPM2TSS_TESTS"]
fn esys_errors() {
    let s = Setup::new("errors");
    for program in ["esys-tcti-rcs", "esys-resubmissions", "esys-tpm-rcs"] {
        let cases = s.cases(program);
        let (mut apply, mut missing) = (0, 0);
        for case in &cases {
            match s.case(program, None, case, &[s.esys()]) {
                Outcome::Passed => apply += 1,
                Outcome::Missing(_) => missing += 1,
                // The only one that asks for creation data, which systemd does not
                Outcome::Failed(_) if case == "test_CreatePrimary" => {}
                outcome => panic!("{program}, {case}: {outcome:?}"),
            }
        }
        println!(
            "{program}: {} cases, {apply} apply and pass, {missing} are about a function that systemd does not call",
            cases.len()
        );
        assert_eq!((cases.len(), apply, missing), (117, 36, 80), "{program}");
    }
}

/// `test/unit/*-marshal.c` and `test_tss2_rc.c`
#[test]
#[ignore = "needs $TPM2TSS_TESTS"]
fn marshalling_and_texts() {
    /// The program, how many cases it has, and how many of them call ours
    const PROGRAMS: &[(&str, usize, usize)] = &[
        ("UINT8-marshal", 13, 13),
        ("UINT16-marshal", 12, 12),
        ("UINT32-marshal", 12, 12),
        ("UINT64-marshal", 12, 12),
        ("TPMA-marshal", 10, 10),
        ("TPM2B-marshal", 17, 17),
        ("TPMS-marshal", 12, 9),
        ("TPML-marshal", 13, 13),
        ("TPMT-marshal", 11, 11),
        ("TPMU-marshal", 11, 11),
        ("tss2_rc", 31, 15),
    ];
    const ABSENT: &[(&str, &str)] = &[
        (
            "tpms_capability_data_intel_ptt_marshal_unmarshal",
            "a capability of one vendor",
        ),
        ("test_custom_handler", "texts of the caller"),
        ("test_null_name", "texts of the caller"),
    ];
    let s = Setup::new("marshalling");
    let ours = find("examples/libmu_interface.so");
    let trace = s.root.join("trace");
    let environment = [("MU_INTERFACE_TRACE", trace.clone().into())];
    let (mut n, mut apply) = (0, 0);
    for (program, expected, expected_to_apply) in PROGRAMS {
        let cases = s.cases(program);
        let mut called = 0;
        for case in &cases {
            let outcome = s.case(program, Some(&ours), case, &environment);
            let calls_ours = std::fs::remove_file(&trace).is_ok();
            let absent = ABSENT.iter().any(|(c, _)| c == case);
            match outcome {
                Outcome::Passed if !absent => called += usize::from(calls_ours),
                Outcome::Failed(_) if absent => {}
                outcome => panic!("{program}, {case}: {outcome:?}"),
            }
        }
        assert_eq!(
            (cases.len(), called),
            (*expected, *expected_to_apply),
            "{program}"
        );
        n += cases.len();
        apply += called;
    }
    println!("marshalling and texts: {n} cases, {apply} apply and pass");
}
