//! `src/shared/swtpm-util.c`: making a software TPM with the help of swtpm_setup(8).

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;

use nix::fcntl::OFlag;
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::fileio::{
    ReadFullFileFlags, WriteStringFileFlags, read_full_fd, write_string_file_at,
};
use sd_basic::fs_util::xopenat;
use sd_basic::log::{LOG_DEBUG, log_get_max_level};
use sd_basic::memfd_util::memfd_new;
use sd_basic::path_util::find_executable;
use sd_basic::path_util::path_join;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, exec_path, pidref_safe_fork, pidref_safe_fork_full,
    pidref_wait_for_terminate_and_check,
};
use sd_basic::string_util::strverscmp_improved;
use sd_basic::sync_util::syncfs_path;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_notice};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{ParseFlags, Value, parse};

/// Exists once the TPM is complete.
pub const SWTPM_MANUFACTURED_MARKER: &str = ".manufactured";

fn debug_logging() -> bool {
    log_get_max_level() >= LOG_DEBUG
}

fn log_command(prefix: &str, args: &[String]) {
    if debug_logging() {
        log_debug!(
            "{prefix}: {}",
            quote_command_line(args, ShellEscapeFlags::EMPTY)
        );
    }
}

fn exec_or_exit(args: &[String]) -> ! {
    let environment: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
    log_error_errno!(
        exec_path(&args[0], args, &environment),
        "Failed to execute '{}'",
        args[0]
    );
    // SAFETY: this ends the process, whatever its state is. exit() would run what the parent registered for its own end.
    unsafe { libc::_exit(1) }
}

/// The newest of the profiles default-v1, default-v2... that a list of swtpm_setup names.
fn best_profile(text: &[u8]) -> Result<Option<String>> {
    let Ok(j) = parse(text, ParseFlags::MUST_BE_OBJECT) else {
        log_notice!(
            "Failed to parse swtpm's --print-profiles output as JSON, assuming the implementation is too old to know the concept of profiles."
        );
        return Ok(None);
    };
    let bad = |message: &str| Err(log_error_synthetic!(Errno::EBADMSG, "{message}"));
    let profiles = match j.get("builtin") {
        None => return Ok(None),
        Some(Value::Array(a)) => a,
        Some(_) => return bad("'builtin' field is not an array."),
    };
    let mut best: Option<&str> = None;
    for profile in profiles {
        let Value::Object(profile) = profile else {
            return bad("Profile object is not a JSON object.");
        };
        let name = match profile.get("Name") {
            None => {
                log_debug!("Object in profiles array does not have a 'Name', skipping.");
                continue;
            }
            Some(Value::String(s)) => s,
            Some(_) => return bad("Profile's 'Name' field is not a string."),
        };
        if name.starts_with("default-v")
            && best.is_none_or(|b| strverscmp_improved(name, b).is_gt())
        {
            best = Some(name);
        }
    }
    Ok(best.map(str::to_owned))
}

fn swtpm_find_best_profile(swtpm_setup: &str) -> Result<Option<String>> {
    let args: Vec<String> = [swtpm_setup, "--tpm2", "--print-profiles"]
        .map(str::to_owned)
        .to_vec();
    let mfd = memfd_new(Some("swtpm-profiles"))
        .map_err(|e| log_error_errno!(e, "Failed to allocate memfd"))?;
    log_command("About to spawn", &args);

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGKILL
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::LOG;
    let stdio = [-libc::EBADF, mfd.as_raw_fd(), libc::STDERR_FILENO];
    let child = match pidref_safe_fork_full("(swtpm-lprof)", Some(stdio), &mut [], flags)
        .map_err(|e| log_error_errno!(e, "Failed to run swtpm_setup"))?
    {
        ForkResult::Child(_) => exec_or_exit(&args),
        ForkResult::Parent(p) => p,
    };
    // The exit status of --print-profiles is broken, what counts is whether there is something to parse.
    pidref_wait_for_terminate_and_check(Some("(swtpm-lprof)"), &child, WaitFlags::LOG_ABNORMAL)?;

    let text = read_full_fd(mfd.as_fd(), Some(0), None, ReadFullFileFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to read memory fd"))?;
    best_profile(&text)
}

fn write_config(dir_fd: BorrowedFd<'_>, name: &str, data: &str) -> Result {
    let flags = WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC;
    write_string_file_at(dir_fd, name, data, flags)
        .map_err(|e| log_error_errno!(e, "Failed to write {name}"))
}

/// Makes a software TPM with endorsement keys and certificates in `state_dir`, encrypted with the key in the file
/// `secret` if there is one.
pub fn manufacture_swtpm(state_dir: &str, secret: Option<&str>) -> Result {
    let state_dir_fd = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(state_dir)
        .map_err(|e| log_error_errno!(e, "Failed to open TPM state directory '{state_dir}'"))?;
    let dir_fd = state_dir_fd.as_fd();
    let find = |name: &str| {
        find_executable(name).map_err(|e| log_error_errno!(e, "Failed to find '{name}' binary"))
    };
    let swtpm_setup = find("swtpm_setup")?;
    let best_profile = swtpm_find_best_profile(&swtpm_setup)?;

    // Without files of our own swtpm_localca uses /var/lib/swtpm-localca/, which may not be writable.
    let config = format!(
        "statedir = {state_dir}\n\
         signingkey = {state_dir}/signing-private-key.pem\n\
         issuercert = {state_dir}/issuer-certificate.pem\n\
         certserial = {state_dir}/certserial\n"
    );
    write_config(dir_fd, "swtpm-localca.conf", &config)?;
    let options =
        "--platform-manufacturer systemd\n--platform-version 2.1\n--platform-model swtpm\n";
    write_config(dir_fd, "swtpm-localca.options", options)?;
    let config = format!(
        "create_certs_tool = {}\ncreate_certs_tool_config = {}\ncreate_certs_tool_options = {}\n",
        find("swtpm_localca")?,
        path_join(&[state_dir, "swtpm-localca.conf"]),
        path_join(&[state_dir, "swtpm-localca.options"]),
    );
    write_config(dir_fd, "swtpm_setup.conf", &config)?;

    let setup_conf = path_join(&[state_dir, "swtpm_setup.conf"]);
    let mut args: Vec<String> = [
        &swtpm_setup,
        "--tpm-state",
        state_dir,
        "--tpm2",
        "--pcr-banks",
        "sha256",
        "--ecc",
        "--createek",
        "--create-ek-cert",
        "--create-platform-cert",
        "--not-overwrite",
        "--config",
        &setup_conf,
    ]
    .map(str::to_owned)
    .to_vec();
    args.extend(secret.map(|s| format!("--keyfile={s}")));
    args.extend(best_profile.map(|p| format!("--profile-name={p}")));
    if !debug_logging() {
        args.extend(["--logfile", "/dev/null"].map(str::to_owned));
    }
    log_command("About to spawn", &args);

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGKILL
        | ForkFlags::LOG
        | ForkFlags::WAIT;
    if let ForkResult::Child(_) = pidref_safe_fork("(swtpm-setup)", flags)
        .map_err(|e| log_error_errno!(e, "Failed to run swtpm_setup"))?
    {
        exec_or_exit(&args);
    }

    // Everything has to be on disk before the marker says so.
    syncfs_path(dir_fd, "")
        .map_err(|e| log_error_errno!(e, "Failed to sync TPM state directory"))?;
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    xopenat(dir_fd, SWTPM_MANUFACTURED_MARKER, flags)
        .map_err(|e| log_error_errno!(e, "Failed to write '{SWTPM_MANUFACTURED_MARKER}' marker"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_newest_default_profile() {
        let profiles = |names: &[&str]| {
            let list: Vec<String> = names
                .iter()
                .map(|n| format!("{{\"Name\":\"{n}\"}}"))
                .collect();
            format!("{{\"local\":[],\"builtin\":[{},{{}}]}}", list.join(","))
        };
        let best = |names: &[&str]| best_profile(profiles(names).as_bytes()).unwrap();
        assert_eq!(
            best(&["null", "default-v9", "default-v10", "default-v2", "custom"]).as_deref(),
            Some("default-v10")
        );
        assert_eq!(best(&["null", "custom"]), None);
        assert_eq!(best_profile(b"no JSON").unwrap(), None);
        assert_eq!(best_profile(b"{}").unwrap(), None);
        assert_eq!(best_profile(b"{\"builtin\":1}"), Err(Errno::EBADMSG));
    }
}
