use super::*;

/// Create a pipe, ensuring neither end reuses fd 0, 1, or 2.
/// When stdin/stdout/stderr are closed, pipe() can return low fds
/// that conflict with standard streams, causing pipeline deadlocks.
#[cfg(unix)]
fn safe_pipe() -> nix::Result<(std::os::unix::io::RawFd, std::os::unix::io::RawFd)> {
    use std::os::unix::io::IntoRawFd;
    let (r, w) = nix::unistd::pipe()?;
    let mut r_fd = r.into_raw_fd();
    let mut w_fd = w.into_raw_fd();
    // Move any fd that landed on 0, 1, or 2 to a higher number
    if r_fd < 3 {
        let new = nix::fcntl::fcntl(r_fd, nix::fcntl::FcntlArg::F_DUPFD(10)).unwrap_or(r_fd);
        if new != r_fd {
            nix::unistd::close(r_fd).ok();
            r_fd = new;
        }
    }
    if w_fd < 3 {
        let new = nix::fcntl::fcntl(w_fd, nix::fcntl::FcntlArg::F_DUPFD(10)).unwrap_or(w_fd);
        if new != w_fd {
            nix::unistd::close(w_fd).ok();
            w_fd = new;
        }
    }
    Ok((r_fd, w_fd))
}

impl Shell {
    pub(super) fn run_pipeline(&mut self, pipeline: &Pipeline) -> i32 {
        let start_time = if pipeline.timed {
            Some(std::time::Instant::now())
        } else {
            None
        };

        // Negated pipelines suppress errexit for inner commands
        let saved_condition = self.in_condition;
        if pipeline.negated {
            self.in_condition = true;
        }
        let status = self.run_pipeline_inner(pipeline);
        self.in_condition = saved_condition;

        if let Some(start) = start_time {
            let elapsed = start.elapsed();
            let secs = elapsed.as_secs_f64();
            if let Some(fmt) = self.vars.get("TIMEFORMAT") {
                let output = fmt
                    .replace("%2R", &format!("{:.2}", secs))
                    .replace("%2U", &format!("{:.2}", 0.0f64))
                    .replace("%2S", &format!("{:.2}", 0.0f64))
                    .replace("%R", &format!("{:.3}", secs))
                    .replace("%U", &format!("{:.3}", 0.0f64))
                    .replace("%S", &format!("{:.3}", 0.0f64));
                eprintln!("{}", output);
            } else if pipeline.time_posix {
                eprintln!("real {:.2}", secs);
                eprintln!("user {:.2}", 0.0f64);
                eprintln!("sys {:.2}", 0.0f64);
            } else {
                eprintln!("real\t{}m{:.3}s", (secs / 60.0) as u64, secs % 60.0);
                eprintln!("user\t{}m{:.3}s", 0, 0.0f64);
                eprintln!("sys\t{}m{:.3}s", 0, 0.0f64);
            }
        }

        status
    }

    fn run_pipeline_inner(&mut self, pipeline: &Pipeline) -> i32 {
        if pipeline.commands.len() == 1 {
            let status = self.run_command(&pipeline.commands[0]);
            return if pipeline.negated {
                if status == 0 { 1 } else { 0 }
            } else {
                status
            };
        }

        #[cfg(unix)]
        {
            use std::os::unix::io::RawFd;

            let mut prev_read_fd: Option<RawFd> = None;
            let mut children: Vec<nix::unistd::Pid> = Vec::new();

            for (i, cmd) in pipeline.commands.iter().enumerate() {
                let is_last = i == pipeline.commands.len() - 1;

                let (read_fd, write_fd): (Option<RawFd>, Option<RawFd>) = if !is_last {
                    match safe_pipe() {
                        Ok((r, w)) => (Some(r), Some(w)),
                        Err(_) => {
                            eprintln!("bash: pipe creation failed");
                            return self.last_status;
                        }
                    }
                } else {
                    (None, None)
                };

                // lastpipe: run last command in current shell
                if is_last && self.shopt_lastpipe {
                    let stdin_was_pipe = prev_read_fd == Some(0);
                    let saved_stdin = if let Some(fd) = prev_read_fd {
                        // Save current stdin (may fail if closed)
                        let saved = if stdin_was_pipe {
                            None // fd 0 IS the pipe — original stdin was closed
                        } else {
                            nix::unistd::dup(0).ok()
                        };
                        if fd != 0 {
                            nix::unistd::dup2(fd, 0).ok();
                            nix::unistd::close(fd).ok();
                        }
                        saved
                    } else {
                        None
                    };

                    let status = self.run_command(cmd);

                    match saved_stdin {
                        Some(fd) => {
                            nix::unistd::dup2(fd, 0).ok();
                            nix::unistd::close(fd).ok();
                        }
                        None if prev_read_fd.is_some() => {
                            // stdin was closed before, close it again
                            nix::unistd::close(0).ok();
                        }
                        _ => {}
                    }

                    // Wait for all pipeline children
                    let mut statuses = Vec::new();
                    for child in &children {
                        match nix::sys::wait::waitpid(*child, None) {
                            Ok(nix::sys::wait::WaitStatus::Exited(_, code)) => statuses.push(code),
                            _ => statuses.push(0),
                        }
                    }
                    statuses.push(status);
                    self.arrays.insert(
                        "PIPESTATUS".to_string(),
                        statuses.iter().map(|s| Some(s.to_string())).collect(),
                    );

                    let final_status = if self.opt_pipefail {
                        statuses
                            .iter()
                            .rev()
                            .find(|&&s| s != 0)
                            .copied()
                            .unwrap_or(0)
                    } else {
                        status
                    };

                    return if pipeline.negated {
                        if final_status == 0 { 1 } else { 0 }
                    } else {
                        final_status
                    };
                }

                // Flush before fork to prevent buffer duplication
                std::io::Write::flush(&mut std::io::stdout()).ok();
                std::io::Write::flush(&mut std::io::stderr()).ok();
                match unsafe { nix::unistd::fork() } {
                    Ok(nix::unistd::ForkResult::Child) => {
                        // Clear EXIT trap in subshell (pipeline children are subshells)
                        self.leave_traps_behind();
                        self.in_pipeline_child = true;
                        // Reset SIGPIPE to default in pipeline children so that
                        // writes to closed pipes kill the child silently (matching
                        // bash behavior).  The Rust runtime sets SIGPIPE to SIG_IGN
                        // which causes write() to return EPIPE instead.
                        unsafe {
                            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                        }
                        if let Some(fd) = prev_read_fd
                            && fd != 0
                        {
                            nix::unistd::dup2(fd, 0).ok();
                            nix::unistd::close(fd).ok();
                        }
                        // If fd == 0, it's already stdin (pipe read end assigned to fd 0)
                        if let Some(fd) = write_fd {
                            nix::unistd::dup2(fd, 1).ok();
                            // |& redirects stderr to the pipe too
                            if i < pipeline.pipe_stderr.len() && pipeline.pipe_stderr[i] {
                                nix::unistd::dup2(fd, 2).ok();
                            }
                            if fd != 1 && fd != 2 {
                                nix::unistd::close(fd).ok();
                            }
                        }
                        if let Some(fd) = read_fd
                            && fd != 0
                            && fd != 1
                        {
                            nix::unistd::close(fd).ok();
                        }

                        let status = self.run_command(cmd);
                        // Run EXIT trap before exiting pipeline child
                        if let Some(handler) = self
                            .traps
                            .get("EXIT")
                            .or_else(|| self.traps.get("0"))
                            .cloned()
                            && !handler.is_empty()
                        {
                            self.run_string(&handler);
                        }
                        std::io::stdout().flush().ok();
                        std::io::stderr().flush().ok();
                        std::process::exit(status);
                    }
                    Ok(nix::unistd::ForkResult::Parent { child }) => {
                        children.push(child);
                        if let Some(fd) = prev_read_fd {
                            nix::unistd::close(fd).ok();
                        }
                        if let Some(fd) = write_fd {
                            nix::unistd::close(fd).ok();
                        }
                        prev_read_fd = read_fd;
                    }
                    Err(e) => {
                        eprintln!("bash: fork: {}", e);
                        return 1;
                    }
                }
            }

            let mut statuses = Vec::new();
            for child in &children {
                match nix::sys::wait::waitpid(*child, None) {
                    Ok(nix::sys::wait::WaitStatus::Exited(_, code)) => statuses.push(code),
                    Ok(nix::sys::wait::WaitStatus::Signaled(_, sig, _)) => {
                        statuses.push(128 + sig as i32);
                    }
                    _ => statuses.push(1),
                }
            }

            // Store PIPESTATUS array
            self.arrays.insert(
                "PIPESTATUS".to_string(),
                statuses.iter().map(|s| Some(s.to_string())).collect(),
            );

            let status = if self.opt_pipefail {
                statuses
                    .iter()
                    .rev()
                    .find(|&&s| s != 0)
                    .copied()
                    .unwrap_or(0)
            } else {
                statuses.last().copied().unwrap_or(0)
            };

            if pipeline.negated {
                if status == 0 { 1 } else { 0 }
            } else {
                status
            }
        }

        #[cfg(not(unix))]
        {
            eprintln!("bash: pipes not supported on this platform");
            1
        }
    }

    /// Set up a function-like scope for funsub/valuesub execution.
    /// Pushes a local scope and a FUNCNAME entry so that `return` and
    /// `local` work inside the nofork substitution.  Returns state
    /// needed by `teardown_funsub_scope`.
    fn setup_funsub_scope(&mut self) {
        // Push an empty local scope so `local` declarations are scoped
        // to this funsub and `return` (which checks local_scopes) works.
        self.local_scopes.push(std::collections::HashMap::new());
        // Push saved_opts_stack entry (for `local -`)
        self.saved_opts_stack.push(None);
    }

    /// Tear down the function-like scope after funsub/valuesub execution.
    fn teardown_funsub_scope(&mut self) {
        // Clear the returning flag so it doesn't propagate out.
        self.returning = false;
        self.return_explicit_arg = false;

        // Restore shell options if `local -` was used.
        if let Some(Some(saved_opts)) = self.saved_opts_stack.pop() {
            saved_opts.restore(self);
        }

        // Restore local variables from the scope we pushed.
        if let Some(scope) = self.local_scopes.pop() {
            for (var_name, saved) in scope {
                match saved.scalar {
                    Some(val) => {
                        self.vars.insert(var_name.clone(), val);
                    }
                    None => {
                        self.vars.remove(&var_name);
                    }
                }
                match saved.array {
                    Some(arr) => {
                        self.arrays.insert(var_name.clone(), arr);
                    }
                    None => {
                        self.arrays.remove(&var_name);
                    }
                }
                match saved.assoc {
                    Some(assoc) => {
                        self.assoc_arrays.insert(var_name.clone(), assoc);
                    }
                    None => {
                        self.assoc_arrays.remove(&var_name);
                    }
                }
                if saved.was_integer {
                    self.integer_vars.insert(var_name.clone());
                } else {
                    self.integer_vars.remove(&var_name);
                }
                if saved.was_readonly {
                    self.readonly_vars.insert(var_name.clone());
                } else {
                    self.readonly_vars.remove(&var_name);
                }
                // Restore declared_unset status
                if saved.was_declared_unset {
                    self.declared_unset.insert(var_name.clone());
                } else {
                    self.declared_unset.remove(&var_name);
                }
                // Restore nameref state
                match saved.nameref {
                    Some(target) => {
                        self.namerefs.insert(var_name.clone(), target);
                    }
                    None => {
                        self.namerefs.remove(&var_name);
                    }
                }
                // Restore export state
                match &saved.was_exported {
                    Some(export_val) => {
                        let env_val = self
                            .vars
                            .get(&var_name)
                            .cloned()
                            .unwrap_or_else(|| export_val.clone());
                        self.exports.insert(var_name.clone(), env_val.clone());
                        if !var_name.is_empty() {
                            unsafe { std::env::set_var(&var_name, &env_val) };
                        }
                    }
                    None => {
                        if self.exports.contains_key(&var_name) {
                            self.exports.remove(&var_name);
                            if !var_name.is_empty() {
                                unsafe { std::env::remove_var(&var_name) };
                            }
                        }
                    }
                }
            }
        }
    }

    /// Nofork command substitution `${ cmd; }` — runs in the current shell
    /// context with stdout redirected to a pipe.  The captured stdout
    /// (trailing newlines stripped) is returned.
    pub fn capture_output_nofork(&mut self, cmd_str: &str) -> String {
        #[cfg(unix)]
        {
            // Flush stdout so buffered data doesn't end up in the capture pipe.
            std::io::Write::flush(&mut std::io::stdout()).ok();

            let (pipe_r, pipe_w) = match safe_pipe() {
                Ok(p) => p,
                Err(_) => return String::new(),
            };

            // Save current stdout and redirect to the pipe write end.
            let saved_stdout =
                nix::fcntl::fcntl(1, nix::fcntl::FcntlArg::F_DUPFD_CLOEXEC(10)).unwrap_or(-1);
            nix::unistd::dup2(pipe_w, 1).ok();
            nix::unistd::close(pipe_w).ok();

            // Make the read end non-blocking so we can drain it after the
            // command finishes (both ends are in the same process).
            nix::fcntl::fcntl(
                pipe_r,
                nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
            )
            .ok();

            // Set up function-like scope so `return` and `local` work.
            self.setup_funsub_scope();

            // Set comsub_line_offset so LINENO inside the funsub reflects
            // the script line where the substitution appeared, not line 1.
            // We store the actual 1-based LINENO and use set_line_number()
            // (absolute set) instead of set_line_offset() (relative add),
            // so that a leading '\n' consumed during parser construction
            // doesn't cause an off-by-one.
            let lineno: usize = self
                .vars
                .get("LINENO")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1);
            self.comsub_line_offset = lineno;
            let saved_in_funsub = self.in_funsub;
            self.in_funsub = true;

            // In non-posix mode, bash disables `set -e` inside funsubs
            // (just like regular command substitutions).  In posix mode,
            // `set -e` propagates into funsubs.
            let saved_errexit = self.opt_errexit;
            if !self.opt_posix {
                self.opt_errexit = false;
            }

            let status = self.run_string(cmd_str);
            self.last_status = status;
            self.in_funsub = saved_in_funsub;

            // Restore errexit (unless the funsub explicitly changed it).
            if !self.opt_posix {
                self.opt_errexit = saved_errexit;
            }

            // Tear down the scope (clears returning, restores locals).
            self.teardown_funsub_scope();

            // Flush any buffered stdout so all data lands in the pipe.
            std::io::Write::flush(&mut std::io::stdout()).ok();

            // Restore stdout.
            if saved_stdout >= 0 {
                nix::unistd::dup2(saved_stdout, 1).ok();
                nix::unistd::close(saved_stdout).ok();
            }

            // Drain the pipe read end.
            let mut output = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match nix::unistd::read(pipe_r, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => output.extend_from_slice(&buf[..n]),
                    Err(nix::Error::EAGAIN) => break, // non-blocking: no more data
                    Err(_) => break,
                }
            }
            nix::unistd::close(pipe_r).ok();

            let mut s = crate::builtins::raw_bytes_to_string(&output);
            // Strip trailing newlines (same as regular comsub).
            while s.ends_with('\n') {
                s.pop();
            }
            // Control characters have to be the same as those of $'\NNN', in IFS for example.
            s.chars()
                .map(|c| match c {
                    '\t' | '\n' => c,
                    '\x01'..='\x1f' | '\x7f' => crate::builtins::raw_byte_char(c as u8),
                    _ => c,
                })
                .collect()
        }
        #[cfg(not(unix))]
        {
            // Fallback: run as regular comsub (forked).
            self.capture_output(cmd_str)
        }
    }

    /// Value substitution `${| cmd; }` — runs in the current shell context.
    /// The value of REPLY after the command finishes is returned (trailing
    /// newlines are NOT stripped — that is the whole point of valuesub).
    pub fn capture_valuesub(&mut self, cmd_str: &str) -> String {
        // Save the current REPLY value.
        let saved_reply = self.vars.get("REPLY").cloned();

        // Clear REPLY so commands start fresh.
        self.vars.remove("REPLY");

        // Set up function-like scope so `return` and `local` work.
        self.setup_funsub_scope();

        // Set comsub_line_offset so LINENO inside the valuesub reflects
        // the script line where the substitution appeared, not line 1.
        // Store actual 1-based LINENO; run_string uses set_line_number().
        let lineno: usize = self
            .vars
            .get("LINENO")
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        self.comsub_line_offset = lineno;
        let saved_in_funsub = self.in_funsub;
        self.in_funsub = true;

        // In non-posix mode, bash disables `set -e` inside valuesubs
        // (just like funsubs and regular command substitutions).
        // In posix mode, `set -e` propagates into valuesubs.
        let saved_errexit = self.opt_errexit;
        if !self.opt_posix {
            self.opt_errexit = false;
        }

        let status = self.run_string(cmd_str);
        self.last_status = status;
        self.in_funsub = saved_in_funsub;

        // Restore errexit (unless the valuesub explicitly changed it).
        if !self.opt_posix {
            self.opt_errexit = saved_errexit;
        }

        // Tear down the scope (clears returning, restores locals).
        self.teardown_funsub_scope();

        // Read REPLY.
        let result = self.vars.get("REPLY").cloned().unwrap_or_default();

        // Restore previous REPLY.
        match saved_reply {
            Some(v) => {
                self.vars.insert("REPLY".to_string(), v);
            }
            None => {
                self.vars.remove("REPLY");
            }
        }

        result
    }

    /// Runs `$(< file)`, and returns its status.
    fn print_file(&mut self, redirection: Redirection, line: usize) -> i32 {
        self.vars.insert("LINENO".to_string(), line.to_string());
        if let Err(message) = self.setup_redirections(&[redirection]) {
            if !message.is_empty() {
                eprintln!("{}: {message}", self.error_prefix());
            }
            return 1;
        }
        // Like bash, no word about a file that can be opened but not read, such as a directory.
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::stdout().lock());
        0
    }

    pub fn capture_output(&mut self, cmd_str: &str) -> String {
        #[cfg(unix)]
        {
            // Flush stdout before forking to prevent buffered data from being
            // inherited by the child and written to the capture pipe.
            std::io::Write::flush(&mut std::io::stdout()).ok();

            let (pipe_r_raw, pipe_w_raw) = match safe_pipe() {
                Ok(p) => p,
                Err(_) => return String::new(),
            };

            match unsafe { nix::unistd::fork() } {
                Ok(nix::unistd::ForkResult::Child) => {
                    nix::unistd::close(pipe_r_raw).ok();
                    nix::unistd::dup2(pipe_w_raw, 1).ok();
                    nix::unistd::close(pipe_w_raw).ok();
                    // Reset SIGPIPE to default so writes to closed pipes
                    // kill the child silently (matching bash behavior).
                    unsafe {
                        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                    }
                    // Command substitution does not inherit errexit or ERR trap
                    // (unless inherit_errexit/errtrace shopt is set or POSIX mode is on)
                    if !self.shopt_inherit_errexit && !self.opt_posix {
                        self.opt_errexit = false;
                    }
                    if !self.shopt_options.get("errtrace").copied().unwrap_or(false) {
                        self.traps.remove("ERR");
                    }
                    // Clear EXIT trap in command substitution subshell
                    self.leave_traps_behind();
                    // Set comsub_line_offset so LINENO inside comsub reflects the script line.
                    // Store actual 1-based LINENO; run_string uses set_line_number() which
                    // sets lexer.line absolutely, so a leading '\n' consumed during parser
                    // construction doesn't cause an off-by-one.
                    let lineno: usize = self
                        .vars
                        .get("LINENO")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(1);
                    self.comsub_line_offset = lineno;
                    self.in_comsub = true;
                    let status = match file_to_print(cmd_str) {
                        Some(redirection) => self.print_file(redirection, lineno),
                        None => self.run_string(cmd_str),
                    };
                    std::io::Write::flush(&mut std::io::stdout()).ok();
                    std::process::exit(status);
                }
                Ok(nix::unistd::ForkResult::Parent { child }) => {
                    nix::unistd::close(pipe_w_raw).ok();
                    let mut output = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        match nix::unistd::read(pipe_r_raw, &mut buf) {
                            Ok(0) => break,
                            Ok(n) => output.extend_from_slice(&buf[..n]),
                            Err(_) => break,
                        }
                    }
                    nix::unistd::close(pipe_r_raw).ok();
                    let code = match nix::sys::wait::waitpid(child, None) {
                        Ok(nix::sys::wait::WaitStatus::Exited(_, code)) => Some(code),
                        Ok(nix::sys::wait::WaitStatus::Signaled(_, signal, _)) => {
                            Some(128 + signal as i32)
                        }
                        _ => None,
                    };
                    if let Some(code) = code {
                        self.last_status = code;
                        self.substitution_status = Some(code);
                    }
                    if output.contains(&0) {
                        eprintln!(
                            "{}: warning: command substitution: ignored null byte in input",
                            self.error_prefix()
                        );
                        output.retain(|byte| *byte != 0);
                    }
                    let mut s = crate::builtins::raw_bytes_to_string(&output);
                    while s.ends_with('\n') {
                        s.pop();
                    }
                    s
                }
                Err(_) => String::new(),
            }
        }
        #[cfg(not(unix))]
        {
            use std::process::Command;
            match Command::new("/proc/self/exe")
                .arg("-c")
                .arg(cmd_str)
                .output()
            {
                Ok(output) => {
                    let mut s = String::from_utf8_lossy(&output.stdout).to_string();
                    while s.ends_with('\n') {
                        s.pop();
                    }
                    s
                }
                Err(_) => String::new(),
            }
        }
    }
}

/// The redirection of `< file`, if that is all there is. In `$(...)` it stands for what is in the file.
fn file_to_print(command: &str) -> Option<Redirection> {
    if !command.trim_start().starts_with('<') {
        return None;
    }
    let mut program = Parser::new(command).parse_program().ok()?;
    let command = program.pop().filter(|_| program.is_empty())?;
    let mut pipeline = command.list.first;
    if command.background || pipeline.negated || pipeline.timed || !command.list.rest.is_empty() {
        return None;
    }
    let Some(Command::Simple(mut simple)) = pipeline.commands.pop() else {
        return None;
    };
    if !pipeline.commands.is_empty() || !simple.words.is_empty() || !simple.assignments.is_empty() {
        return None;
    }
    let redirection = simple.redirections.pop()?;
    let reads_input = matches!(redirection.kind, RedirectKind::Input) && redirection.fd.is_none();
    (reads_input && simple.redirections.is_empty()).then_some(redirection)
}
