//! `fuzz-journal-remote.c` with its corpus, and the server itself.

use fuzz_harness::Target;
use std::io::Write;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use journal_remote::http_client::{Client, ClientOptions, TlsFiles, Upload};
use journal_remote::tls::ServerTls;
use sd_basic::hexdecoct::base64mem_full;
use sd_basic::time::USEC_PER_SEC;
use sd_compress::{Compression, compress_blob};
use sd_journal::logs_show::show_journal;
use sd_journal::sd_journal::{
    Journal, JournalFlags, sd_journal_enumerate_data, sd_journal_next, sd_journal_open_files,
    sd_journal_restart_data, sd_journal_seek_head,
};
use sd_shared::output_mode::{OutputFlags, OutputMode};

use super::*;

/// A directory that is removed with everything in it.
struct TemporaryDirectory(String);

impl TemporaryDirectory {
    fn new() -> Self {
        let template = std::env::temp_dir().join("test-journal-remote-XXXXXX");
        Self(
            nix::unistd::mkdtemp(&template)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
        )
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file_with(directory: &str, data: &[u8]) -> OwnedFd {
    let path = format!("{directory}/input");
    std::fs::write(&path, data).unwrap();
    std::fs::File::open(path).unwrap().into()
}

fn read(path: &str) -> Vec<Vec<String>> {
    let mut j = sd_journal_open_files(&[path.to_owned()], JournalFlags::ASSUME_IMMUTABLE).unwrap();
    let mut entries = Vec::new();
    while sd_journal_next(&mut j).unwrap() {
        sd_journal_restart_data(&mut j);
        let mut fields = Vec::new();
        while let Some(d) = sd_journal_enumerate_data(&mut j).unwrap() {
            fields.push(String::from_utf8_lossy(&d).into_owned());
        }
        fields.sort();
        entries.push(fields);
    }
    entries
}

fn import(directory: &str, data: &[u8]) -> (u64, String) {
    let output = format!("{directory}/fuzz-journal-remote.journal");
    let flags = JournalFileFlags::empty();
    let mut s = RemoteServer::new(
        Some(&output),
        JournalWriteSplitMode::None,
        flags,
        JournalMetrics::default(),
    )
    .unwrap();
    let fd = file_with(directory, data);
    let raw = fd.as_raw_fd();
    journal_remote_add_source(&mut s, fd, "fuzz-data").unwrap();
    while s.active > 0 {
        journal_remote_handle_raw_source(&mut s, raw);
    }
    assert!(s.sources.is_empty());
    let count = s.event_count;
    s.destroy();
    (count, output)
}

fn show_in_all_modes(j: &mut Journal) {
    for mode in OutputMode::ALL {
        let mut out = std::io::sink();
        show_journal(
            &mut out,
            j,
            *mode,
            0,
            0,
            u32::MAX,
            OutputFlags::empty(),
            &mut false,
        )
        .unwrap();
        out.flush().unwrap();
        sd_journal_seek_head(j).unwrap();
    }
}

#[test]
fn fuzz_corpus() {
    let mut n = 0;
    for case in std::fs::read_dir(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/tests/fuzz-journal-remote"
    ))
    .unwrap()
    {
        let data = std::fs::read(case.unwrap().path()).unwrap();
        let directory = TemporaryDirectory::new();
        let (_, output) = import(&directory.0, &data);
        match sd_journal_open_files(&[output], JournalFlags::ASSUME_IMMUTABLE) {
            Ok(mut j) => show_in_all_modes(&mut j),
            Err(e) => assert_eq!(e, Errno::ENODATA),
        }
        n += 1;
    }
    assert_eq!(n, 12);
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_journal_remote() {
    sd_basic::log::fuzz_setup_logging();
    let directory = TemporaryDirectory::new();
    // For a field that claims to be 768M long the buffer is made twice as large at once, as in C. Nothing touches it.
    let target = Target::new("fuzz-journal-remote").memory(4 << 30);
    target.run(|data| {
        if data.len() < 3 {
            return;
        }
        let (_, output) = import(&directory.0, data);
        match sd_journal_open_files(
            std::slice::from_ref(&output),
            JournalFlags::ASSUME_IMMUTABLE,
        ) {
            Ok(mut j) => show_in_all_modes(&mut j),
            Err(e) => assert_eq!(e, Errno::ENODATA),
        }
        std::fs::remove_file(output).unwrap();
    });
}

const BOOT: &str = "_BOOT_ID=1531fd22ec84429e85ae888b12fadb91";

fn entry(t: u32, s: &str) -> String {
    format!("__REALTIME_TIMESTAMP={t}\n__MONOTONIC_TIMESTAMP={t}\n{BOOT}\nMESSAGE={s}\n\n")
}

#[test]
fn entries_arrive() {
    let directory = TemporaryDirectory::new();
    // An entry without a time has the one of the entry before it, without which it is not valid.
    let timeless = "MESSAGE=no time\n\n".to_owned();
    let data = [
        timeless.clone(),
        entry(1000, "one"),
        entry(2000, "two"),
        timeless,
    ]
    .concat();
    let (count, output) = import(&directory.0, data.as_bytes());
    assert_eq!(count, 3);
    let with_boot = |m: &str| vec![format!("MESSAGE={m}"), BOOT.to_owned()];
    assert_eq!(
        read(&output),
        [
            with_boot("one"),
            with_boot("two"),
            vec!["MESSAGE=no time".to_owned()]
        ]
    );
}

/// Sends entries one by one in a single request, each only once the one before it can be read.
fn upload_step_by_step(url: &str, output: &str, compression: Compression) {
    let mut headers = vec![
        "Content-Type: application/vnd.fdo.journal".to_owned(),
        "Transfer-Encoding: chunked".to_owned(),
    ];
    if compression != Compression::None {
        headers.push(format!("Content-Encoding: {}", compression.as_str()));
    }
    let readable = || {
        let j = sd_journal_open_files(&[output.to_owned()], JournalFlags::empty());
        // The file is only there after the first entry.
        j.map_or(0, |mut j| {
            std::iter::from_fn(|| sd_journal_next(&mut j).unwrap().then_some(())).count()
        })
    };

    let mut sent = 0;
    let mut client = Client::new(ClientOptions {
        user_agent: "test".into(),
        tls: TlsFiles::default(),
        timeout: 60 * USEC_PER_SEC,
    });
    let r = client.post(url, &headers, &mut |_| {
        let start = Instant::now();
        while readable() < sent {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "entry {sent} is held back"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        if sent == 5 {
            return Upload::End;
        }
        sent += 1;
        let data = entry(sent as u32, "x").into_bytes();
        Upload::Data(match compression {
            Compression::None => data,
            c => compress_blob(c, &data, usize::MAX, -1).unwrap(),
        })
    });
    assert_eq!(r.unwrap().status, 202);
}

/// An upload does not end as long as there are new entries, hence nobody may wait for its end, or for a buffer to
/// fill up.
#[test]
fn uploaded_entries_are_readable_at_once() {
    let key = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        base64mem_full(
            include_bytes!("../../../sd-tls/src/tests/pki/server.pkcs8"),
            Some(64)
        )
    );
    let tls = ServerTls::new(
        key.as_bytes(),
        include_bytes!("../../../sd-tls/src/tests/pki/server.crt"),
        None,
    )
    .unwrap();

    for (tls, compression) in [
        (None, Compression::None),
        (Some(&tls), Compression::None),
        (Some(&tls), Compression::Zstd),
    ] {
        let directory = TemporaryDirectory::new();
        let output = format!("{}/remote.journal", directory.0);
        let mut s = RemoteServer::new(
            Some(&output),
            JournalWriteSplitMode::None,
            JournalFileFlags::empty(),
            JournalMetrics::default(),
        )
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let scheme = if tls.is_some() { "https" } else { "http" };
        let url = format!("{scheme}://{}/upload", listener.local_addr().unwrap());
        crate::setup_microhttpd_server(&mut s, listener.into(), tls).unwrap();

        std::thread::scope(|scope| {
            let client = scope.spawn(|| upload_step_by_step(&url, &output, compression));
            while !client.is_finished() {
                sd_event::run(&mut s, 20_000).unwrap();
            }
        });
        assert_eq!(s.event_count, 5);
    }
}

#[test]
fn one_file_per_host() {
    let directory = TemporaryDirectory::new();
    let flags = JournalFileFlags::COMPRESS;
    let mut s = RemoteServer::new(
        Some(&directory.0),
        JournalWriteSplitMode::Host,
        flags,
        JournalMetrics::default(),
    )
    .unwrap();
    let a = s.get_writer("a host/b").unwrap();
    assert!(Rc::ptr_eq(&a, &s.get_writer("a host/b").unwrap()));
    let b = s.get_writer("C=CZ,CN=x").unwrap();
    assert!(!Rc::ptr_eq(&a, &b));
    drop((a, b));
    // Nobody uses them anymore, hence they are closed.
    assert_eq!(
        s.writers.values().filter(|w| w.strong_count() > 0).count(),
        0
    );

    let mut names: Vec<_> = std::fs::read_dir(&directory.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            r"remote-C=CZ,CN=x.journal",
            r"remote-a\x20host\x2fb.journal"
        ]
    );
}

#[test]
fn sockets() {
    let socket = std::os::unix::net::UnixListener::bind_addr(
        &std::os::unix::net::SocketAddr::from_pathname("/nonexistent/x").unwrap(),
    );
    assert!(socket.is_err());
    let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
    assert_eq!(
        (is_socket(a.as_fd(), true), is_socket(a.as_fd(), false)),
        (Ok(false), Ok(true))
    );
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    assert_eq!(
        (is_socket(l.as_fd(), true), is_socket(l.as_fd(), false)),
        (Ok(true), Ok(false))
    );
    let f = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(
        (is_socket(f.as_fd(), true), is_socket(f.as_fd(), false)),
        (Ok(false), Ok(false))
    );
}
