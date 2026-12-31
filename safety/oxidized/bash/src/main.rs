mod ast;
mod builtins;
mod expand;
mod interpreter;
mod lexer;
mod parser;
mod posix;

use interpreter::Shell;
use std::io::{self, BufRead, Write};

/// Record whether SIGPIPE was SIG_IGN *before* the Rust runtime touches it.
/// We use a `.init_array` constructor which the dynamic linker calls before
/// the Rust runtime's own init code that unconditionally sets SIGPIPE to
/// SIG_IGN (on editions < 2024 and current rustc ≤ 1.91).
#[cfg(unix)]
static SIGPIPE_WAS_IGNORED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
unsafe extern "C" fn check_sigpipe_early() {
    unsafe {
        let prev = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        // Restore immediately — we only wanted to query
        libc::signal(libc::SIGPIPE, prev);
        if prev == libc::SIG_IGN {
            SIGPIPE_WAS_IGNORED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Place the constructor in `.init_array` so it runs before Rust runtime init.
/// Priority 101 is the earliest user-accessible slot (below 100 is reserved).
#[cfg(unix)]
#[used]
#[unsafe(link_section = ".init_array.00101")]
static INIT_CHECK_SIGPIPE: unsafe extern "C" fn() = check_sigpipe_early;

fn main() {
    // Ignore SIGPIPE so builtins can handle write errors gracefully.
    // External commands reset SIGPIPE to SIG_DFL before exec.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    builtins::set_collation("");

    #[cfg(unix)]
    let sigpipe_was_ignored = SIGPIPE_WAS_IGNORED.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(unix))]
    let sigpipe_was_ignored = false;

    let code = run(sigpipe_was_ignored);
    // Flush stdout before exiting - std::process::exit() doesn't flush
    std::io::stdout().flush().ok();
    std::io::stderr().flush().ok();
    std::process::exit(code);
}

fn run(sigpipe_was_ignored: bool) -> i32 {
    let mut args: Vec<String> = std::env::args().collect();
    if args.len() > 1 {
        args.splice(1.., builtins::separate_option_names(&args[1..].to_vec()));
    }
    let mut shell = Shell::new();

    // Only record SIGPIPE in the trap table when the *parent* process had
    // it set to SIG_IGN (i.e. it was inherited).  Real bash behaves the
    // same way: it shows `trap -- '' SIGPIPE` only when SIGPIPE was
    // already ignored at startup, not when the shell ignores it internally.
    #[cfg(unix)]
    {
        if sigpipe_was_ignored {
            shell.traps.insert("PIPE".to_string(), String::new());
            shell.original_ignored_signals.insert("PIPE".to_string());
        }
        // Check which signals were already ignored (SIG_IGN) at startup.
        // These cannot be trapped by the shell (POSIX requirement).
        let signals_to_check: &[(i32, &str)] = &[
            (libc::SIGHUP, "HUP"),
            (libc::SIGINT, "INT"),
            (libc::SIGQUIT, "QUIT"),
            (libc::SIGUSR1, "USR1"),
            (libc::SIGUSR2, "USR2"),
            (libc::SIGTERM, "TERM"),
            (libc::SIGCHLD, "CHLD"),
        ];
        for &(signum, name) in signals_to_check {
            unsafe {
                let prev = libc::signal(signum, libc::SIG_DFL);
                if prev == libc::SIG_IGN {
                    // Signal was ignored — restore and record
                    libc::signal(signum, libc::SIG_IGN);
                    shell.original_ignored_signals.insert(name.to_string());
                    // Also set the trap to empty (representing the inherited ignore)
                    shell.traps.insert(name.to_string(), String::new());
                } else {
                    // Restore original handler
                    libc::signal(signum, prev);
                }
            }
        }
    }

    // Detect if invoked as "sh" (posix mode, like bash's act_like_sh)
    if let Some(argv0) = args.first() {
        let base = argv0.rsplit('/').next().unwrap_or(argv0);
        if base == "sh" || base == "sh.exe" {
            shell.opt_posix = true;
            shell.shopt_expand_aliases = true;
            shell
                .shopt_options
                .insert("expand_aliases".to_string(), true);
        }
    }

    let mut command_string: Option<String> = None;
    let mut script_file: Option<String> = None;
    let mut force_interactive = false;
    let mut read_stdin = false;
    let mut positional_start = None;
    let mut i = 1;

    while i < args.len() {
        match args[i].as_str() {
            "--version" => {
                println!("bash (oxidized-bash) {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "-c" => {
                i += 1;
                if i < args.len() {
                    command_string = Some(args[i].clone());
                    // Remaining args become positional parameters
                    if i + 1 < args.len() {
                        positional_start = Some(i + 1);
                    }
                    break;
                } else {
                    eprintln!("bash: -c: option requires an argument");
                    return 2;
                }
            }
            "-i" => force_interactive = true,
            "-s" => read_stdin = true,
            "-l" | "--login" => {}         // Accepted but ignored
            "--norc" | "--noprofile" => {} // Accepted but ignored
            "--" => {
                i += 1;
                if i < args.len() && script_file.is_none() && command_string.is_none() {
                    script_file = Some(args[i].clone());
                    if i + 1 < args.len() {
                        positional_start = Some(i + 1);
                    }
                }
                break;
            }
            arg if arg.starts_with('-') || arg.starts_with('+') => {
                // Parse set-style options
                let enable = arg.starts_with('-');
                let flags = &arg[1..];
                if flags == "o" {
                    i += 1;
                    if i < args.len() {
                        let status = builtins::set_options(&mut shell, &args[i - 1..=i]);
                        if status != 0 {
                            return status;
                        }
                    }
                } else {
                    let has_c = flags.contains('c');
                    force_interactive |= flags.contains('i');
                    read_stdin |= flags.contains('s');
                    let others: String = flags.chars().filter(|f| !"cilsrD".contains(*f)).collect();
                    if !others.is_empty() {
                        let sign = if enable { '-' } else { '+' };
                        let status =
                            builtins::set_options(&mut shell, &[format!("{sign}{others}")]);
                        if status != 0 {
                            return status;
                        }
                    }
                    if has_c {
                        i += 1;
                        if i < args.len() {
                            command_string = Some(args[i].clone());
                            if i + 1 < args.len() {
                                positional_start = Some(i + 1);
                            }
                            break;
                        }
                    }
                }
            }
            _ => {
                // First non-option argument is the script file
                script_file = Some(args[i].clone());
                if i + 1 < args.len() {
                    positional_start = Some(i + 1);
                }
                break;
            }
        }
        i += 1;
    }

    // Set positional parameters
    if read_stdin && command_string.is_none() {
        shell.positional = vec![args[0].clone()];
        shell.positional.extend(script_file.take());
        if let Some(start) = positional_start {
            shell.positional.extend_from_slice(&args[start..]);
        }
    } else if let Some(start) = positional_start {
        if command_string.is_some() {
            // For -c: bash -c 'cmd' arg0 arg1 ... → $0=arg0, $1=arg1, ...
            shell.positional = vec![
                args.get(start)
                    .cloned()
                    .unwrap_or_else(|| "bash".to_string()),
            ];
            if start + 1 < args.len() {
                shell.positional.extend(args[start + 1..].to_vec());
            }
        } else {
            // For scripts: bash script.sh arg1 ... → $0=script.sh, $1=arg1, ...
            shell.positional = vec![
                args.get(start - 1)
                    .cloned()
                    .unwrap_or_else(|| "bash".to_string()),
            ];
            shell.positional.extend(args[start..].to_vec());
        }
    } else if command_string.is_some() {
        // For -c without explicit arg0: use argv[0] (the program name)
        // This matters for `exec -a specialname bash -c 'echo $0'`
        shell.positional = vec![args.first().cloned().unwrap_or_else(|| "bash".to_string())];
    } else if let Some(ref file) = script_file {
        shell.positional = vec![file.clone()];
    }

    // Close inherited fds on startup to prevent leaked fds from the parent
    // environment (e.g. nix sandbox) from shifting {var} fd-allocation.
    //
    // Strategy: close CLOEXEC fds everywhere (3-255), and close non-CLOEXEC
    // fds only in the range 10-255 (the {var} allocation range).  Fds 3-9
    // are left alone because they may be explicitly passed by the caller
    // (e.g. `bash 3<&0`).  This matches bash's behavior of preserving
    // user-range fds while cleaning up internal ones.
    #[cfg(unix)]
    {
        for fd in 3..256 {
            if let Ok(flags) = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFD) {
                if flags & libc::FD_CLOEXEC != 0 {
                    // Always close CLOEXEC fds (internal fds from parent)
                    nix::unistd::close(fd).ok();
                } else if fd >= 10 {
                    // Close non-CLOEXEC fds >= 10 to keep the {var}
                    // allocation range clean.  Fds 3-9 are preserved
                    // for explicit user redirections.
                    nix::unistd::close(fd).ok();
                }
            }
        }
    }

    // Set script_name for error messages
    if let Some(ref file) = script_file {
        shell.script_name = file.clone();
    } else if command_string.is_some() {
        shell.script_name = shell
            .positional
            .first()
            .cloned()
            .unwrap_or_else(|| "bash".to_string());
    }
    // Store in a special internal variable for error reporting
    shell
        .vars
        .insert("_BASH_SOURCE_FILE".to_string(), shell.script_name.clone());
    crate::expand::set_script_name(&shell.script_name);

    // Initialize $_ to the shell's own absolute path (matching bash behavior).
    // Bash always overrides the inherited $_ from the environment at startup.
    {
        let shell_path = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .or_else(|_| {
                std::fs::read_link("/proc/self/exe").map(|p| p.to_string_lossy().to_string())
            })
            .unwrap_or_else(|_| args.first().cloned().unwrap_or_else(|| "bash".to_string()));
        shell.vars.insert("_".to_string(), shell_path.clone());
        shell.exports.insert("_".to_string(), shell_path);
    }

    // What is in the environment may be wrong.
    let directory = builtins::working_directory(&shell);
    shell.vars.insert("PWD".to_string(), directory.clone());
    shell.exports.insert("PWD".to_string(), directory);

    // Set BASH_SOURCE array
    if !shell.script_name.is_empty() {
        shell.arrays.insert(
            "BASH_SOURCE".to_string(),
            vec![Some(shell.script_name.clone())],
        );
    }

    // Set BASH_LINENO[0]=0 when running a script file (not -c mode)
    if script_file.is_some() && command_string.is_none() {
        shell
            .arrays
            .insert("BASH_LINENO".to_string(), vec![Some("0".to_string())]);
    }

    // Execute based on mode
    if let Some(cmd) = command_string {
        shell.dash_c_mode = true;
        crate::expand::set_command_string(true);
        shell.vars.insert("_BASH_C_STRING".to_string(), cmd.clone());
        let status = shell.run_string(&cmd);
        shell.run_exit_trap();
        return status;
    }

    if let Some(file) = script_file
        && !read_stdin
    {
        #[cfg(unix)]
        if let Ok(script) = std::fs::File::open(&file)
            && script.metadata().is_ok_and(|m| !m.is_file() && !m.is_dir())
        {
            use std::os::unix::io::AsRawFd;
            // Out of the way of the numbers that a script uses.
            let fd = nix::fcntl::fcntl(
                script.as_raw_fd(),
                nix::fcntl::FcntlArg::F_DUPFD_CLOEXEC(100),
            )
            .unwrap_or(script.as_raw_fd());
            let status = shell.run_lines(fd);
            shell.run_exit_trap();
            return status;
        }
        const MAX_SCRIPT_SIZE: u64 = 1 << 30; // 1 GiB
        match (|| -> Result<String, std::io::Error> {
            use std::io::Read;
            let f = std::fs::File::open(&file)?;
            let meta = f.metadata()?;
            let len = meta.len();
            if len > MAX_SCRIPT_SIZE {
                return Err(std::io::Error::other(format!(
                    "file too large ({} bytes)",
                    len
                )));
            }
            let mut buf = Vec::with_capacity(len as usize);
            f.take(MAX_SCRIPT_SIZE).read_to_end(&mut buf)?;
            String::from_utf8(buf)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })() {
            Ok(content) => {
                // Open script file on fd 0 (matching bash behavior).
                // This makes `read -t 0` work correctly on regular files.
                // Save original fd 0 if it differs from the script (explicit redirect).
                // Open script file on fd 0 (matching bash behavior) so that
                // `read -t 0` and `read` from stdin work correctly.
                // Only do this if fd 0 is NOT explicitly redirected (pipe, regular file).
                // If fd 0 is a tty or /dev/null, replace it with the script file.
                // Open script file on fd 0 (matching bash behavior).
                // Replace fd 0 unless it's explicitly redirected (pipe or regular file).
                // This ensures `read -t 0` on inherited stdin works correctly.
                #[cfg(unix)]
                {
                    use std::os::unix::io::IntoRawFd;
                    // Only replace fd 0 when it's a terminal (interactive use).
                    // Don't replace for: pipes, regular files, /dev/null, closed fds.
                    let fd0_is_tty = nix::unistd::isatty(0).unwrap_or(false);
                    if fd0_is_tty && let Ok(f) = std::fs::File::open(&file) {
                        let raw = f.into_raw_fd();
                        if raw != 0 {
                            nix::unistd::dup2(raw, 0).ok();
                            nix::unistd::close(raw).ok();
                        }
                        nix::unistd::lseek(0, content.len() as i64, nix::unistd::Whence::SeekSet)
                            .ok();
                    }
                }
                let status = shell.run_string(&content);
                shell.run_exit_trap();
                return status;
            }
            Err(e) => {
                let argv0 = std::env::args()
                    .next()
                    .unwrap_or_else(|| "bash".to_string());
                let msg = match e.kind() {
                    std::io::ErrorKind::NotFound => "No such file or directory",
                    std::io::ErrorKind::PermissionDenied => "Permission denied",
                    _ => "No such file or directory",
                };
                eprintln!("{}: {}: {}", argv0, file, msg);
                return 127;
            }
        }
    }

    // Interactive mode or reading from stdin
    let is_tty = atty_is_tty();
    let interactive = force_interactive || (is_tty && command_string.is_none());

    if interactive {
        run_interactive(&mut shell);
        shell.last_status
    } else if std::fs::metadata("/proc/self/fd/0").is_ok_and(|m| !m.is_file()) {
        let status = shell.run_lines(0);
        shell.run_exit_trap();
        status
    } else {
        // Read all of stdin and execute (bounded to 1 GiB)
        let mut buf = Vec::new();
        io::stdin().take(1 << 30).read_to_end(&mut buf).ok();
        let input = String::from_utf8(buf)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        // Save a dup of fd 0 for exec 0< detection (so the shell can detect
        // when exec redirects stdin to a different file)
        #[cfg(unix)]
        {
            if let Ok(dup_fd) = nix::fcntl::fcntl(0, nix::fcntl::FcntlArg::F_DUPFD_CLOEXEC(100)) {
                shell.script_fd = Some(dup_fd);
            }
        }
        let status = shell.run_string(&input);
        #[cfg(unix)]
        if let Some(fd) = shell.script_fd.take() {
            nix::unistd::close(fd).ok();
        }
        shell.run_exit_trap();
        status
    }
}

fn run_interactive(shell: &mut Shell) {
    let stdin = io::stdin();
    let mut reader = stdin.lock();

    loop {
        // Print prompt
        let ps1 = shell
            .vars
            .get("PS1")
            .cloned()
            .unwrap_or_else(|| "$ ".to_string());
        eprint!("{}", ps1);
        io::stderr().flush().ok();

        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break, // EOF
            Err(_) => break,
            _ => {}
        }

        if line.trim().is_empty() {
            continue;
        }

        // Handle multi-line input (check for unclosed quotes, etc.)
        // For now, just execute line by line
        shell.run_string(&line);
    }
}

fn atty_is_tty() -> bool {
    #[cfg(unix)]
    {
        nix::unistd::isatty(0).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

use std::io::Read;
