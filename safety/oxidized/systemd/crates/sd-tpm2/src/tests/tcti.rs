//! The names in the comments are those of the cases in tpm2-tss' test/unit/tcti-device.c and tcti-swtpm.c. Those replace the system calls while they are
//! linked, and look into the transport, so they are written anew here, with somebody at the other end.

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::thread::JoinHandle;

use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
use sd_basic::memory_util::Erased;

use super::*;

const COMMAND: &[u8] = &[0x80, 1, 0, 0, 0, 12, 0, 0, 1, 0x44, 0, 0];
const RESPONSE: &[u8] = &[0x80, 1, 0, 0, 0, 12, 0, 0, 0, 0, 1, 2];

#[test]
fn module_that_is_not_installed() {
    assert!(matches!(
        open("nobody-has-it", ""),
        Err(OpenError::NoModule)
    ));
}

/// `esys-tcti-rcs.c`: the command is not sent again.
#[test]
fn module_that_does_not_wait() {
    struct Impatient(VecDeque<Result<Vec<u8>, u32>>, usize);
    impl Transport for Impatient {
        fn transmit(&mut self, command: &[u8]) -> Result<(), u32> {
            assert_eq!(command, COMMAND);
            self.1 += 1;
            assert_eq!(self.1, 1);
            Ok(())
        }
        fn receive(&mut self, timeout: i32) -> Result<Erased, u32> {
            assert_eq!(timeout, TIMEOUT_BLOCK);
            self.0.pop_front().unwrap().map(Erased::from)
        }
        fn cancel(&mut self) -> Result<(), u32> {
            unreachable!()
        }
        fn set_locality(&mut self, _locality: u8) -> Result<(), u32> {
            unreachable!()
        }
    }
    let module = |last| {
        let again = Err(Tss2Rc::TCTI_TRY_AGAIN.0);
        over(Box::new(Impatient([again.clone(), again, last].into(), 0))).transceive(COMMAND)
    };
    assert_eq!(module(Ok(RESPONSE.to_vec())), Ok(RESPONSE.to_vec()));
    let lost = Tss2Rc::TCTI_NO_CONNECTION;
    assert_eq!(module(Err(lost.0)), Err(lost));
}

/// A device returns what was written to it in one piece, as this kind of socket does.
fn device() -> (Device, File) {
    let (ours, theirs) = socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .unwrap();
    let file = |fd: OwnedFd| File::from(fd);
    (Device { file: file(ours) }, file(theirs))
}

/// Takes one command, and is gone after its response.
fn answer(mut driver: File, response: Vec<u8>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut command = [0; 100];
        let n = driver.read(&mut command).unwrap();
        assert_eq!(&command[..n], COMMAND);
        driver.write_all(&response).unwrap();
    })
}

/// `tcti_device_transmit_success`, `tcti_device_receive_success`, `tcti_device_poll_success`
#[test]
fn device_exchange() {
    let (mut device, driver) = device();
    let largest = [RESPONSE, &[7; TPM2_MAX_RESPONSE_SIZE - 12]].concat();
    let driver = answer(driver, largest.clone());
    assert_eq!(device.transceive(COMMAND), Ok(largest));
    driver.join().unwrap();
}

/// `tcti_device_receive_eof_test`, `tcti_device_poll_io_error`
#[test]
fn device_that_goes_away() {
    let (mut device, driver) = device();
    let driver = answer(driver, Vec::new());
    assert_eq!(device.transceive(COMMAND), Err(Tss2Rc::TCTI_NO_CONNECTION));
    driver.join().unwrap();
    assert_eq!(device.transceive(COMMAND), Err(Tss2Rc::TCTI_IO_ERROR));
}

/// `tcti_device_init_conf_fail`
#[test]
fn device_that_does_not_exist() {
    let e = Device::open("/dev/null/nonexistent").err();
    assert_eq!(e, Some(Errno::ENOTDIR));
}

/// `conf_str_to_*`
#[test]
fn swtpm_parameters() {
    let tcp = |host: &str, port| {
        Ok(Swtpm {
            path: None,
            host: host.to_owned(),
            port,
        })
    };
    assert_eq!(
        Swtpm::parse("host=127.0.0.1,port=2322"),
        tcp("127.0.0.1", 2322)
    );
    assert_eq!(Swtpm::parse("host=127.0.0.1"), tcp("127.0.0.1", 2321));
    assert_eq!(Swtpm::parse("host=::1,port=2322"), tcp("::1", 2322));
    assert_eq!(Swtpm::parse("host=::1"), tcp("::1", 2321));
    assert_eq!(Swtpm::parse(""), tcp("localhost", 2321));
    let e = Err(Errno::EINVAL);
    assert_eq!(Swtpm::parse("host=127.0.0.1,port=99999"), e);
    assert_eq!(Swtpm::parse("host=127.0.0.1,port=0"), e);
    // `parse_key_value_no_value_test` of key-value-parse.c
    assert_eq!(Swtpm::parse("path="), e);
    assert_eq!(Swtpm::parse("port"), e);
    assert_eq!(Swtpm::parse("nobody=knows"), e);
    let path = Swtpm::parse("path=/some/path").unwrap().path;
    assert_eq!(path.as_deref(), Some("/some/path"));
}

/// The port for the commands to swtpm itself is the next one.
#[test]
fn swtpm_last_port() {
    let e = Swtpm::parse("host=127.0.0.1,port=65535")
        .unwrap()
        .set_locality(0);
    assert_eq!(e.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
}

/// Somebody who answers every connection with the next of these, on both sockets.
struct FakeSwtpm {
    path: PathBuf,
    threads: Vec<JoinHandle<Vec<Vec<u8>>>>,
}

impl FakeSwtpm {
    fn new(name: &str, answers: &[&[u8]], control: &[&[u8]]) -> Self {
        let path = std::env::temp_dir().join(format!("swtpm-{name}-{}", std::process::id()));
        let serve = |path: &std::path::Path, answers: &[&[u8]], size| {
            let _ = std::fs::remove_file(path);
            let listener = UnixListener::bind(path).unwrap();
            let answers: Vec<_> = answers.iter().map(|a| a.to_vec()).collect();
            std::thread::spawn(move || {
                let one = |answer: Vec<u8>| {
                    let (mut s, _) = listener.accept().unwrap();
                    let mut request = vec![0; size];
                    s.read_exact(&mut request).unwrap_or_default();
                    s.write_all(&answer).unwrap();
                    request
                };
                answers.into_iter().map(one).collect()
            })
        };
        let threads = vec![
            serve(&path, answers, COMMAND.len()),
            serve(&path.with_added_extension("ctrl"), control, 5),
        ];
        Self { path, threads }
    }

    fn open(&self) -> sd_basic::Result<Swtpm> {
        Swtpm::open(&format!("path={}", self.path.display()))
    }

    /// What it was sent
    fn end(self) -> Vec<Vec<Vec<u8>>> {
        let requests = self.threads.into_iter().map(|t| t.join().unwrap());
        let requests = requests.collect();
        std::fs::remove_file(&self.path).unwrap();
        std::fs::remove_file(self.path.with_added_extension("ctrl")).unwrap();
        requests
    }
}

/// `tcti_swtpm_transmit_success_test`, `tcti_swtpm_receive_success_test`, `tcti_swtpm_locality_test`. The first connection only looks whether it is there.
#[test]
fn swtpm_exchange() {
    let fake = FakeSwtpm::new("exchange", &[&[], RESPONSE], &[&[0; 4]]);
    let mut swtpm = fake.open().unwrap();
    assert_eq!(swtpm.transceive(COMMAND), Ok(RESPONSE.to_vec()));
    let requests = fake.end();
    assert_eq!(requests[0][1], COMMAND);
    assert_eq!(requests[1], [[0, 0, 0, 5, 0]]);
}

/// `tcti_swtpm_receive_eof_first_read_test`, `tcti_swtpm_receive_eof_second_read_test`, and sizes that no response can have
#[test]
fn swtpm_bad_responses() {
    let sizes = |size: u32| [&[0x80, 1][..], &size.to_be_bytes(), &[0; 10]].concat();
    let (small, large) = (sizes(9), sizes(4097));
    let answers: &[&[u8]] = &[&[], &[], &RESPONSE[..9], &RESPONSE[..11], &small, &large];
    let fake = FakeSwtpm::new("bad", answers, &[&[0; 4]]);
    let mut swtpm = fake.open().unwrap();
    for _ in 1..answers.len() {
        assert_eq!(swtpm.transceive(COMMAND), Err(Tss2Rc::TCTI_IO_ERROR));
    }
    fake.end();
}

/// `tcti_swtpm_init_fail_connect_test`, `tcti_swtpm_control_command_recv_fail_test`
#[test]
fn swtpm_that_does_not_start() {
    let path = "path=/dev/null/nonexistent";
    assert_eq!(Swtpm::open(path).err(), Some(Errno::ENOTDIR));
    for answer in [&[][..], &[0xff; 4]] {
        let fake = FakeSwtpm::new("start", &[&[]], &[answer]);
        assert!(fake.open().is_err());
        fake.end();
    }
}
