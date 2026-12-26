//! From `src/test/test-ask-password-agent.c`.

use super::*;
use crate::terminal_util::terminal_new_session;
use crate::terminal_util::tests::{Terminal, run_child};

/// Runs `f`, as the main thread of a process with a controlling terminal, which is what agents need.
pub(crate) fn with_terminal(f: impl FnOnce()) -> String {
    use crate::process_util::{ForkFlags, ForkResult, pidref_safe_fork};

    terminal_new_session().unwrap();
    match pidref_safe_fork("(test)", ForkFlags::WAIT | ForkFlags::LOG) {
        Ok(ForkResult::Child(_)) => {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(r.is_err().into()) }
        }
        r => format!("{:?}", r.map(drop)),
    }
}

#[test]
fn child() {
    run_child(|_| {
        with_terminal(|| {
            assert_eq!(ask_password_agent_open_if_enabled(false, true), Ok(false));
            assert_eq!(ask_password_agent_open_if_enabled(true, false), Ok(false));
            for _ in 0..2 {
                assert_eq!(ask_password_agent_open_if_enabled(true, true), Ok(true));
                assert_eq!(ask_password_agent_open(), Ok(false));
                ask_password_agent_close();
            }
        })
    });
}

#[test]
fn test_ask_password_agent() {
    let (output, result) =
        Terminal::spawn("ask_password_agent::tests::child", "agent", &[]).result();
    assert_eq!(result, "Ok(())", "{output}");
}
