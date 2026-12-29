//! `src/home/homed-operation.c`

use std::cell::{Cell, RefCell};
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use sd_basic::errno::strerror;
use sd_basic::log::ToErrno;
use sd_basic::{Errno, log_warning_errno};
use sd_bus::{Error, Message};
use sd_home_shared::SecretRecord;

/// What a function of upstream fails with that returns an errno and may set an `sd_bus_error`. Whether it did
/// makes a difference to what the client is told.
#[derive(Clone, Debug)]
pub struct Failure {
    pub errno: Errno,
    pub error: Option<Error>,
}

pub type Fallible<T = ()> = std::result::Result<T, Failure>;

impl Failure {
    /// `bus_error_message()`
    pub fn message(&self) -> String {
        self.error
            .as_ref()
            .map_or_else(|| strerror(self.errno), Error::bus_error_message)
    }
}

impl ToErrno for Failure {
    fn to_errno(&self) -> Errno {
        self.errno
    }
}

impl From<Errno> for Failure {
    fn from(errno: Errno) -> Self {
        Self { errno, error: None }
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self {
            errno: error.errno(),
            error: Some(error),
        }
    }
}

impl From<Failure> for Error {
    fn from(f: Failure) -> Self {
        f.error.unwrap_or_else(|| f.errno.into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationType {
    /// AcquireHome()
    Acquire,
    /// ReleaseHome()
    Release,
    /// LockAllHomes()
    LockAll,
    /// DeactivateAllHomes()
    DeactivateAll,
    /// Nobody has the pipe of the home open anymore.
    PipeEof,
    /// The device was unplugged.
    DeactivateForce,
    /// Never enqueued, it was started right away.
    Immediate,
}

/// Something to do with one home or several: queued because there is already something going on, or started
/// right away. The caller gets the reply when the last reference is dropped, i.e. when all homes are done.
pub struct Operation {
    pub kind: OperationType,
    pub message: Option<Message>,
    pub secret: Option<SecretRecord>,
    /// The flags of UpdateEx() or CreateHomeEx()
    pub call_flags: Cell<u64>,
    /// What AcquireHome() returns, allocated when the operation is.
    pub send_fd: Option<OwnedFd>,
    result: RefCell<Option<Fallible>>,
}

pub fn operation_new(kind: OperationType, message: Option<&Message>) -> Operation {
    Operation {
        kind,
        message: message.cloned(),
        secret: None,
        call_flags: Cell::new(0),
        send_fd: None,
        result: RefCell::new(None),
    }
}

/// `operation_free()`
impl Drop for Operation {
    fn drop(&mut self) {
        let (Some(message), Some(result)) = (&self.message, self.result.take()) else {
            return;
        };
        let r = match (result, &self.send_fd) {
            (Ok(()), None) => message.reply_method_return(&()),
            (Ok(()), Some(fd)) => message.reply_method_return(&(fd.as_fd(),)),
            (Err(f), _) => message.reply_method_error(&f.error.unwrap_or_else(|| {
                Error::from_errno(
                    f.errno,
                    format!("Failed to execute operation: {}", strerror(f.errno)),
                )
            })),
        };
        if let Err(e) = r {
            log_warning_errno!(
                e,
                "Failed to reply to {} method call, ignoring",
                message.member().unwrap_or("(null)")
            );
        }
    }
}

pub fn operation_result(o: &Operation, r: Fallible) {
    *o.result.borrow_mut() = Some(r);
}

pub fn operation_result_unref(o: &mut Option<Rc<Operation>>, r: Fallible) {
    if let Some(o) = o.take() {
        operation_result(&o, r);
    }
}
