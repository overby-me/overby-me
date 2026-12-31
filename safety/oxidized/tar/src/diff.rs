//! `tar --diff`: compares a member with the file that has its name now.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

use tar::EntryType;

use crate::member::Member;
use crate::{Args, describe_open_error, names, output, owner_of};

pub enum Outcome {
    Same,
    Differs,
    /// There was a message about what went wrong.
    Failed,
}

/// `link` is where the other name of a hard link is here.
pub fn compare(
    entry: &mut Member<'_, impl Read>,
    path: &Path,
    name: &str,
    link: Option<&Path>,
    args: &Args,
) -> io::Result<Outcome> {
    let name = output::listed(name.trim_end_matches('/'));
    let mut outcome = Outcome::Same;
    let mut report = |difference: &str| {
        println!("{name}: {difference}");
        outcome = Outcome::Differs;
    };
    let stat = |path: &Path| {
        let metadata = if args.dereference {
            fs::metadata(path)
        } else {
            fs::symlink_metadata(path)
        };
        let warn = |e: &io::Error| {
            let path = names::from_os(path);
            eprintln!(
                "tar: {path}: Warning: Cannot stat: {}",
                describe_open_error(e)
            );
        };
        metadata.inspect_err(warn).ok()
    };
    let Some(there) = stat(path) else {
        return Ok(Outcome::Differs);
    };
    let header = entry.header().clone();
    let kind = header.entry_type();
    let file_type = there.file_type();
    match kind {
        EntryType::Link => {
            let target = entry.link_name_bytes().map(|target| names::decode(&target));
            let Some(other) = link.and_then(stat) else {
                return Ok(Outcome::Differs);
            };
            if (there.dev(), there.ino()) != (other.dev(), other.ino()) {
                let target = output::listed(&target.unwrap_or_default());
                report(&format!("Not linked to {target}"));
            }
            return Ok(outcome);
        }
        EntryType::Symlink => {
            match fs::read_link(path) {
                Ok(target) if entry.link_name()?.as_deref() == Some(&target) => {}
                Ok(_) => report("Symlink differs"),
                Err(e) => {
                    let name = names::from_os(path);
                    eprintln!("tar: {name}: Cannot readlink: {}", describe_open_error(&e));
                    return Ok(Outcome::Failed);
                }
            }
            return Ok(outcome);
        }
        _ => {}
    }
    let has_same_type = match kind {
        EntryType::Directory => file_type.is_dir(),
        // A directory with a list of what was in it.
        kind if kind.as_byte() == b'D' => file_type.is_dir(),
        EntryType::Fifo => file_type.is_fifo(),
        EntryType::Char => file_type.is_char_device(),
        EntryType::Block => file_type.is_block_device(),
        _ => file_type.is_file(),
    };
    if !has_same_type {
        report("File type differs");
        return Ok(outcome);
    }
    if matches!(kind, EntryType::Char | EntryType::Block) {
        let device = libc::makedev(
            header.device_major()?.unwrap_or(0),
            header.device_minor()?.unwrap_or(0),
        );
        if device != there.rdev() {
            report("Device number differs");
        }
    }
    if header.mode()? & 0o7777 != there.mode() & 0o7777 {
        report("Mode differs");
    }
    if !file_type.is_file() {
        return Ok(outcome);
    }
    let (user, group) = owner_of(&header, args)?;
    if user != there.uid() {
        report("Uid differs");
    }
    if group != there.gid() {
        report("Gid differs");
    }
    let nanoseconds = there.mtime_nsec() as u32;
    let has_same_time = header.seconds() == there.mtime()
        && header
            .nanoseconds
            .is_none_or(|archived| archived == nanoseconds);
    if !has_same_time {
        report("Mod time differs");
    }
    if entry.size() != there.len() {
        report("Size differs");
        return Ok(outcome);
    }
    match File::open(path) {
        Ok(file) => {
            let difference = if entry.is_sparse() {
                // Its holes are not in the archive, but there is something to see while they are compared.
                let file = args.checkpoints.watch(file, false, args);
                compare_content(entry, file, args.record_size())?
            } else {
                compare_content(entry, file, args.record_size())?
            };
            if let Some(difference) = difference {
                report(difference);
            }
        }
        Err(e) => {
            let name = names::from_os(path);
            eprintln!("tar: {name}: Cannot open: {}", describe_open_error(&e));
            return Ok(Outcome::Failed);
        }
    }
    Ok(outcome)
}

/// The file can become shorter or longer meanwhile.
fn compare_content(
    archived: &mut impl Read,
    mut file: impl Read,
    record: u64,
) -> io::Result<Option<&'static str>> {
    let (mut old, mut new) = (Vec::new(), Vec::new());
    loop {
        old.clear();
        new.clear();
        archived.take(record).read_to_end(&mut old)?;
        file.by_ref().take(record).read_to_end(&mut new)?;
        if old.len() != new.len() {
            return Ok(Some("Size differs"));
        }
        if old != new {
            return Ok(Some("Contents differ"));
        }
        if old.is_empty() {
            return Ok(None);
        }
    }
}
