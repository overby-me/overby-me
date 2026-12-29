//! Transports to a TPM, as the TCTI modules `device` and `swtpm` of the TSS have them. Any other name is that of a module to load,
//! `libtss2-tcti-NAME.so.0`. The TSS comes with some, and anybody may add one.

use std::ffi::{CStr, CString, c_char, c_void};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use sd_basic::dlfcn_util::Library;
use sd_basic::errno::strerror;
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, log_debug, log_debug_errno, log_debug_errno_field};

use super::constants::{TPM2_MAX_RESPONSE_SIZE, TPM2_RC_SUCCESS};
use super::rc::Tss2Rc;

const HEADER_SIZE: usize = 10;

pub trait Tcti {
    /// Sends a command, and waits for the response.
    fn transceive(&mut self, command: &[u8]) -> Result<Vec<u8>, Tss2Rc>;
}

/// Why there is no transport. Only the last one is not logged yet.
#[derive(Debug)]
pub enum OpenError {
    NoModule,
    BadModule,
    Failed(Tss2Rc),
}

/// Opens the transport `driver` with its parameter.
pub fn open(driver: &str, param: &str) -> Result<Box<dyn Tcti>, OpenError> {
    let failed = |_: Errno| OpenError::Failed(Tss2Rc::TCTI_IO_ERROR);
    match driver {
        "device" => Ok(Box::new(Device::open(param).map_err(failed)?)),
        "swtpm" => Ok(Box::new(Swtpm::open(param).map_err(failed)?)),
        _ => {
            let file = format!("libtss2-tcti-{driver}.so.0");
            Ok(Box::new(Module::open(&file, Some(param))?))
        }
    }
}

/// The first transport that works, in the order in which the TSS tries them if it is not told which one to use.
pub fn open_any() -> Result<Box<dyn Tcti>, Tss2Rc> {
    if let Some(m) = ["libtss2-tcti-default.so", "libtss2-tcti-tabrmd.so.0"]
        .into_iter()
        .find_map(|file| Module::open(file, None).ok())
    {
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
    Module::open("libtss2-tcti-mssim.so.0", None)
        .map(|m| Box::new(m) as Box<dyn Tcti>)
        .map_err(|_e| Tss2Rc::TCTI_IO_ERROR)
}

/// `TSS2_TCTI_INFO` of tss2_tcti.h
#[repr(C)]
struct Info {
    version: u32,
    name: *const c_char,
    description: *const c_char,
    config_help: *const c_char,
    init: Option<unsafe extern "C" fn(*mut Common, *mut usize, *const c_char) -> u32>,
}

/// `TSS2_TCTI_CONTEXT_COMMON_V1`, how the context of every module begins
#[repr(C)]
struct Common {
    magic: u64,
    version: u32,
    transmit: Option<unsafe extern "C" fn(*mut Common, usize, *const u8) -> u32>,
    receive: Option<unsafe extern "C" fn(*mut Common, *mut usize, *mut u8, i32) -> u32>,
    finalize: Option<unsafe extern "C" fn(*mut Common)>,
    cancel: Option<unsafe extern "C" fn(*mut Common) -> u32>,
    get_poll_handles: Option<unsafe extern "C" fn(*mut Common, *mut c_void, *mut usize) -> u32>,
    set_locality: Option<unsafe extern "C" fn(*mut Common, u8) -> u32>,
}

fn check(rc: u32) -> Result<(), Tss2Rc> {
    if rc == TPM2_RC_SUCCESS {
        Ok(())
    } else {
        Err(Tss2Rc(rc))
    }
}

/// A module of the TSS, or of somebody else.
struct Module {
    /// As large as the module wants it, and aligned for everything.
    context: Vec<u128>,
}

impl Module {
    fn open(file: &str, param: Option<&str>) -> Result<Self, OpenError> {
        const SYMBOL: &str = "Tss2_Tcti_Info";
        let library = Library::open(file).map_err(|(e, error)| {
            let error = error.unwrap_or_else(|| strerror(e));
            log_debug_errno_field!(e, "Failed to load {file}: {error}");
            OpenError::NoModule
        })?;
        log_debug!("Loaded '{file}' via dlopen()");
        let info = library
            .symbol(SYMBOL, LOG_DEBUG)
            .map_err(|_e| OpenError::BadModule)?;
        // SAFETY: this is the type of the function with this name.
        let info: unsafe extern "C" fn() -> *const Info = unsafe { std::mem::transmute(info) };
        // SAFETY: it takes nothing.
        let info = unsafe { info() };
        // SAFETY: NULL, or a structure in the module, which stays loaded.
        let Some(info) = (unsafe { info.as_ref() }) else {
            log_debug!("Unable to get TCTI info data.");
            return Err(OpenError::BadModule);
        };
        // SAFETY: what the module says about itself.
        unsafe { Self::new(info, param) }
    }

    /// # Safety
    ///
    /// The strings are valid or NULL, and the functions are like tss2_tcti.h says.
    unsafe fn new(info: &Info, param: Option<&str>) -> Result<Self, OpenError> {
        let text = |s: *const c_char| {
            // SAFETY: NULL or a string in the module.
            (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy())
        };
        log_debug!(
            "Loaded TCTI module '{}' ({}) [Version {}]",
            text(info.name).unwrap_or_default(),
            text(info.description).unwrap_or_default(),
            info.version
        );
        let init = info.init.ok_or(OpenError::BadModule)?;
        let check = |rc| check(rc).map_err(OpenError::Failed);

        let mut size = 0;
        // SAFETY: without a context the module only says how large it has to be.
        check(unsafe { init(std::ptr::null_mut(), &raw mut size, std::ptr::null()) })?;
        let units = size.max(size_of::<Common>()).div_ceil(size_of::<u128>());
        let mut context = vec![0u128; units];
        let param = param
            .map(CString::new)
            .transpose()
            .map_err(|_e| OpenError::Failed(Tss2Rc::TCTI_IO_ERROR))?;
        let param = param.as_deref().map_or(std::ptr::null(), CStr::as_ptr);
        // SAFETY: a context of this size, full of zeros, and a string or NULL.
        check(unsafe { init(context.as_mut_ptr().cast(), &raw mut size, param) })?;
        Ok(Self { context })
    }

    fn context(&mut self) -> *mut Common {
        self.context.as_mut_ptr().cast()
    }

    fn common(&self) -> &Common {
        // SAFETY: open() has made it, it is large enough, and init() of the module has filled it in.
        unsafe { &*self.context.as_ptr().cast() }
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        if let Some(finalize) = self.common().finalize {
            // SAFETY: a context that was initialized, and is not used after this.
            unsafe { finalize(self.context()) };
        }
    }
}

impl Tcti for Module {
    fn transceive(&mut self, command: &[u8]) -> Result<Vec<u8>, Tss2Rc> {
        /// `TSS2_TCTI_TIMEOUT_BLOCK`
        const BLOCK: i32 = -1;
        let common = self.common();
        let (Some(transmit), Some(receive)) = (common.transmit, common.receive) else {
            return Err(Tss2Rc::TCTI_NOT_IMPLEMENTED);
        };
        let common = self.context();
        // SAFETY: the context, and a command of this size.
        check(unsafe { transmit(common, command.len(), command.as_ptr()) })?;
        let mut response = vec![0; TPM2_MAX_RESPONSE_SIZE];
        let mut size = response.len();
        // SAFETY: the context, and a buffer of this size.
        check(unsafe { receive(common, &raw mut size, response.as_mut_ptr(), BLOCK) })?;
        response.truncate(size);
        Ok(response)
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

#[cfg(test)]
#[path = "../tests/tcti.rs"]
mod tests;
