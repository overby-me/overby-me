use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

use fuzz_harness::Target;

use super::*;

/// Returns commands as they are, and has its own idea of errors.
struct Echo(Vec<u8>);

impl Transport for Echo {
    fn transmit(&mut self, command: &[u8]) -> Result<(), u32> {
        self.0 = command.to_vec();
        if command == b"error" { Err(7) } else { Ok(()) }
    }
    fn receive(&mut self, timeout: i32) -> Result<Erased, u32> {
        match timeout {
            0 => Err(9),
            1 => Ok(Erased::from(vec![0; MAX_SIZE + 1])),
            _ => Ok(Erased::from(self.0.clone())),
        }
    }
    fn cancel(&mut self) -> Result<(), u32> {
        Ok(())
    }
    fn set_locality(&mut self, locality: u8) -> Result<(), u32> {
        if locality == 4 {
            Ok(())
        } else {
            Err(locality.into())
        }
    }
}

/// The parameter says what happens.
fn open(param: Option<CString>) -> Result<Echo, OpenError> {
    match param.as_deref().map(|p| p.to_bytes()) {
        None => Ok(Echo(b"none".to_vec())),
        Some(b"missing") => Err(OpenError::NoModule),
        Some(b"bad") => Err(OpenError::BadModule),
        Some(b"fails") => Err(OpenError::Failed(0x1234_5678)),
        Some(b"zero") => Err(OpenError::Failed(0)),
        Some(p) => Ok(Echo(p.to_vec())),
    }
}

fn with_server<T>(param: Option<&str>, f: impl FnOnce(Result<Remote, OpenError>) -> T) -> T {
    let (client, server) = UnixStream::pair().unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| serve(&OwnedFd::from(server).into(), open));
        f(Remote::with(OwnedFd::from(client).into(), param))
    })
}

#[test]
fn both_ends() {
    with_server(None, |r| {
        let mut r = r.unwrap();
        assert_eq!(&*r.receive(TIMEOUT_BLOCK).unwrap(), b"none");
        for command in [&b"abc"[..], b"", &[7; MAX_SIZE]] {
            r.transmit(command).unwrap();
            assert_eq!(&*r.receive(5).unwrap(), command);
        }
        assert_eq!(r.transmit(b"error"), Err(7));
        assert_eq!(r.transmit(&[0; MAX_SIZE + 1]), Err(RC_BAD_VALUE));
        assert_eq!(r.receive(0).err(), Some(9));
        assert_eq!(r.receive(1).err(), Some(RC_IO_ERROR));
        assert_eq!(r.cancel(), Ok(()));
        assert_eq!(r.set_locality(4), Ok(()));
        assert_eq!(r.set_locality(200), Err(200));
    });
    with_server(Some("a parameter"), |r| {
        assert_eq!(&*r.unwrap().receive(5).unwrap(), b"a parameter");
    });
    for (param, e) in [
        ("missing", OpenError::NoModule),
        ("bad", OpenError::BadModule),
        ("fails", OpenError::Failed(0x1234_5678)),
        ("zero", OpenError::Failed(RC_IO_ERROR)),
        ("with a \0", OpenError::Failed(RC_IO_ERROR)),
    ] {
        assert_eq!(with_server(Some(param), |r| r.err()), Some(e), "{param}");
    }
}

#[test]
fn the_first_that_works() {
    let open = |file: &str| match file {
        "a" => Err(OpenError::NoModule),
        "b" => Err(OpenError::Failed(3)),
        _ => Ok(file.to_owned()),
    };
    assert_eq!(first_of(&["a", "b", "c", "d"], open).unwrap(), "c");
    assert_eq!(first_of(&["b", "a"], open), Err(OpenError::NoModule));
    assert_eq!(first_of(&["a", "b"], open), Err(OpenError::Failed(3)));
    assert_eq!(first_of(&[], open), Err(OpenError::NoModule));
}

/// All that the server answers to these bytes, for which there has to be room in the socket.
fn serve_bytes(data: &[u8]) -> (std::io::Result<()>, Vec<u8>) {
    let (mut client, server) = UnixStream::pair().unwrap();
    client.write_all(data).unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let r = serve(&OwnedFd::from(server).into(), open);
    let mut answers = Vec::new();
    // It ends with an error if the server has not read everything.
    let _ = client.read_to_end(&mut answers);
    (r, answers)
}

fn request(function: u8, data: &[u8]) -> Vec<u8> {
    header(&[function], data).to_vec()
}

const OPENED: [u8; 8] = [0; 8];

#[test]
fn hostile_requests() {
    let opened = request(OPEN, &[0]);
    let after = |r: Vec<u8>| serve_bytes(&[opened.clone(), r].concat());
    let (r, answers) = after(vec![]);
    assert!(r.is_ok());
    assert_eq!(answers, OPENED);
    for bad in [
        request(OPEN, &[0]),
        request(0, &[]),
        request(9, &[]),
        request(RECEIVE, &[0; 3]),
        request(RECEIVE, &[0; 5]),
        request(CANCEL, &[0]),
        request(SET_LOCALITY, &[]),
        vec![TRANSMIT, 0xff, 0xff, 0xff, 0xff],
        vec![TRANSMIT, 0, 1, 0, 1],
        vec![TRANSMIT, 0, 0, 0, 4, 1],
        vec![TRANSMIT, 0],
    ] {
        let (r, answers) = after(bad.clone());
        assert!(r.is_err(), "{bad:?}");
        assert_eq!(answers, OPENED, "{bad:?}");
    }
    for first in [request(OPEN, &[]), request(TRANSMIT, b"x")] {
        let (r, answers) = serve_bytes(&first);
        assert!(r.is_err() && answers.is_empty());
    }
}

/// All functions, one of which finds these bytes where its answer should be.
fn with_answers(data: &[u8]) {
    let Some((first, data)) = data.split_first() else {
        return;
    };
    let (client, mut server) = UnixStream::pair().unwrap();
    if *first != 0 {
        server.write_all(&OPENED).unwrap();
    }
    server.write_all(data).unwrap();
    server.shutdown(Shutdown::Write).unwrap();
    let Ok(mut r) = Remote::with(OwnedFd::from(client).into(), None) else {
        return;
    };
    for _ in 0..2 {
        match first % 4 {
            0 => drop(r.transmit(b"x")),
            1 => {
                if let Ok(response) = r.receive(5) {
                    assert!(response.len() <= data.len());
                }
            }
            2 => drop(r.cancel()),
            _ => drop(r.set_locality(1)),
        }
    }
}

#[test]
fn hostile_answers() {
    let answer = |data: &[u8]| {
        let (client, mut server) = UnixStream::pair().unwrap();
        server.write_all(&OPENED).unwrap();
        server.write_all(data).unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        let mut r = Remote::with(OwnedFd::from(client).into(), None).unwrap();
        let first = r.receive(5).map(|r| r.to_vec());
        // It is not asked again after something that makes no sense.
        if first == Err(RC_IO_ERROR) {
            assert!(!r.0.is_open());
        }
        first
    };
    assert_eq!(answer(&header(&[0; 4], b"abc")), Ok(b"abc".to_vec()));
    assert_eq!(answer(&header(&[0, 0, 0, 5], b"abc")), Err(5));
    for bad in [
        &[][..],
        &[0; 7],
        &[0, 0, 0, 0, 0, 0, 0, 1],
        &[0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff],
        &[0, 0, 0, 0, 0, 1, 0, 1],
    ] {
        assert_eq!(answer(bad), Err(RC_IO_ERROR), "{bad:?}");
    }
}

#[test]
#[ignore = "takes time"]
fn fuzz_tcti_serve() {
    let all = [
        request(OPEN, &[0]),
        request(TRANSMIT, b"command"),
        request(RECEIVE, &TIMEOUT_BLOCK.to_be_bytes()),
        request(CANCEL, &[]),
        request(SET_LOCALITY, &[4]),
    ];
    Target::without_corpus("fuzz-tcti-serve")
        .max_len(512)
        .seeds([all.concat(), all[..2].concat(), request(OPEN, b"\x01bad")])
        .words([&b"\0\0\0\x01"[..], b"\0\x01\0\0", b"\xff\xff\xff\xff"])
        .run(|data| {
            let (_, answers) = serve_bytes(data);
            // Nothing but whole answers
            let mut rest = &answers[..];
            while !rest.is_empty() {
                let n = number(&rest[4..]).unwrap() as usize;
                rest = &rest[8 + n..];
            }
        });
}

#[test]
#[ignore = "takes time"]
fn fuzz_tcti_remote() {
    let seeds = (0..5u8).map(|f| [&[f][..], &header(&[0; 4], b"response")].concat());
    Target::without_corpus("fuzz-tcti-remote")
        .seeds(seeds)
        .words([&b"\0\0\0\x01"[..], b"\0\x01\0\0", b"\xff\xff\xff\xff"])
        .run(with_answers);
}
