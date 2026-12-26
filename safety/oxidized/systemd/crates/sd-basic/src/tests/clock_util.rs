use super::*;
use crate::errno::errno_is_privilege;

#[test]
fn clock_is_localtime_reads_the_third_line() {
    let scenarios = [
        ("0.0 0 0\n0\nUTC\n", false),
        ("0.0 0 0\n0\nLOCAL\n", true),
        ("0.0 0 0\n0\nUTC", false),
        ("0.0 0 0\n0\nLOCAL", true),
        ("0.0 0 0\n0\n", false),
        ("0.0 0 0\n0\nFOO\n", false),
        ("0.0 0 0", false),
        ("0.0 0 0\n", false),
        ("0.0 0 0\n0", false),
    ];
    assert_eq!(clock_is_localtime(Some("/nonexisting/adjtime")), Ok(false));

    let path = std::env::temp_dir().join(format!("test-adjtime.{}", std::process::id()));
    let name = path.to_str().unwrap();
    for (contents, expected) in scenarios {
        std::fs::write(&path, contents).unwrap();
        assert_eq!(clock_is_localtime(Some(name)), Ok(expected), "{contents:?}");
    }
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn clock_is_localtime_of_the_system() {
    match clock_is_localtime(None) {
        Ok(local) => assert!(!local || std::path::Path::new("/etc/adjtime").exists()),
        Err(e) => assert!(errno_is_privilege(e)),
    }
}
