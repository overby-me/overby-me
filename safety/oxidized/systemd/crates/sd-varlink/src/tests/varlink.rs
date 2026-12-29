use super::{call, connect, pump, socketpair};
use crate::json::{self, Builder, DispatchFlags, VariantType};
use crate::socket_util::set_passrights;
use crate::varlink_util::{varlink_execute_directory, varlink_server_new};
use crate::{
    ERROR_DISCONNECTED, ERROR_EXPECTED_MORE, ERROR_EXPECTED_UPGRADE, ERROR_INVALID_PARAMETER,
    ERROR_METHOD_NOT_FOUND, ERROR_PROTOCOL, ERROR_SYSTEM, ERROR_TIMEOUT, Link, LinkId,
    MODE_INVALID, MethodFlags, Reply, ReplyFlags, SERVER_MODE_MKDIR_0755, Server, ServerFlags,
    Source, Step, Varlink, error_is_invalid_parameter, error_to_errno,
};
use nix::sys::memfd::{MFdFlags, memfd_create};
use nix::sys::socket::{Shutdown, shutdown};
use sd_basic::json::{Value, json};
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;

const NONE: ServerFlags = ServerFlags::empty();

/// Servers change the umask of the whole process while they create their sockets, so nothing else
/// may make a file or directory at the same time.
static UMASK: Mutex<()> = Mutex::new(());

fn mkdir(path: impl AsRef<Path>) -> std::io::Result<()> {
    let _guard = UMASK.lock();
    std::fs::create_dir(path)
}

fn listen<M: 'static>(server: &Server<M>, address: &str, mode: u32) -> Result {
    let _guard = UMASK.lock();
    server.listen_address(address, mode)
}

/// A directory of its own for each test, removed afterwards. Not below `$TMPDIR`, which can be too
/// long for the address of a socket.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/varlink-test-{}-{n}", std::process::id()));
        mkdir(&path).unwrap();
        TempDir(path)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn memfd(content: &str) -> OwnedFd {
    let mut f = File::from(memfd_create(c"data", MFdFlags::MFD_CLOEXEC).unwrap());
    f.write_all(content.as_bytes()).unwrap();
    f.rewind().unwrap();
    f.into()
}

fn content(fd: impl AsFd) -> String {
    let mut s = String::new();
    let mut f = File::from(fd.as_fd().try_clone_to_owned().unwrap());
    f.rewind().unwrap();
    f.read_to_string(&mut s).unwrap();
    s
}

fn content_of(link: &Link<()>, i: usize) -> Result<String> {
    link.peek_dup_fd(i).map(content)
}

fn something(_: &mut (), link: &Link<()>, p: &Value, _: MethodFlags) -> Result {
    match (json::integer(&p["a"]), json::integer(&p["b"])) {
        (Some(a), Some(b)) => link.reply(json!({"sum": a + b})),
        _ => {
            assert_eq!(link.error("io.test.BadParameters", ()), Err(Errno::EBADR));
            Err(Errno::EBADR)
        }
    }
}

fn something_more(_: &mut (), link: &Link<()>, p: &Value, _: MethodFlags) -> Result {
    #[derive(Default)]
    struct Something {
        x: i32,
        y: i32,
    }
    static TABLE: &[json::DispatchField<Something>] = crate::dispatch_table! { Something;
        "a", VariantType::Integer, json::dispatch_int32, x, json::MANDATORY;
        "b", VariantType::Integer, json::dispatch_int32, y, json::MANDATORY;
    };
    let mut s = Something::default();
    link.dispatch(p, TABLE, &mut s)?;
    for i in 0..5 {
        link.notify(json!({"sum": s.x + s.y * i}))?;
    }
    link.reply(json!({"sum": s.x + s.y * 5}))
}

fn pass_fd(_: &mut (), link: &Link<()>, p: &Value, _: MethodFlags) -> Result {
    if p.get("fd").is_none() {
        return link.error_invalid_parameter_name("fd");
    }
    assert_eq!(p["fd"], "whoop");
    assert_eq!(link.n_fds(), Ok(3));
    for (i, expected) in ["foo", "bar", "quux"].iter().enumerate() {
        assert_eq!(content_of(link, i).unwrap(), *expected);
    }
    assert_eq!(content(link.take_fd(1).unwrap()), "bar");
    assert_eq!(link.take_fd(1).unwrap_err(), Errno::EBADF);
    assert_eq!(link.peek_fd(3), Err(Errno::ENXIO));

    assert_eq!(link.push_fd(memfd("miau")), Ok(0));
    assert_eq!(link.push_fd(memfd("wuff")), Ok(1));
    link.reply(json!({"yo": 88}))
}

#[test]
fn chat() {
    const OVERLOAD_CONNECTIONS: u32 = 20;

    let dir = TempDir::new();
    let address = dir.path("sub/socket");
    let server_address = address.clone();
    let (ready, wait_ready) = mpsc::channel();
    let (block, blocked) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let server: Server<()> = varlink_server_new(ServerFlags::ACCOUNT_UID);
        server.set_info("Vendor", "Product", "Version", "URL");
        server.set_description("our-server");
        server
            .bind_method_many(&[
                ("io.test.PassFD", pass_fd),
                ("io.test.DoSomething", something),
                ("io.test.DoSomethingMore", something_more),
                ("io.test.FailWithErrno", |_, link, p, _| {
                    link.dispatch_empty(p)?;
                    link.error_errno(Errno::EHWPOISON)
                }),
            ])
            .unwrap();
        assert_eq!(
            server.bind_method("io.test.PassFD", pass_fd),
            Err(Errno::EEXIST)
        );
        assert_eq!(
            server.bind_method("org.varlink.service.GetInfo", pass_fd),
            Err(Errno::EEXIST)
        );
        // The flood goes on while this blocks, so that all of it is there afterwards.
        server
            .bind_method("io.test.Block", move |_, link, _, _| {
                link.reply(())?;
                link.flush()?;
                let _ = blocked.recv();
                Ok(())
            })
            .unwrap();
        let handle = server.clone();
        server
            .bind_method("io.test.Done", move |_, _, _, flags| {
                assert_eq!(flags, MethodFlags::ONEWAY);
                handle.exit();
                Ok(())
            })
            .unwrap();
        server.bind_connect(|_, link| {
            assert_eq!(link.peer_uid(), Ok(nix::unistd::getuid().as_raw()));
            assert_eq!(link.peer_gid(), Ok(nix::unistd::getgid().as_raw()));
            assert_eq!(link.peer_pid(), Ok(std::process::id() as i32));
            link.set_allow_fd_passing_input(true)?;
            link.set_allow_fd_passing_output(true)
        });
        assert!(listen(&server, &server_address, 0o600).is_err());
        listen(&server, &server_address, 0o600 | SERVER_MODE_MKDIR_0755).unwrap();
        assert!(server.contains_socket(&server_address));
        server.set_connections_max(OVERLOAD_CONNECTIONS).unwrap();
        ready.send(()).unwrap();
        server.run(&mut ()).unwrap();
        assert_eq!(server.current_connections(), 0);
    });
    wait_ready.recv().unwrap();

    let mut c = Varlink::connect_url(&format!("unix:{address}")).unwrap();
    c.set_description("main-client");
    c.set_allow_fd_passing_input(true).unwrap();
    c.set_allow_fd_passing_output(true).unwrap();
    assert_eq!(c.peer_uid(), Ok(nix::unistd::getuid().as_raw()));

    // An error does not keep the connection from being used again.
    let r = c
        .collect_full("io.test.DoSomethingMore", json!({"a": 88, "c": 99}))
        .unwrap();
    assert_eq!(r.error_id.as_deref(), Some(ERROR_INVALID_PARAMETER));
    let i = json!({"a": 88, "b": 99});
    let sums = c.collect("io.test.DoSomethingMore", i.clone()).unwrap();
    let expected: Vec<Value> = (0..6).map(|x| json!({"sum": 88 + 99 * x})).collect();
    assert_eq!(sums, expected);

    let r = c.call_full("io.test.DoSomethingMore", i.clone()).unwrap();
    assert_eq!(r.error_id.as_deref(), Some(ERROR_EXPECTED_MORE));

    assert_eq!(
        c.call("io.test.DoSomething", i).unwrap(),
        json!({"sum": 88 + 99})
    );
    let r = c.call_full("io.test.DoSomething", ()).unwrap();
    assert_eq!(r.error_id.as_deref(), Some("io.test.BadParameters"));
    assert_eq!(r.parameters, json!({}));

    for (i, s) in ["foo", "bar", "quux"].iter().enumerate() {
        assert_eq!(c.push_fd(memfd(s)), Ok(i));
    }
    let mut r = c
        .call_full("io.test.PassFD", json!({"fd": "whoop"}))
        .unwrap();
    assert_eq!(r.error_id, None);
    assert_eq!(content(r.peek_fd(0).unwrap()), "miau");
    assert_eq!(content(r.take_fd(1).unwrap()), "wuff");
    assert_eq!(r.take_fd(1).unwrap_err(), Errno::EBADF);
    assert_eq!(r.take_fd(2).unwrap_err(), Errno::ENXIO);

    let r = c
        .call_full("io.test.PassFD", json!({"fdx": "whoopx"}))
        .unwrap();
    assert!(error_is_invalid_parameter(
        r.error_id.as_deref(),
        &r.parameters,
        Some("fd")
    ));
    let r = c
        .call_full("io.test.IDontExist", json!({"x": 5.5}))
        .unwrap();
    assert_eq!(r.error_id.as_deref(), Some(ERROR_METHOD_NOT_FOUND));
    assert_eq!(r.parameters, json!({"method": "io.test.IDontExist"}));
    assert_eq!(c.call("io.test.FailWithErrno", ()), Err(Errno::EHWPOISON));

    let info = c.call("org.varlink.service.GetInfo", ()).unwrap();
    assert_eq!(
        info,
        json!({
            "vendor": "Vendor", "product": "Product", "version": "Version", "url": "URL",
            "interfaces": ["io.systemd", "org.varlink.service"],
        })
    );

    // More connections than the server takes, and one that notices.
    c.call("io.test.Block", ()).unwrap();
    let mut connections: Vec<Varlink> = (0..OVERLOAD_CONNECTIONS)
        .map(|k| {
            let mut v = Varlink::connect_address(&address).unwrap();
            v.send("io.test.Rubbish", json!({"id": k})).unwrap();
            v.flush().unwrap();
            v
        })
        .collect();
    let mut overload = Varlink::connect_address(&address).unwrap();
    overload
        .invoke("io.test.Overload", json!({"foo": "bar"}))
        .unwrap();
    drop(block);
    let r = loop {
        match overload.process() {
            Ok(Step::Reply(r)) => break r,
            Ok(Step::Progress) => {}
            Ok(Step::Idle) => assert!(overload.wait(USEC_INFINITY).unwrap()),
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(r.error_id.as_deref(), Some(ERROR_DISCONNECTED));
    assert_eq!(r.parameters, json!({}));
    assert_eq!(r.flags, ReplyFlags::ERROR | ReplyFlags::LOCAL);
    assert!(!overload.is_connected());
    assert_eq!(overload.process().unwrap_err(), Errno::ENOTCONN);
    connections.clear();

    c.send("io.test.Done", ()).unwrap();
    c.flush().unwrap();
    server.join().unwrap();
}

#[test]
fn invalid_parameters() {
    #[derive(Default)]
    struct Parameters {
        iexist: Option<String>,
    }
    static TABLE: &[json::DispatchField<Parameters>] = crate::dispatch_table! { Parameters;
        "iexist", VariantType::String, json::dispatch_string, iexist, json::MANDATORY;
    };
    let server = Server::<()>::new(NONE);
    server
        .bind_method("foo.mytest.Invalid", |_, link, p, _| {
            link.dispatch(p, TABLE, &mut Parameters::default())?;
            link.reply(())
        })
        .unwrap();
    server
        .bind_method("foo.mytest.Empty", |_, link, p, _| {
            link.dispatch_empty(p)?;
            link.reply(())
        })
        .unwrap();
    server
        .bind_method("foo.mytest.First", |_, link, p, _| {
            link.error_invalid_parameter(p)
        })
        .unwrap();
    let mut c = connect(&server);
    for (method, p, bad) in [
        (
            "foo.mytest.Invalid",
            json!({"iexist": "foo", "idontexist": "bar"}),
            "idontexist",
        ),
        ("foo.mytest.Invalid", json!({"iexist": 1}), "iexist"),
        ("foo.mytest.Invalid", json!({}), "iexist"),
        ("foo.mytest.Empty", json!({"x": 1}), "x"),
        ("foo.mytest.First", json!({"y": 1}), "y"),
    ] {
        let r = call(&server, &mut (), &mut c, method, p);
        let error_id = r.error_id.as_deref();
        assert!(error_is_invalid_parameter(
            error_id,
            &r.parameters,
            Some(bad)
        ));
        assert!(error_is_invalid_parameter(error_id, &r.parameters, None));
        assert!(!error_is_invalid_parameter(
            error_id,
            &r.parameters,
            Some("q")
        ));
    }
    let r = call(&server, &mut (), &mut c, "foo.mytest.Empty", ());
    assert_eq!(r.into_result(), Ok(json!({})));
}

#[test]
fn nested_dispatch() {
    #[derive(Default)]
    struct Inner {
        mandatory: Option<String>,
        optional: Option<String>,
    }
    #[derive(Default)]
    struct Outer {
        inner: Inner,
    }
    fn dispatch_inner(_: &str, v: &Value, flags: DispatchFlags, t: &mut Inner) -> Result {
        static TABLE: &[json::DispatchField<Inner>] = crate::dispatch_table! { Inner;
            "mandatory", VariantType::String, json::dispatch_string, mandatory, json::MANDATORY;
            "optional",  VariantType::String, json::dispatch_string, optional,  0;
        };
        json::dispatch_nested(v, TABLE, flags, t)
    }
    // The flag of the outer field is not to make the inner fields mandatory as well.
    static TABLE: &[json::DispatchField<Outer>] = crate::dispatch_table! { Outer;
        "mandatoryField", VariantType::Object, dispatch_inner, inner, json::MANDATORY;
    };
    let mut o = Outer::default();
    json::dispatch(
        &json!({"mandatoryField": {"mandatory": "hi"}}),
        TABLE,
        DispatchFlags::empty(),
        &mut o,
    )
    .unwrap();
    assert_eq!(
        (o.inner.mandatory.as_deref(), o.inner.optional),
        (Some("hi"), None)
    );
}

#[test]
fn sentinels() {
    let server = Server::<()>::new(NONE);
    for (method, error) in [
        ("io.test.ErrorSentinel", Some("io.test.SentinelError")),
        ("io.test.EmptySentinel", None),
    ] {
        server
            .bind_method(method, move |_, link, _, _| link.set_sentinel(error))
            .unwrap();
    }
    server
        .bind_method("io.test.SentinelButReply", |_, link, _, _| {
            link.set_sentinel(Some("io.test.SentinelError"))?;
            link.reply(json!({"result": "explicit-reply"}))
        })
        .unwrap();
    server
        .bind_method("io.test.Pong", |_, link, _, _| {
            link.reply(json!({"result": "pong"}))
        })
        .unwrap();

    let mut c = connect(&server);
    let r = call(&server, &mut (), &mut c, "io.test.ErrorSentinel", ());
    assert_eq!(r.error_id.as_deref(), Some("io.test.SentinelError"));
    let r = call(&server, &mut (), &mut c, "io.test.EmptySentinel", ());
    assert_eq!((r.error_id, r.parameters), (None, json!({})));
    let r = call(&server, &mut (), &mut c, "io.test.SentinelButReply", ());
    assert_eq!(
        (r.error_id, r.parameters),
        (None, json!({"result": "explicit-reply"}))
    );

    // Without a reply to send the sentinel is ignored, and the connection still good.
    c.send("io.test.ErrorSentinel", ()).unwrap();
    let r = call(&server, &mut (), &mut c, "io.test.Pong", ());
    assert_eq!(r.parameters, json!({"result": "pong"}));
}

#[test]
fn sentinel_with_fds() {
    let flags = ServerFlags::ALLOW_FD_PASSING_INPUT | ServerFlags::ALLOW_FD_PASSING_OUTPUT;
    let server = Server::<()>::new(flags);
    server
        .bind_method("io.test.FDSentinel", |_, link, _, _| {
            link.set_sentinel(Some("io.test.SentinelError"))?;
            for (i, s) in ["alpha", "beta"].iter().enumerate() {
                assert_eq!(link.push_fd(memfd(s)), Ok(0));
                link.reply(json!({"index": i}))?;
            }
            Ok(())
        })
        .unwrap();
    let mut c = connect(&server);
    c.set_allow_fd_passing_input(true).unwrap();
    c.observe("io.test.FDSentinel", ()).unwrap();
    let replies = pump(&server, &mut (), &mut c);
    let seen: Vec<(Value, bool, String)> = replies
        .iter()
        .map(|r| {
            let index = r.parameters["index"].clone();
            (index, r.continues(), content(r.peek_fd(0).unwrap()))
        })
        .collect();
    assert_eq!(
        seen,
        [
            (json!(0), true, "alpha".into()),
            (json!(1), false, "beta".into())
        ]
    );
    assert!(c.is_idle());
}

#[test]
fn fds_belong_to_their_message() {
    #[derive(Default)]
    struct App {
        first: Option<Result<RawFd>>,
        second: Option<String>,
    }
    for upgradable in [NONE, ServerFlags::UPGRADABLE] {
        let flags = ServerFlags::ALLOW_FD_PASSING_INPUT | upgradable;
        let server = Server::<App>::new(flags);
        server
            .bind_method("io.test.OnewayPulse", |m: &mut App, link, _, flags| {
                assert_eq!(flags, MethodFlags::ONEWAY);
                m.first = Some(link.peek_fd(0));
                Ok(())
            })
            .unwrap();
        server
            .bind_method("io.test.DeliverFD", |m: &mut App, link, _, _| {
                m.second = link.peek_dup_fd(0).ok().map(content);
                link.reply(())
            })
            .unwrap();
        let mut c = connect(&server);
        c.set_allow_fd_passing_output(true).unwrap();
        c.send("io.test.OnewayPulse", ()).unwrap();
        c.push_dup_fd(memfd("second-message").as_fd()).unwrap();
        c.invoke("io.test.DeliverFD", ()).unwrap();
        c.flush().unwrap();

        let mut m = App::default();
        assert_eq!(pump(&server, &mut m, &mut c).len(), 1);
        assert_eq!(m.first, Some(Err(Errno::ENXIO)));
        assert_eq!(m.second.as_deref(), Some("second-message"));
    }

    // The same in the other direction.
    let server = Server::<()>::new(ServerFlags::ALLOW_FD_PASSING_OUTPUT);
    server
        .bind_method("io.test.DeliverReplies", |_, link, _, flags| {
            assert_eq!(flags, MethodFlags::MORE);
            link.notify(json!({"sequence": 0}))?;
            link.push_fd(memfd("second-message"))?;
            link.reply(json!({"sequence": 1}))
        })
        .unwrap();
    let mut c = connect(&server);
    c.set_allow_fd_passing_input(true).unwrap();
    c.observe("io.test.DeliverReplies", ()).unwrap();
    let replies = pump(&server, &mut (), &mut c);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0].peek_fd(0).unwrap_err(), Errno::ENXIO);
    assert_eq!(content(replies[1].peek_fd(0).unwrap()), "second-message");
}

#[test]
fn fds_need_permission() {
    let server = Server::<()>::new(NONE);
    server
        .bind_method("io.test.Fds", |_, link, _, _| {
            assert_eq!(link.n_fds(), Err(Errno::EPERM));
            assert_eq!(link.peek_fd(0), Err(Errno::EPERM));
            assert_eq!(link.push_fd(memfd("x")), Err(Errno::EPERM));
            link.reply(())
        })
        .unwrap();
    let mut c = connect(&server);
    assert_eq!(c.push_fd(memfd("x")), Err(Errno::EPERM));
    let r = call(&server, &mut (), &mut c, "io.test.Fds", ());
    assert_eq!(r.error_id, None);

    let mut c = Varlink::connect_fd(memfd("x")).unwrap();
    assert_eq!(c.set_allow_fd_passing_output(true), Err(Errno::ENOTSOCK));
}

#[test]
fn notify_then_error() {
    let server = Server::<()>::new(NONE);
    server
        .bind_method("io.test.NotifyThenError", |_, link, _, _| {
            link.notify(json!({"status": "in-progress"}))?;
            link.error("io.test.OperationFailed", ())
        })
        .unwrap();
    let mut c = connect(&server);
    c.observe("io.test.NotifyThenError", ()).unwrap();
    let replies = pump(&server, &mut (), &mut c);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0].error_id, None);
    assert!(replies[0].continues());
    assert_eq!(replies[0].parameters, json!({"status": "in-progress"}));
    assert_eq!(
        replies[1].error_id.as_deref(),
        Some("io.test.OperationFailed")
    );
    assert!(!replies[1].continues());
}

#[test]
fn errors_of_methods_are_sent() {
    let server = Server::<()>::new(NONE);
    server
        .bind_method("io.test.Errno", |_, _, _, _| Err(Errno::ENOANO))
        .unwrap();
    let mut c = connect(&server);
    let r = call(&server, &mut (), &mut c, "io.test.Errno", ());
    assert_eq!(r.error_id.as_deref(), Some(ERROR_SYSTEM));
    assert_eq!(
        r.parameters,
        json!({"origin": "linux", "errno": 55, "errnoName": "ENOANO"})
    );
    assert_eq!(r.into_result(), Err(Errno::ENOANO));
}

/// A mount point can have any name, and services pass such names on.
#[test]
fn text_that_no_message_can_have() {
    const BAD: &str = "/a/\u{fffe}";
    const SENTINEL: Option<&str> = Some("io.test.Nothing");
    let bad = || json!({"path": BAD});

    let flags = ServerFlags::ALLOW_FD_PASSING_OUTPUT | ServerFlags::UPGRADABLE;
    let server = Server::<Vec<LinkId>>::new(flags);
    let bind = |name: &str, f: crate::MethodFn<Vec<LinkId>, ()>| {
        server.bind_method(&format!("io.test.{name}"), f).unwrap();
    };
    bind("Reply", |_, link, _, _| {
        link.push_fd(memfd("x"))?;
        link.reply(json!({"path": BAD}))
    });
    bind("Key", |_, link, _, _| link.reply(json!({ BAD: 1 })));
    bind("Error", |_, link, _, _| {
        link.error("io.test.X", json!({"path": BAD}))
    });
    bind("Notify", |_, link, _, _| {
        link.notify(json!({"n": 1}))?;
        link.notify(json!({"path": BAD}))
    });
    bind("Sentinel", |_, link, _, _| {
        link.set_sentinel(SENTINEL)?;
        link.reply(json!({"n": 1}))?;
        link.reply(json!({"path": BAD}))
    });
    bind("Upgrade", |_, link, _, _| {
        link.respond_and_upgrade(json!({"path": BAD}))
    });
    bind("Defer", |m, link, _, _| {
        m.push(link.defer());
        Ok(())
    });
    bind("Good", |_, link, _, _| link.reply(json!({"n": 2})));

    let mut m = Vec::new();
    let mut c = connect(&server);
    c.set_allow_fd_passing_input(true).unwrap();
    let is_system_error = |r: &Reply| {
        assert_eq!(r.error_id.as_deref(), Some(ERROR_SYSTEM));
        assert_eq!(r.parameters["errnoName"], "EUCLEAN");
        assert!(r.fds.is_empty());
    };

    for method in ["Reply", "Key", "Error"] {
        let method = format!("io.test.{method}");
        is_system_error(&call(&server, &mut m, &mut c, &method, ()));
    }
    // What was sent before stays valid.
    for method in ["io.test.Notify", "io.test.Sentinel"] {
        c.observe(method, ()).unwrap();
        let replies = pump(&server, &mut m, &mut c);
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0].parameters, json!({"n": 1}));
        assert!(replies[0].continues());
        is_system_error(&replies[1]);
    }

    // With a delayed reply it is up to the application to send the error.
    c.invoke("io.test.Defer", ()).unwrap();
    assert!(pump(&server, &mut m, &mut c).is_empty());
    let link = server.link(m.pop().unwrap()).unwrap();
    assert_eq!(link.reply(bad()), Err(Errno::EUCLEAN));
    assert_eq!(link.error_errno(Errno::EUCLEAN), Err(Errno::EUCLEAN));
    is_system_error(&pump(&server, &mut m, &mut c)[0]);

    // Calls are refused before anything is sent, and the connection is as good as before.
    let unclean = Errno::EUCLEAN;
    assert_eq!(c.send("io.test.Good", bad()), Err(unclean));
    assert_eq!(c.invoke("io.test.Good", bad()), Err(unclean));
    assert_eq!(c.observe("io.test.Good", bad()), Err(unclean));
    assert_eq!(c.call("io.test.Good", bad()), Err(unclean));
    assert_eq!(c.collect("io.test.Good", bad()), Err(unclean));
    assert_eq!(c.call("io.test.\u{ffff}", ()), Err(unclean));
    let r = c.call_and_upgrade("io.test.Good", bad());
    assert_eq!(r.unwrap_err(), unclean);
    assert!(c.is_idle());
    let r = call(&server, &mut m, &mut c, "io.test.Good", ());
    assert_eq!(r.parameters, json!({"n": 2}));

    let mut peer = |text: String| {
        let (a, b) = socketpair();
        server.add_connection(a).unwrap();
        let mut b = File::from(b);
        b.write_all(format!("{text}\0").as_bytes()).unwrap();
        while server.run_once(&mut m, 0).unwrap() {}
        let mut reply = vec![0; 1000];
        let n = b.read(&mut reply).unwrap();
        String::from_utf8_lossy(&reply[..n]).into_owned()
    };
    let reply = peer(r#"{"method":"io.test.Upgrade","upgrade":true}"#.to_owned());
    assert!(reply.contains(r#""errnoName":"EUCLEAN""#), "{reply}");
    // From others such text is a protocol violation, as a broken character is.
    let text = format!("{{\"method\":\"io.test.Good\",\"parameters\":{{\"a\":\"{BAD}\"}}}}");
    assert_eq!(peer(text), "");
}

#[test]
fn errors_as_errnos() {
    let e = |id: &str, p: Value| error_to_errno(id, &p);
    assert_eq!(e(ERROR_TIMEOUT, json!({})), Errno::ETIMEDOUT);
    assert_eq!(e("io.test.Foo", json!({})), Errno::EBADR);
    assert_eq!(e(ERROR_SYSTEM, json!({})), Errno::EBADR);
    assert_eq!(e(ERROR_SYSTEM, json!({"errno": 2})), Errno::ENOENT);
    assert_eq!(e(ERROR_SYSTEM, json!({"errno": -2})), Errno::EBADR);
    assert_eq!(
        e(ERROR_SYSTEM, json!({"errnoName": "ENOENT"})),
        Errno::ENOENT
    );
    assert_eq!(
        e(ERROR_SYSTEM, json!({"errnoName": "EFOO", "errno": 2})),
        Errno::EBADR
    );
    assert_eq!(
        e(ERROR_SYSTEM, json!({"errno": 2, "origin": "hurd"})),
        Errno::EBADR
    );
}

#[derive(Default)]
struct App {
    stashed: Vec<Link<u32>>,
    deferred: Vec<LinkId>,
    waited: bool,
    disconnected: Vec<u32>,
}

fn delaying_server() -> Server<App, u32> {
    let server = Server::<App, u32>::new(NONE);
    server
        .bind_method("io.test.Stash", |m: &mut App, link, _, _| {
            m.stashed.push(link.clone());
            Ok(())
        })
        .unwrap();
    server
        .bind_method("io.test.Defer", |m: &mut App, link, _, _| {
            *link.userdata() += 1;
            m.deferred.push(link.defer());
            Ok(())
        })
        .unwrap();
    server
        .bind_method("io.test.Forget", |_, _, _, _| Ok(()))
        .unwrap();
    server
        .bind_method("io.test.Again", |m: &mut App, link, p, _| {
            if !std::mem::replace(&mut m.waited, true) {
                assert_eq!(link.current_method().unwrap(), "io.test.Again");
                assert_eq!(*link.current_parameters().unwrap(), *p);
                m.deferred.push(link.defer());
                return Ok(());
            }
            link.reply(p.clone())
        })
        .unwrap();
    server.bind_disconnect(|m: &mut App, link| {
        assert!(!link.is_connected());
        m.stashed.retain(|l| l != link);
        m.disconnected.push(*link.userdata());
    });
    server
}

#[test]
fn delayed_replies() {
    let server = delaying_server();
    let mut m = App::default();
    let mut c = connect(&server);

    // By keeping the link.
    c.invoke("io.test.Stash", ()).unwrap();
    c.invoke("io.test.Defer", ()).unwrap();
    assert!(pump(&server, &mut m, &mut c).is_empty());
    let link = m.stashed.pop().unwrap();
    assert!(!link.is_idle());
    // The second call has to wait for the reply to the first one.
    assert!(m.deferred.is_empty());
    link.reply(json!({"x": 1})).unwrap();
    assert_eq!(link.reply(()), Err(Errno::EBUSY));
    drop(link);
    let replies = pump(&server, &mut m, &mut c);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].parameters, json!({"x": 1}));

    // By the ID of the connection.
    let link = server.link(m.deferred.pop().unwrap()).unwrap();
    assert_eq!(*link.userdata(), 1);
    assert_eq!(link.error("io.test.Late", ()), Err(Errno::EBADR));
    let replies = pump(&server, &mut m, &mut c);
    assert_eq!(replies[0].error_id.as_deref(), Some("io.test.Late"));
    assert!(m.disconnected.is_empty());
}

#[test]
fn streaming_replies() {
    let server = delaying_server();
    let mut m = App::default();
    let mut c = connect(&server);
    c.observe("io.test.Stash", ()).unwrap();
    assert!(pump(&server, &mut m, &mut c).is_empty());
    for i in 0..3 {
        m.stashed[0].notify(json!({"i": i})).unwrap();
        let replies = pump(&server, &mut m, &mut c);
        assert_eq!(replies.len(), 1);
        assert!(replies[0].continues());
        assert_eq!(replies[0].parameters, json!({"i": i}));
    }

    // The client goes away, which the server notices even though it has nothing to send.
    drop(c);
    while !m.stashed.is_empty() {
        assert!(server.run_once(&mut m, 5_000_000).unwrap());
    }
    assert_eq!(m.disconnected, [0]);
    assert_eq!(server.current_connections(), 0);
    assert!(server.links().is_empty());
}

#[test]
fn notify_needs_more() {
    let server = delaying_server();
    let mut m = App::default();
    let mut c = connect(&server);
    c.invoke("io.test.Stash", ()).unwrap();
    pump(&server, &mut m, &mut c);
    let link = m.stashed.pop().unwrap();
    assert_eq!(link.notify(json!({"i": 1})), Err(Errno::EBADE));
    drop(link);
    let replies = pump(&server, &mut m, &mut c);
    assert_eq!(replies[0].error_id.as_deref(), Some(ERROR_EXPECTED_MORE));
}

#[test]
fn methods_must_reply_or_say_that_they_will() {
    let server = delaying_server();
    let mut m = App::default();
    let mut c = connect(&server);
    c.invoke("io.test.Forget", ()).unwrap();
    let replies = pump(&server, &mut m, &mut c);
    assert_eq!(replies[0].error_id.as_deref(), Some(ERROR_DISCONNECTED));
    assert_eq!(m.disconnected, [0]);

    // Nobody waits for a reply here, so there is nothing to forget.
    let mut c = connect(&server);
    c.send("io.test.Forget", ()).unwrap();
    assert!(pump(&server, &mut m, &mut c).is_empty());
    assert!(c.is_connected());
}

#[test]
fn dispatch_again() {
    let server = delaying_server();
    let mut m = App::default();
    let mut c = connect(&server);
    let p = json!({"some": ["parameters"]});
    c.invoke("io.test.Again", p.clone()).unwrap();
    assert!(pump(&server, &mut m, &mut c).is_empty());

    let link = server.link(m.deferred[0]).unwrap();
    assert!(!link.ready());
    link.dispatch_again().unwrap();
    assert!(link.ready() && server.ready());
    drop(link);
    let replies = pump(&server, &mut m, &mut c);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].parameters, p);
    let link = server.link(m.deferred[0]).unwrap();
    assert_eq!(link.dispatch_again(), Err(Errno::EBUSY));
}

/// What a client gets that sends `text`.
fn raw(server: &Server<App, u32>, m: &mut App, text: &str) -> Vec<Value> {
    let (a, b) = socketpair();
    server.add_connection(a).unwrap();
    let mut f = File::from(b);
    f.write_all(text.as_bytes()).unwrap();
    while server.run_once(m, 0).unwrap() {}
    let mut out = Vec::new();
    match f.read_to_end(&mut out) {
        Ok(_) => out.extend(b"\"closed\"\0"),
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock),
    }
    out.split(|c| *c == 0)
        .filter(|s| !s.is_empty())
        .map(|s| sd_basic::json::parse(s, sd_basic::json::ParseFlags::empty()).unwrap())
        .collect()
}

#[test]
fn malformed_messages_close_the_connection() {
    let server = delaying_server();
    let mut m = App {
        waited: true,
        ..App::default()
    };
    let mut raw = |text: &str| raw(&server, &mut m, text);

    let good = r#"{"method":"io.test.Again","parameters":{"a":1}}"#;
    let reply = json!({"parameters": {"a": 1}});
    assert_eq!(raw(&format!("{good}\0")), std::slice::from_ref(&reply));
    assert_eq!(raw(&format!("{good}\0{good}\0")), [reply.clone(), reply]);
    assert_eq!(raw(good), [] as [Value; 0]);
    for p in [
        "",
        r#","parameters":null"#,
        r#","parameters":{}"#,
        r#","more":false"#,
    ] {
        let text = format!("{{\"method\":\"io.test.Again\"{p}}}\0");
        assert_eq!(raw(&text), [json!({})], "{text}");
    }
    for bad in [
        "foo\0",
        "[]\0",
        "{}\0",
        "{\"method\":1}\0",
        "{\"method\":\"io.test.Again\",\"foo\":1}\0",
        "{\"method\":\"io.test.Again\",\"parameters\":[]}\0",
        "{\"method\":\"io.test.Again\",\"more\":1}\0",
        "{\"method\":\"io.test.Again\",\"more\":true,\"upgrade\":true}\0",
        "{\"method\":\"io.test.Again\",\"method\":\"io.test.Again\"}\0",
    ] {
        assert_eq!(raw(bad), [json!("closed")], "{bad}");
    }
    // It is up to the method to look at its parameters.
    let twice = r#"{"parameters":{"a":1,"b":{"c":1,"c":2}}}"#;
    let call = twice.replacen('{', r#"{"method":"io.test.Again","#, 1) + "\0";
    assert_eq!(raw(&call)[0].to_string(), twice);
}

#[test]
fn malformed_replies_are_errors() {
    for bad in [
        "{\"foo\":1}\0",
        "{\"error\":1}\0",
        "{\"parameters\":1}\0",
        "{\"continues\":true}\0",
        "{\"parameters\":{},\"parameters\":{}}\0",
    ] {
        let (a, b) = socketpair();
        let mut c = Varlink::connect_fd(a).unwrap();
        c.invoke("io.test.Foo", ()).unwrap();
        File::from(b.try_clone().unwrap())
            .write_all(bad.as_bytes())
            .unwrap();
        let r = loop {
            match c.process().unwrap() {
                Step::Reply(r) => break r,
                Step::Progress => {}
                Step::Idle => panic!("{bad}"),
            }
        };
        assert_eq!(r.error_id.as_deref(), Some(ERROR_PROTOCOL), "{bad}");
    }
}

#[test]
fn timeouts() {
    let server = delaying_server();
    let mut m = App::default();
    let mut c = connect(&server);
    assert_eq!(c.timeout(), Ok(USEC_INFINITY));
    c.set_relative_timeout(20_000);
    c.invoke("io.test.Stash", ()).unwrap();
    pump(&server, &mut m, &mut c);
    assert_ne!(c.timeout(), Ok(USEC_INFINITY));
    assert_eq!(c.wait(USEC_INFINITY), Ok(false));
    assert!(matches!(c.process(), Ok(Step::Progress)));
    let Ok(Step::Reply(r)) = c.process() else {
        panic!();
    };
    assert_eq!(r.error_id.as_deref(), Some(ERROR_TIMEOUT));

    let mut c = connect(&server);
    c.set_relative_timeout(20_000);
    assert_eq!(c.call("io.test.Stash", ()), Err(Errno::ETIME));
}

#[test]
fn calls_are_refused_while_busy() {
    let server = delaying_server();
    let mut c = connect(&server);
    c.invoke("io.test.Stash", ()).unwrap();
    assert_eq!(c.call("io.test.Stash", ()), Err(Errno::EBUSY));
    assert_eq!(c.observe("io.test.Stash", ()), Err(Errno::EBUSY));
    assert!(!c.is_idle());
    let mut c = connect(&server);
    c.observe("io.test.Stash", ()).unwrap();
    assert_eq!(c.invoke("io.test.Stash", ()), Err(Errno::EBUSY));
    assert_eq!(c.send("io.test.Stash", ()), Err(Errno::EBUSY));
    c.close();
    assert_eq!(c.send("io.test.Stash", ()), Err(Errno::ENOTCONN));
    assert!(c.is_idle());
}

/// Reads to the end, and writes what that was, backwards.
fn reverse(input: OwnedFd, output: OwnedFd) {
    let mut buf = Vec::new();
    File::from(input).read_to_end(&mut buf).unwrap();
    buf.reverse();
    File::from(output).write_all(&buf).unwrap();
}

fn upgrade_server(address: String, client: impl FnOnce(&str) + Send + 'static) {
    let server = Server::<()>::new(ServerFlags::UPGRADABLE);
    server.set_description("upgrade-server");
    server
        .bind_method("io.test.Upgrade", |_, link, _, flags| {
            assert_eq!(flags, MethodFlags::UPGRADE);
            let (input, output) = link.reply_and_upgrade(())?;
            thread::spawn(|| reverse(input, output));
            Ok(())
        })
        .unwrap();
    server
        .bind_method("io.test.RespondUpgrade", |_, link, _, _| {
            link.respond_and_upgrade(json!({"greeting": "aloha"}))
        })
        .unwrap();
    server.bind_upgrade(|_, link, input, output| {
        assert!(!link.is_connected());
        thread::spawn(|| reverse(input, output));
        Ok(())
    });
    server
        .bind_method("io.test.UpgradeWithoutFlag", |_, link, _, _| {
            assert_eq!(link.reply_and_upgrade(()).unwrap_err(), Errno::EPROTO);
            assert!(!link.is_connected());
            Ok(())
        })
        .unwrap();
    server
        .bind_method("io.test.RespondUpgradeWithoutFlag", |_, link, _, _| {
            assert_eq!(link.respond_and_upgrade(()), Err(Errno::EPROTO));
            link.reply(())
        })
        .unwrap();
    let handle = server.clone();
    server
        .bind_method("io.test.Done", move |_, _, _, _| {
            handle.exit();
            Ok(())
        })
        .unwrap();
    listen(&server, &address, 0o600).unwrap();
    let t = thread::spawn(move || {
        client(&address);
        let mut c = Varlink::connect_address(&address).unwrap();
        c.send("io.test.Done", ()).unwrap();
        c.flush().unwrap();
    });
    server.run(&mut ()).unwrap();
    t.join().unwrap();
}

#[test]
fn upgrades() {
    let dir = TempDir::new();
    upgrade_server(dir.path("socket"), |address| {
        for (method, expected) in [
            ("io.test.Upgrade", json!({})),
            ("io.test.RespondUpgrade", json!({"greeting": "aloha"})),
        ] {
            let mut c = Varlink::connect_address(address).unwrap();
            let (reply, fds) = c.call_and_upgrade(method, ()).unwrap();
            assert_eq!((reply.error_id, reply.parameters), (None, expected));
            assert!(!c.is_connected());
            let (input, output) = fds.unwrap();
            assert_ne!(input.as_raw_fd(), output.as_raw_fd());
            let mut output = File::from(output);
            output.write_all(b"Hello!").unwrap();
            shutdown(output.as_raw_fd(), Shutdown::Write).unwrap();
            let mut s = String::new();
            File::from(input).read_to_string(&mut s).unwrap();
            assert_eq!(s, "!olleH");
        }

        let mut c = Varlink::connect_address(address).unwrap();
        c.call("io.test.RespondUpgradeWithoutFlag", ()).unwrap();
        // The connection goes on as before if the server has no such method.
        let (reply, fds) = c.call_and_upgrade("io.test.Foo", ()).unwrap();
        assert_eq!(reply.error_id.as_deref(), Some(ERROR_METHOD_NOT_FOUND));
        assert!(fds.is_none());
        c.call("io.test.RespondUpgradeWithoutFlag", ()).unwrap();
    });
}

#[test]
fn upgrade_with_data_right_behind() {
    let dir = TempDir::new();
    upgrade_server(dir.path("socket"), |address| {
        use std::os::unix::net::UnixStream;
        let mut s = UnixStream::connect(address).unwrap();
        s.write_all(b"{\"method\":\"io.test.Upgrade\",\"upgrade\":true}\0Pipelined!")
            .unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"{}\0!denilepiP");
    });
}

#[test]
fn upgrade_needs_a_flag() {
    use crate::idl::{Interface, REQUIRES_MORE, REQUIRES_UPGRADE, interface, method_full};
    static INTERFACE: Interface = interface(
        "io.test",
        &[
            method_full("Upgrade", REQUIRES_UPGRADE, &[]),
            method_full("More", REQUIRES_MORE, &[]),
        ],
    );
    let server = Server::<()>::new(ServerFlags::UPGRADABLE);
    server.add_interface(&INTERFACE).unwrap();
    for method in ["io.test.Upgrade", "io.test.More"] {
        server
            .bind_method(method, |_, link, _, _| link.reply(()))
            .unwrap();
    }
    let mut c = connect(&server);
    let r = call(&server, &mut (), &mut c, "io.test.Upgrade", ());
    assert_eq!(r.error_id.as_deref(), Some(ERROR_EXPECTED_UPGRADE));
    let r = call(&server, &mut (), &mut c, "io.test.More", ());
    assert_eq!(r.error_id.as_deref(), Some(ERROR_EXPECTED_MORE));
    c.observe("io.test.More", ()).unwrap();
    assert_eq!(pump(&server, &mut (), &mut c)[0].error_id, None);
}

#[test]
fn execute_directory() {
    let dir = TempDir::new();
    let names = ["alpha", "beta", "gamma"];
    let (ready, wait_ready) = mpsc::channel();
    let links = dir.path("links");
    mkdir(&links).unwrap();
    // The first one is in the directory itself, the others have links there.
    let path = |n: &str| {
        dir.path(&if n == "alpha" {
            "links/alpha".into()
        } else {
            format!("{n}.sock")
        })
    };
    let sockets = names.map(path);
    let servers = names.map(|name| {
        let address = path(name);
        let ready = ready.clone();
        thread::spawn(move || {
            let server: Server<()> = varlink_server_new(NONE);
            server
                .bind_method("io.test.ExecDirPing", move |_, link, _, _| {
                    link.reply(json!({ "name": name }))
                })
                .unwrap();
            listen(&server, &address, 0o600).unwrap();
            server.set_exit_on_idle(true);
            ready.send(()).unwrap();
            server.run(&mut ()).unwrap();
        })
    });
    drop(ready);
    for _ in names {
        wait_ready.recv().unwrap();
    }
    for (name, socket) in names.iter().zip(&sockets).skip(1) {
        std::os::unix::fs::symlink(socket, format!("{links}/{name}")).unwrap();
    }
    std::os::unix::fs::symlink("nowhere", format!("{links}/dead")).unwrap();

    let mut seen = Vec::new();
    let go = |path: &str, seen: &mut Vec<Value>| {
        varlink_execute_directory(
            path,
            "io.test.ExecDirPing",
            &Value::NULL,
            false,
            USEC_INFINITY,
            |_, r| {
                assert_eq!(r.error_id, None);
                seen.push(r.parameters["name"].clone());
                Ok(())
            },
        )
    };
    assert_eq!(go(&links, &mut seen), Ok(3));
    seen.sort_by_key(Value::to_string);
    assert_eq!(seen, names);
    for t in servers {
        t.join().unwrap();
    }

    assert_eq!(
        go(&dir.path("does-not-exist"), &mut seen),
        Err(Errno::ENOENT)
    );
    let empty = dir.path("empty");
    mkdir(&empty).unwrap();
    assert_eq!(go(&empty, &mut seen), Ok(0));
    assert_eq!(seen.len(), 3);
}

#[test]
fn connections_are_counted() {
    #[derive(Default)]
    struct Counter(u32);
    let server = Server::<Counter>::new(ServerFlags::ACCOUNT_UID);
    server.bind_disconnect(|m: &mut Counter, _| m.0 += 1);
    server.set_connections_per_uid_max(1).unwrap();
    assert_eq!(server.set_connections_max(0), Err(Errno::EINVAL));
    let mut m = Counter::default();

    // No credentials, so there is no telling whether it is allowed.
    let (a, b) = socketpair();
    assert_eq!(
        server.add_connection_pair(a, b, None),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(server.current_connections(), 0);

    let (a, _b) = socketpair();
    let id = server.add_connection(a).unwrap();
    assert_eq!(server.current_connections(), 1);
    let (a, _c) = socketpair();
    assert_eq!(server.add_connection(a), Err(Errno::EPERM));
    assert_eq!(server.current_connections(), 1);

    server.link(id).unwrap().close();
    assert_eq!(server.current_connections(), 0);
    assert!(server.link(id).is_none());
    assert_eq!(m.0, 0);
    assert!(!server.process(&mut m, id, 0));
    assert_eq!(m.0, 1);

    let (a, _d) = socketpair();
    let other = server.add_connection(a).unwrap();
    assert_ne!(other, id);
}

#[test]
fn an_event_loop_of_the_application() {
    // Everything that Server::run() uses is public, and does not need more than this.
    let dir = TempDir::new();
    let address = dir.path("socket");
    let server = Server::<()>::new(NONE);
    server
        .bind_method("io.test.DoSomething", something)
        .unwrap();
    listen(&server, &address, MODE_INVALID).unwrap();
    let mode = std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(&address).unwrap());
    assert_eq!(mode & 0o777, 0o666);

    let mut c = Varlink::connect_address(&address).unwrap();
    c.invoke("io.test.DoSomething", json!({"a": 1, "b": 2}))
        .unwrap();
    let mut reply = None;
    while reply.is_none() {
        for item in server.poll_items() {
            let mut fds = [libc::pollfd {
                fd: item.fd,
                events: item.events,
                revents: 0,
            }];
            // SAFETY: one element, and the count says so.
            unsafe { libc::poll(fds.as_mut_ptr(), 1, 0) };
            match item.source {
                Source::Listen if fds[0].revents != 0 => {
                    assert!(server.accept(&mut (), item.fd).unwrap().is_some());
                    assert_eq!(server.accept(&mut (), item.fd), Ok(None));
                }
                Source::Link(id) if fds[0].revents != 0 => {
                    server.process(&mut (), id, fds[0].revents);
                }
                _ => {}
            }
        }
        match c.process().unwrap() {
            Step::Reply(r) => reply = Some(r),
            Step::Progress => {}
            Step::Idle => {
                c.wait(1000).unwrap();
            }
        }
    }
    assert_eq!(reply.unwrap().parameters, json!({"sum": 3}));
}

#[test]
fn serialization_of_sockets() {
    let dir = TempDir::new();
    let address = dir.path("socket");
    // The whole machine shares these names, and with it others who run the tests.
    let name = format!("@sd-varlink-test-{}", std::process::id());
    let old = Server::<()>::new(NONE);
    listen(&old, &address, 0o600).unwrap();
    listen(&old, &name, MODE_INVALID).unwrap();

    let text = old
        .serialize(Some("foo"), |fd| {
            use std::os::fd::IntoRawFd;
            Ok(fd.try_clone_to_owned().unwrap().into_raw_fd())
        })
        .unwrap();
    old.shutdown();
    assert!(old.listen_fds().is_empty());

    let new = Server::<()>::new(NONE);
    new.bind_method("io.test.DoSomething", something).unwrap();
    // SAFETY: the number comes from the serialization, which owns the descriptor.
    let take = |s: &str| Ok(unsafe { OwnedFd::from_raw_fd(s.parse().unwrap()) });
    for line in text.lines() {
        let value = line.strip_prefix("varlink-server-foo-").unwrap();
        new.deserialize_one(value, take).unwrap();
    }
    assert!(new.contains_socket(&address));
    assert!(new.contains_socket(&name));
    assert!(!new.contains_socket("/foo"));
    assert_eq!(
        new.deserialize_one("socket-address=/foo", take),
        Err(Errno::EBADF)
    );
    assert_eq!(new.deserialize_one("foo", take), Err(Errno::EINVAL));

    let mut c = Varlink::connect_address(&address).unwrap();
    let r = call(
        &new,
        &mut (),
        &mut c,
        "io.test.DoSomething",
        json!({"a": 1, "b": 1}),
    );
    assert_eq!(r.parameters, json!({"sum": 2}));
}

#[test]
fn big_messages() {
    let server = Server::<()>::new(NONE);
    server
        .bind_method("io.test.Echo", |_, link, p, _| link.reply(p.clone()))
        .unwrap();
    let mut c = connect(&server);
    let p = json!({"data": "x".repeat(5_000_000)});
    let r = call(&server, &mut (), &mut c, "io.test.Echo", p.clone());
    assert_eq!(r.parameters, p);

    let p = json!({"data": "x".repeat(17_000_000)});
    assert_eq!(c.invoke("io.test.Echo", p), Err(Errno::ENOBUFS));
}

#[test]
fn many_small_messages() {
    let server = Server::<()>::new(NONE);
    server
        .bind_method("io.test.Echo", |_, link, p, _| link.reply(p.clone()))
        .unwrap();
    let mut c = connect(&server);
    for i in 0..2000 {
        c.invoke("io.test.Echo", json!({ "i": i })).unwrap();
    }
    let replies = pump(&server, &mut (), &mut c);
    assert_eq!(replies.len(), 2000);
    for (i, r) in replies.iter().enumerate() {
        assert_eq!(r.parameters, json!({ "i": i }));
    }
}

#[test]
fn addresses() {
    let error = |url: &str| Varlink::connect_url(url).map(|_| ()).unwrap_err();
    assert_eq!(error("foo"), Errno::EPROTONOSUPPORT);
    assert_eq!(error("foobar:/x"), Errno::EPROTONOSUPPORT);
    assert_eq!(error("Foo:/x"), Errno::EPROTONOSUPPORT);
    assert_eq!(error("unix:/x;mode=0666"), Errno::EPROTONOSUPPORT);
    assert_eq!(error("unix:x"), Errno::EINVAL);
    assert_eq!(error("unix:/x/../y"), Errno::EINVAL);
    assert_eq!(error("exec:x"), Errno::EINVAL);
    assert_eq!(error("ssh-unix:foo"), Errno::EINVAL);
    assert_eq!(error("ssh-unix:foo:bar"), Errno::EINVAL);
    assert_eq!(error("ssh-exec:foo:"), Errno::EINVAL);
    assert_eq!(error("unix:/does/not/exist"), Errno::ENOENT);
    assert_eq!(
        error("unix:@sd-varlink-test-does-not-exist"),
        Errno::ECONNREFUSED
    );

    // Longer than fits into a socket address.
    let dir = TempDir::new();
    let long = dir.path(&"x".repeat(100));
    mkdir(&long).unwrap();
    let server = Server::<()>::new(NONE);
    server
        .bind_method("io.test.DoSomething", something)
        .unwrap();
    let short = dir.path("s");
    listen(&server, &short, 0o600).unwrap();
    std::os::unix::fs::symlink(&short, format!("{long}/socket")).unwrap();
    let mut c = Varlink::connect_address(&format!("{long}/socket")).unwrap();
    let r = call(
        &server,
        &mut (),
        &mut c,
        "io.test.DoSomething",
        json!({"a": 1, "b": 1}),
    );
    assert_eq!(r.parameters, json!({"sum": 2}));
}

#[test]
fn strict_servers_let_the_kernel_refuse_fds() {
    let (a, b) = socketpair();
    if set_passrights(a.as_raw_fd(), true).is_err() {
        // Before Linux 6.16.
        return;
    }
    let server = Server::<()>::new(ServerFlags::FD_PASSING_INPUT_STRICT);
    set_passrights(a.as_raw_fd(), false).unwrap();
    server.add_connection(a).unwrap();
    let mut c = Varlink::connect_fd(b).unwrap();
    c.set_allow_fd_passing_output(true).unwrap();
    c.push_fd(memfd("x")).unwrap();
    c.invoke("org.varlink.service.GetInfo", ()).unwrap();
    assert!(c.process().is_err());
}

#[test]
fn the_server_is_part_of_the_application() {
    struct Manager {
        server: Server<Manager>,
        n_calls: u32,
    }
    fn count(m: &mut Manager, link: &Link<()>, _: &Value, _: MethodFlags) -> Result {
        m.n_calls += 1;
        link.reply(
            Builder::new()
                .unsigned("calls", m.n_calls)
                .unsigned("connections", m.server.current_connections()),
        )
    }
    let mut m = Manager {
        server: Server::new(NONE),
        n_calls: 0,
    };
    m.server
        .bind_method_many(&[("io.test.Count", count)])
        .unwrap();
    let mut c = connect(&m.server);
    let server = m.server.clone();
    for i in 1..3 {
        let r = call(&server, &mut m, &mut c, "io.test.Count", ());
        assert_eq!(r.parameters, json!({"calls": i, "connections": 1}));
    }
}

#[test]
fn methods_of_all_services() {
    use crate::interfaces::varlink_io_systemd_service::*;
    let server = Server::<()>::new(NONE);
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_SERVICE)
        .unwrap();
    server
        .bind_method_many(&[
            ("io.systemd.service.Ping", varlink_method_ping),
            (
                "io.systemd.service.GetLogLevel",
                varlink_method_get_log_level,
            ),
            (
                "io.systemd.service.GetEnvironment",
                varlink_method_get_environment,
            ),
            (
                "io.systemd.service.SetLogLevel",
                varlink_method_set_log_level,
            ),
        ])
        .unwrap();
    let mut c = connect(&server);
    let mut go = |method: &str, p: Value| {
        call(
            &server,
            &mut (),
            &mut c,
            &format!("io.systemd.service.{method}"),
            p,
        )
        .into_result()
    };
    assert_eq!(go("Ping", Value::NULL), Ok(json!({})));
    let level = go("GetLogLevel", Value::NULL).unwrap();
    assert_eq!(level, json!({"level": sd_basic::log::log_get_max_level()}));
    assert_eq!(go("SetLogLevel", level), Ok(json!({})));
    assert_eq!(go("SetLogLevel", json!({"level": 9})), Err(Errno::EINVAL));
    let environment = go("GetEnvironment", Value::NULL).unwrap();
    let path = format!("PATH={}", std::env::var("PATH").unwrap());
    assert!(
        json::variant_strv(&environment["environment"])
            .unwrap()
            .contains(&path)
    );
}
