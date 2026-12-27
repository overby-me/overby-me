//! Transports to a TPM, as the TCTI modules `device` and `swtpm` of the TSS have them. Others are not supported.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use sd_basic::{Errno, log_debug, log_debug_errno};

use super::constants::TPM2_MAX_RESPONSE_SIZE;
use super::rc::Tss2Rc;

const HEADER_SIZE: usize = 10;

pub trait Tcti {
    /// Sends a command, and waits for the response.
    fn transceive(&mut self, command: &[u8]) -> Result<Vec<u8>, Tss2Rc>;
}

/// Opens the transport `driver`, a name for which the TSS has a module, with its parameter.
pub fn open(driver: &str, param: &str) -> sd_basic::Result<Box<dyn Tcti>> {
    match driver {
        "device" => Ok(Box::new(Device::open(param)?)),
        "swtpm" => Ok(Box::new(Swtpm::open(param)?)),
        _ => {
            log_debug!("There is no TPM2 transport driver '{driver}'.");
            Err(Errno::EOPNOTSUPP)
        }
    }
}

fn io_error(e: &std::io::Error) -> Tss2Rc {
    log_debug_errno!(sd_basic::errno::errno_of(e), "Failed to talk to the TPM");
    Tss2Rc::TCTI_IO_ERROR
}

struct Device {
    file: File,
}

impl Device {
    fn open(path: &str) -> sd_basic::Result<Self> {
        let path = if path.is_empty() { "/dev/tpmrm0" } else { path };
        // A kernel that supports it answers a non-blocking descriptor asynchronously, so that poll() works.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| {
                log_debug_errno!(
                    sd_basic::errno::errno_of(&e),
                    "Failed to open TPM device '{path}'"
                )
            })?;
        Ok(Self { file })
    }

    fn wait(&self) -> Result<(), Tss2Rc> {
        loop {
            let mut fds = [PollFd::new(self.file.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fds, PollTimeout::NONE) {
                Err(nix::errno::Errno::EINTR) => {}
                Ok(_) => return Ok(()),
                Err(_) => return Err(Tss2Rc::TCTI_IO_ERROR),
            }
        }
    }
}

impl Tcti for Device {
    fn transceive(&mut self, command: &[u8]) -> Result<Vec<u8>, Tss2Rc> {
        // The driver takes a command in a single write only.
        match self.file.write(command) {
            Ok(n) if n == command.len() => {}
            Ok(_) => return Err(Tss2Rc::TCTI_IO_ERROR),
            Err(e) => return Err(io_error(&e)),
        }
        // Old drivers discard what the first read does not take, so the buffer has to be large enough for everything.
        let mut response = vec![0; TPM2_MAX_RESPONSE_SIZE];
        loop {
            self.wait()?;
            match self.file.read(&mut response) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(e) => return Err(io_error(&e)),
                Ok(0) => return Err(Tss2Rc::TCTI_NO_CONNECTION),
                Ok(n) => {
                    response.truncate(n);
                    return Ok(response);
                }
            }
        }
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// The socket interface of swtpm(8). Every command uses a connection of its own, swtpm handles one at a time.
struct Swtpm {
    path: Option<String>,
    host: String,
    port: u16,
}

const CMD_SET_LOCALITY: u32 = 5;

impl Swtpm {
    /// `param` is a list such as "path=/run/swtpm.sock" or "host=localhost,port=2321".
    fn open(param: &str) -> sd_basic::Result<Self> {
        let mut t = Self {
            path: None,
            host: "localhost".to_owned(),
            port: 2321,
        };
        for pair in param.split(',').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=').ok_or(Errno::EINVAL)?;
            match key {
                "path" => t.path = Some(value.to_owned()),
                "host" => {
                    t.host = value.to_owned();
                    t.path = None;
                }
                "port" => t.port = value.parse().map_err(|_e| Errno::EINVAL)?,
                _ => {
                    return Err(log_debug_errno!(
                        Errno::EINVAL,
                        "Unknown parameter '{key}' of the swtpm driver"
                    ));
                }
            }
        }
        let failed = |e: std::io::Error| {
            log_debug_errno!(sd_basic::errno::errno_of(&e), "Failed to connect to swtpm")
        };
        t.connect(false).map_err(failed)?;
        t.set_locality(0).map_err(failed)?;
        Ok(t)
    }

    fn connect(&self, control: bool) -> std::io::Result<Box<dyn Stream>> {
        match &self.path {
            Some(p) if control => Ok(Box::new(UnixStream::connect(format!("{p}.ctrl"))?)),
            Some(p) => Ok(Box::new(UnixStream::connect(p)?)),
            None => Ok(Box::new(TcpStream::connect((
                self.host.as_str(),
                self.port + u16::from(control),
            ))?)),
        }
    }

    fn set_locality(&self, locality: u8) -> std::io::Result<()> {
        let mut s = self.connect(true)?;
        let mut command = CMD_SET_LOCALITY.to_be_bytes().to_vec();
        command.push(locality);
        s.write_all(&command)?;
        let mut result = [0; 4];
        s.read_exact(&mut result)?;
        if result != [0; 4] {
            return Err(std::io::Error::other("swtpm refused to set the locality"));
        }
        Ok(())
    }

    fn exchange(&self, command: &[u8]) -> std::io::Result<Vec<u8>> {
        let mut s = self.connect(false)?;
        s.write_all(command)?;
        let mut response = vec![0; HEADER_SIZE];
        s.read_exact(&mut response)?;
        let size =
            u32::from_be_bytes([response[2], response[3], response[4], response[5]]) as usize;
        if !(HEADER_SIZE..=TPM2_MAX_RESPONSE_SIZE).contains(&size) {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        response.resize(size, 0);
        s.read_exact(&mut response[HEADER_SIZE..])?;
        Ok(response)
    }
}

impl Tcti for Swtpm {
    fn transceive(&mut self, command: &[u8]) -> Result<Vec<u8>, Tss2Rc> {
        self.exchange(command).map_err(|e| io_error(&e))
    }
}
