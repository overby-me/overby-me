//! test-journal-send.c, but not with the journal of the system: every test has /run and the sockets there to itself.

use std::io::Read;
use std::os::unix::net::{UnixDatagram, UnixListener};

use nix::mount::{MsFlags, mount};
use nix::sys::wait::{WaitStatus, waitpid};
use nix::unistd::{ForkResult, fork};
use sd_basic::argv_util::get_program_name;
use sd_basic::fileio::read_full_file;
use sd_basic::log::{LOG_INFO, LOG_NOTICE};
use sd_basic::memfd_util::memfd_get_sealed;
use sd_basic::namespace_util::detach_mount_namespace_harder;
use sd_basic::socket_util::receive_one_fd;

use super::*;

const EXIT_TEST_SKIP: i32 = 77;

fn with_private_run(test: fn()) {
    // SAFETY: the child only runs the function and exits.
    match unsafe { fork() }.unwrap() {
        ForkResult::Child => {
            let r = std::panic::catch_unwind(|| {
                if let Err(e) = detach_mount_namespace_harder(0, 0) {
                    eprintln!("Failed to detach mount namespace: {e}");
                    return EXIT_TEST_SKIP;
                }
                mount(
                    Some("tmpfs"),
                    "/run",
                    Some("tmpfs"),
                    MsFlags::empty(),
                    Some("mode=0755"),
                )
                .unwrap();
                std::fs::create_dir_all("/run/systemd/journal").unwrap();
                test();
                0
            });
            // SAFETY: ends the child without the exit handlers of the test program.
            unsafe { libc::_exit(r.unwrap_or(1)) }
        }
        ForkResult::Parent { child } => match waitpid(child, None).unwrap() {
            WaitStatus::Exited(_, EXIT_TEST_SKIP) => {
                eprintln!("Cannot create a private mount namespace, skipping.")
            }
            status => assert_eq!(status, WaitStatus::Exited(child, 0)),
        },
    }
}

fn receive(socket: &UnixDatagram) -> Vec<u8> {
    let mut buffer = vec![0; 2 << 20];
    let n = socket.recv(&mut buffer).unwrap();
    buffer.truncate(n);
    buffer
}

fn journal_socket() -> UnixDatagram {
    let socket = UnixDatagram::bind(JOURNAL_SOCKET).unwrap();
    socket.set_nonblocking(true).unwrap();
    socket
}

fn identifier() -> String {
    format!("SYSLOG_IDENTIFIER={}\n", get_program_name())
}

#[test]
fn print() {
    with_private_run(|| {
        // Without a journal messages are dropped silently.
        sd_journal_print(LOG_INFO, format_args!("dropped")).unwrap();

        let socket = journal_socket();
        sd_journal_print(LOG_INFO, format_args!("  XXX {} \n", 1)).unwrap();
        assert_eq!(
            receive(&socket),
            format!("MESSAGE=  XXX 1\nPRIORITY=6\n{}", identifier()).as_bytes()
        );

        // Nothing to log
        sd_journal_print(LOG_INFO, format_args!(" \n")).unwrap();
        assert_eq!(
            socket.recv(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );

        assert_eq!(sd_journal_print(-1, format_args!("x")), Err(Errno::EINVAL));
        assert_eq!(sd_journal_print(8, format_args!("x")), Err(Errno::EINVAL));

        let longest = "x".repeat(LONG_LINE_MAX - 8 - 1);
        sd_journal_print(LOG_INFO, format_args!("{longest}")).unwrap();
        assert!(receive(&socket).starts_with(format!("MESSAGE={longest}\n").as_bytes()));
        assert_eq!(
            sd_journal_print(LOG_INFO, format_args!("{longest}x")),
            Err(Errno::ENOBUFS)
        );
    });
}

#[test]
fn send() {
    with_private_run(|| {
        let socket = journal_socket();

        sd_journal_send(&["MESSAGE=foobar\n", "VALUE=7"]).unwrap();
        assert_eq!(
            receive(&socket),
            format!("MESSAGE=foobar\nVALUE=7\n{}", identifier()).as_bytes()
        );

        // With an identifier no other one is added.
        sd_journal_send(&[
            "SYSLOG_IDENTIFIER=x",
            "VALUE=A",
            "VALUE=B",
            "WITH_BINARY=binary \x07",
        ])
        .unwrap();
        assert_eq!(
            receive(&socket),
            b"SYSLOG_IDENTIFIER=x\nVALUE=A\nVALUE=B\nWITH_BINARY=binary \x07\n"
        );

        // A value with a newline comes with its length.
        sd_journal_sendv(&[b"SYSLOG_IDENTIFIER=x", b"MESSAGE=graph\n", b"A=1"]).unwrap();
        assert_eq!(
            receive(&socket),
            b"SYSLOG_IDENTIFIER=x\nMESSAGE\n\x06\0\0\0\0\0\0\0graph\n\nA=1\n"
        );

        for bad in [&b""[..], b"X", b"=x", b"no field", b"A\nB=x"] {
            assert_eq!(sd_journal_sendv(&[b"MESSAGE=x", bad]), Err(Errno::EINVAL));
        }
        assert_eq!(sd_journal_sendv(&[]), Err(Errno::EINVAL));
    });
}

#[test]
fn location_and_perror() {
    with_private_run(|| {
        let socket = journal_socket();
        let location = CodeLocation {
            file: "a.rs",
            line: 7,
            func: "a::b",
        };
        let code = "CODE_FILE=a.rs\nCODE_LINE=7\nCODE_FUNC=a::b\n";

        sd_journal_perror("Foobar", Errno::ENOENT).unwrap();
        let error = "MESSAGE=Foobar: No such file or directory\nERRNO=2\n";
        assert_eq!(
            receive(&socket),
            format!("PRIORITY=3\n{error}{}", identifier()).as_bytes()
        );
        sd_journal_perror("", Errno::ENOENT).unwrap();
        assert!(receive(&socket).starts_with(b"PRIORITY=3\nMESSAGE=No such file or directory\n"));
        sd_journal_perror_with_location(&location, "Foobar", Errno::ENOENT).unwrap();
        assert_eq!(
            receive(&socket),
            format!("{code}PRIORITY=3\n{error}{}", identifier()).as_bytes()
        );

        sd_journal_print_with_location(LOG_NOTICE, &location, format_args!("hello")).unwrap();
        assert_eq!(
            receive(&socket),
            format!("MESSAGE=hello\nPRIORITY=5\n{code}{}", identifier()).as_bytes()
        );
        sd_journal_send_with_location(&location, &["A=1"]).unwrap();
        assert_eq!(
            receive(&socket),
            format!("{code}A=1\n{}", identifier()).as_bytes()
        );
        sd_journal_sendv_with_location(&location, &[b"A=1"]).unwrap();
        assert_eq!(
            receive(&socket),
            format!("A=1\n{code}{}", identifier()).as_bytes()
        );

        let here = code_location!();
        assert!(
            here.file.ends_with("journal_send.rs")
                && here.line > 0
                && here.func.contains("journal_send")
        );
    });
}

/// What is larger than the buffer of the socket is passed as a sealed memfd.
#[test]
fn send_huge() {
    with_private_run(|| {
        let socket = journal_socket();
        let huge = format!("HUGE={}", "x".repeat(16 * 1024 * 1024));
        sd_journal_send(&["MESSAGE=Huge field attached", &huge]).unwrap();

        let fd = receive_one_fd(socket.as_fd(), libc::MSG_DONTWAIT).unwrap();
        assert_eq!(memfd_get_sealed(fd.as_fd()), Ok(true));
        let received = read_full_file(&format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap();
        assert_eq!(
            received,
            format!("MESSAGE=Huge field attached\n{huge}\n{}", identifier()).as_bytes()
        );
    });
}

#[test]
fn stream_fd() {
    with_private_run(|| {
        assert_eq!(
            sd_journal_stream_fd(None, LOG_INFO, true).err(),
            Some(Errno::ENOENT)
        );

        std::fs::create_dir("/run/systemd/journal.foo").unwrap();
        for (namespace, path) in [(None, "journal"), (Some("foo"), "journal.foo")] {
            let listener = UnixListener::bind(format!("/run/systemd/{path}/stdout")).unwrap();
            let fd = sd_journal_stream_fd_with_namespace(namespace, Some("me"), LOG_NOTICE, true)
                .unwrap();
            loop_write(fd.as_fd(), "a line\n").unwrap();
            drop(fd);
            let mut received = String::new();
            listener
                .accept()
                .unwrap()
                .0
                .read_to_string(&mut received)
                .unwrap();
            assert_eq!(received, "me\n\n5\n1\n0\n0\n0\na line\n");
        }

        assert_eq!(
            sd_journal_stream_fd(None, 8, true).err(),
            Some(Errno::EINVAL)
        );
        let r = sd_journal_stream_fd_with_namespace(Some("a/b"), None, LOG_INFO, false);
        assert_eq!(r.err(), Some(Errno::EINVAL));

        // SAFETY: there are no other threads in this process.
        unsafe { std::env::set_var("LOG_NAMESPACE", "foo") };
        let r = sd_journal_stream_fd_with_namespace(Some("bar"), None, LOG_INFO, false);
        assert_eq!(r.err(), Some(Errno::EREMOTE));
        // Here the default socket is that of the namespace.
        std::fs::remove_file("/run/systemd/journal/stdout").unwrap();
        let listener = UnixListener::bind("/run/systemd/journal/stdout").unwrap();
        sd_journal_stream_fd_with_namespace(Some("foo"), None, LOG_INFO, false).unwrap();
        let mut received = String::new();
        listener
            .accept()
            .unwrap()
            .0
            .read_to_string(&mut received)
            .unwrap();
        assert_eq!(received, "\n\n6\n0\n0\n0\n0\n");
    });
}
