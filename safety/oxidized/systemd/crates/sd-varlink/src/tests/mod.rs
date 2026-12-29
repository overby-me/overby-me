//! `test-varlink.c` and `test-varlink-idl.c`, less what they test about fibers and events.

mod fuzz;
mod idl;
mod json_stream;
mod varlink;

use crate::json::Value;
use crate::{Reply, Server, Step, Varlink};
use nix::sys::socket::{AddressFamily, SockFlag, SockType};
use std::os::fd::OwnedFd;

pub fn socketpair() -> (OwnedFd, OwnedFd) {
    nix::sys::socket::socketpair(
        AddressFamily::Unix,
        SockType::Stream,
        None,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
    )
    .unwrap()
}

/// A client connected to a server.
pub fn connect<M: 'static, U: Default + 'static>(server: &Server<M, U>) -> Varlink {
    let (a, b) = socketpair();
    server.add_connection(a).unwrap();
    Varlink::connect_fd(b).unwrap()
}

/// Lets both sides work until neither has anything to do, and returns the replies.
pub fn pump<M: 'static, U: Default + 'static>(
    server: &Server<M, U>,
    m: &mut M,
    client: &mut Varlink,
) -> Vec<Reply> {
    let mut replies = Vec::new();
    loop {
        let mut progress = server.run_once(m, 0).unwrap();
        while client.is_connected() {
            match client.process() {
                Ok(Step::Reply(r)) => replies.push(r),
                Ok(Step::Progress) | Err(_) => {}
                Ok(Step::Idle) => {
                    if client.wait(0).unwrap() {
                        continue;
                    }
                    break;
                }
            }
            progress = true;
        }
        if !progress {
            return replies;
        }
    }
}

/// Calls a method and returns its only reply.
pub fn call<M: 'static, U: Default + 'static>(
    server: &Server<M, U>,
    m: &mut M,
    client: &mut Varlink,
    method: &str,
    parameters: impl Into<Value>,
) -> Reply {
    client.invoke(method, parameters).unwrap();
    let mut replies = pump(server, m, client);
    assert_eq!(replies.len(), 1);
    replies.remove(0)
}
