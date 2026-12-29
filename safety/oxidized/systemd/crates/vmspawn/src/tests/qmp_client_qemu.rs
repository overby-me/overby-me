//! `src/test/test-qmp-client-qemu.c`: the client with a real QEMU, which has no machine and so needs no image.

use std::cell::RefCell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;

use sd_basic::json::json;
use sd_basic::time::{USEC_PER_MINUTE, now};
use sd_basic::{Errno, Result};
use sd_event::{EventLoop, HasEventLoop, PRIORITY_NORMAL};
use sd_machine_shared::qmp_client::{QmpClient, QmpClientArgs, QmpResult, qmp_schema_has_member};

use crate::vmspawn_util::find_qemu_binary;

struct State {
    event: EventLoop<Self>,
}

impl HasEventLoop for State {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

struct Qemu {
    m: State,
    client: QmpClient<State>,
    child: Child,
}

impl Drop for Qemu {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Qemu {
    /// `None` if there is none.
    fn start() -> Option<Self> {
        let Ok(qemu) = find_qemu_binary() else {
            println!("QEMU not found, skipping");
            return None;
        };
        println!("Using QEMU: {qemu}");
        let (ours, theirs) = UnixStream::pair().unwrap();
        let fd = theirs.as_raw_fd();
        let mut command = Command::new(qemu);
        command
            .args(["-machine", "none", "-nographic", "-nodefaults"])
            .args(["-chardev", &format!("socket,id=qmp,fd={fd}")])
            .args(["-mon", "chardev=qmp,mode=control"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only makes a system call.
        unsafe {
            command.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            })
        };
        let child = command.spawn().unwrap();
        drop(theirs);

        let mut m = State {
            event: EventLoop::new().unwrap(),
        };
        let client = QmpClient::connect_fd(ours.into()).unwrap();
        client.attach_event(&mut m, PRIORITY_NORMAL).unwrap();
        Some(Self { m, client, child })
    }

    fn invoke_with(&mut self, command: &str, args: QmpClientArgs) -> QmpResult {
        let result = Rc::new(RefCell::new(None));
        let r = result.clone();
        let sent: Result = self
            .client
            .invoke(&mut self.m, command, args, move |_, _, v| {
                *r.borrow_mut() = Some(v);
                Ok(())
            });
        sent.unwrap();
        let deadline = now(libc::CLOCK_MONOTONIC) + 5 * USEC_PER_MINUTE;
        loop {
            if let Some(v) = result.take() {
                return v;
            }
            let left = deadline.checked_sub(now(libc::CLOCK_MONOTONIC)).unwrap();
            sd_event::run(&mut self.m, left).unwrap();
        }
    }

    fn invoke(&mut self, command: &str) -> QmpResult {
        self.invoke_with(command, QmpClientArgs::default())
    }

    fn quit(mut self) {
        self.invoke("quit").unwrap();
        assert!(self.child.wait().unwrap().success());
        self.client.close(&mut self.m);
    }
}

#[test]
fn qmp_client_qemu_handshake_and_schema() {
    let Some(mut q) = Qemu::start() else { return };
    // About 200 KB
    let schema = q.invoke("query-qmp-schema").unwrap();
    assert!(!schema.as_array().unwrap().is_empty());
    assert!(qmp_schema_has_member(&schema, "node-name"));
    assert!(!qmp_schema_has_member(
        &schema,
        "definitely-not-a-real-field"
    ));
    q.quit();
}

#[test]
fn qmp_client_qemu_query_status() {
    let Some(mut q) = Qemu::start() else { return };
    let status = q.invoke("query-status").unwrap();
    assert!(status["status"].is_string());
    assert!(status["running"].is_boolean());

    q.invoke("stop").unwrap();
    assert_eq!(q.invoke("query-status").unwrap()["running"], false);
    q.invoke("cont").unwrap();
    q.quit();
}

#[test]
fn qmp_client_qemu_add_fd() {
    let Some(mut q) = Qemu::start() else { return };
    // SAFETY: takes numbers only.
    let fd = Errno::result(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) }).unwrap();
    // SAFETY: the descriptor is new.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // The first command of ours, right behind the one of the client itself.
    let args = QmpClientArgs::with_fd(json!({"fdset-id": 0}), fd);
    let result = q.invoke_with("add-fd", args).unwrap();
    assert_eq!(result["fdset-id"], 0);
    assert!(result["fd"].as_u64().is_some());
    q.quit();
}
