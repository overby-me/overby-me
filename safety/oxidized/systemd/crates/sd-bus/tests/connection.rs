//! Connections without a bus in between: test-bus-server.c, test-bus-peersockaddr.c,
//! test-bus-watch-bind.c and what else can happen on a socket.

use sd_basic::Errno;
use sd_bus::bus_creds::*;
use sd_bus::error::BusResult;
use sd_bus::*;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::thread;
use std::time::Duration;

const TEST: &str = "org.freedesktop.systemd.test";
const ID: Id128 = Id128::make("0123456789abcdef0123456789abcdef");

/// The next message, `None` when the connection is closed.
fn next(bus: &Bus) -> Result<Option<Message>, Errno> {
    loop {
        match bus.process() {
            Ok(Processed::Message(m)) => return Ok(Some(m)),
            Ok(Processed::Progress) => (),
            Ok(Processed::Idle) => {
                bus.wait(u64::MAX)?;
            }
            Err(Errno::ECONNRESET) => return Ok(None),
            Err(e) => return Err(e),
        }
    }
}

fn server(fd: OwnedFd, configure: impl FnOnce(&Bus)) -> Result<Bus, Errno> {
    let bus = Bus::new();
    bus.set_description("server".into())?;
    bus.set_fd(fd)?;
    bus.set_server(ID)?;
    configure(&bus);
    bus.start()?;
    Ok(bus)
}

fn client(fd: OwnedFd, configure: impl FnOnce(&Bus)) -> Result<Bus, Errno> {
    let bus = Bus::new();
    bus.set_description("client".into())?;
    bus.set_fd(fd)?;
    configure(&bus);
    bus.start()?;
    Ok(bus)
}

fn call(member: &str) -> Message {
    Message::new_method_call(Some(TEST), "/", Some(TEST), member).unwrap()
}

/// Runs a client against a server that answers calls until it is told to quit.
fn with_server(
    configure: impl FnOnce(&Bus) + Send + 'static,
    f: impl FnOnce(OwnedFd),
) -> Result<Bus1, Errno> {
    let (a, b) = UnixStream::pair().unwrap();
    let s = thread::spawn(move || {
        let bus = server(a.into(), configure)?;
        while let Some(m) = next(&bus)? {
            match m.member() {
                Some("Exit") => {
                    m.reply_method_return(&())?;
                    let r = Bus1 {
                        can_fds: bus.can_send(b'h')?,
                    };
                    bus.flush_close();
                    return Ok(r);
                }
                Some("Echo") => {
                    let mut r = m.new_method_return()?;
                    r.copy(&m, true)?;
                    r.send()?;
                }
                Some("Slow") => (),
                Some("Drop") => {
                    bus.close();
                    return Err(Errno::ECANCELED);
                }
                _ => bus.process_unhandled(&m)?,
            }
        }
        Err(Errno::ECONNRESET)
    });
    f(b.into());
    s.join().unwrap()
}

#[derive(Debug)]
struct Bus1 {
    can_fds: bool,
}

#[test]
fn authentication() {
    let test_one = |client_fds: bool, server_fds: bool, client_anon: bool, server_anon: bool| {
        let mut r = Ok(());
        let s = with_server(
            move |b| {
                b.negotiate_fds(server_fds).unwrap();
                b.set_anonymous(server_anon).unwrap();
            },
            |fd| {
                r = client(fd, |b| {
                    b.negotiate_fds(client_fds).unwrap();
                    b.set_anonymous(client_anon).unwrap();
                })
                .map_err(Error::from)
                .and_then(|bus| {
                    assert_eq!(
                        bus.call(call("Nope"), 0).unwrap_err().name,
                        names::SD_BUS_ERROR_UNKNOWN_OBJECT
                    );
                    bus.call(call("Exit"), 0)?;
                    assert_eq!(bus.can_send(b'h'), Ok(client_fds && server_fds));
                    assert_eq!(bus.bus_id(), Ok(ID));
                    Ok(())
                });
            },
        );
        if r.is_ok() {
            assert_eq!(s.unwrap().can_fds, client_fds && server_fds);
        }
        r
    };

    for (c, s) in [(true, true), (true, false), (false, true), (false, false)] {
        test_one(c, s, false, false).unwrap();
    }
    test_one(true, true, true, true).unwrap();
    test_one(true, true, false, true).unwrap();
}

#[test]
fn anonymous_client_is_rejected() {
    let (a, b) = UnixStream::pair().unwrap();
    let s = thread::spawn(move || {
        let bus = server(a.into(), |_| ()).unwrap();
        next(&bus).map(|m| m.map(|m| m.member().map(str::to_owned)))
    });
    let bus = client(b.into(), |b| b.set_anonymous(true).unwrap()).unwrap();
    assert_eq!(bus.call(call("Exit"), 0).unwrap_err().errno(), Errno::EPERM);
    bus.close();
    // The server only learns that the connection is gone.
    assert_eq!(s.join().unwrap(), Ok(Some(Some("Disconnected".into()))));
}

#[test]
fn description() {
    let l = UnixListener::bind_addr(
        &SocketAddr::from_abstract_name(format!("sd-bus-test-{}", std::process::id())).unwrap(),
    )
    .unwrap();
    let name = l.local_addr().unwrap().as_abstract_name().unwrap().to_vec();
    let address = format!("unix:abstract={}", String::from_utf8(name).unwrap());

    let s = thread::spawn(move || {
        let bus = server(l.accept().unwrap().0.into(), |_| ()).unwrap();
        let c = bus
            .get_owner_creds(
                SD_BUS_CREDS_EUID
                    | SD_BUS_CREDS_EGID
                    | SD_BUS_CREDS_PID
                    | SD_BUS_CREDS_COMM
                    | SD_BUS_CREDS_DESCRIPTION
                    | SD_BUS_CREDS_PIDFD
                    | SD_BUS_CREDS_SUPPLEMENTARY_GIDS,
            )
            .unwrap();
        assert_eq!(c.euid(), Ok(nix::unistd::getuid().as_raw()));
        assert_eq!(c.egid(), Ok(nix::unistd::getgid().as_raw()));
        assert_eq!(c.pid(), Ok(std::process::id() as i32));
        assert!(c.pidfd().is_ok());
        assert_eq!(c.description().as_deref(), Ok("wuffwuff"));
        let comm = std::fs::read_to_string("/proc/self/comm").unwrap();
        assert_eq!(c.comm(), Ok(comm.trim_end()));
        let mut ours: Vec<u32> = nix::unistd::getgroups()
            .unwrap()
            .iter()
            .map(|g| g.as_raw())
            .collect();
        let mut theirs = c.supplementary_gids().unwrap().to_vec();
        ours.sort();
        theirs.sort();
        assert_eq!(theirs, ours);

        let m = next(&bus).unwrap().unwrap();
        // On a direct connection the sender is the other end of the socket.
        assert_eq!(m.query_sender_privilege(None), Ok(true));
        m.reply_method_return(&("bar",)).unwrap();
        bus.flush_close();
    });

    let bus = Bus::new();
    bus.set_description("wuffwuff".into()).unwrap();
    bus.set_address(address).unwrap();
    bus.start().unwrap();
    assert_eq!(bus.call(call("Foo"), 0).unwrap().read::<&str>(), Ok("bar"));
    s.join().unwrap();
}

#[test]
fn watch_bind() {
    let dir = std::env::temp_dir().join(format!("sd-bus-watch-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let parent = dir.join("this/is/a");
    let path = parent.join("socket");

    let clients: Vec<_> = (0..2)
        .map(|_| {
            let address = format!("unix:path={}", path.display());
            thread::spawn(move || {
                let bus = Bus::new();
                bus.set_address(address).unwrap();
                bus.set_watch_bind(true).unwrap();
                bus.start().unwrap();
                assert_eq!(bus.state(), BusState::WatchBind);
                assert_eq!(bus.flush(), Err(Errno::EUNATCH));
                bus.call(call("Foobar"), 0).map(drop)
            })
        })
        .collect();

    // Create the directory slowly, and replace it by a chain of symlinks in the middle.
    let pause = || thread::sleep(Duration::from_millis(50));
    pause();
    std::fs::create_dir_all(&parent).unwrap();
    pause();
    std::fs::rename(&parent, dir.join("this/is/x")).unwrap();
    pause();
    std::os::unix::fs::symlink(dir.join("this/is/y"), &parent).unwrap();
    pause();
    std::os::unix::fs::symlink("x", dir.join("this/is/y")).unwrap();
    pause();
    let l = UnixListener::bind(&path).unwrap();

    for _ in 0..2 {
        let bus = server(l.accept().unwrap().0.into(), |_| ()).unwrap();
        next(&bus)
            .unwrap()
            .unwrap()
            .reply_method_return(&())
            .unwrap();
        bus.flush_close();
    }
    for c in clients {
        c.join().unwrap().unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn asynchronous_calls() {
    let r = with_server(
        |_| (),
        |fd| {
            let bus = client(fd, |b| b.set_connected_signal(true).unwrap()).unwrap();
            let mut m = call("Echo");
            m.append("one").unwrap();
            // Before the connection is up.
            let one = bus.send_with_reply(m, 0).unwrap();
            let slow = bus.send_with_reply(call("Slow"), 100_000).unwrap();
            let nope = bus.send_with_reply(call("Nope"), 0).unwrap();
            assert_eq!(bus.pending_method_calls(), 3);

            let m = next(&bus).unwrap().unwrap();
            assert!(m.is_signal(Some("org.freedesktop.DBus.Local"), Some("Connected")));

            let m = next(&bus).unwrap().unwrap();
            assert_eq!((m.reply_cookie(), m.read::<&str>()), (one, Ok("one")));
            let m = next(&bus).unwrap().unwrap();
            assert_eq!(m.reply_cookie(), nope);
            assert!(m.is_method_error(Some(names::SD_BUS_ERROR_UNKNOWN_OBJECT)));

            assert!(bus.is_reply_pending(slow));
            assert!(bus.timeout().unwrap() < u64::MAX);
            // A blocking call does not get in the way.
            let mut m = call("Echo");
            m.append("two").unwrap();
            assert_eq!(bus.call(m, 0).unwrap().read::<&str>(), Ok("two"));

            let m = next(&bus).unwrap().unwrap();
            assert_eq!(m.reply_cookie(), slow);
            assert_eq!(
                m.error(),
                Some(&Error::new(
                    names::SD_BUS_ERROR_NO_REPLY,
                    "Method call timed out"
                ))
            );
            assert_eq!(bus.pending_method_calls(), 0);
            assert_eq!(bus.timeout(), Ok(u64::MAX));

            let e = bus.call(call("Slow"), 50_000).unwrap_err();
            assert_eq!(e.errno(), Errno::ETIMEDOUT);
            bus.call(call("Exit"), 0).unwrap();
        },
    );
    r.unwrap();
}

#[test]
fn disconnect() {
    let r = with_server(
        |_| (),
        |fd| {
            let bus = client(fd, |_| ()).unwrap();
            let a = bus.send_with_reply(call("Slow"), 0).unwrap();
            let b = bus.send_with_reply(call("Drop"), 0).unwrap();
            for cookie in [a, b] {
                let m = next(&bus).unwrap().unwrap();
                assert_eq!(m.reply_cookie(), cookie);
                assert_eq!(
                    m.error(),
                    Some(&Error::new(
                        names::SD_BUS_ERROR_DISCONNECTED,
                        "Connection terminated"
                    ))
                );
            }
            let m = next(&bus).unwrap().unwrap();
            assert!(m.is_signal(Some("org.freedesktop.DBus.Local"), Some("Disconnected")));
            assert_eq!(m.sender(), Some("org.freedesktop.DBus.Local"));
            assert_eq!(bus.state(), BusState::Closed);
            assert_eq!(bus.process().err(), Some(Errno::ECONNRESET));
            assert_eq!(bus.send(call("Echo")), Err(Errno::ENOTCONN));
            assert_eq!(bus.fd(), Err(Errno::ENOTCONN));
        },
    );
    assert_eq!(r.err(), Some(Errno::ECANCELED));
}

#[test]
fn large_messages_and_descriptors() {
    let r = with_server(
        |_| (),
        |fd| -> () {
            let bus = client(fd, |_| ()).unwrap();
            let blob: Vec<u8> = (0..40_000_000u32).map(|i| (i % 251) as u8).collect();
            let null = std::fs::File::open("/dev/null").unwrap();
            let mut m = call("Echo");
            m.append_args(&(&blob, null.as_fd(), "after")).unwrap();
            // Larger than any socket buffer, hence written in pieces while the other end reads.
            let cookie = bus.send_with_reply(m, 0).unwrap();
            let mut m = call("Echo");
            m.append("next").unwrap();
            assert_eq!(bus.call(m, 0).unwrap().read::<&str>(), Ok("next"));

            let m = next(&bus).unwrap().unwrap();
            assert_eq!(m.reply_cookie(), cookie);
            let (b, fd, s): (&[u8], UnixFd, &str) = m.read_args().unwrap();
            assert!(b == blob);
            assert_ne!(fd.0.as_raw_fd(), null.as_raw_fd());
            assert_eq!(
                std::fs::read_link(format!("/proc/self/fd/{}", fd.0.as_raw_fd()))
                    .unwrap()
                    .to_str(),
                Some("/dev/null")
            );
            assert_eq!(s, "after");
            bus.call(call("Exit"), 0).unwrap();
        },
    );
    r.unwrap();
}

#[test]
fn unwanted_descriptors() {
    let r = with_server(
        |b| b.negotiate_fds(false).unwrap(),
        |fd| {
            let bus = client(fd, |_| ()).unwrap();
            let null = std::fs::File::open("/dev/null").unwrap();
            let mut m = call("Echo");
            m.append(&null.as_fd()).unwrap();
            // At this point nobody knows yet that the peer does not take them.
            let cookie = bus.send_with_reply(m, 0).unwrap();
            let m = next(&bus).unwrap().unwrap();
            assert_eq!(m.reply_cookie(), cookie);
            assert_eq!(m.error().unwrap().errno(), Errno::EOPNOTSUPP);

            let mut m = bus.new_method_call(None, "/", None, "Echo").unwrap();
            assert_eq!(m.append(&null.as_fd()), Err(Errno::EOPNOTSUPP));
            bus.call(call("Exit"), 0).unwrap();
        },
    );
    r.unwrap();
}

/// What a peer sends that does not play by the rules.
#[test]
fn garbage() {
    use std::io::Write;
    for (sent, e) in [
        (&b"foo"[..], Errno::EIO),
        (
            b"\0AUTH EXTERNAL\r\nDATA\r\nBEGIN\r\nxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            Errno::EBADMSG,
        ),
    ] {
        let (a, mut b) = UnixStream::pair().unwrap();
        let bus = server(a.into(), |_| ());
        let r = bus.and_then(|bus| {
            b.write_all(sent).unwrap();
            next(&bus).map(drop)
        });
        assert_eq!(r, Err(e));
    }

    let (a, b) = UnixStream::pair().unwrap();
    let bus = server(a.into(), |_| ()).unwrap();
    drop(b);
    assert!(
        next(&bus)
            .unwrap()
            .unwrap()
            .is_signal(None, Some("Disconnected"))
    );
}

#[test]
fn program_as_transport() -> BusResult {
    // Quits right away, hence the connection breaks down during authentication.
    let bus = Bus::new();
    bus.set_address("unixexec:path=true".into())?;
    bus.start()?;
    assert_eq!(bus.ensure_running(), Err(Errno::ENOTCONN));

    let bus = Bus::new();
    bus.set_address("unixexec:path=/nonexistent/program".into())?;
    bus.start()?;
    assert_eq!(bus.ensure_running(), Err(Errno::ENOTCONN));
    Ok(())
}
