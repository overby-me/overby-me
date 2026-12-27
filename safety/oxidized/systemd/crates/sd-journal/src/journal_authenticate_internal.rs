//! `journal-authenticate-internal.c`. Upstream goes through a table of functions here, so that the library
//! does not depend on a crypto library. There is no such need in Rust.

use sd_basic::time::Usec;
use sd_basic::{Errno, Result};

pub use crate::journal_authenticate::JournalAuthContext;
use crate::journal_authenticate::*;
use crate::journal_def::{Object, ObjectType, TAG_LENGTH};
use crate::journal_file::{JournalFile, journal_file_writable};

pub const fn journal_auth_supported() -> bool {
    true
}

fn context(f: &JournalFile) -> Result<&JournalAuthContext> {
    if !f.header.sealed() {
        return Err(Errno::EOPNOTSUPP);
    }
    f.auth_context.as_deref().ok_or(Errno::ENOKEY)
}

/// A sealed file that is written to or verified has a context, `ENOKEY` is for misuse.
fn with_context<T>(
    f: &mut JournalFile,
    call: impl FnOnce(&mut JournalAuthContext, &mut JournalFile) -> Result<T>,
) -> Result<T> {
    let mut c = f.auth_context.take().ok_or(Errno::ENOKEY)?;
    let r = call(&mut c, f);
    f.auth_context = Some(c);
    r
}

/// Called before the file exists, unlike upstream.
pub fn journal_file_auth_load() -> Result<Box<JournalAuthContext>> {
    journal_auth_load().map(Box::new)
}

pub fn journal_file_auth_load_key(f: &mut JournalFile, key: &str) -> Result {
    if f.auth_context.is_some() {
        return Err(Errno::EBUSY);
    }
    f.auth_context = Some(Box::new(journal_auth_load_key(key)?));
    Ok(())
}

pub fn journal_file_auth_epoch_to_realtime_usec(
    f: &JournalFile,
    epoch: u64,
) -> Result<(Usec, Usec)> {
    journal_auth_epoch_to_realtime_usec(context(f)?, epoch)
}

pub fn journal_file_auth_next_evolve_usec(f: &JournalFile) -> Result<Usec> {
    journal_auth_next_evolve_usec(context(f)?)
}

pub fn journal_file_auth_seek(f: &mut JournalFile, goal: u64) -> Result {
    if !f.header.sealed() {
        return Ok(());
    }
    with_context(f, |c, _| journal_auth_seek(c, goal))
}

pub fn journal_file_auth_start(f: &mut JournalFile) -> Result {
    if !f.header.sealed() {
        return Ok(());
    }
    with_context(f, |c, _| journal_auth_start(c))
}

pub fn journal_file_auth_end(f: &mut JournalFile) -> Result<[u8; TAG_LENGTH]> {
    if !f.header.sealed() {
        return Err(Errno::EOPNOTSUPP);
    }
    with_context(f, |c, _| journal_auth_end(c))
}

pub fn journal_file_auth_put_header(f: &mut JournalFile) -> Result {
    if !f.header.sealed() {
        return Ok(());
    }
    with_context(f, |c, f| journal_auth_put_header(c, f))
}

/// `o` is the object at `p` if the caller has it already.
pub fn journal_file_auth_put_object(
    f: &mut JournalFile,
    type_: ObjectType,
    o: Option<&Object>,
    p: u64,
) -> Result {
    if !f.header.sealed() {
        return Ok(());
    }
    with_context(f, |c, f| journal_auth_put_object(c, f, type_, o, p))
}

pub fn journal_file_auth_append_tag(f: &mut JournalFile) -> Result {
    if !f.header.sealed() || !journal_file_writable(f) {
        return Ok(());
    }
    with_context(f, journal_auth_append_tag)
}

pub fn journal_file_auth_append_tag_first(f: &mut JournalFile) -> Result {
    if !f.header.sealed() || !journal_file_writable(f) {
        return Ok(());
    }
    with_context(f, journal_auth_append_tag_first)
}

pub fn journal_file_auth_append_tag_maybe(f: &mut JournalFile, realtime: Usec) -> Result {
    if !f.header.sealed() || !journal_file_writable(f) {
        return Ok(());
    }
    with_context(f, |c, f| journal_auth_append_tag_maybe(c, f, realtime))
}
