//! `src/test/test-qmp-client.c`. Its tests of the JSON stream are in sd-varlink. Upstream's QEMU is a coroutine on the
//! event loop of the client, here it is a thread, and what upstream's client awaits is a callback.

use std::cell::Cell;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::thread::JoinHandle;
use std::time::Duration;

use sd_basic::errno::errno_is_disconnect;
use sd_basic::json::json;
use sd_event::{EventLoop, PRIORITY_NORMAL};

use super::*;

struct Client {
    event: EventLoop<Self>,
}

impl HasEventLoop for Client {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

/// QEMU's side of the connection.
struct Mock(JsonStream);

impl Mock {
    fn new(fd: UnixStream) -> Self {
        fd.set_nonblocking(true).unwrap();
        let mut s = JsonStream::new(USEC_INFINITY).with_delimiter(b"\r\n");
        s.attach_fd(fd.into()).unwrap();
        Self(s)
    }

    fn recv(&mut self) -> Value {
        loop {
            if let Some(parsed) = self.0.parse().unwrap() {
                return parsed;
            }
            if !self.0.read().unwrap() {
                self.0.wait(Phase::Reading, USEC_INFINITY).unwrap();
            }
        }
    }

    fn send(&mut self, v: Value) {
        self.0.enqueue(v, false, Vec::new()).unwrap();
        self.0.flush().unwrap();
    }

    /// Returns the ID of the command.
    fn expect(&mut self, command: &str) -> Value {
        let mut cmd = self.recv();
        assert_eq!(cmd["execute"], command);
        cmd["id"].take()
    }

    fn reply(&mut self, id: &Value, data: Value) {
        self.send(json!({"return": data, "id": id}));
    }

    fn expect_and_reply(&mut self, command: &str, data: Value) {
        let id = self.expect(command);
        self.reply(&id, data);
    }

    fn expect_and_reply_error(&mut self, command: &str, desc: &str) {
        let id = self.expect(command);
        self.send(json!({"error": {"class": "GenericError", "desc": desc}, "id": id}));
    }

    fn send_greeting(&mut self) {
        let version = json!({"qemu": {"micro": 0, "minor": 2, "major": 9}});
        self.send(json!({"QMP": {"version": version, "capabilities": ["oob"]}}));
    }

    fn handshake(&mut self) {
        self.send_greeting();
        self.expect_and_reply("qmp_capabilities", json!({}));
    }

    fn query_status_running(&mut self) {
        self.expect_and_reply(
            "query-status",
            json!({"running": true, "status": "running"}),
        );
    }
}

/// A client on an event loop, connected to `mock`.
fn start(
    mock: impl FnOnce(&mut Mock) + Send + 'static,
) -> (Client, QmpClient<Client>, JoinHandle<()>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let mut m = Client {
        event: EventLoop::new().unwrap(),
    };
    let client = QmpClient::connect_fd(ours.into()).unwrap();
    client.set_description("test-qmp-client");
    client.attach_event(&mut m, PRIORITY_NORMAL).unwrap();
    let mock = std::thread::spawn(move || mock(&mut Mock::new(theirs)));
    (m, client, mock)
}

/// Runs the event loop until there is a value.
fn wait_for<T>(m: &mut Client, value: &Rc<RefCell<Option<T>>>) -> T {
    loop {
        if let Some(value) = value.take() {
            return value;
        }
        sd_event::run(m, USEC_INFINITY).unwrap();
    }
}

/// Has the event loop do the work of [`QmpClient::call`].
fn call_async(m: &mut Client, client: &QmpClient<Client>, command: &str) -> QmpResult {
    let reply = Rc::new(RefCell::new(None));
    let r = reply.clone();
    client.invoke(m, command, QmpClientArgs::default(), move |_, _, v| {
        *r.borrow_mut() = Some(v);
        Ok(())
    })?;
    wait_for(m, &reply)
}

fn call(m: &mut Client, client: &QmpClient<Client>, command: &str) -> QmpResult {
    client.call(m, command, QmpClientArgs::default())
}

fn bind_stop(client: &QmpClient<Client>) -> Rc<Cell<bool>> {
    let received = Rc::new(Cell::new(false));
    let r = received.clone();
    client.bind_event(Rc::new(move |_, _, event, _| {
        r.set(r.get() || event == "STOP");
        Ok(())
    }));
    received
}

type Call = fn(&mut Client, &QmpClient<Client>, &str) -> QmpResult;

#[test]
fn qmp_basic() {
    for call in [call as Call, call_async] {
        let (mut m, client, mock) = start(|s| {
            s.handshake();
            s.query_status_running();
            s.expect_and_reply("stop", json!({}));
            s.send(json!({"event": "STOP", "timestamp": {"seconds": 1234, "microseconds": 5678}}));
            s.expect_and_reply("cont", json!({}));
        });
        let received = bind_stop(&client);

        let result = call(&mut m, &client, "query-status").unwrap();
        assert_eq!(result, json!({"running": true, "status": "running"}));
        call(&mut m, &client, "stop").unwrap();
        call(&mut m, &client, "cont").unwrap();
        assert!(received.get());
        client.close(&mut m);
        mock.join().unwrap();
    }
}

#[test]
fn qmp_eof() {
    for call in [call as Call, call_async] {
        let (mut m, client, mock) = start(Mock::handshake);
        let e = call(&mut m, &client, "query-status").unwrap_err();
        assert!(errno_is_disconnect(e.errno), "{e:?}");
        assert_eq!(e.desc, None);
        mock.join().unwrap();
    }
}

#[test]
fn qmp_call() {
    let (mut m, client, mock) = start(|s| {
        s.handshake();
        s.query_status_running();
        s.expect_and_reply_error("stop", "not running");
        s.expect_and_reply_error("stop", "still not running");
    });
    let result = call_async(&mut m, &client, "query-status").unwrap();
    assert_eq!(result["running"], true);
    assert_eq!(result["status"], "running");

    let error = |desc: &str| {
        Err(QmpError {
            errno: Errno::EIO,
            desc: Some(desc.to_owned()),
        })
    };
    assert_eq!(call_async(&mut m, &client, "stop"), error("not running"));
    assert_eq!(call(&mut m, &client, "stop"), error("still not running"));
    client.close(&mut m);
    mock.join().unwrap();
}

#[test]
fn qmp_call_disconnect() {
    for call in [call as Call, call_async] {
        let (mut m, client, mock) = start(|s| {
            s.handshake();
            s.expect("stop");
        });
        let e = call(&mut m, &client, "stop").unwrap_err();
        assert!(errno_is_disconnect(e.errno), "{e:?}");
        assert!(client.is_disconnected());
        assert_eq!(
            call(&mut m, &client, "cont").unwrap_err(),
            Errno::ENOTCONN.into()
        );
        mock.join().unwrap();
    }
}

fn eventfd() -> OwnedFd {
    // SAFETY: takes numbers only.
    let fd = Errno::result(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) }).unwrap();
    // SAFETY: the descriptor is new.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

#[test]
fn qmp_invoke_with_fd() {
    let (mut m, client, mock) = start(|s| {
        s.0.set_allow_fd_passing_input(true, true).unwrap();
        s.send_greeting();

        // It may come with either message, depending on how the kernel puts them together.
        let id = s.expect("qmp_capabilities");
        let mut n_fds = std::mem::take(&mut s.0.input_fds).len();
        s.reply(&id, json!({}));
        let id = s.expect("add-fd");
        n_fds += std::mem::take(&mut s.0.input_fds).len();
        assert_eq!(n_fds, 1);
        s.reply(&id, json!({"fdset-id": 0, "fd": 42}));
    });
    let args = QmpClientArgs::with_fd(json!({"fdset-id": 0}), eventfd());
    let result = client.call(&mut m, "add-fd", args).unwrap();
    assert_eq!(result["fd"], 42);
    client.close(&mut m);
    mock.join().unwrap();
}

#[test]
fn qmp_client_invoke_failure_closes_fds() {
    let (ours, theirs) = UnixStream::pair().unwrap();
    drop(theirs);
    let mut m = Client {
        event: EventLoop::new().unwrap(),
    };
    // Its number may be in use again after it was closed, since tests run in threads. The other end knows.
    let (fd, mut other) = UnixStream::pair().unwrap();
    let mut is_closed_within = |ms| {
        let timeout = Duration::from_millis(ms);
        other.set_read_timeout(Some(timeout)).unwrap();
        matches!(other.read(&mut [0]), Ok(0))
    };

    let client = QmpClient::connect_fd(ours.into()).unwrap();
    let fired = Rc::new(Cell::new(false));
    let f = fired.clone();
    client
        .invoke(
            &mut m,
            "add-fd",
            QmpClientArgs::with_fd(json!({"fdset-id": 0}), fd.into()),
            move |_, _, r| {
                assert!(errno_is_disconnect(r.unwrap_err().errno));
                f.set(true);
                Ok(())
            },
        )
        .unwrap();
    assert!(!is_closed_within(1));

    client.close(&mut m);
    // Another test may be starting a program, which has a copy for a moment.
    assert!(is_closed_within(10_000));
    assert!(fired.get());
}

fn slot_mock(s: &mut Mock) {
    s.handshake();
    s.query_status_running();
    s.expect_and_reply("stop", json!({}));
}

#[test]
fn qmp_invoke_slot_lifecycle() {
    let (mut m, client, mock) = start(slot_mock);
    let slot = client
        .invoke_with_slot(
            &mut m,
            "query-status",
            QmpClientArgs::default(),
            |_, _, _| Ok(()),
        )
        .unwrap();
    assert!(slot.client().is_some_and(|c| c.is_same(&client)));
    call_async(&mut m, &client, "stop").unwrap();
    assert!(slot.client().is_none());
    drop(slot);
    client.close(&mut m);
    mock.join().unwrap();
}

#[test]
fn qmp_invoke_slot_cancel() {
    let (mut m, client, mock) = start(slot_mock);
    let slot = client
        .invoke_with_slot(
            &mut m,
            "query-status",
            QmpClientArgs::default(),
            |_, _, _| panic!("was cancelled"),
        )
        .unwrap();
    // The reply has an ID that nobody knows then.
    drop(slot);
    call_async(&mut m, &client, "stop").unwrap();
    client.close(&mut m);
    mock.join().unwrap();
}

#[test]
fn qmp_schema() {
    let schema = json!([
        {"name": "0", "meta-type": "object", "members": [{"name": "offset", "type": "int"}]},
        {"name": "SomeEnum", "meta-type": "enum"},
        {"name": "1", "meta-type": "object", "members": [
            {"name": "lazy-refcounts", "type": "bool"},
            {"name": "discard-no-unref", "type": "bool"},
        ]},
    ]);
    assert!(qmp_schema_has_member(&schema, "discard-no-unref"));
    assert!(qmp_schema_has_member(&schema, "offset"));
    assert!(!qmp_schema_has_member(
        &schema,
        "definitely-not-a-real-field"
    ));
    assert!(!qmp_schema_has_member(&Value::NULL, "discard-no-unref"));
}

/// Of our own: what upstream's coroutines are for. Commands that wait at the same time do not get into each other's way,
/// the replies come in the order of QEMU, and the end of the connection is told last.
#[test]
fn order_of_callbacks() {
    let (mut m, client, mock) = start(|s| {
        s.handshake();
        let ids: Vec<_> = ["a", "b", "c"].iter().map(|c| s.expect(c)).collect();
        s.reply(&ids[1], json!("b"));
        s.send(json!({"event": "E", "data": {"x": 1}}));
        s.reply(&ids[0], json!("a"));
        s.expect("d");
    });
    let log = Rc::new(RefCell::new(Vec::new()));
    let l = log.clone();
    client.bind_event(Rc::new(move |_, _, event, data| {
        l.borrow_mut()
            .push(format!("event {event} {}", data.unwrap()));
        Ok(())
    }));
    let done = Rc::new(RefCell::new(None));
    let (l, d) = (log.clone(), done.clone());
    client.bind_disconnect(Rc::new(move |_, _| {
        l.borrow_mut().push("disconnect".into());
        *d.borrow_mut() = Some(());
    }));
    let push = |command: &'static str| {
        let l = log.clone();
        move |_: &mut Client, _: &QmpClient<Client>, r: QmpResult| {
            let r = r.map_err(|e| e.errno);
            l.borrow_mut().push(format!("{command} {r:?}"));
            Ok(())
        }
    };
    let none = QmpClientArgs::default;
    // One that is sent from the callback of another.
    let (a, d) = (push("a"), push("d"));
    client
        .invoke(&mut m, "a", none(), move |m, c, r| {
            a(m, c, r)?;
            c.invoke(m, "d", none(), d)
        })
        .unwrap();
    client.invoke(&mut m, "b", none(), push("b")).unwrap();
    client.invoke(&mut m, "c", none(), push("c")).unwrap();
    wait_for(&mut m, &done);
    assert_eq!(
        *log.borrow(),
        [
            r#"b Ok(String("b"))"#,
            r#"event E {"x":1}"#,
            r#"a Ok(String("a"))"#,
            "c Err(ECONNRESET)",
            "d Err(ECONNRESET)",
            r#"event SHUTDOWN {"guest":false,"reason":"disconnected"}"#,
            "disconnect",
        ]
    );
    mock.join().unwrap();
}
