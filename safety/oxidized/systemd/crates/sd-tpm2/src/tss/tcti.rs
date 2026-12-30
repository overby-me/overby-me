//! Transports to a TPM, as the TCTI modules `device` and `swtpm` of the TSS have them. Any other name is that of a module to load,
//! `libtss2-tcti-NAME.so.0`. The TSS comes with some, and anybody may add one.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use sd_basic::{Errno, log_debug_errno};
use sd_driver::tcti::{TIMEOUT_BLOCK, Transport};

/// Why there is no transport. Only the last one is not logged yet.
pub use sd_driver::tcti::OpenError;

use super::constants::TPM2_MAX_RESPONSE_SIZE;
use super::rc::Tss2Rc;

const HEADER_SIZE: usize = 10;

pub trait Tcti {
    /// Sends a command, and waits for the response.
    fn transceive(&mut self, command: &[u8]) -> Result<Vec<u8>, Tss2Rc>;
}

/// Opens the transport `driver` with its parameter.
pub fn open(driver: &str, param: &str) -> Result<Box<dyn Tcti>, OpenError> {
    let failed = |_: Errno| OpenError::Failed(Tss2Rc::TCTI_IO_ERROR.0);
    match driver {
        "device" => Ok(Box::new(Device::open(param).map_err(failed)?)),
        "swtpm" => Ok(Box::new(Swtpm::open(param).map_err(failed)?)),
        _ => {
            let file = format!("libtss2-tcti-{driver}.so.0");
            Ok(Box::new(Module::open(&[&file], Some(param))?))
        }
    }
}

/// The first transport that works, in the order in which the TSS tries them if it is not told which one to use.
pub fn open_any() -> Result<Box<dyn Tcti>, Tss2Rc> {
    let services = ["libtss2-tcti-default.so", "libtss2-tcti-tabrmd.so.0"];
    if let Ok(m) = Module::open(&services, None) {
        return Ok(Box::new(m));
    }
    if let Some(d) = ["/dev/tpmrm0", "/dev/tpm0", "/dev/tcm0"]
        .into_iter()
        .find_map(|path| Device::open(path).ok())
    {
        return Ok(Box::new(d));
    }
    if let Ok(s) = Swtpm::open("") {
        return Ok(Box::new(s));
    }
    Module::open(&["libtss2-tcti-mssim.so.0"], None)
        .map(|m| Box::new(m) as Box<dyn Tcti>)
        .map_err(|_e| Tss2Rc::TCTI_IO_ERROR)
}

/// The module of somebody else, in this process or in systemd-driver-host.
struct Module(Box<dyn Transport>);

/// A transport that is there already, for the C interface in `examples/esys_interface.rs`.
#[doc(hidden)]
pub fn over(transport: Box<dyn Transport>) -> Box<dyn Tcti> {
    Box::new(Module(transport))
}

impl Module {
    /// The first of these files that works.
    fn open(files: &[&str], param: Option<&str>) -> Result<Self, OpenError> {
        #[cfg(driver_host)]
        let transport = sd_driver::tcti::Remote::open(files, param);
        #[cfg(not(driver_host))]
        let transport = {
            let param = param
                .map(std::ffi::CString::new)
                .transpose()
                .map_err(|_e| OpenError::Failed(Tss2Rc::TCTI_IO_ERROR.0))?;
            sd_driver::tcti::first_of(files, |file| {
                sd_driver_loader::tcti::Module::open(file, param.as_deref())
            })
        };
        transport.map(|t| Self(Box::new(t)))
    }
}

impl Tcti for Module {
    fn transceive(&mut self, command: &[u8]) -> Result<Vec<u8>, Tss2Rc> {
        self.0.transmit(command).map_err(Tss2Rc)?;
        loop {
            match self.0.receive(TIMEOUT_BLOCK).map_err(Tss2Rc) {
                Ok(response) => return Ok(response.to_vec()),
                // Not all of them wait, though they are told to.
                Err(Tss2Rc::TCTI_TRY_AGAIN) => std::thread::sleep(Duration::from_millis(1)),
                Err(e) => return Err(e),
            }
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
#[derive(Debug, PartialEq, Eq)]
struct Swtpm {
    path: Option<String>,
    host: String,
    port: u16,
}

const CMD_SET_LOCALITY: u32 = 5;

impl Swtpm {
    /// `param` is a list such as "path=/run/swtpm.sock" or "host=localhost,port=2321".
    fn parse(param: &str) -> sd_basic::Result<Self> {
        let mut t = Self {
            path: None,
            host: "localhost".to_owned(),
            port: 2321,
        };
        for pair in param.split(',').filter(|p| !p.is_empty()) {
            let pair = pair.split_once('=').filter(|(_, value)| !value.is_empty());
            let (key, value) = pair.ok_or(Errno::EINVAL)?;
            match key {
                "path" => t.path = Some(value.to_owned()),
                "host" => {
                    t.host = value.to_owned();
                    t.path = None;
                }
                "port" => {
                    t.port = value.parse().map_err(|_e| Errno::EINVAL)?;
                    if t.port == 0 {
                        return Err(Errno::EINVAL);
                    }
                }
                _ => {
                    return Err(log_debug_errno!(
                        Errno::EINVAL,
                        "Unknown parameter '{key}' of the swtpm driver"
                    ));
                }
            }
        }
        Ok(t)
    }

    fn open(param: &str) -> sd_basic::Result<Self> {
        let t = Self::parse(param)?;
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
            None => {
                let port = self
                    .port
                    .checked_add(control.into())
                    .ok_or(std::io::ErrorKind::InvalidInput)?;
                Ok(Box::new(TcpStream::connect((self.host.as_str(), port))?))
            }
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

#[cfg(test)]
#[path = "../tests/tcti.rs"]
mod tests;
