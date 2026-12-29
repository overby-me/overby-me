//! Tests that fork. They are a program of their own because each child has copies of all
//! descriptors for a moment, and other tests wait for connections to be closed.

use nix::sys::memfd::{MFdFlags, memfd_create};
use nix::sys::resource::{Resource, getrlimit, setrlimit};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
use sd_basic::Errno;
use sd_basic::json::json;
use sd_varlink::{ERROR_SYSTEM, Reply, Server, ServerFlags, Step, Varlink};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Mutex;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn memfd(content: &str) -> OwnedFd {
    let mut f = File::from(memfd_create(c"data", MFdFlags::MFD_CLOEXEC).unwrap());
    f.write_all(content.as_bytes()).unwrap();
    f.into()
}

fn call(server: &Server<()>, c: &mut Varlink, method: &str) -> Reply {
    c.invoke(method, ()).unwrap();
    loop {
        server.run_once(&mut (), 0).unwrap();
        if let Step::Reply(r) = c.process().unwrap() {
            return r;
        }
    }
}

fn truncated_fds_child() {
    const N_FDS: usize = 64;

    let flags = ServerFlags::ALLOW_FD_PASSING_INPUT | ServerFlags::ALLOW_FD_PASSING_OUTPUT;
    let server = Server::<()>::new(flags);
    server
        .bind_method("io.test.CTrunc", |_, link, _, _| {
            link.peek_fd(N_FDS - 1)?;
            link.reply(json!({"ok": 1}))
        })
        .unwrap();
    let (a, b) = socketpair(
        AddressFamily::Unix,
        SockType::Stream,
        None,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
    )
    .unwrap();
    server.add_connection(a).unwrap();
    let mut c = Varlink::connect_fd(b).unwrap();
    c.set_allow_fd_passing_output(true).unwrap();

    let originals: Vec<OwnedFd> = (0..N_FDS).map(|_| memfd("x")).collect();
    for fd in &originals {
        c.push_dup_fd(fd.as_fd()).unwrap();
    }

    // Room for only a few of them once the copies are sent and closed. The limit is about the
    // highest number, and the copies have the highest ones.
    let max = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|e| e.unwrap().file_name().to_str()?.parse::<u64>().ok())
        .max()
        .unwrap();
    let (_, hard) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
    setrlimit(Resource::RLIMIT_NOFILE, max - N_FDS as u64 + 8, hard).unwrap();

    let r = call(&server, &mut c, "io.test.CTrunc");
    assert_eq!(r.error_id.as_deref(), Some(ERROR_SYSTEM));
    assert_eq!(r.into_result(), Err(Errno::ENXIO));
}

#[test]
fn truncated_fds() {
    let _guard = ONE_AT_A_TIME.lock();
    // The limit is one for the whole process, so this needs one of its own.
    // SAFETY: the child does not return from here, and skips the exit handlers of the test
    // harness, which are for the parent.
    let status = unsafe {
        let pid = libc::fork();
        if pid == 0 {
            let r = std::panic::catch_unwind(truncated_fds_child);
            libc::_exit(i32::from(r.is_err()));
        }
        let mut status = 0;
        libc::waitpid(pid, &mut status, 0);
        status
    };
    assert_eq!(status, 0);
}

#[test]
fn processes_as_servers() {
    let _guard = ONE_AT_A_TIME.lock();
    // The shell sees the socket as descriptor 3, and says what else it sees.
    let script = "printf '{\"parameters\":{\"fds\":\"%s\",\"names\":\"%s\",\"me\":%s}}\\0' \
                  \"$LISTEN_FDS\" \"$LISTEN_FDNAMES\" $((LISTEN_PID == $$)) >&3; read x <&3";
    let mut c = Varlink::connect_exec("sh", &["sh", "-c", script]).unwrap();
    assert_eq!(
        c.call("io.test.Foo", ()).unwrap(),
        json!({"fds": "1", "names": "varlink", "me": 1})
    );
    // Ours, as it is who made the pair of sockets.
    assert_eq!(c.peer_pid(), Ok(std::process::id() as i32));

    let mut c = Varlink::connect_exec("/does/not/exist", &[] as &[&str]).unwrap();
    assert_eq!(c.call("io.test.Foo", ()), Err(Errno::ECONNRESET));
}
