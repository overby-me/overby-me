//! `--to-command`: the content of each file goes to a program, which hears the rest from its environment.

use std::io::{self, Read};
use std::process::{Command, Stdio};

use crate::member::Member;
use crate::{Args, names};

/// Whether the program was content. If not, there was a message.
pub fn pipe_to(
    command: &str,
    entry: &mut Member<'_, impl Read>,
    name: &str,
    stored_name: &str,
    args: &Args,
) -> io::Result<bool> {
    let header = entry.header().clone();
    let text = |bytes: Option<&[u8]>| names::to_path(&names::decode(bytes.unwrap_or_default()));
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(names::to_path(command))
        .env("TAR_VERSION", "1.35")
        .env(
            "TAR_ARCHIVE",
            names::to_path(args.file.as_deref().unwrap_or("-")),
        )
        .env("TAR_BLOCKING_FACTOR", args.blocking_factor.to_string())
        .env("TAR_FILETYPE", "f")
        .env("TAR_FILENAME", names::to_path(name))
        .env("TAR_REALNAME", names::to_path(stored_name))
        .env("TAR_MODE", format!("0{:o}", header.mode()? & 0o7777))
        .env("TAR_UID", header.uid()?.to_string())
        .env("TAR_GID", header.gid()?.to_string())
        .env("TAR_UNAME", text(header.username_bytes()))
        .env("TAR_GNAME", text(header.groupname_bytes()))
        .env("TAR_SIZE", entry.size().to_string())
        .env("TAR_MTIME", header.seconds().to_string())
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut input) = child.stdin.take() {
        match io::copy(entry, &mut input) {
            // It need not read all of it.
            Err(e) if e.kind() != io::ErrorKind::BrokenPipe => return Err(e),
            _ => {}
        }
    }
    let id = child.id();
    let status = child.wait()?;
    if !status.success() && !args.ignore_command_error {
        let status = status.code().unwrap_or(128);
        eprintln!("tar: {id}: Child returned status {status}");
        return Ok(false);
    }
    Ok(true)
}
