//! Upstream's client against our server. `TEST_VARLINKCTL` says where upstream's `varlinkctl`
//! is; the server is `examples/server.rs`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// Cargo does not say where examples are. It builds them unless `--test` limits what it does.
fn server_program() -> PathBuf {
    let ours = std::env::current_exe().unwrap();
    let mut candidates = ours.ancestors().map(|d| d.join("examples/server"));
    candidates
        .find(|p| p.exists())
        .expect("build it with --examples")
}

struct Output {
    stdout: String,
    stderr: String,
    success: bool,
}

fn varlinkctl(args: &[&str], environment: &[(&str, &str)], input: &str) -> Output {
    let program = std::env::var_os("TEST_VARLINKCTL").expect("$TEST_VARLINKCTL is not set");
    let mut child = Command::new(program)
        .args(["--timeout=20", "--no-pager"])
        .args(args)
        .envs(environment.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    Output {
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
        success: output.status.success(),
    }
}

struct Server {
    child: Child,
    address: String,
}

impl Server {
    fn start(name: &str) -> Self {
        // Not below $TMPDIR, which can be too long for the address of a socket.
        let address = format!("/tmp/varlink-{name}-{}", std::process::id());
        let mut child = Command::new(server_program())
            .arg(&address)
            .spawn()
            .unwrap();
        while !Path::new(&address).exists() {
            assert_eq!(child.try_wait().unwrap(), None, "the server is gone");
            std::thread::sleep(Duration::from_millis(5));
        }
        Server { child, address }
    }

    fn ctl(&self, args: &[&str], more: &[&str]) -> Output {
        let args = [args, &[&self.address], more].concat();
        varlinkctl(&args, &[], "")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.address);
    }
}

#[test]
#[ignore = "needs upstream's varlinkctl in $TEST_VARLINKCTL"]
fn introspection() {
    let s = Server::start("introspection");
    assert_eq!(
        s.ctl(&["info", "--json=short"], &[]).stdout,
        "{\"vendor\":\"Example\",\"product\":\"Test server\",\"version\":\"1\",\
         \"url\":\"https://example.com/\",\"interfaces\":[\"com.example.Test\",\"io.systemd\",\
         \"org.varlink.service\"]}\n"
    );
    let methods = s.ctl(&["list-methods"], &["com.example.Test"]).stdout;
    assert_eq!(methods.lines().count(), 6);
    let text = s.ctl(&["introspect"], &["com.example.Test"]).stdout;
    assert!(text.contains("# What there is to test."));
    assert!(text.contains("method Greet(\n\tname: string\n) -> (\n\tgreeting: string\n)\n"));
    assert!(text.contains("# [Requires 'more' flag]"), "{text}");
}

#[test]
#[ignore = "needs upstream's varlinkctl in $TEST_VARLINKCTL"]
fn calls() {
    let s = Server::start("calls");
    let call = |flags: &[&str], method: &str, parameters: &str| {
        let method = format!("com.example.Test.{method}");
        let flags = [&["--json=short", "call"], flags].concat();
        s.ctl(&flags, &[&method, parameters])
    };

    let r = call(&[], "Greet", r#"{"name":"Lennart"}"#);
    assert_eq!(r.stdout, "{\"greeting\":\"Hello Lennart\"}\n");

    let r = call(&[], "Greet", r#"{"name":"nobody"}"#);
    assert!(!r.success);
    assert!(r.stderr.contains("com.example.Test.NoSuchName"));
    let r = call(&[], "Greet", r#"{"nome":"x"}"#);
    assert!(r.stderr.contains("Invalid argument"), "{}", r.stderr);
    assert_eq!(r.stdout, "{\"parameter\":\"name\"}\n");

    let r = call(&[], "Count", r#"{"to":3}"#);
    assert!(r.stderr.contains("called without 'more' flag"));
    let r = call(&["--more"], "Count", r#"{"to":3}"#);
    assert_eq!(
        r.stdout,
        "\u{1e}{\"n\":0}\n\u{1e}{\"n\":1}\n\u{1e}{\"n\":2}\n"
    );
    let r = call(&["--collect"], "Count", r#"{"to":3}"#);
    assert_eq!(r.stdout, "[{\"n\":0},{\"n\":1},{\"n\":2}]\n");
    let r = call(&["--more"], "Count", r#"{"to":0}"#);
    assert!(r.stderr.contains("NoSuchName"), "{}", r.stderr);

    let r = call(&[], "Later", "{}");
    assert_eq!(r.stdout, "{\"done\":true}\n");
}

#[test]
#[ignore = "needs upstream's varlinkctl in $TEST_VARLINKCTL"]
fn descriptors() {
    let s = Server::start("descriptors");
    let file = format!("{}.txt", s.address);
    std::fs::write(&file, "abc").unwrap();
    let push = format!("--push-fd={file}");
    let r = s.ctl(
        &["--exec", &push, "call"],
        &[
            "com.example.Test.Swap",
            "{}",
            "--",
            "sh",
            "-c",
            "cat; cat <&3",
        ],
    );
    std::fs::remove_file(&file).unwrap();
    assert_eq!(r.stdout, "{\"fd\":0}\ncba", "{}", r.stderr);
}

#[test]
#[ignore = "needs upstream's varlinkctl in $TEST_VARLINKCTL"]
fn upgrade() {
    let s = Server::start("upgrade");
    let args = [
        "call",
        "--upgrade",
        &s.address,
        "com.example.Test.Raw",
        "{}",
    ];
    let r = varlinkctl(&args, &[], "some text\n");
    assert_eq!(r.stdout, "SOME TEXT\n", "{}", r.stderr);
}

#[test]
#[ignore = "needs upstream's varlinkctl in $TEST_VARLINKCTL"]
fn started_by_the_client() {
    let program = server_program();
    let program = program.to_str().unwrap();
    let greet = ["com.example.Test.Greet", r#"{"name":"you"}"#];

    // On a socket that is passed as descriptor 3.
    let r = varlinkctl(&["call", program, greet[0], greet[1]], &[], "");
    assert_eq!(r.stdout, "{\"greeting\":\"Hello you\"}\n", "{}", r.stderr);

    // On its standard streams, which is what happens on the other end of ssh.
    let ssh = std::env::temp_dir().join(format!("varlink-ssh-{}", std::process::id()));
    let script = "#!/bin/sh\nshift 4\nexec \"$@\"\n";
    std::fs::write(&ssh, script).unwrap();
    std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let url = format!("ssh-exec:somewhere:{program}");
    let r = varlinkctl(
        &["call", &url, greet[0], greet[1]],
        &[("SYSTEMD_SSH", ssh.to_str().unwrap())],
        "",
    );
    std::fs::remove_file(&ssh).unwrap();
    assert_eq!(r.stdout, "{\"greeting\":\"Hello you\"}\n", "{}", r.stderr);
}

#[test]
#[ignore = "needs upstream's varlinkctl in $TEST_VARLINKCTL"]
fn signals_end_it() {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::{CommandExt, ExitStatusExt};

    let (ours, theirs) = UnixStream::pair().unwrap();
    let fd = theirs.as_raw_fd();
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            "LISTEN_PID=$$ LISTEN_FDS=1 LISTEN_FDNAMES=varlink exec \"$0\"",
        ])
        .arg(server_program());
    // SAFETY: only calls dup2(), which is fine after fork().
    let mut child = unsafe {
        command.pre_exec(move || match libc::dup2(fd, 3) {
            3 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        })
    }
    .spawn()
    .unwrap();
    drop(theirs);

    // It handles signals once it answers.
    let mut client = sd_varlink::Varlink::connect_fd(ours.into()).unwrap();
    client.call("org.varlink.service.GetInfo", ()).unwrap();
    // SAFETY: no pointers, and the child is not reaped yet.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let status = child.wait().unwrap();
    assert_eq!((status.code(), status.signal()), (Some(0), None));
}
