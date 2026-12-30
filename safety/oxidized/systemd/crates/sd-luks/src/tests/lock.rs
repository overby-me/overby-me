use std::rc::Rc;
use std::sync::mpsc::channel;
use std::time::Duration;

use super::*;

fn file(name: &str) -> (String, Rc<Device>) {
    let path = std::env::temp_dir().join(format!("test-lock-{}-{name}", std::process::id()));
    std::fs::write(&path, b"").unwrap();
    let path = path.into_os_string().into_string().unwrap();
    let device = Device::new(&path).unwrap();
    (path, device)
}

#[test]
fn many_read_and_one_writes() {
    let (path, device) = file("rw");
    let a = Lock::read(&device).unwrap();
    let b = Lock::read(&device).unwrap();
    let (tx, rx) = channel();
    let thread = {
        let path = path.clone();
        std::thread::spawn(move || {
            let device = Device::new(&path).unwrap();
            let _lock = Lock::write(&device).unwrap();
            tx.send(()).unwrap();
        })
    };
    let wait = Duration::from_millis(50);
    assert!(rx.recv_timeout(wait).is_err());
    drop(a);
    assert!(rx.recv_timeout(wait).is_err());
    drop(b);
    assert!(rx.recv_timeout(Duration::from_secs(20)).is_ok());
    thread.join().unwrap();
    std::fs::remove_file(path).unwrap();
}

/// As root in a virtual machine: the files are gone when nobody needs them, and one that was replaced does not count.
#[test]
fn files_for_locks() {
    if std::env::var("SYSTEMD_CRYPTSETUP_TEST_VM").is_err() {
        println!("not in a virtual machine, nothing tested");
        return;
    }
    let name = format!("test-{}", std::process::id());
    let path = format!("/run/cryptsetup/{name}");
    let there = || std::path::Path::new(&path).exists();
    let lock = Lock::named(&name, true, true).unwrap();
    assert!(there());
    assert_eq!(
        Lock::named(&name, false, false).map(drop),
        Err(Errno::EAGAIN)
    );
    std::fs::remove_file(&path).unwrap();
    let other = Lock::named(&name, true, false).unwrap();
    drop(lock);
    assert!(there());
    drop(other);
    assert!(!there());
}
