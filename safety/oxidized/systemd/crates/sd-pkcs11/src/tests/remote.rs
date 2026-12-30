use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use super::config::Temporary;
use crate::module::Calls;
use crate::remote::{Address, Answer, Remote, split_arguments};
use crate::*;

fn arguments(s: &str) -> Option<Vec<String>> {
    let text = |a: std::ffi::OsString| a.into_string().unwrap();
    split_arguments(s.as_bytes()).map(|v| v.into_iter().map(text).collect())
}

/// The first two are cases of p11-kit's test-argv.c, as is the one with `\'`.
#[test]
fn command_lines() {
    for (s, expected) in [
        ("foo=foo bar=bar", vec!["foo=foo", "bar=bar"]),
        (
            "foo='foo bar' bar=\"bar baz\"",
            vec!["foo=foo bar", "bar=bar baz"],
        ),
        (
            r"foo='\this\isn\'t\a\path' bar=bar",
            vec![r"foo=\this\isn't\a\path", "bar=bar"],
        ),
        ("a  b", vec!["a", "", "b"]),
        ("a ", vec!["a"]),
        (r"a\ b", vec![r"a\ b"]),
    ] {
        assert_eq!(arguments(s).unwrap(), expected, "{s}");
    }
    for s in ["", "a\\", "'a\\", &"a ".repeat(1000)] {
        assert_eq!(arguments(s), None);
    }
}

#[test]
fn addresses() {
    let parse = |s: &str| Address::parse(s.as_bytes());
    let unix = |s| Some(Address::Unix(PathBuf::from(s)));
    let vsock = |cid, port| Some(Address::Vsock { cid, port });
    assert_eq!(
        parse("|p11-kit remote"),
        Some(Address::Command(vec!["p11-kit".into(), "remote".into()]))
    );
    assert_eq!(parse("unix:path=/run/a%20b"), unix("/run/a b"));
    assert_eq!(parse("vsock:cid=3;port=99"), vsock(3, 99));
    assert_eq!(parse("vsock:port=0x10;cid=010;"), vsock(8, 16));
    for s in [
        "",
        "|",
        "unix:path=run",
        "unix:path=/a%2",
        "vsock:",
        "vsock:cid=3",
        "vsock:port=3",
        "vsock:cid=4294967295;port=1",
        "vsock:cid=3;port=99;x=1",
        "vsock:cid=3;port=",
        "tcp:x",
    ] {
        assert_eq!(parse(s), None, "{s}");
    }
}

/// A message as it is on the wire: the number of the function, its signature, and the arguments
fn message(call: u32, signature: &str, arguments: &[u8]) -> Vec<u8> {
    let mut m = call.to_be_bytes().to_vec();
    m.extend((signature.len() as u32).to_be_bytes());
    m.extend(signature.as_bytes());
    m.extend(arguments);
    m
}

fn answer_with(stream: &mut UnixStream, message: &[u8]) -> std::io::Result<()> {
    let mut header = [0; 12];
    stream.read_exact(&mut header)?;
    let n = |i: usize| u32::from_be_bytes(header[i..i + 4].try_into().unwrap());
    let mut request = vec![0; (n(4) + n(8)) as usize];
    stream.read_exact(&mut request)?;
    stream.write_all(&header[..4])?;
    stream.write_all(&[0; 4])?;
    stream.write_all(&(message.len() as u32).to_be_bytes())?;
    stream.write_all(message)
}

/// Calls the function with a module at whose other end is a server that takes any request and returns these messages.
fn with_server<T>(name: &str, answers: Vec<Vec<u8>>, f: impl FnOnce(&Remote) -> T) -> T {
    let t = Temporary::new(name);
    let path = t.0.join("socket");
    let listener = UnixListener::bind(&path).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut version = [0];
            stream.read_exact(&mut version).unwrap();
            stream.write_all(&version).unwrap();
            for a in [message(1, "", &[])].iter().chain(&answers) {
                if answer_with(&mut stream, a).is_err() {
                    break;
                }
            }
        });
        let address = format!("unix:path={}", path.display());
        let r = Remote::new(address.as_bytes(), b"test").unwrap();
        r.initialize(None).unwrap();
        f(&r)
    })
}

#[test]
fn server() {
    let slots = [
        &[1u8][..],
        &2u32.to_be_bytes(),
        &[0; 7],
        &[8, 0, 0, 0, 0, 0, 0, 0, 7],
    ]
    .concat();
    let answers = vec![
        message(4, "au", &slots),
        message(4, "au", &[0, 0, 0, 0, 9]),
        message(0, "u", &[0, 0, 0, 0, 0, 0, 0, 0xe0]),
        message(10, "u", &[0, 0, 0, 0, 0, 0, 0, 42]),
    ];
    with_server("server", answers, |r| {
        let mut slots = [0; 2];
        assert_eq!(r.slots(&mut slots), Ok(2));
        assert_eq!(slots, [8, 7]);
        assert_eq!(r.slots(&mut slots), Err(Error(CKR_BUFFER_TOO_SMALL)));
        assert_eq!(r.token_info(7).err(), Some(Error(CKR_TOKEN_NOT_PRESENT)));
        assert_eq!(r.open_session(7, 4), Ok(42));
        // Now it is gone, for good.
        let gone = Some(Error(CKR_DEVICE_ERROR));
        assert_eq!(r.info().err(), gone);
        assert_eq!(r.slot_count().err(), gone);
    });
}

/// Nobody is there: a module without slots, as in C.
#[test]
fn nobody() {
    let r = Remote::new(b"unix:path=/nonexistent/socket", b"test").unwrap();
    r.initialize(None).unwrap();
    let uri = Uri::from(&r.info().unwrap()).to_string();
    assert_eq!(
        uri,
        "pkcs11:library-description=p11-kit%20%28no%20connection%29;library-manufacturer=p11-kit;library-version=1.1"
    );
    assert_eq!(r.slot_count(), Ok(0));
    assert_eq!(r.token_info(1).err(), Some(Error(CKR_SLOT_ID_INVALID)));
    assert_eq!(
        r.close_session(1).err(),
        Some(Error(CKR_SESSION_HANDLE_INVALID))
    );
    r.finalize().unwrap();
}

/// A program that does not know the protocol, or is not there.
#[test]
fn commands() {
    for command in ["|/nonexistent/program", "|true", "|echo x"] {
        let r = Remote::new(command.as_bytes(), b"test").unwrap();
        assert_eq!(
            r.initialize(None),
            Err(Error(CKR_DEVICE_ERROR)),
            "{command}"
        );
    }
}

#[test]
fn broken_answers() {
    let text = |n: u32| [&n.to_be_bytes()[..], &vec![b'x'; n as usize]].concat();
    let info = |first: Vec<u8>| [vec![3, 0], first, vec![0; 8], text(32), vec![1, 0]].concat();
    let good = message(3, "vsusv", &info(text(32)));
    with_server("good", vec![good.clone()], |r| {
        assert_eq!(r.info().unwrap().manufacturerID, [b'x'; 32]);
    });
    for (what, m) in [
        ("empty", vec![]),
        ("another function", message(5, "ssuvv", &[])),
        ("another signature", message(3, "vsusu", &info(text(32)))),
        ("cut off", good[..good.len() - 1].to_vec()),
        ("short text", message(3, "vsusv", &info(text(31)))),
        ("no text", message(3, "vsusv", &info(vec![0xff; 4]))),
        (
            "size",
            message(3, "vsusv", &info(vec![0x7f, 0xff, 0xff, 0xff])),
        ),
        ("error zero", message(0, "u", &[0; 8])),
        ("no number", message(0, "u", &[])),
        (
            "function without end",
            vec![0, 0, 0, 3, 0xff, 0xff, 0xff, 0xfe],
        ),
    ] {
        with_server("broken", vec![m], |r| {
            assert_eq!(r.info().err(), Some(Error(CKR_DEVICE_ERROR)), "{what}");
        });
    }
}

/// Attributes for a request with a label, whose buffer has room for 4 bytes, and a class, of which only the size is asked for.
#[test]
fn attributes() {
    let u32 = |n: u32| n.to_be_bytes().to_vec();
    let label = |size: u32, value: &[u8]| {
        [
            u32(3),
            vec![1],
            u32(size),
            u32(value.len() as u32),
            value.to_vec(),
        ]
        .concat()
    };
    let class = |size: u32| [u32(0), vec![1], u32(size), vec![0, 0, 0, 0, 0, 0, 0, 2]].concat();
    let all = |parts: &[Vec<u8>]| {
        let end = vec![0; 8];
        message(24, "aAu", &[u32(2), parts.concat(), end].concat())
    };
    let ask = |m: Vec<u8>| {
        with_server("attributes", vec![m], |r| {
            let mut buffer = [0; 4];
            let mut wanted = [(CKA_LABEL, Some(&mut buffer[..])), (CKA_CLASS, None)];
            let (r, sizes) = r.attributes(1, 2, &mut wanted);
            (r, sizes, buffer)
        })
    };
    let failed = |m| assert_eq!(ask(m).0, Err(Error(CKR_DEVICE_ERROR)));
    let good = (Ok(()), vec![3, 8], *b"abc\0");
    assert_eq!(ask(all(&[label(3, b"abc"), class(8)])), good);
    let missing = [u32(3), vec![0]].concat();
    let (r, sizes, _) = ask(all(&[missing, class(8)]));
    assert_eq!((r, sizes), (Ok(()), vec![CK_UNAVAILABLE_INFORMATION, 8]));
    // More than there is room for: nothing is written, and the caller sees it from the size.
    let (r, sizes, buffer) = ask(all(&[label(5, b"abcde"), class(8)]));
    assert_eq!((r, sizes, buffer), (Ok(()), vec![5, 8], [0; 4]));
    // The size is not that of the value.
    failed(all(&[label(4, b"abc"), class(8)]));
    failed(all(&[label(3, b"abcde"), class(8)]));
    // Another order, or another number
    failed(all(&[class(8), label(3, b"abc")]));
    failed(all(&[label(3, b"abc")]));
    failed(message(24, "aAu", &u32(1)));
}

pub fn answers() -> Vec<Vec<u8>> {
    vec![
        message(3, "vsusv", &[0; 100]),
        message(
            24,
            "aAu",
            &[
                0, 0, 0, 1, 0, 0, 0, 3, 1, 0, 0, 0, 1, 0, 0, 0, 1, 65, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        message(4, "au", &[1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 5]),
        message(34, "ay", &[1, 0, 0, 0, 2, 65, 66]),
    ]
}

/// Everything that an answer can be read as. No call may panic, or take more memory than there is data.
pub fn with_answer(data: &[u8]) {
    let new = || Answer::new(data.to_vec());
    let _ = new().bytes().map(<[u8]>::len);
    let _ = new().byte_array().map(|r| r.map(<[u8]>::len));
    let _ = new().ulong_array(Some(&mut [0; 4]));
    let _ = new().text::<32>();
    let mut a = new();
    while let Ok((_, _, value)) = a.attribute() {
        assert!(value.len() <= data.len().max(8));
    }
}
