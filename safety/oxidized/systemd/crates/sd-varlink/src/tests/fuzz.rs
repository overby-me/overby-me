//! Upstream's `fuzz-json.c`, `fuzz-varlink.c` and `fuzz-varlink-idl.c`, see `fuzz-harness`.

use super::socketpair;
use crate::json::{self, FormatFlags, Kind, ParseFlags, Value, VariantType};
use crate::sd_varlink_idl::{format, parse, varlink_idl_consistent};
use crate::{Server, ServerFlags, Step, Varlink};
use fuzz_harness::Target;
use nix::errno::Errno as SysErrno;
use nix::unistd::{read, write};
use sd_basic::json::json;
use sd_basic::log::{LOG_DEBUG, fuzz_setup_logging};
use std::os::fd::OwnedFd;

fn has_real(v: &Value) -> bool {
    match v.kind() {
        Kind::Number(n) => n.is_f64(),
        Kind::Array(a) => a.iter().any(has_real),
        Kind::Object(m) => m.values().any(has_real),
        _ => false,
    }
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_json() {
    fuzz_setup_logging();
    Target::new("fuzz-json").run(|data| {
        let Ok(mut v) = json::parse(data, ParseFlags::empty()) else {
            return;
        };
        let pretty = FormatFlags::PRETTY | FormatFlags::COLOR;
        json::dump(Some(&v), FormatFlags::empty(), &mut Vec::new()).unwrap();
        json::dump(Some(&v), pretty, &mut Vec::new()).unwrap();
        // What we write can be read. Real numbers lose a little by it, as in C.
        let again = json::format(&v, FormatFlags::empty()).unwrap();
        let again = json::parse(&again, ParseFlags::empty()).unwrap();
        assert!(has_real(&v) || json::equal(&again, &v));

        let _ = json::is_sorted(&v);
        assert!(json::sort(&mut v).is_err() || json::is_sorted(&v));
        let _ = json::is_normalized(&v);
        assert!(json::normalize(&mut v).is_err() || json::is_normalized(&v));
        for t in [
            VariantType::Integer,
            VariantType::Unsigned,
            VariantType::Real,
            VariantType::Number,
        ] {
            let _ = json::has_type(&v, t);
        }
        let _ = json::is_negative(&v);
        assert!(json::equal(&v, &v));
        let _ = json::set_field(&mut v, "a", json!("string-a"));
        let _ = json::set_field(&mut v, "b", json!(-12345));
        let _ = json::set_field(&mut v, "e", json!(["e-1", "e-2", "e-3"]));
        let _ = json::filter(&mut v, &["a", "b", "c", "d", "e"]);
        let other = v.clone();
        let _ = json::merge_object(&mut v, &other);
        let _ = json::append_array(&mut v, other);
    });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_varlink_idl() {
    fuzz_setup_logging();
    // What parse() returns is never freed.
    Target::new("fuzz-varlink-idl").leaks().run(|data| {
        let Ok(interface) = parse(data) else {
            return;
        };
        let _ = format(interface);
        let _ = varlink_idl_consistent(interface, LOG_DEBUG);
    });
}

/// The other side: sends the data a bit at a time, so that it arrives in pieces, and takes what comes back.
struct Peer<'a> {
    fd: OwnedFd,
    data: &'a [u8],
}

impl Peer<'_> {
    /// Whether there is something left to do.
    fn run(&mut self) -> bool {
        let mut progress = false;
        if !self.data.is_empty() {
            match write(&self.fd, &self.data[..self.data.len().min(143)]) {
                Ok(n) => {
                    self.data = &self.data[n..];
                    progress = true;
                }
                Err(SysErrno::EAGAIN) => {}
                Err(_) => self.data = &[],
            }
        }
        progress | matches!(read(&self.fd, &mut [0; 137]), Ok(1..))
    }
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_varlink() {
    fuzz_setup_logging();
    // Writing to a socket whose other end is closed, which upstream does with MSG_NOSIGNAL.
    sd_basic::signal_util::ignore_signals(&[libc::SIGPIPE]).unwrap();
    Target::new("fuzz-varlink").run(|data| {
        let (ours, theirs) = socketpair();
        let server: Server<()> = Server::new(ServerFlags::empty());
        server.set_info("Vendor", "Product", "Version", "URL");
        server.set_description("myserver");
        server
            .bind_method("io.test.DoSomething", |_, _, p, _| {
                json::dump(
                    Some(p),
                    FormatFlags::NEWLINE | FormatFlags::PRETTY,
                    &mut Vec::new(),
                )
            })
            .unwrap();
        server.add_connection(ours).unwrap();
        let mut peer = Peer { fd: theirs, data };
        while peer.run() | server.run_once(&mut (), 0).unwrap() {}

        let (ours, theirs) = socketpair();
        let mut client = Varlink::connect_fd(ours).unwrap();
        client.set_description("myclient");
        client.invoke("io.test.DoSomething", json!({})).unwrap();
        let mut peer = Peer { fd: theirs, data };
        loop {
            let mut progress = peer.run();
            while client.is_connected() {
                match client.process() {
                    Ok(Step::Idle) => {
                        if !client.wait(0).unwrap() {
                            break;
                        }
                    }
                    Ok(Step::Reply(_) | Step::Progress) | Err(_) => progress = true,
                }
            }
            if !progress {
                break;
            }
        }
    });
}
