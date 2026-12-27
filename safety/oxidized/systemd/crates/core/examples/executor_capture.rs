//! Takes the place of systemd-executor to find out what PID 1 sends: stores a copy of the
//! invocation in /run/executor-capture/, then runs the real one, which is next to it with the
//! suffix `.real`. See exec_format.rs for what to do with the copies.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::process::Command;

const DIR: &str = "/run/executor-capture";

fn capture(args: &[String]) -> std::io::Result<()> {
    let Some(i) = args.iter().position(|a| a == "--deserialize") else {
        return Ok(());
    };
    // Opened anew, so that the real one finds the descriptor at its start.
    let text = std::fs::read(format!("/proc/self/fd/{}", args[i + 1]))?;
    if std::fs::create_dir(DIR).is_ok() {
        // User managers have an executor as well.
        std::fs::set_permissions(DIR, std::fs::Permissions::from_mode(0o1777))?;
    }
    std::fs::write(format!("{DIR}/{}", std::process::id()), text)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = capture(&args) {
        eprintln!("Failed to capture the invocation: {e}");
    }
    let e = Command::new("/usr/lib/systemd/systemd-executor.real")
        .arg0("systemd-executor")
        .args(&args)
        .exec();
    eprintln!("Failed to run the executor: {e}");
    std::process::exit(1);
}
