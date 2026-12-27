//! `src/home/homed-bus.c`

use std::os::fd::BorrowedFd;

use sd_basic::Errno;
use sd_basic::errno::strerror;
use sd_basic::fd_util::fd_verify_safe_flags;
use sd_basic::stat_util::fd_verify_regular;
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_bus::{BusResult, DictEntry, Error, Message};
use sd_home_shared::{BlobFds, SecretRecord, erase_json};
use sd_userdb::user_record::suitable_blob_filename;
use sd_userdb::{UserRecord, UserRecordLoadFlags as L};
use sd_varlink::json::{self, Builder, ParseFlags, Value};

pub fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

fn read_json(m: &Message, what: &str) -> BusResult<Value> {
    let text: &str = m.read()?;
    json::parse(text, ParseFlags::MUST_BE_OBJECT).map_err(|e| {
        invalid_args(format!(
            "Failed to parse JSON {what} record at {}:{}: {}",
            e.line,
            e.column,
            strerror(e.errno)
        ))
    })
}

pub fn bus_message_read_secret(m: &Message) -> BusResult<SecretRecord> {
    let v = read_json(m, "secret")?;
    let mut full = Builder::new().pair("secret", v).build();
    let r = UserRecord::load(&full, L::REQUIRE_SECRET | L::PERMISSIVE);
    erase_json(&mut full);
    Ok(r?.into())
}

#[expect(
    clippy::map_err_ignore,
    reason = "upstream tells the client the same whatever is wrong with the record"
)]
pub fn bus_message_read_home_record(m: &Message, flags: L) -> BusResult<SecretRecord> {
    let mut v = read_json(m, "identity")?;
    let r = UserRecord::load(&v, flags);
    erase_json(&mut v);
    r.map(SecretRecord::from)
        .map_err(|_| invalid_args("JSON data is not a valid identity record"))
}

/// The files for a blob directory. That there are none is not the same as that the caller cannot say.
pub fn bus_message_read_blobs(m: &Message) -> BusResult<BlobFds> {
    let mut blobs = BlobFds::new();
    m.enter_container(b'a', Some("{sh}"))?;
    while let Some(DictEntry(filename, fd)) = m.read_next::<DictEntry<&str, BorrowedFd>>()? {
        let fd = fd
            .try_clone_to_owned()
            .map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO)))?;
        // Upstream means to refuse these here, but takes the boolean for an errno.
        if !suitable_blob_filename(filename) {
            return Err(invalid_args(format!(
                "Invalid blob directory filename: {filename}"
            )));
        }
        if fd_verify_regular(std::os::fd::AsFd::as_fd(&fd)).is_err() {
            return Err(invalid_args(format!(
                "FD for '{filename}' is not a regular file"
            )));
        }
        match fd_verify_safe_flags(std::os::fd::AsFd::as_fd(&fd)) {
            Err(Errno::EREMOTEIO) => {
                return Err(invalid_args(format!(
                    "FD for '{filename}' has unexpected flags set"
                )));
            }
            r => r?,
        };
        if blobs.contains_key(filename) {
            return Err(Errno::EEXIST.into());
        }
        blobs.insert(filename.to_owned(), fd);
    }
    m.exit_container()?;
    Ok(blobs)
}
