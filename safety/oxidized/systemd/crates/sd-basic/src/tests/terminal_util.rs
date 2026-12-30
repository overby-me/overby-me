//! From `src/test/test-terminal-util.c`. What needs a terminal of its own runs in a copy of the test
//! program that has a pty for its standard streams, with the test playing the terminal emulator.

use std::io::{Cursor, Seek, SeekFrom};
use std::process::{Child, Command, Stdio};

use super::*;
use crate::ansi_color::{ColorMode, get_color_mode};
use crate::time::{USEC_PER_SEC, format_timespan};

fn memory_file(contents: &str) -> std::fs::File {
    let mut f: std::fs::File =
        nix::sys::memfd::memfd_create(c"test", nix::sys::memfd::MFdFlags::MFD_CLOEXEC)
            .unwrap()
            .into();
    f.write_all(contents.as_bytes()).unwrap();
    f.seek(SeekFrom::Start(0)).unwrap();
    f
}

#[test]
fn test_read_one_char() {
    let mut file = BufReader::new(memory_file("c\n"));
    assert_eq!(read_one_char(&mut file, 1_000_000, true), Ok((b'c', false)));
    assert_eq!(read_one_char(&mut file, 1_000_000, true), Err(Errno::EIO));

    for (text, error) in [
        ("foobar\n", Errno::EBADMSG),
        ("\n", Errno::EBADMSG),
        ("", Errno::EIO),
    ] {
        let mut file = BufReader::new(memory_file(text));
        assert_eq!(
            read_one_char(&mut file, 1_000_000, true),
            Err(error),
            "{text:?}"
        );
    }
    let mut memory: &[u8] = b"x\ny";
    assert_eq!(read_one_char(&mut memory, 1, true), Ok((b'x', false)));
    assert_eq!(read_one_char(&mut memory, 1, true), Ok((b'y', false)));
}

#[test]
fn test_getttyname_malloc() {
    let master = openpt_allocate_fd(OFlag::O_RDWR).unwrap();
    let ttyname = getttyname_malloc(master.as_fd()).unwrap();
    assert!(ttyname == "ptmx" || ttyname == "pts/ptmx", "{ttyname}");
    let null = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(getttyname_malloc(null.as_fd()), Err(Errno::ENOTTY));
}

#[test]
fn test_get_ctty() {
    let Ok((devnr, ctty)) = get_ctty(0) else {
        return;
    };
    let st = nix::sys::stat::fstat(STDIN).unwrap();
    if st.st_mode & libc::S_IFMT == libc::S_IFCHR && st.st_rdev == devnr {
        assert_eq!(getttyname_malloc(STDIN).unwrap(), ctty);
    }
}

#[test]
fn test_vc_names() {
    for (name, nr) in [
        ("tty1", Ok(1)),
        ("/dev/tty63", Ok(63)),
        ("/dev/tty64", Err(Errno::ERANGE)),
        ("tty0", Err(Errno::ERANGE)),
        ("ttyS0", Err(Errno::EINVAL)),
        ("tty", Err(Errno::EINVAL)),
        ("console", Err(Errno::EINVAL)),
    ] {
        assert_eq!(vtnr_from_tty(name), nr, "{name}");
        assert_eq!(tty_is_vc(name), !matches!(nr, Err(Errno::EINVAL)), "{name}");
    }
    assert!(
        tty_is_console("/dev/console") && tty_is_console("console") && !tty_is_console("/dev/tty1")
    );
    assert!(!tty_is_vc_resolve("/dev/ttyS0") && tty_is_vc_resolve("/dev/tty1"));
}

#[test]
fn test_term_env_valid() {
    for good in [
        "xterm-256color",
        "linux",
        "screen.xterm-256color",
        "xterm+pcf_x",
    ] {
        assert!(term_env_valid(Some(good)), "{good}");
    }
    for bad in [
        None,
        Some(""),
        Some("unknown"),
        Some("a b"),
        Some("xterm\u{e9}"),
    ] {
        assert!(!term_env_valid(bad), "{bad:?}");
    }
}

#[test]
fn test_have_terminfo_file() {
    for name in ["linux", "xterm", "vt220", "xterm-256color"] {
        assert!(have_terminfo_file(name).is_ok());
    }
    assert_eq!(have_terminfo_file("nosuchfile"), Ok(false));
}

#[test]
fn test_terminal_is_pty_fd() {
    let fd1 = openpt_allocate_fd(OFlag::O_RDWR).unwrap();
    assert_eq!(terminal_is_pty_fd(fd1.as_fd()), Ok(true));
    let fd2 = pty_open_peer(
        fd1.as_fd(),
        OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
    )
    .unwrap();
    assert_eq!(terminal_is_pty_fd(fd2.as_fd()), Ok(true));

    let null = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(terminal_is_pty_fd(null.as_fd()), Ok(false));

    if crate::stat_util::path_is_read_only_fs("/sys") != Ok(false) {
        return;
    }
    for p in ["/dev/ttyS0", "/dev/tty1"] {
        let flags = OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_RDONLY | OFlag::O_NONBLOCK;
        if let Ok(tfd) = open_terminal(p, flags) {
            assert_ne!(terminal_is_pty_fd(tfd.as_fd()), Ok(true));
        }
    }
}

#[test]
fn test_open_terminal() {
    assert!(matches!(
        open_terminal("/dev/null", OFlag::O_RDONLY),
        Err(Errno::ENOTTY)
    ));
    assert!(matches!(
        open_terminal("/dev/idontexist", OFlag::O_RDONLY),
        Err(Errno::ENOENT)
    ));
}

#[test]
fn test_pty_open_peer() {
    let (pty_fd, pty_path) = openpt_allocate(OFlag::O_RDWR | OFlag::O_NONBLOCK).unwrap();
    let peer_fd = pty_open_peer(
        pty_fd.as_fd(),
        OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
    )
    .unwrap();
    assert_eq!(
        format!("/dev/{}", getttyname_malloc(peer_fd.as_fd()).unwrap()),
        pty_path
    );

    assert_eq!(nix::unistd::write(&pty_fd, b"x\n"), Ok(2));
    let mut buf = [0; 3];
    assert_eq!(nix::unistd::read(&peer_fd, &mut buf), Ok(2));
    assert_eq!(&buf[..2], b"x\n");
}

#[test]
fn test_terminal_size() {
    let (pty_fd, _) = openpt_allocate(OFlag::O_RDWR).unwrap();
    let fd = pty_fd.as_fd();
    assert_eq!(
        (fd_lines(fd), fd_columns(fd)),
        (Err(Errno::ENODATA), Err(Errno::ENODATA))
    );
    assert_eq!(terminal_set_size_fd(fd, None, 24, u32::MAX), Ok(()));
    assert_eq!(
        (fd_lines(fd), fd_columns(fd)),
        (Ok(24), Err(Errno::ENODATA))
    );
    assert_eq!(terminal_set_size_fd(fd, None, u32::MAX, 100_000), Ok(()));
    assert_eq!((fd_lines(fd), fd_columns(fd)), (Ok(24), Ok(65535)));
    let null = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(
        terminal_set_size_fd(null.as_fd(), None, u32::MAX, u32::MAX),
        Ok(())
    );
    assert_eq!(
        terminal_set_size_fd(null.as_fd(), None, 1, 1),
        Err(Errno::ENOTTY)
    );
}

#[test]
fn test_proc_cmdline_tty_size() {
    assert_eq!(proc_cmdline_tty_size("/dev/pts/7"), Err(Errno::EMEDIUMTYPE));
    assert_eq!(proc_cmdline_tty_size("/dev/foo/bar"), Err(Errno::EINVAL));
    assert_eq!(proc_cmdline_tty_size("/dev/nosuchtty"), Ok(None));
}

#[test]
fn test_terminal_reset_defensive() {
    let (pty_fd, _) = openpt_allocate(OFlag::O_RDWR | OFlag::O_NONBLOCK).unwrap();
    let peer_fd = pty_open_peer(
        pty_fd.as_fd(),
        OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
    )
    .unwrap();
    let mut t = tcgetattr(peer_fd.as_fd()).unwrap();
    termios_disable_echo(&mut t);
    t.c_iflag |= libc::IGNCR;
    tcsetattr(peer_fd.as_fd(), &t).unwrap();

    terminal_reset_defensive(peer_fd.as_fd(), TerminalResetFlags::AVOID_ANSI_SEQ).unwrap();
    let t = tcgetattr(peer_fd.as_fd()).unwrap();
    assert_eq!(
        t.c_lflag & (libc::ICANON | libc::ECHO),
        libc::ICANON | libc::ECHO
    );
    assert_eq!(t.c_iflag & libc::IGNCR, 0);
    assert_eq!(t.c_cc[libc::VINTR], 3);
    let mut buf = [0; 100];
    assert_eq!(nix::unistd::read(&pty_fd, &mut buf), Err(Errno::EAGAIN));

    terminal_reset_ansi_seq_unconditionally(peer_fd.as_fd()).unwrap();
    let n = nix::unistd::read(&pty_fd, &mut buf).unwrap();
    assert_eq!(
        &buf[..n],
        b"\x1b[!p\x1b]104\x1b\\\x1b[0m\x1b[?7h\x1b[1G\x1b[0J"
    );

    let null = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(
        terminal_reset_defensive(null.as_fd(), TerminalResetFlags::empty()),
        Err(Errno::ENOTTY)
    );
}

fn menu(
    x: &[&str],
    columns: usize,
    n: usize,
    width: Option<usize>,
    prefix: Option<&str>,
    numbers: bool,
) -> String {
    let mut out = Vec::new();
    write_menu(
        &mut out,
        (columns, 1000),
        x,
        Some(n),
        width,
        50,
        prefix,
        numbers,
    )
    .unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn test_show_menu() {
    for columns in [200, 80, 10, 1] {
        assert_eq!(menu(&[], columns, 3, None, None, true), "");
    }

    // The longest entry is 7 columns wide, so the minimum of 10 applies whatever the screen is like.
    let items = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf",
    ];
    for columns in [200, 80, 40, 20, 10, 5, 1] {
        assert_eq!(
            menu(&items, columns, 3, None, None, true),
            concat!(
                "   1) alpha        4) delta        7) golf      \n",
                "   2) bravo        5) echo      \n",
                "   3) charlie      6) foxtrot   \n"
            )
        );
    }
    assert_eq!(
        menu(&items, 200, 1, None, None, false),
        "alpha     \nbravo     \ncharlie   \ndelta     \necho      \nfoxtrot   \ngolf      \n"
    );

    let items = ["fourteen-chars", "short", "two"];
    assert_eq!(
        menu(&items, 200, 3, None, None, true),
        "   1) fourteen-chars    2) short             3) two            \n"
    );
    assert_eq!(
        menu(&items, 30, 3, None, None, true),
        concat!(
            "   1) fourteen-chars \n",
            "   2) short          \n",
            "   3) two            \n"
        )
    );

    assert_eq!(
        menu(
            &["net.foo", "net.bar", "other", "net.baz"],
            200,
            2,
            Some(20),
            Some("net."),
            true
        ),
        concat!(
            "   1) net.foo                3) other               \n",
            "   2) net.bar                4) net.baz             \n"
        )
    );
}

#[test]
fn test_pick_completion() {
    use CompletionResult::*;
    for (string, completions, expected) in [
        ("f", &["foobar", "foobaz", "quux"][..], (Partial, "fooba")),
        ("fooba", &["foobar", "foobaz"], (Partial, "fooba")),
        ("q", &["foobar", "quux"], (Full, "quux")),
        ("quux", &["foobar", "quux"], (Already, "quux")),
        ("x", &["foobar"], (None, "")),
        ("", &["a", "b"], (Partial, "")),
        ("", &["ä", "å"], (Partial, "")),
        ("", &[], (None, "")),
    ] {
        assert_eq!(
            pick_completion(string, completions),
            (expected.0, expected.1.to_owned()),
            "{string}"
        );
    }
}

#[test]
fn test_scan_responses() {
    let cursor = |s: &str| CursorPositionScanner::new().scan(s.as_bytes());
    assert_eq!(cursor("\x1b[12;34R"), Some((12, 34)));
    assert_eq!(cursor("junk\x1b[x\x1b[1;1Rmore"), Some((1, 1)));
    for bad in [
        "\x1b[\x1b[1;1R",
        "\x1b[0;1R",
        "\x1b[1;0R",
        "\x1b[1;1",
        "\x1b[99999999999;1R",
        "\x1b[1;x1R",
        "",
    ] {
        assert_eq!(cursor(bad), None, "{bad:?}");
    }

    let color = |s: &str| BackgroundColorScanner::new().scan(s.as_bytes());
    assert_eq!(
        color("\x1b]11;rgb:ffff/0000/8000\x07"),
        Some((1.0, 0.0, 32768.0 / 65535.0))
    );
    assert_eq!(color("x\x1b]11;rgb:f/0/3\x1b\\"), Some((1.0, 0.0, 0.2)));
    assert_eq!(
        color("\x1b]11;rgb:ffffffff/0/0\x1b\\"),
        Some((1.0, 0.0, 0.0))
    );
    for bad in [
        "\x1b]11;rgb:/0/0\x07",
        "\x1b]11;rgb:0/0/\x07",
        "\x1b]11;rgb:123456789/0/0\x07",
        "\x1b]11;rgb:0/0/0",
    ] {
        assert_eq!(color(bad), None, "{bad:?}");
    }

    let size = |s: &str| scan_text_area_size_response(s.as_bytes());
    assert_eq!(size("\x1b[8;50;200t"), Ok((50, 200)));
    assert_eq!(size("\x1b[8;50;200"), Err(Errno::EAGAIN));
    assert_eq!(size("t"), Err(Errno::EAGAIN));
    assert_eq!(size("\x1b[9;50;200t"), Err(Errno::EINVAL));
    assert_eq!(size("\x1b[8;50,200t"), Err(Errno::EINVAL));

    let terminfo = |s: &str| scan_terminfo_response(s.as_bytes());
    assert_eq!(
        terminfo("\x1bP1+r6E616D65=787465726D\x1b\\").as_deref(),
        Ok("xterm")
    );
    assert_eq!(terminfo("\x1bP1+r6E616D65=7874"), Err(Errno::EAGAIN));
    assert_eq!(terminfo("\x1bP0+r\x1b\\"), Err(Errno::EINVAL));
    assert_eq!(terminfo("\x1bP1+r6E616D65=\x1b\\"), Err(Errno::EINVAL));
    assert_eq!(
        terminfo("\x1bP1+r6E616D65=782F79\x1b\\"),
        Err(Errno::EUCLEAN)
    );
    assert_eq!(
        terminfo("\x1bP1+r6E616D65=780079\x1b\\"),
        Err(Errno::EUCLEAN)
    );
}

/// What a test that runs in the copy of the program consists of. Prints the result of `f` between "<<"
/// and ">>". Does nothing in the original.
pub(crate) fn run_child(f: impl FnOnce(&str) -> String) {
    let Ok(role) = std::env::var("SD_TEST_TERMINAL_ROLE") else {
        return;
    };
    // To leave the output of the test harness behind.
    print!("<<READY>>");
    crate::stdio::stdout().flush().unwrap();
    let result = f(&role);
    print!("<<{result}>>");
    crate::stdio::stdout().flush().unwrap();
}

#[test]
fn child() {
    run_child(|role| match role {
        "size-csi18" => format!("{:?}", terminal_get_size(STDIN, STDOUT, false, true)),
        "size-dsr" => format!("{:?}", terminal_get_size(STDIN, STDOUT, true, false)),
        "size-both" => format!("{:?}", terminal_get_size(STDIN, STDOUT, true, true)),
        "fix-size" => format!(
            "{:?} {:?} {:?}",
            terminal_fix_size(STDIN, STDOUT),
            fd_lines(STDIN),
            fd_columns(STDIN)
        ),
        "cursor" => format!("{:?}", terminal_get_cursor_position(STDIN, STDOUT)),
        "background" => format!("{:?}", get_default_background_color()),
        "terminfo" => {
            let fd = fd_reopen(
                STDIN,
                OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY,
            )
            .unwrap();
            format!("{:?}", terminal_get_terminfo_by_dcs(fd.as_fd()))
        }
        "ask-string" => {
            let mut get = |_: &str, flags: GetCompletionsFlags| {
                let l = if flags.contains(GetCompletionsFlags::PRESELECT) {
                    &[][..]
                } else {
                    &["foobar", "foobaz", "quux"]
                };
                Ok(l.iter().map(|s| s.to_string()).collect())
            };
            format!("{:?}", ask_string_full(None, Some(&mut get), "Name: "))
        }
        "ask-char" => format!("{:?}", ask_char("yn", "Really?")),
        "any-key" => format!("{:?} {:?}", any_key_to_proceed(), any_key_to_proceed()),
        "session" => {
            terminal_new_session().unwrap();
            let devnr = get_ctty_devnr(0).unwrap();
            assert_eq!(devnr, nix::sys::stat::fstat(STDIN).unwrap().st_rdev);
            assert_eq!(
                get_ctty(0).unwrap(),
                (devnr, getttyname_malloc(STDIN).unwrap())
            );
            let dev_tty = open_terminal("/dev/tty", OFlag::O_RDWR | OFlag::O_NOCTTY).unwrap();
            assert_eq!(getttyname_malloc(dev_tty.as_fd()).as_deref(), Ok("tty"));
            assert_eq!(getttyname_harder(dev_tty.as_fd()), getttyname_malloc(STDIN));

            terminal_detach_session();
            assert_eq!(get_ctty_devnr(0), Err(Errno::ENXIO));

            let name = format!("/dev/{}", getttyname_malloc(STDIN).unwrap());
            for flags in [
                AcquireTerminalFlags::TRY,
                AcquireTerminalFlags::WAIT,
                AcquireTerminalFlags::PERMISSIVE,
            ] {
                let fd = acquire_terminal(&name, flags, USEC_PER_SEC).unwrap();
                assert_eq!(
                    get_ctty_devnr(0),
                    Ok(nix::sys::stat::fstat(&fd).unwrap().st_rdev)
                );
                release_terminal().unwrap();
                assert_eq!(get_ctty_devnr(0), Err(Errno::ENXIO));
            }
            // SAFETY: none is above the standard streams.
            unsafe { rearrange_stdio(-1, 1, 2) }.unwrap();
            assert_eq!(terminal_new_session(), Err(Errno::ENXIO));
            "done".into()
        }
        role => panic!("{role}"),
    });
}

/// The other side of a pty that a copy of the test program runs on.
pub(crate) struct Terminal {
    pty: OwnedFd,
    child: Child,
    seen: Vec<u8>,
}

impl Terminal {
    fn new(role: &str) -> Self {
        Self::spawn("terminal_util::tests::child", role, &[])
    }

    /// Runs the given test with the role, and more, in its environment.
    pub(crate) fn spawn(test: &str, role: &str, env: &[(&str, &str)]) -> Self {
        let (pty, _) = openpt_allocate(OFlag::O_RDWR).unwrap();
        let peer = pty_open_peer(
            pty.as_fd(),
            OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
        )
        .unwrap();
        terminal_set_size_fd(pty.as_fd(), None, 24, 80).unwrap();
        let stdio = || Stdio::from(peer.try_clone().unwrap());
        // Not the leader of a process group, so that it may start a session.
        let child = Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env("SD_TEST_TERMINAL_ROLE", role)
            .env("TERM", "xterm")
            .env("SYSTEMD_COLORS", "16")
            .env_remove("COLUMNS")
            .env_remove("LINES")
            .envs(env.iter().copied())
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio())
            .spawn()
            .unwrap();
        let mut terminal = Self {
            pty,
            child,
            seen: Vec::new(),
        };
        terminal.expect("<<READY>>");
        terminal
    }

    /// Reads until this shows up, and returns what came before.
    pub(crate) fn expect(&mut self, text: &str) -> String {
        let end = now(libc::CLOCK_MONOTONIC) + 20 * USEC_PER_SEC;
        loop {
            if let Some(i) = self
                .seen
                .windows(text.len())
                .position(|w| w == text.as_bytes())
            {
                let rest = self.seen.split_off(i + text.len());
                let mut before = std::mem::replace(&mut self.seen, rest);
                before.truncate(i);
                return String::from_utf8_lossy(&before).into_owned();
            }
            let left = usec_sub_unsigned(end, now(libc::CLOCK_MONOTONIC));
            let mut buf = [0; 4096];
            match fd_wait_for_event(self.pty.as_fd(), libc::POLLIN, left)
                .map(|_| nix::unistd::read(&self.pty, &mut buf))
            {
                Ok(Ok(n)) if n > 0 && left > 0 => self.seen.extend_from_slice(&buf[..n]),
                r => panic!(
                    "no {text:?} in {:?}: {r:?}",
                    String::from_utf8_lossy(&self.seen)
                ),
            }
        }
    }

    pub(crate) fn send(&mut self, text: &str) {
        // The prompt comes before the terminal is told not to echo.
        while tcgetattr(self.pty.as_fd()).unwrap().c_lflag & libc::ICANON != 0 {
            usleep_safe(USEC_PER_MSEC).unwrap();
        }
        loop_write(self.pty.as_fd(), text).unwrap();
    }

    /// The output up to the result, and the result.
    pub(crate) fn result(mut self) -> (String, String) {
        let output = self.expect("<<");
        let result = self.expect(">>");
        self.expect("ok");
        (output, result)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn test_terminal_queries() {
    for (role, query, response, expected) in [
        ("size-csi18", "\x1b[18t", "\x1b[8;50;200t", "Ok((50, 200))"),
        ("size-csi18", "\x1b[18t", "\x1b[7;50;200t", "Err(EINVAL)"),
        (
            "size-dsr",
            "\x1b7\x1b[32766;32766H\x1b[6n\x1b8",
            "\x1b[50;200R",
            "Ok((50, 200))",
        ),
        (
            "size-dsr",
            "\x1b7\x1b[32766;32766H\x1b[6n\x1b8",
            "\x1b[3;200R",
            "Err(ENODATA)",
        ),
        (
            "fix-size",
            "\x1b[18t",
            "\x1b[8;50;200t",
            "Ok(true) Ok(50) Ok(200)",
        ),
        (
            "fix-size",
            "\x1b[18t",
            "\x1b[8;24;80t",
            "Ok(false) Ok(24) Ok(80)",
        ),
        ("cursor", "\x1b[6n", "\x1b[7;9R", "Ok((7, 9))"),
        (
            "background",
            "\x1b]11;?\x1b\\",
            "\x1b]11;rgb:ffff/ffff/0000\x1b\\",
            "Ok((1.0, 1.0, 0.0))",
        ),
        (
            "terminfo",
            "\x1bP+q6E616D65\x1b\\",
            "\x1bP1+r6E616D65=787465726D\x1b\\",
            "Ok(\"xterm\")",
        ),
        (
            "terminfo",
            "\x1bP+q6E616D65\x1b\\",
            "\x1bP0+r\x1b\\",
            "Err(EINVAL)",
        ),
    ] {
        let mut t = Terminal::new(role);
        assert_eq!(t.expect(query), "", "{role}");
        t.send(response);
        assert_eq!(t.result(), ("".into(), expected.into()), "{role}");
    }
}

#[test]
fn test_terminal_queries_without_answer() {
    for role in ["size-both", "cursor", "background", "terminfo"] {
        let before = now(libc::CLOCK_MONOTONIC);
        assert_eq!(Terminal::new(role).result().1, "Err(EOPNOTSUPP)", "{role}");
        let elapsed = now(libc::CLOCK_MONOTONIC) - before;
        assert!(
            elapsed >= CONSOLE_ANSI_SEQUENCE_TIMEOUT_USEC,
            "{}",
            format_timespan(elapsed, 1)
        );
    }
}

#[test]
fn test_ask_string() {
    let prompt = "\x1b[0;1;39mName: \x1b[0m";

    let mut t = Terminal::new("ask-string");
    t.expect(prompt);
    t.send("f\t");
    let menu = t.expect(&format!("{prompt}fooba"));
    assert_eq!(
        menu,
        "fooba\r\n\x1b[0;90mfooba\x1b[0mr    \x1b[0;90mfooba\x1b[0mz    \r\n"
    );
    t.send("r\t");
    assert_eq!(
        t.expect(&format!("{prompt}foobar")),
        "r\r\n\x1b[0;90mfoobar\x1b[0m    \r\n"
    );
    t.send("\r");
    assert_eq!(t.result(), ("\r\n".into(), "Ok(\"foobar\")".into()));

    // Erasing, and what is refused.
    let mut t = Terminal::new("ask-string");
    t.expect(prompt);
    t.send("\x7faß\x7f\x01b\x15xyz\n");
    let output = "\x07aß\x08 \x08\x07b\x08 \x08\x08 \x08xyz\r\n";
    assert_eq!(t.result(), (output.into(), "Ok(\"xyz\")".into()));

    let mut t = Terminal::new("ask-string");
    t.expect(prompt);
    t.send("x\t\x04");
    assert_eq!(t.result(), ("x\x07".into(), "Err(ECANCELED)".into()));
}

#[test]
fn test_ask_char() {
    let mut t = Terminal::new("ask-char");
    t.expect("\x1b[0;1;39m\rReally?\x1b[0m");
    t.send("x");
    assert_eq!(
        t.expect("\x1b[0;1;39m\rReally?\x1b[0m"),
        "x\r\nRead unexpected character, please try again.\r\n"
    );
    t.send("y");
    assert_eq!(t.result(), ("y\r\n".into(), "Ok(121)".into()));
}

#[test]
fn test_any_key_to_proceed() {
    let question = "\r\n\x1b[0;1;35m-- Press any key to proceed --\x1b[0m\r\n";
    let mut t = Terminal::new("any-key");
    t.expect(question);
    t.send(" ");
    assert_eq!(t.expect(question), "\r\n");
    t.send("q");
    assert_eq!(t.result(), ("\r\n".into(), "true false".into()));
}

#[test]
fn test_terminal_new_session() {
    assert_eq!(Terminal::new("session").result().1, "done");
}

#[test]
fn test_log_colors() {
    let expected = match get_color_mode() {
        ColorMode::Off => ("", "", ""),
        _ => ("\x1b[0;1;31m", "\x1b[0m", "\x1b[0;1;39m"),
    };
    let c = get_log_colors(LOG_ERR);
    assert_eq!((c.on, c.off, c.highlight), expected);
    assert_eq!(get_log_colors(crate::log::LOG_INFO), LogColors::default());
}

#[test]
fn test_fgetc() {
    let mut c = Cursor::new(b"ab");
    assert_eq!(
        (fgetc(&mut c), fgetc(&mut c), fgetc(&mut c)),
        (Ok(Some(b'a')), Ok(Some(b'b')), Ok(None))
    );
}

#[test]
fn test_openpt_allocate_in_namespace() {
    let me = crate::pidref::pidref_set_self().unwrap();
    match openpt_allocate_in_namespace(&me, OFlag::O_RDWR | OFlag::O_NONBLOCK) {
        Ok((fd, path)) => {
            assert_eq!(terminal_is_pty_fd(fd.as_fd()), Ok(true));
            assert_eq!(ptsname_malloc(fd.as_fd()), Ok(path));
        }
        // Changing the root directory needs privileges.
        Err(e) => assert!(
            crate::errno::errno_is_privilege(e) || e == Errno::EIO,
            "{e}"
        ),
    }
}
