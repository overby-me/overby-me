//! The lists that `--type=help`, `--state=help` and `--signal=help` print, pinned to what systemd
//! 262 has. `differential_vs_c.rs` compares them with the C program, but only if there is one.

use std::process::Command;

fn help(option: &str) -> Vec<String> {
    let o = Command::new(env!("CARGO_BIN_EXE_systemctl"))
        .arg(option)
        .output()
        .unwrap();
    assert!(o.status.success(), "{option}");
    String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .map(Into::into)
        .collect()
}

#[test]
fn unit_types_are_in_enum_order() {
    assert_eq!(
        help("--type=help"),
        [
            "Available unit types:",
            "service",
            "mount",
            "swap",
            "socket",
            "target",
            "device",
            "automount",
            "timer",
            "path",
            "slice",
            "scope",
        ]
    );
}

#[test]
fn state_groups() {
    let lines = help("--state=help");
    let groups: Vec<_> = lines.split(|l| l.is_empty()).collect();
    assert_eq!(groups.len(), 14);
    assert!(groups.iter().all(|g| g.len() > 1));

    assert_eq!(groups[0][..2], ["Available unit load states:", "stub"]);
    assert_eq!(groups[1][0], "Available unit active states:");
    assert!(groups[1].iter().any(|s| s == "refreshing"));

    let group = |header: &str| *groups.iter().find(|g| g[0] == header).unwrap();
    for (header, states) in [
        (
            "Available service unit substates:",
            &[
                "refresh-extensions",
                "refresh-credentials",
                "reload-signal",
                "reload-notify",
                "reload-post",
                "mounting",
                "failed-before-auto-restart",
                "auto-restart-queued",
            ][..],
        ),
        (
            "Available socket unit substates:",
            &["start-open", "deferred"],
        ),
    ] {
        for s in states {
            assert!(group(header).iter().any(|l| l == s), "{header} {s}");
        }
    }

    // 148 in systemd 260.
    assert_eq!(lines.len(), 149);
}

#[test]
fn signals() {
    let (rtmin, rtmax) = (libc::SIGRTMIN(), libc::SIGRTMAX());
    let lines = help("--signal=help");
    assert_eq!(lines.len(), rtmax as usize + 1);
    // No table, no header and no "SIG".
    assert!(
        lines
            .iter()
            .all(|l| !l.is_empty() && !l.starts_with("SIG") && !l.contains(')'))
    );

    // Those that glibc keeps for itself have no name.
    for (signo, name) in [
        (0, "0"),
        (1, "HUP"),
        (9, "KILL"),
        (15, "TERM"),
        (31, "SYS"),
        (32, "32"),
        (33, "33"),
    ] {
        assert_eq!(lines[signo], name);
    }
    for signo in rtmin..=rtmax {
        assert_eq!(lines[signo as usize], format!("RTMIN+{}", signo - rtmin));
    }
}
