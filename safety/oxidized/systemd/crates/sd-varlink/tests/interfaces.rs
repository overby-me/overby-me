use sd_varlink::idl::{self, FormatFlags};
use sd_varlink::interfaces::ALL;
use std::collections::BTreeSet;
use std::process::Command;

/// Upstream's `test-varlink-idl` prints every interface twice, in colour, once unbroken and once
/// broken to 23 columns. Point `TEST_VARLINK_IDL` at one of the systemd version the definitions
/// are from.
#[test]
#[ignore = "needs upstream's test-varlink-idl program in $TEST_VARLINK_IDL"]
fn definitions_are_identical_to_upstream() {
    let program = std::env::var_os("TEST_VARLINK_IDL").expect("$TEST_VARLINK_IDL is not set");
    let output = Command::new(program).output().expect("cannot run it");
    let theirs = String::from_utf8(output.stdout).expect("output is not UTF-8");

    let mut names = BTreeSet::new();
    for interface in ALL {
        let ours = idl::format_full(interface, FormatFlags::COLOR, usize::MAX)
            + &idl::format_full(interface, FormatFlags::COLOR, 23);
        assert!(
            theirs.contains(&ours),
            "{} differs:\n{ours}",
            interface.name
        );
        names.insert(interface.name);
    }

    // The other way around: whatever upstream has is here, except for its test interfaces.
    for line in theirs.lines() {
        let Some(name) = line.strip_prefix("\x1b[0;1;32minterface \x1b[0m") else {
            continue;
        };
        let name = name.trim_end_matches("\x1b[0m");
        if name.starts_with("io.systemd") || name.starts_with("org.") {
            assert!(names.contains(name), "{name} is missing");
        }
    }
    assert_eq!(names.len(), ALL.len());
}

#[test]
fn definitions_are_consistent_and_survive_parsing() {
    for interface in ALL {
        idl::varlink_idl_consistent(interface, libc::LOG_ERR).expect(interface.name);
        for cols in [usize::MAX, 23] {
            let text = idl::format_full(interface, FormatFlags::empty(), cols);
            let parsed = idl::parse(&text).expect(interface.name);
            idl::varlink_idl_consistent(parsed, libc::LOG_ERR).expect(interface.name);
            let again = idl::format_full(parsed, FormatFlags::empty(), cols);
            assert_eq!(text, again);
        }
    }
}
