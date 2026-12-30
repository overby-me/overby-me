//! Transports to a TPM as `tss2_tcti.h` describes them, without the descriptors for poll(), and how systemd-driver-host is asked to use one.
//!
//! A request is one byte for the function, its size, and the data. An answer is the return code of the driver, a size, and data. Numbers are in
//! big endian. The other side is not trusted on either end: a size is checked before anything is read.

use std::ffi::{CString, OsStr};
use std::io::ErrorKind;
use std::time::Duration;

use sd_basic::memory_util::Erased;
use sd_basic::{log_debug, log_warning};

use crate::connection::{Connection, Limit};
use crate::host::{self, limit};

/// `TSS2_TCTI_RC_NOT_IMPLEMENTED`, `TSS2_TCTI_RC_IO_ERROR` and so on
pub const RC_NOT_IMPLEMENTED: u32 = 0xa_0002;
pub const RC_IO_ERROR: u32 = 0xa_000a;
pub const RC_BAD_VALUE: u32 = 0xa_000b;
/// `TSS2_TCTI_TIMEOUT_BLOCK`
pub const TIMEOUT_BLOCK: i32 = -1;

/// No TPM takes or returns as much. The TSS has room for 4096 bytes.
pub const MAX_SIZE: usize = 64 * 1024;

const OPEN: u8 = 1;
const TRANSMIT: u8 = 2;
const RECEIVE: u8 = 3;
const CANCEL: u8 = 4;
const SET_LOCALITY: u8 = 5;

/// What a driver can do. Errors are its return codes.
pub trait Transport {
    fn transmit(&mut self, command: &[u8]) -> Result<(), u32>;
    /// Milliseconds, [`TIMEOUT_BLOCK`] for as long as it takes.
    fn receive(&mut self, timeout: i32) -> Result<Erased, u32>;
    fn cancel(&mut self) -> Result<(), u32>;
    fn set_locality(&mut self, locality: u8) -> Result<(), u32>;
}

/// Why there is no transport
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenError {
    NoModule,
    BadModule,
    Failed(u32),
}

/// Opens the first that works, and says what is wrong with the last one if none does.
pub fn first_of<T>(
    files: &[&str],
    mut open: impl FnMut(&str) -> Result<T, OpenError>,
) -> Result<T, OpenError> {
    let mut last = OpenError::NoModule;
    for file in files {
        match open(file) {
            Ok(t) => return Ok(t),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// A driver in systemd-driver-host
pub struct Remote(Connection);

fn header(first: &[u8], data: &[u8]) -> Erased {
    // It cannot be longer, which exchange() and handle() have made sure of.
    let n = u32::try_from(data.len()).unwrap_or(u32::MAX);
    Erased::from([first, &n.to_be_bytes(), data].concat())
}

fn number(data: &[u8]) -> Option<u32> {
    data.first_chunk().map(|b| u32::from_be_bytes(*b))
}

impl Remote {
    /// The first of these files that works, with a parameter that only the driver understands.
    pub fn open(files: &[&str], param: Option<&str>) -> Result<Self, OpenError> {
        let mut arguments = vec![OsStr::new("tcti")];
        arguments.extend(files.iter().map(OsStr::new));
        let connection = host::start(&arguments).map_err(|_logged| OpenError::NoModule)?;
        Self::with(connection, param)
    }

    fn with(connection: Connection, param: Option<&str>) -> Result<Self, OpenError> {
        let mut remote = Self(connection);
        let mut data = vec![u8::from(param.is_some())];
        data.extend(param.unwrap_or_default().bytes());
        match remote.exchange(OPEN, &data, limit(false)) {
            Ok((0, _)) => Ok(remote),
            Ok((rc, why)) => Err(match why.first() {
                Some(1) => OpenError::NoModule,
                Some(2) => OpenError::BadModule,
                _ => OpenError::Failed(rc),
            }),
            Err(rc) => Err(OpenError::Failed(rc)),
        }
    }

    fn exchange(
        &mut self,
        function: u8,
        data: &[u8],
        limit: Duration,
    ) -> Result<(u32, Erased), u32> {
        if data.len() > MAX_SIZE {
            return Err(RC_BAD_VALUE);
        }
        let limit = Limit::after(limit);
        let r = (|| {
            self.0.write(&header(&[function], data), limit)?;
            let answer = self.0.read(8, limit)?;
            let (rc, n) = (number(&answer), number(&answer[4..]));
            match (rc, n) {
                (Some(rc), Some(n)) if n as usize <= MAX_SIZE => {
                    Ok((rc, self.0.read(n as usize, limit)?))
                }
                _ => Err(std::io::Error::from(ErrorKind::InvalidData)),
            }
        })();
        r.map_err(|e| {
            if e.kind() == ErrorKind::TimedOut {
                log_warning!("The driver of the TPM does not answer, giving up on it.");
            }
            log_debug!("Lost the process with the TCTI module: {e}");
            self.0.close();
            RC_IO_ERROR
        })
    }

    fn call(&mut self, function: u8, data: &[u8], limit: Duration) -> Result<Erased, u32> {
        match self.exchange(function, data, limit)? {
            (0, data) => Ok(data),
            (rc, _) => Err(rc),
        }
    }
}

impl Transport for Remote {
    fn transmit(&mut self, command: &[u8]) -> Result<(), u32> {
        self.call(TRANSMIT, command, limit(false))
            .map(|_nothing| ())
    }

    fn receive(&mut self, timeout: i32) -> Result<Erased, u32> {
        let own = match u64::try_from(timeout) {
            Ok(ms) => limit(false).saturating_add(Duration::from_millis(ms)),
            Err(_) => limit(true),
        };
        self.call(RECEIVE, &timeout.to_be_bytes(), own)
    }

    fn cancel(&mut self) -> Result<(), u32> {
        self.call(CANCEL, &[], limit(false)).map(|_nothing| ())
    }

    fn set_locality(&mut self, locality: u8) -> Result<(), u32> {
        self.call(SET_LOCALITY, &[locality], limit(false))
            .map(|_nothing| ())
    }
}

/// Answers one request. `None` if it makes no sense, after which there is nothing to be expected from the other side.
fn handle<T: Transport>(
    function: u8,
    data: &[u8],
    transport: &mut Option<T>,
    open: &mut impl FnMut(Option<CString>) -> Result<T, OpenError>,
) -> Option<Erased> {
    let nothing = |r: Result<(), u32>| match r {
        Ok(()) => header(&0u32.to_be_bytes(), &[]),
        Err(rc) => header(&rc.to_be_bytes(), &[]),
    };
    let (driver, data) = match (function, transport, data) {
        (OPEN, transport @ None, [has_param, param @ ..]) => {
            let param = (*has_param != 0)
                .then(|| CString::new(param))
                .transpose()
                .ok()?;
            let (rc, why) = match open(param) {
                Ok(t) => {
                    *transport = Some(t);
                    return Some(nothing(Ok(())));
                }
                Err(OpenError::NoModule) => (RC_IO_ERROR, 1),
                Err(OpenError::BadModule) => (RC_IO_ERROR, 2),
                Err(OpenError::Failed(rc)) => (rc, 3),
            };
            // Nobody would see an error without a code.
            let rc = if rc == 0 { RC_IO_ERROR } else { rc };
            return Some(header(&rc.to_be_bytes(), &[why]));
        }
        (_, Some(driver), data) => (driver, data),
        _ => return None,
    };
    Some(match (function, data) {
        (TRANSMIT, command) => nothing(driver.transmit(command)),
        (RECEIVE, data) => {
            let timeout = i32::from_be_bytes(*data.as_array()?);
            match driver.receive(timeout) {
                Ok(response) if response.len() <= MAX_SIZE => {
                    header(&0u32.to_be_bytes(), &response)
                }
                Ok(_) => nothing(Err(RC_IO_ERROR)),
                Err(rc) => nothing(Err(rc)),
            }
        }
        (CANCEL, []) => nothing(driver.cancel()),
        (SET_LOCALITY, [locality]) => nothing(driver.set_locality(*locality)),
        _ => return None,
    })
}

/// The end with the driver, which the first request opens. Returns when the other side hangs up.
pub fn serve<T: Transport>(
    connection: &Connection,
    mut open: impl FnMut(Option<CString>) -> Result<T, OpenError>,
) -> std::io::Result<()> {
    let mut transport = None;
    while let Some(request) = connection.read_or_end(5, Limit::NONE)? {
        let n = number(&request[1..]).map_or(usize::MAX, |n| n as usize);
        if n > MAX_SIZE {
            return Err(ErrorKind::InvalidData.into());
        }
        let data = connection.read(n, Limit::NONE)?;
        let answer = handle(request[0], &data, &mut transport, &mut open)
            .ok_or(std::io::Error::from(ErrorKind::InvalidData))?;
        connection.write(&answer, Limit::NONE)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/tcti.rs"]
mod tests;
