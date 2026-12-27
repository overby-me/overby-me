//! Upstream has no unit test for this. The settings are those of systemd.dnssd(5).

use std::fs;
use std::path::PathBuf;

use super::*;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("resolved-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, contents: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn load(&self) -> Manager {
        let mut m = Manager::new_for_test();
        m.mdns_support = ResolveSupport::Yes;
        m.llmnr_hostname = Some("box".into());
        m.mdns_hostname = Some("box.local".into());
        load_from(&mut m, &[self.0.to_str().unwrap().into()]).unwrap();
        m
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn records(m: &Manager, id: &str) -> Vec<String> {
    let service = &m.dnssd_registered_services[id];
    service.records().iter().map(|rr| rr.to_string()).collect()
}

#[test]
fn records_of_a_service() {
    let dir = Dir::new("dnssd-records");
    dir.write(
        "web.dnssd",
        "[Service]\nName=Web on %H\nType=_http._tcp\nSubType=_printer\nPort=80\nPriority=1\nWeight=2\n\
         TxtText=path=/index.html \"quoted=a b\" flag\nTxtData=data=YW55IGJpbmFyeSBkYXRhAQ==\n",
    );
    let m = dir.load();

    let expected = [
        r"_http._tcp.local IN PTR Web\032on\032box._http._tcp.local",
        r"_printer._sub._http._tcp.local IN PTR Web\032on\032box._http._tcp.local",
        r"Web\032on\032box._http._tcp.local IN SRV 1 2 80 box.local",
        r#"Web\032on\032box._http._tcp.local IN TXT "data=any binary data\001""#,
        r#"Web\032on\032box._http._tcp.local IN TXT "path=/index.html" "quoted=a b" "flag""#,
    ];
    assert_eq!(records(&m, "web"), expected);
    let service = &m.dnssd_registered_services["web"];
    assert!(service.records().iter().all(|rr| rr.ttl.get() == 120));
}

#[test]
fn drop_ins_and_defaults() {
    let dir = Dir::new("dnssd-dropins");
    let service = "[Service]\nName=Foo\nType=_ftp._tcp\nPort=21\nTxtText=a=b\n";
    dir.write("a.dnssd", service);
    dir.write("a.dnssd.d/x.conf", "[Service]\nPort=2121\nTxtText=\n");
    let m = dir.load();

    let expected = [
        "_ftp._tcp.local IN PTR Foo._ftp._tcp.local",
        "Foo._ftp._tcp.local IN SRV 0 0 2121 box.local",
        r#"Foo._ftp._tcp.local IN TXT """#,
    ];
    assert_eq!(records(&m, "a"), expected);
}

#[test]
fn incomplete_and_invalid_files() {
    let dir = Dir::new("dnssd-invalid");
    dir.write("no-name.dnssd", "[Service]\nType=_http._tcp\n");
    dir.write("no-type.dnssd", "[Service]\nName=Foo\n");
    dir.write("bad-type.dnssd", "[Service]\nName=Foo\nType=http\n");
    dir.write("bad-name.dnssd", "[Service]\nName=%Z\nType=_http._tcp\n");
    dir.write("ignored.conf", "[Service]\nName=Foo\nType=_http._tcp\n");
    dir.write(
        "good.dnssd",
        "[Service]\nName=Foo\nType=_http._tcp\nType=nonsense\nPort=99999\nTxtData=a=*** b=Yg==\n",
    );
    let m = dir.load();

    assert_eq!(m.dnssd_registered_services.len(), 1);
    let expected = [
        "_http._tcp.local IN PTR Foo._http._tcp.local",
        "Foo._http._tcp.local IN SRV 0 0 0 box.local",
        r#"Foo._http._tcp.local IN TXT "b=b""#,
    ];
    assert_eq!(records(&m, "good"), expected);
}

#[test]
fn txt_items() {
    assert_eq!(dnssd_txt_item_new_from_string("a", Some("b=c")), b"a=b=c");
    assert_eq!(dnssd_txt_item_new_from_string("a", Some("")), b"a");
    assert_eq!(dnssd_txt_item_new_from_string("a", None), b"a");
    assert_eq!(dnssd_txt_item_new_from_data("a", &[0, 255]), b"a=\0\xff");
}

#[test]
fn reload_keeps_services_of_the_bus() {
    let mut m = Manager::new_for_test();
    for (id, config_source) in [
        ("file", ResolveConfigSource::File),
        ("bus", ResolveConfigSource::Dbus),
    ] {
        let service = DnssdRegisteredService {
            id: id.into(),
            config_source,
            ..Default::default()
        };
        m.dnssd_registered_services
            .insert(id.into(), Rc::new(service));
    }

    dnssd_registered_service_clear_on_reload(&mut m);
    let ids: Vec<_> = m.dnssd_registered_services.keys().collect();
    assert_eq!(ids, ["bus"]);
}
