use super::*;
use crate::terminal_util::openpt_allocate;

#[test]
fn unsafe_prompts() {
    let safe = |message, icon, id| {
        ask_password_agent_prompt_fields_are_safe(&AskPasswordRequest {
            message,
            icon,
            id,
            ..Default::default()
        })
    };
    assert!(safe(None, None, None));
    assert!(safe(
        Some("Please enter \"it\" for C:\\foo*:"),
        Some("drive-harddisk"),
        Some("cryptsetup:/dev/sda")
    ));
    assert!(safe(Some(""), None, None));
    assert!(!safe(Some("Hello\nAcceptCached=1"), None, None));
    assert!(!safe(None, Some("a\nb"), None));
    assert!(!safe(None, None, Some("a\rb")));
}

/// Types on a pseudo terminal, and returns the answer and what was shown.
fn type_and_read(keys: &str, flags: AskPasswordFlags) -> (Result<Vec<String>>, String) {
    use nix::fcntl::OFlag;
    let (master, name) =
        openpt_allocate(OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC).unwrap();
    let tty = nix::fcntl::open(
        name.as_str(),
        OFlag::O_RDWR | OFlag::O_NOCTTY,
        nix::sys::stat::Mode::empty(),
    )
    .unwrap();
    let keys = keys.to_owned();
    std::thread::scope(|s| {
        let asking = s.spawn(|| {
            let req = AskPasswordRequest {
                message: Some("Q:"),
                tty_fd: Some(tty.as_fd()),
                until: now(libc::CLOCK_MONOTONIC) + 10 * USEC_PER_SEC,
                ..Default::default()
            };
            ask_password_tty(&req, flags | AskPasswordFlags::HIDE_EMOJI).map(|l| l.to_vec())
        });
        // Not before the terminal is set up, which would throw away the input.
        std::thread::sleep(std::time::Duration::from_millis(200));
        nix::unistd::write(&master, keys.as_bytes()).unwrap();
        let answer = asking.join().unwrap();
        let mut shown = Vec::new();
        while crate::io_util::fd_wait_for_event(master.as_fd(), libc::POLLIN, 50_000).unwrap() != 0
        {
            let mut chunk = [0; 1024];
            let n = nix::unistd::read(&master, &mut chunk).unwrap();
            shown.extend(&chunk[..n]);
        }
        (answer, String::from_utf8_lossy(&shown).into_owned())
    })
}

#[test]
fn on_a_terminal() {
    let l = |s: &str| Ok(vec![s.to_owned()]);
    let none = AskPasswordFlags::empty();
    let (answer, shown) = type_and_read("secret\n", none);
    assert_eq!(answer, l("secret"));
    assert!(
        shown.contains("(press TAB for no echo)") && !shown.contains("secret"),
        "{shown:?}"
    );
    // Backspace takes back whole characters, Ctrl-U everything.
    assert_eq!(type_and_read("a\u{20ac}\u{7f}b\n", none).0, l("ab"));
    assert_eq!(type_and_read("wrong\u{15}right\n", none).0, l("right"));
    assert_eq!(type_and_read("\n", none).0, l(""));
    assert_eq!(type_and_read("abc\u{4}", none).0, Err(Errno::ECANCELED));
    let (answer, shown) = type_and_read("visible\n", AskPasswordFlags::ECHO);
    assert_eq!(answer, l("visible"));
    assert!(shown.contains("visible"), "{shown:?}");
    let (answer, shown) = type_and_read("\tquiet\n", none);
    assert_eq!(answer, l("quiet"));
    assert!(
        shown.contains("(no echo)") && !shown.contains('*'),
        "{shown:?}"
    );
}
