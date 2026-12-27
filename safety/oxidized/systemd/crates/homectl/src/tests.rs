//! Upstream has no tests of homectl beyond TEST-46-HOMED. The expected values are what C's homectl makes of the same
//! arguments with $SYSTEMD_HOME_DRY_RUN.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;

use sd_basic::Errno;
use sd_basic::id128::sd_id128_get_machine;
use sd_basic::libcrypt_util::dlopen_libcrypt;
use sd_basic::log::LOG_DEBUG;
use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_varlink::json::{Value, parse};

use crate::fallback_shell::is_fallback_shell;
use crate::homectl_recovery_key::{identity_add_recovery_key, recovery_key_file_write};
use crate::options::parse_argv;
use crate::record::acquire_new_home_record;

/// The record that `homectl create` with these arguments starts from, with "MID" for our machine ID and without times.
fn record(args: &[&str], input: Option<&str>) -> String {
    let argv: Vec<OsString> = ["homectl"].iter().chain(args).map(OsString::from).collect();
    let (c, rest) = parse_argv(argv, String::new()).unwrap().unwrap();
    assert!(rest.is_empty());
    let mid = sd_id128_get_machine().unwrap().to_string();
    let input = input.map(|i| parse(i.replace("MID", &mid), Default::default()).unwrap());
    let (hr, _) = acquire_new_home_record(&c, input.as_ref()).unwrap();
    let mut json = hr.json.clone();
    let object = json.as_object_mut().unwrap();
    object.shift_remove("lastChangeUSec");
    object.shift_remove("lastPasswordChangeUSec");
    json.to_string().replace(&mid, "MID")
}

const WALDO: Option<&str> = Some(r#"{"userName":"waldo"}"#);

#[test]
fn names_of_the_fallback_shell() {
    for p in [
        "systemd-home-fallback-shell",
        "-systemd-home-fallback-shell",
        "-ystemd-home-fallback-shell",
        "/usr/bin/systemd-home-fallback-shell",
        "-/usr/bin/systemd-home-fallback-shell",
    ] {
        assert!(is_fallback_shell(p), "{p}");
    }
    for p in ["", "homectl", "/bin/bash", "ystemd-home-fallback-shell"] {
        assert!(!is_fallback_shell(p), "{p}");
    }
}

#[test]
fn settings_go_where_they_belong() {
    let args = [
        "--nice=3",
        "--storage=luks",
        "--password-hint=x",
        "-N",
        "--nice=7",
        "--disk-size=100M",
    ];
    assert_eq!(
        record(&args, WALDO),
        r#"{"userName":"waldo","niceLevel":3,"perMachine":[{"storage":"luks","matchMachineId":"MID"},{"niceLevel":7,"diskSize":104857600,"rebalanceWeight":0,"matchNotMachineId":"MID"}],"privileged":{"passwordHint":"x"},"disposition":"regular"}"#
    );
}

#[test]
fn entries_for_this_machine_are_merged() {
    let input = r#"{"userName":"waldo","disposition":"regular","perMachine":[
        {"matchMachineId":"MID","diskSize":1000,"resourceLimits":{"RLIMIT_NOFILE":{"cur":1,"max":2}}},
        {"matchHostname":"x","shell":"/bin/a"},{"matchNotMachineId":"MID","storage":"cifs"},
        {"matchMachineId":"MID","memoryMax":77}]}"#;
    assert_eq!(
        record(
            &["--storage=directory", "--disk-size=", "--rlimit=CORE=0"],
            Some(input)
        ),
        r#"{"userName":"waldo","disposition":"regular","perMachine":[{"matchHostname":"x","shell":"/bin/a"},{"memoryMax":77,"storage":"directory","resourceLimits":{"RLIMIT_NOFILE":{"cur":1,"max":2},"RLIMIT_CORE":{"cur":0,"max":0}},"matchMachineId":"MID"},{"storage":"cifs","matchNotMachineId":"MID"}]}"#
    );
}

#[test]
fn an_empty_value_drops_a_field() {
    let input = r#"{"userName":"waldo","realName":"W","shell":"/bin/a","environment":["A=1"],"perMachine":[]}"#;
    assert_eq!(
        record(
            &[
                "--real-name=",
                "--shell=/bin/b",
                "--setenv=B=2",
                "--setenv=A=3"
            ],
            Some(input)
        ),
        r#"{"userName":"waldo","shell":"/bin/b","environment":["A=3","B=2"],"perMachine":[],"disposition":"regular"}"#
    );
}

#[test]
fn recovery_key_is_in_all_sections() {
    if dlopen_libcrypt(LOG_DEBUG).is_err() {
        eprintln!("libcrypt is not installed, not testing recovery keys.");
        return;
    }
    let mut v = Value::Null;
    let key = identity_add_recovery_key(&mut v).unwrap();
    identity_add_recovery_key(&mut v).unwrap();
    assert_eq!(
        v["recoveryKeyType"].to_string(),
        r#"["modhex64","modhex64"]"#
    );
    assert_eq!(v["secret"]["password"][0], key.as_str());
    assert_eq!(v["privileged"]["recoveryKey"].as_array().unwrap().len(), 2);
}

#[test]
fn recovery_key_file_is_private_and_never_replaced() {
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/key");
    recovery_key_file_write(&path, "foo").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "foo\n");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    assert_eq!(recovery_key_file_write(&path, "bar"), Err(Errno::EEXIST));

    let link = format!("{dir}/link");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    assert_eq!(
        recovery_key_file_write(&format!("{link}/new"), "bar"),
        Err(Errno::ELOOP)
    );
    assert_eq!(recovery_key_file_write("/", "bar"), Err(Errno::EINVAL));
    std::fs::remove_dir_all(dir).unwrap();
}
