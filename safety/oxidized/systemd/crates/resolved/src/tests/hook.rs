//! C has no test for this one, but TEST-75-RESOLVED. The hooks here are threads that speak just enough Varlink.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use sd_dns::dns_packet::DNS_RCODE_NXDOMAIN;
use sd_dns::dns_question::{DnsQuestionFlags, dns_question_add, dns_question_new};
use sd_dns::dns_rr::{
    dns_resource_key_new, dns_resource_record_new_address, dns_resource_record_to_wire_format,
};
use sd_dns::dns_type::{DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_AAAA};
use sd_varlink::json::{ParseFlags, parse};

use super::*;

struct Hooks {
    directory: PathBuf,
    m: Manager,
}

/// What a hook replies: the parameters, or the name of an error.
type Replies = fn(method: &str, parameters: &Value) -> std::result::Result<Value, &'static str>;

fn serve(stream: UnixStream, replies: Replies, delay: Duration) {
    let mut input = BufReader::new(stream.try_clone().unwrap());
    let mut output = stream;
    loop {
        let mut message = Vec::new();
        if input.read_until(0, &mut message).unwrap_or(0) == 0 {
            return;
        }
        message.pop();
        let call = parse(&message, ParseFlags::empty()).unwrap();
        let method = call["method"].as_str().unwrap();
        if method.ends_with(".ResolveRecord") {
            std::thread::sleep(delay);
        }
        let mut reply = Builder::new();
        match replies(method.rsplit('.').next().unwrap(), &call["parameters"]) {
            Ok(parameters) => {
                reply = reply.pair("parameters", parameters);
                if call["more"] == Value::from(true) {
                    reply = reply.boolean("continues", true);
                }
            }
            Err(error) => {
                reply = reply
                    .pair("error", error)
                    .pair("parameters", Builder::new());
            }
        }
        let text = format!("{}\0", Value::from(reply));
        if output.write_all(text.as_bytes()).is_err() {
            return;
        }
    }
}

impl Hooks {
    fn new(name: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("resolved-hook-{name}-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        Self {
            directory,
            m: Manager::new_for_test(),
        }
    }

    fn path(&self, name: &str) -> String {
        self.directory.join(name).to_str().unwrap().to_owned()
    }

    /// Returns how many connections there were.
    fn add(&mut self, name: &str, replies: Replies) -> Arc<AtomicUsize> {
        self.add_slow(name, replies, Duration::ZERO)
    }

    fn add_slow(&mut self, name: &str, replies: Replies, delay: Duration) -> Arc<AtomicUsize> {
        let listener = UnixListener::bind(self.path(name)).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let n = connections.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                n.fetch_add(1, SeqCst);
                let stream = stream.unwrap();
                std::thread::spawn(move || serve(stream, replies, delay));
            }
        });
        self.m.hook_stat = None;
        connections
    }

    fn hook(&self, name: &str) -> Rc<Hook> {
        self.m.hooks[&self.path(name)].clone()
    }

    fn run_until(&mut self, mut condition: impl FnMut(&Manager) -> bool) {
        for _ in 0..1000 {
            if condition(&self.m) {
                return;
            }
            sd_event::run(&mut self.m, 10 * USEC_PER_MSEC).unwrap();
        }
        panic!("nothing happened");
    }

    /// `None` if no hook is asked, else the rcode and the records.
    fn query(&mut self, name: &str) -> Option<(i32, Vec<String>)> {
        let directory = self.path("");
        let mut question = dns_question_new(2);
        for type_ in [DNS_TYPE_A, DNS_TYPE_AAAA] {
            let key = dns_resource_key_new(DNS_CLASS_IN, type_, name);
            dns_question_add(&mut question, &key, DnsQuestionFlags::empty()).unwrap();
        }

        let result = Rc::new(RefCell::new(None));
        let r = result.clone();
        manager_hook_query_internal(
            &mut self.m,
            directory.trim_end_matches('/'),
            &question,
            &question,
            Rc::new(move |m, hq, rcode, answer| {
                hook_query_free(m, hq);
                let records = answer.iter().map(|i| i.rr.to_string()).collect();
                assert!(r.replace(Some((rcode, records))).is_none());
            }),
        )
        .unwrap()?;

        self.run_until(|_| result.borrow().is_some());
        result.take()
    }

    /// Lets the filters arrive.
    fn wait_for_filter(&mut self, name: &str) {
        let h = self.hook(name);
        self.run_until(|_| {
            h.filter_domains.borrow().is_some() || h.filter_labels_max.get().is_some()
        });
    }

    fn free(mut self) {
        let hooks: Vec<_> = self.m.hooks.values().cloned().collect();
        for h in &hooks {
            hook_unlink(&mut self.m, h);
            // All queries are gone, and with them all references.
            assert_eq!(h.n_ref.get(), 0);
            assert!(h.filter_link.borrow().is_none() && h.idle_links.borrow().is_empty());
        }
        fs::remove_dir_all(&self.directory).unwrap();
    }
}

/// An address for the first key of the question.
fn success(parameters: &Value, last: u8) -> Value {
    let name = parameters["question"][0]["key"]["name"].as_str().unwrap();
    let rr = dns_resource_record_new_address(Ipv4Addr::new(192, 0, 2, last).into(), name);
    let raw = &dns_resource_record_to_wire_format(&rr, false).unwrap().data;
    let record = Builder::new().base64("raw", raw);
    Builder::new()
        .integer("rcode", 0)
        .pair("answer", vec![Value::from(record)])
        .into()
}

fn failure(rcode: i32) -> Value {
    Builder::new().integer("rcode", rcode).into()
}

fn nothing() -> Value {
    Builder::new().into()
}

const NO_FILTER: std::result::Result<Value, &str> = Err("org.varlink.service.MethodNotFound");

fn one(method: &str, parameters: &Value) -> std::result::Result<Value, &'static str> {
    match method {
        "ResolveRecord" => Ok(success(parameters, 1)),
        _ => NO_FILTER,
    }
}

fn two(method: &str, parameters: &Value) -> std::result::Result<Value, &'static str> {
    match method {
        "ResolveRecord" => Ok(success(parameters, 2)),
        _ => NO_FILTER,
    }
}

fn nxdomain(method: &str, _: &Value) -> std::result::Result<Value, &'static str> {
    match method {
        "ResolveRecord" => Ok(failure(DNS_RCODE_NXDOMAIN)),
        _ => NO_FILTER,
    }
}

fn empty(method: &str, _: &Value) -> std::result::Result<Value, &'static str> {
    match method {
        "ResolveRecord" => Ok(failure(0)),
        _ => NO_FILTER,
    }
}

fn refused(method: &str, _: &Value) -> std::result::Result<Value, &'static str> {
    match method {
        "ResolveRecord" => Ok(failure(5)),
        _ => NO_FILTER,
    }
}

fn no_opinion(method: &str, _: &Value) -> std::result::Result<Value, &'static str> {
    match method {
        "ResolveRecord" => Ok(nothing()),
        _ => NO_FILTER,
    }
}

fn error(method: &str, _: &Value) -> std::result::Result<Value, &'static str> {
    match method {
        "ResolveRecord" => Err("com.example.Broken"),
        _ => NO_FILTER,
    }
}

fn a(last: u8) -> Vec<String> {
    vec![format!("foo.example IN A 192.0.2.{last}")]
}

#[test]
fn which_hook_wins() {
    for (name, hooks, expected) in [
        ("order", &[one as Replies, two][..], (0, a(1))),
        ("reverse", &[two, one], (0, a(2))),
        // Success wins over failure, best with records.
        ("success", &[nxdomain, two], (0, a(2))),
        ("records", &[empty, two], (0, a(2))),
        ("empty", &[nxdomain, empty], (0, vec![])),
        ("failure", &[refused, nxdomain], (5, vec![])),
        ("no-opinion", &[no_opinion, nxdomain], (3, vec![])),
        ("nobody", &[no_opinion, error], (-1, vec![])),
    ] {
        // Whoever is the last to reply.
        for last in 0..hooks.len() {
            let mut h = Hooks::new(name);
            for (i, replies) in hooks.iter().enumerate() {
                let delay = if i == last { 50 } else { 0 };
                h.add_slow(&i.to_string(), *replies, Duration::from_millis(delay));
            }
            let result = h.query("foo.example");
            assert_eq!(result.as_ref(), Some(&expected), "{name}, {last} is late");
            h.free();
        }
    }
}

#[test]
fn connections_are_used_again() {
    let mut h = Hooks::new("idle");
    let connections = h.add("hook", one);
    for _ in 0..5 {
        assert_eq!(h.query("foo.example"), Some((0, a(1))));
    }
    assert_eq!(h.hook("hook").idle_links.borrow().len(), 1);
    // One is for the filter.
    assert_eq!(connections.load(SeqCst), 2);
    h.free();
}

fn filtered(method: &str, parameters: &Value) -> std::result::Result<Value, &'static str> {
    match method {
        "ResolveRecord" => Ok(success(parameters, 1)),
        _ => Ok(Builder::new()
            .strv("filterDomains", ["example", "a.b"])
            .into()),
    }
}

fn single_label(method: &str, parameters: &Value) -> std::result::Result<Value, &'static str> {
    match method {
        "ResolveRecord" => Ok(success(parameters, 1)),
        _ => Ok(Builder::new()
            .unsigned("filterLabelsMin", 1u32)
            .unsigned("filterLabelsMax", 1u32)
            .into()),
    }
}

fn no_domain(method: &str, parameters: &Value) -> std::result::Result<Value, &'static str> {
    match method {
        "ResolveRecord" => Ok(success(parameters, 1)),
        _ => Ok(Builder::new().strv("filterDomains", [""; 0]).into()),
    }
}

#[test]
fn filters() {
    for (name, replies, matching, others) in [
        (
            "domains",
            filtered as Replies,
            &["example", "Foo.Example", "c.a.b"][..],
            &["example.com", "b"][..],
        ),
        ("labels", single_label, &["foo"], &["foo.example", "."]),
        ("nothing", no_domain, &[], &["foo", "."]),
    ] {
        let mut h = Hooks::new(name);
        h.add("hook", replies);
        // Until the filter is there everything goes through.
        assert_eq!(h.query("foo.example").unwrap().0, 0, "{name}");
        h.wait_for_filter("hook");

        for domain in matching {
            assert_eq!(h.query(domain).map(|r| r.0), Some(0), "{name}: {domain}");
        }
        for domain in others {
            assert_eq!(h.query(domain), None, "{name}: {domain}");
        }
        h.free();
    }
}

#[test]
fn hooks_come_and_go() {
    let mut h = Hooks::new("gc");
    assert_eq!(h.query("foo.example"), None);

    // Nobody listens there any more.
    drop(UnixListener::bind(h.path("stale")).unwrap());
    // And this is no socket.
    fs::write(h.path("file"), "").unwrap();
    h.m.hook_stat = None;
    assert_eq!(h.query("foo.example"), None);
    assert_eq!(h.m.hooks.len(), 1);

    h.add("hook", one);
    assert_eq!(h.query("foo.example"), Some((0, a(1))));
    assert_eq!(h.m.hooks.len(), 2);

    fs::remove_file(h.path("stale")).unwrap();
    fs::remove_file(h.path("hook")).unwrap();
    h.m.hook_stat = None;
    let gone = h.hook("hook");
    assert_eq!(h.query("foo.example"), None);
    assert!(h.m.hooks.is_empty());
    assert!(!gone.linked.get() && gone.idle_links.borrow().is_empty());

    h.free();
}

fn hangs_up(method: &str, _: &Value) -> std::result::Result<Value, &'static str> {
    // The connection ends with the thread.
    panic!("{method}");
}

#[test]
fn a_hook_that_hangs_up_is_ignored() {
    let mut h = Hooks::new("hangup");
    h.add("0", hangs_up);
    h.add("1", two);
    assert_eq!(h.query("foo.example"), Some((0, a(2))));
    let hook = h.hook("0");
    h.run_until(|_| hook.filter_link.borrow().is_none());
    h.free();
}

#[test]
fn both_questions_are_sent_once() {
    let question = |names: &[&str]| {
        let mut q = dns_question_new(names.len());
        for name in names {
            let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, *name);
            dns_question_add(&mut q, &key, DnsQuestionFlags::empty()).unwrap();
        }
        q
    };
    let names = |v: Value| -> Vec<String> {
        let keys = v.as_array().unwrap().iter();
        keys.map(|k| k["key"]["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let a = question(&["xn--tl8h.example"]);
    let b = question(&["xn--tl8h.example", "\u{1F3BC}.example"]);
    assert_eq!(names(dns_questions_to_json(&a, &a)), ["xn--tl8h.example"]);
    assert_eq!(
        names(dns_questions_to_json(&a, &b)),
        ["xn--tl8h.example", "\u{1F3BC}.example"]
    );
}
