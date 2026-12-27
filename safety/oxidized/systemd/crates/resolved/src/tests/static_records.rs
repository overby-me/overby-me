//! C has no test for this one, but TEST-75-RESOLVED.

use std::fs;
use std::path::PathBuf;

use sd_dns::dns_question::{DnsQuestionFlags, dns_question_add, dns_question_new};
use sd_dns::dns_rr::dns_resource_key_new;
use sd_dns::dns_type::{DNS_CLASS_IN, DNS_TYPE_A};

use super::*;

struct Directories(PathBuf);

impl Directories {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("resolved-{name}-{}", std::process::id()));
        fs::create_dir_all(path.join("etc")).unwrap();
        fs::create_dir_all(path.join("usr")).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.0.join(name), text).unwrap();
    }

    fn list(&self) -> Vec<String> {
        ["etc", "usr"]
            .map(|d| self.0.join(d).to_str().unwrap().to_owned())
            .to_vec()
    }
}

impl Drop for Directories {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn lookup(m: &mut Manager, d: &Directories, name: &str) -> Option<Vec<String>> {
    // As if the last check was long ago.
    m.static_records_last = USEC_INFINITY;
    let mut q = dns_question_new(1);
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, name);
    dns_question_add(&mut q, &key, DnsQuestionFlags::empty()).unwrap();
    let answer = manager_static_records_lookup_internal(m, &q, &d.list()).unwrap()?;
    Some(answer.iter().map(|i| i.rr.to_string()).collect())
}

fn a(name: &str, address: [u8; 4]) -> String {
    format!(r#"{{"key":{{"class":1,"type":1,"name":"{name}"}},"address":{address:?}}}"#)
}

#[test]
fn static_records() {
    let d = Directories::new("static-records");
    let mut m = Manager::new_for_test();

    d.write(
        "usr/array.rr",
        &format!(
            "[{},{},{{}},{}]",
            a("foo.example", [1, 2, 3, 4]),
            a("bar.example", [5, 6, 7, 8]),
            a("FOO.example", [1, 2, 3, 5])
        ),
    );
    d.write("usr/masked.rr", &a("masked.example", [1, 2, 3, 4]));
    d.write("etc/masked.rr", "");
    d.write("etc/broken.rr", "[1, 2");
    d.write("etc/string.rr", "\"foo\"");
    d.write("etc/other.conf", &a("other.example", [1, 2, 3, 4]));

    assert_eq!(lookup(&mut m, &d, "foo.example"), None, "it is turned off");
    m.read_static_records = true;

    assert_eq!(
        lookup(&mut m, &d, "Foo.example").unwrap(),
        ["foo.example IN A 1.2.3.4", "FOO.example IN A 1.2.3.5"]
    );
    assert_eq!(
        lookup(&mut m, &d, "bar.example").unwrap(),
        ["bar.example IN A 5.6.7.8"]
    );
    for name in ["sub.bar.example", "masked.example", "other.example"] {
        assert_eq!(lookup(&mut m, &d, name), None, "{name}");
    }

    // A new file is seen, but not within two seconds after the last check.
    d.write("etc/new.rr", &a("new.example", [9, 9, 9, 9]));
    let mut q = dns_question_new(1);
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "new.example");
    dns_question_add(&mut q, &key, DnsQuestionFlags::empty()).unwrap();
    let answer = manager_static_records_lookup_internal(&mut m, &q, &d.list()).unwrap();
    assert!(answer.is_none());
    assert_eq!(
        lookup(&mut m, &d, "new.example").unwrap(),
        ["new.example IN A 9.9.9.9"]
    );

    manager_static_records_flush(&mut m);
    assert!(m.static_records.is_empty() && m.static_records_stat.is_empty());
}
