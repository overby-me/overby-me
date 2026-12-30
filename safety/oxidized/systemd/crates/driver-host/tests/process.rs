//! What a driver finds in the process of systemd-driver-host, and what becomes of the program that uses it if the driver goes wrong. Needs
//! `cargo build -p sd-driver-loader --examples` before.

use std::io::{BufRead, BufReader};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::sys::signal::kill;
use nix::unistd::Pid;
use sd_driver::tcti::{OpenError, RC_IO_ERROR, Remote, TIMEOUT_BLOCK, Transport};

fn driver() -> String {
    let exe = std::env::current_exe().unwrap();
    let path: Option<PathBuf> = exe
        .ancestors()
        .map(|d| d.join("examples/libtcti_test_module.so"))
        .find(|p| p.exists());
    path.expect("build the examples first")
        .to_str()
        .unwrap()
        .to_owned()
}

fn open(param: Option<&str>) -> Result<Remote, OpenError> {
    Remote::open(&["/nonexistent.so", &driver()], param)
}

fn ask(r: &mut Remote, command: &str) -> Result<String, u32> {
    r.transmit(command.as_bytes())?;
    let response = r.receive(TIMEOUT_BLOCK)?;
    Ok(String::from_utf8(response.to_vec()).unwrap())
}

fn is_gone(pid: i32) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if kill(Pid::from_raw(pid), None) == Err(Errno::ESRCH) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// All in one, since it needs an environment of its own.
#[test]
fn process() {
    if let Ok(command) = std::env::var("VICTIM") {
        return victim(&command);
    }
    // SAFETY: no other test runs at the same time.
    unsafe {
        std::env::set_var(
            "SYSTEMD_DRIVER_HOST_PATH",
            env!("CARGO_BIN_EXE_systemd-driver-host"),
        );
        std::env::set_var("SYSTEMD_DRIVER_TIMEOUT_SEC", "1500ms");
        for (name, value) in [
            ("PIN", "1234"),
            ("NEWPASSWORD", "secret"),
            ("CREDENTIALS_DIRECTORY", "/run/credentials"),
            ("NOTIFY_SOCKET", "/run/notify"),
            ("LISTEN_FDS", "1"),
            ("SOFTHSM2_CONF", "/etc/softhsm2.conf"),
            ("PIN_PAD", "yes"),
        ] {
            std::env::set_var(name, value);
        }
    }
    works();
    surroundings();
    broken();
    dies_with_the_program();
}

fn works() {
    let mut r = open(Some("a=b,c")).unwrap();
    assert_eq!(ask(&mut r, "abc").unwrap(), "cba");
    assert_eq!(ask(&mut r, "param").unwrap(), "a=b,c");
    r.transmit(b"slow").unwrap();
    assert_eq!(r.receive(100).err(), Some(0xa_0009));
    r.cancel().unwrap();
    r.set_locality(3).unwrap();
    assert_eq!(r.set_locality(5), Err(0xa_000b));
    assert_eq!(
        ask(&mut r, "calls").unwrap(),
        "receive -1\nreceive -1\nreceive 100\ncancel\nlocality 3\nlocality 5\nreceive -1\n"
    );
    assert_eq!(ask(&mut open(None).unwrap(), "param").unwrap(), "NULL");
    assert_eq!(ask(&mut open(Some("")).unwrap(), "param").unwrap(), "");
    // Another process has another state.
    assert_eq!(
        ask(&mut open(None).unwrap(), "calls").unwrap(),
        "receive -1\n"
    );
}

fn surroundings() {
    let file = std::fs::File::open("/dev/null").unwrap();
    // A descriptor that this program has forgotten to protect
    // SAFETY: the descriptor is valid.
    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) };
    let mut r = open(None).unwrap();
    // Its own standard input and output, and the socket
    assert_eq!(ask(&mut r, "descriptors").unwrap(), "0 1 2 3x ");
    assert_eq!(ask(&mut r, "stdin").unwrap(), "0");
    assert_eq!(ask(&mut r, "print").unwrap(), "printed");
    assert_eq!(ask(&mut r, "signals").unwrap(), "still here");

    let process = ask(&mut r, "process").unwrap();
    let words: Vec<&str> = process.split(' ').collect();
    assert_eq!(words[1], std::process::id().to_string());
    assert_eq!(words[2..], ["Ok(false)", "Ok(Some(SIGKILL))"]);
    let pid = words[0].parse().unwrap();
    // Only root may do that, and the unit tests in a virtual machine run as root as well.
    if nix::unistd::geteuid().is_root() {
        assert_ne!(ask(&mut r, "locked memory").unwrap(), "0 kB");
    }

    let mut variable = |name: &str| ask(&mut r, &format!("${name}")).unwrap();
    assert_eq!(variable("SOFTHSM2_CONF"), "/etc/softhsm2.conf");
    assert_eq!(variable("PIN_PAD"), "yes");
    assert_eq!(variable("SYSTEMD_LOG_LEVEL"), "info");
    for name in [
        "PIN",
        "NEWPASSWORD",
        "CREDENTIALS_DIRECTORY",
        "NOTIFY_SOCKET",
        "LISTEN_FDS",
        "SYSTEMD_DRIVER_HOST_PATH",
    ] {
        assert_eq!(variable(name), "not set", "{name}");
    }

    let start = Instant::now();
    drop(r);
    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(is_gone(pid));
}

fn broken() {
    let failed = |param| open(Some(param)).err();
    assert_eq!(failed("fail"), Some(OpenError::Failed(0xa_0008)));
    assert_eq!(
        Remote::open(&["/nonexistent.so"], None).err(),
        Some(OpenError::NoModule)
    );
    let host = env!("CARGO_BIN_EXE_systemd-driver-host");
    assert_eq!(Remote::open(&[host], None).err(), Some(OpenError::NoModule));
    for command in ["crash", "exit", "hang"] {
        let mut r = open(None).unwrap();
        let start = Instant::now();
        for _ in 0..2 {
            assert_eq!(ask(&mut r, command), Err(RC_IO_ERROR), "{command}");
        }
        drop(r);
        assert!(start.elapsed() < Duration::from_secs(3), "{command}");
    }
    let mut r = open(None).unwrap();
    assert_eq!(ask(&mut r, "too much").unwrap().len(), 4096);
    assert_eq!(r.transmit(&[0; 65537]), Err(0xa_000b));
    assert_eq!(ask(&mut r, "ab").unwrap(), "ba");

    // By hand, or by somebody who has something else in mind
    let run = |arguments: &[&str], stdin| {
        let output = Command::new(host)
            .args(arguments)
            .stdin(stdin)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
    };
    run(&["pkcs11", "x.so"], Stdio::null());
    run(&["tcti", "x.so"], Stdio::piped());
}

fn dies_with_the_program() {
    // Waiting for a request, and in the middle of one
    for command in ["", "hang"] {
        let mut victim = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", "process"])
            .env("VICTIM", command)
            .env("SYSTEMD_DRIVER_TIMEOUT_SEC", "100")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(victim.stdout.take().unwrap()).lines();
        let pid = lines
            .find_map(|l| {
                l.unwrap()
                    .strip_prefix("driver ")
                    .map(|n| n.parse().unwrap())
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(kill(Pid::from_raw(pid), None), Ok(()), "{command}");
        victim.kill().unwrap();
        victim.wait().unwrap();
        assert!(is_gone(pid), "{command}");
    }
}

/// The other program: tells who its driver is, asks it for something, and waits to be killed.
fn victim(command: &str) {
    let mut r = open(None).unwrap();
    let process = ask(&mut r, "process").unwrap();
    println!("\ndriver {}", process.split(' ').next().unwrap());
    let _ = ask(&mut r, command);
    std::thread::sleep(Duration::from_secs(100));
}
