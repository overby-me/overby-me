use super::*;
use crate::Errno;

#[test]
fn names_round_trip() {
    let mut n = 0;
    for i in -1..=256 {
        assert_eq!(
            exit_status_class(i).is_some(),
            exit_status_to_string(i, ExitStatusClass::FULL).is_some()
        );
        if let Some(s) = exit_status_to_string(i, ExitStatusClass::FULL) {
            assert_eq!(exit_status_from_string(s).map(i32::from), Ok(i));
            n += 1;
        }
    }
    assert_eq!(n, 69);
}

#[test]
fn numbers_and_names_parse() {
    assert_eq!(exit_status_from_string("11"), Ok(11));
    assert_eq!(exit_status_from_string("-1"), Err(Errno::ERANGE));
    assert_eq!(exit_status_from_string("256"), Err(Errno::ERANGE));
    assert_eq!(exit_status_from_string("foo"), Err(Errno::EINVAL));
    assert_eq!(exit_status_from_string("SUCCESS"), Ok(0));
    assert_eq!(exit_status_from_string("FAILURE"), Ok(1));
}

#[test]
fn class_filters_names() {
    assert_eq!(
        exit_status_to_string(EXIT_NUMA_POLICY, ExitStatusClass::FULL),
        Some("NUMA_POLICY")
    );
    assert_eq!(
        exit_status_to_string(EXIT_NUMA_POLICY, ExitStatusClass::SYSTEMD),
        Some("NUMA_POLICY")
    );
    assert_eq!(
        exit_status_to_string(EXIT_NUMA_POLICY, ExitStatusClass::BSD),
        None
    );
    assert_eq!(
        exit_status_to_string(EXIT_NUMA_POLICY, ExitStatusClass::LSB),
        None
    );
}

#[test]
fn clean_exits() {
    let mut set = ExitStatusSet::default();
    assert!(set.is_empty());
    assert!(is_clean_exit(libc::CLD_EXITED, 0, ExitClean::Command, None));
    assert!(!is_clean_exit(
        libc::CLD_EXITED,
        1,
        ExitClean::Command,
        Some(&set)
    ));
    assert!(is_clean_exit(
        libc::CLD_KILLED,
        libc::SIGTERM,
        ExitClean::Daemon,
        None
    ));
    assert!(!is_clean_exit(
        libc::CLD_KILLED,
        libc::SIGTERM,
        ExitClean::Command,
        None
    ));
    assert!(!is_clean_exit(
        libc::CLD_DUMPED,
        libc::SIGTERM,
        ExitClean::Daemon,
        None
    ));
    set.status.set(1).unwrap();
    set.signal.set(libc::SIGABRT as u32).unwrap();
    assert!(!set.is_empty());
    assert!(is_clean_exit(
        libc::CLD_EXITED,
        1,
        ExitClean::Command,
        Some(&set)
    ));
    assert!(is_clean_exit(
        libc::CLD_KILLED,
        libc::SIGABRT,
        ExitClean::Command,
        Some(&set)
    ));
    assert!(set.test(libc::CLD_DUMPED, libc::SIGABRT));
    assert!(!set.test(libc::CLD_STOPPED, libc::SIGABRT));
    set.clear();
    assert!(set.is_empty());
}
