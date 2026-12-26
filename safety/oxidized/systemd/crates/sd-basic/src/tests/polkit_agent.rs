//! With a copy of the test program as pkttyagent. It exits at once, and with that tells that it is
//! ready.

use super::*;
use crate::ask_password_agent::tests::with_terminal;
use crate::terminal_util::tests::{Terminal, run_child};

#[test]
fn child() {
    run_child(|role| {
        let started = role == "installed" && !nix::unistd::geteuid().is_root();
        with_terminal(|| {
            assert_eq!(polkit_agent_open_if_enabled(false, true), Ok(false));
            assert_eq!(polkit_agent_open_if_enabled(true, false), Ok(false));
            for _ in 0..2 {
                assert_eq!(polkit_agent_open_if_enabled(true, true), Ok(started));
                assert_eq!(polkit_agent_open(), Ok(false));
                polkit_agent_close();
            }
        })
    });
}

#[test]
fn test_polkit_agent() {
    let dir = std::env::temp_dir().join(format!("test-polkit-agent.{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), dir.join("pkttyagent")).unwrap();
    for (role, path) in [
        ("missing", "/nosuchdirectory"),
        ("installed", dir.to_str().unwrap()),
    ] {
        let (output, result) =
            Terminal::spawn("polkit_agent::tests::child", role, &[("PATH", path)]).result();
        assert_eq!(result, "Ok(())", "{role} {output}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
