//! The programs that do parts of the work.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use sd_basic::config::LIBEXECDIR;

use std::os::unix::process::ExitStatusExt;

use crate::error::{Error, Result};
use crate::python::{self, repr_os, shell_join};

/// `--tools=`
#[derive(Clone, Debug, Default)]
pub struct Tools(pub Vec<PathBuf>);

/// `shutil.which()`
fn which(name: &str) -> bool {
    let path = std::env::var_os("PATH");
    let default = OsStr::new("/bin:/usr/bin");
    std::env::split_paths(path.as_deref().unwrap_or(default)).any(|dir| {
        let file = dir.join(name);
        file.is_file() && nix::unistd::access(&file, nix::unistd::AccessFlags::X_OK).is_ok()
    })
}

impl Tools {
    /// `fallback` is the name of one in /usr/lib/systemd, `message` the one if there is no such program.
    pub fn find(
        &self,
        name: &str,
        fallback: Option<&str>,
        message: Option<&str>,
    ) -> Result<OsString> {
        let in_tools = self.0.iter().map(|d| python::join(d, name));
        if let Some(tool) = in_tools.into_iter().find(|t| t.exists()) {
            return Ok(tool.into());
        }
        if which(name) {
            return Ok(name.into());
        }
        match (fallback, message) {
            (Some(fallback), _) => Ok(format!("{LIBEXECDIR}/{fallback}").into()),
            (_, Some(message)) => Err(Error::value(message)),
            _ => Err(Error::value(format!("Tool {name} not installed!"))),
        }
    }
}

fn failed(cmd: &[OsString], status: ExitStatus) -> Error {
    let cmd: Vec<_> = cmd.iter().map(|w| repr_os(w)).collect();
    let how = match (status.signal(), status.code()) {
        (Some(signal), _) => format!("died with signal {signal}"),
        (_, code) => format!("returned non-zero exit status {}", code.unwrap_or_default()),
    };
    Error::other(
        "subprocess.CalledProcessError",
        format!("Command '[{}]' {how}.", cmd.join(", ")),
    )
}

fn start(cmd: &[OsString]) -> Result<Command> {
    let program = cmd.first().ok_or_else(|| Error::value("No program"))?;
    eprintln!("+ {}", shell_join(cmd));
    let mut command = Command::new(program);
    command.args(&cmd[1..]);
    Ok(command)
}

/// Runs a program whose output is that of ours.
pub fn check_call(cmd: &[OsString]) -> Result {
    // The program writes to the same place, but upstream's own output only gets there at the end if that is no terminal.
    let status = start(cmd)?
        .status()
        .map_err(|e| Error::io(&e, Path::new(&cmd[0])))?;
    if status.success() {
        Ok(())
    } else {
        Err(failed(cmd, status))
    }
}

/// What a program prints
pub fn check_output(cmd: &[OsString]) -> Result<Vec<u8>> {
    let output = start(cmd)?
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| Error::io(&e, Path::new(&cmd[0])))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(failed(cmd, output.status))
    }
}
