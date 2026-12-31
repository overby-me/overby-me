use std::cell::RefCell;
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::rc::Rc;

use super::*;

/// The numbers that were replaced, each with a copy of what it was.
pub(super) type SavedFds = Vec<(i32, FdCopy)>;

/// The number that the copy has now, and before it those that the script has taken for itself since. Without any if there was
/// nothing to copy.
#[derive(Clone, Default)]
pub(super) struct FdCopy(Rc<RefCell<Vec<RawFd>>>);

impl FdCopy {
    pub(super) fn close(self) {
        for number in self.0.take() {
            nix::unistd::close(number).ok();
        }
    }
}

fn copy_fd(fd: i32) -> nix::Result<RawFd> {
    nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_DUPFD_CLOEXEC(10))
}

impl Shell {
    fn dup_error_message(raw_target: &str, e: &nix::Error) -> String {
        let msg = match *e {
            nix::Error::EBADF => "Bad file descriptor",
            nix::Error::EINVAL => "invalid value",
            _ => "Bad file descriptor",
        };
        format!("{}: {}", raw_target, msg)
    }

    #[cfg(unix)]
    /// The target is expanded like any other word, but has to become exactly one.
    fn redirection_target(&mut self, target: &Word) -> Option<String> {
        let ifs = self.vars.get("IFS").cloned();
        let noglob = self.opt_noglob;
        self.opt_noglob |= self.opt_posix;
        let mut names = self.expand_word_fields(target, ifs.as_deref().unwrap_or(" \t\n"));
        self.opt_noglob = noglob;
        names.pop().filter(|_| names.is_empty())
    }

    /// What was there before, for `restore_redirections`. None after a message, and then everything is as it was.
    pub(super) fn setup_redirections(&mut self, redirections: &[Redirection]) -> Option<SavedFds> {
        let mut saved = Vec::new();
        match self.apply_redirections(redirections, &mut saved) {
            Ok(()) => Some(saved),
            Err(message) => {
                // It goes to where standard error leads by now.
                if !message.is_empty() {
                    eprintln!("{}: {message}", self.error_prefix());
                }
                self.restore_redirections(saved);
                None
            }
        }
    }

    /// Opens a file for one of the kinds with a name.
    fn open_target(&mut self, target: &str, kind: &RedirectKind) -> Result<RawFd, String> {
        let describe = |e: &std::io::Error| crate::builtins::io_error_message(e);
        if let Some(socket) = network::connect(target) {
            return socket.map_err(|problem| match problem {
                network::Problem::Name(name, reason) => {
                    eprintln!("{}: {name}: {reason}", self.error_prefix());
                    format!("{target}: Invalid argument")
                }
                network::Problem::Connection(e) => {
                    let script = self.positional.first().map_or("bash", String::as_str);
                    eprintln!("{script}: connect: {}", describe(&e));
                    format!("{target}: {}", describe(&e))
                }
            });
        }
        let path = crate::builtins::to_os_string(target);
        let is_kept = self.opt_noclobber
            && matches!(kind, RedirectKind::Output | RedirectKind::OutputAll)
            && std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file());
        if is_kept {
            return Err(format!("{target}: cannot overwrite existing file"));
        }
        let mut options = std::fs::OpenOptions::new();
        match kind {
            RedirectKind::Input => options.read(true),
            RedirectKind::ReadWrite => options.read(true).write(true).create(true),
            RedirectKind::Append | RedirectKind::AppendAll => options.create(true).append(true),
            _ => options.write(true).create(true).truncate(true),
        };
        let file = options.open(path);
        file.map(IntoRawFd::into_raw_fd)
            .map_err(|e| format!("{target}: {}", describe(&e)))
    }

    /// Keeps what `fd` is, or that it is closed.
    fn save_fd(&mut self, fd: i32, saved: &mut SavedFds) {
        self.fd_copies.retain(|copy| Rc::strong_count(&copy.0) > 1);
        let has_number = |copy: &&FdCopy| copy.0.borrow().last() == Some(&fd);
        if let Some(copy) = self.fd_copies.iter().find(has_number) {
            // The script wants the number that a copy has.
            if let Ok(number) = copy_fd(fd) {
                copy.0.borrow_mut().push(number);
                saved.push((fd, FdCopy::default()));
            }
            return;
        }
        let copy = match copy_fd(fd) {
            Ok(number) => FdCopy(Rc::new(RefCell::new(vec![number]))),
            Err(nix::Error::EBADF) => FdCopy::default(),
            Err(_) => return,
        };
        self.fd_copies.push(copy.clone());
        saved.push((fd, copy));
    }

    fn apply_redirections(
        &mut self,
        redirections: &[Redirection],
        saved: &mut SavedFds,
    ) -> Result<(), String> {
        let is_var_fd = |redir: &Redirection| matches!(&redir.fd, Some(RedirFd::Var(_)));

        for redir in redirections {
            // Get raw target text (before expansion) for error messages
            let raw_target = crate::ast::word_to_string(&redir.target);
            let is_file = !matches!(
                redir.kind,
                RedirectKind::HereDoc(..)
                    | RedirectKind::HereString
                    | RedirectKind::DupInput
                    | RedirectKind::DupOutput
            ) && !redir
                .target
                .iter()
                .any(|part| matches!(part, WordPart::ProcessSub(..)));
            let target_str = if is_file {
                match self.redirection_target(&redir.target) {
                    Some(name) => name,
                    None => {
                        return Err(format!("{raw_target}: ambiguous redirect"));
                    }
                }
            } else {
                self.expand_word_single(&redir.target)
            };

            // Check for expansion errors (bad substitution, etc.) during heredoc/here-string expansion
            if matches!(
                redir.kind,
                RedirectKind::HereDoc(_, _) | RedirectKind::HereString
            ) && crate::expand::take_arith_error()
            {
                self.last_status = 1;
                return Err(String::new());
            }

            match &redir.kind {
                RedirectKind::Output
                | RedirectKind::Clobber
                | RedirectKind::Append
                | RedirectKind::Input
                | RedirectKind::ReadWrite => {
                    let is_input =
                        matches!(redir.kind, RedirectKind::Input | RedirectKind::ReadWrite);
                    let (fd, var_fail) =
                        match self.resolve_redir_fd(&redir.fd, if is_input { 0 } else { 1 }) {
                            Ok(fd) => (fd, false),
                            Err(fd) => (fd, true),
                        };
                    let alloc_failed = std::mem::take(&mut self.redir_alloc_failed);
                    if !is_var_fd(redir) {
                        self.save_fd(fd, saved);
                    }
                    // A process substitution is open already, and this is its only use.
                    let from_process = target_str
                        .strip_prefix("/dev/fd/")
                        .filter(|_| !is_file && !is_input)
                        .and_then(|number| number.parse().ok());
                    let raw_fd = match from_process {
                        Some(fd) => fd,
                        None => self.open_target(&target_str, &redir.kind)?,
                    };
                    if raw_fd != fd {
                        let result = nix::unistd::dup2(raw_fd, fd);
                        nix::unistd::close(raw_fd).ok();
                        if let Err(e) = result {
                            // The cause is a limit that left no number for `{name}>`.
                            return Err(match alloc_failed {
                                true => format!("{target_str}: Invalid argument"),
                                false => e.to_string(),
                            });
                        }
                    }
                    // Commands inherit it.
                    let flags = nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty());
                    nix::fcntl::fcntl(fd, flags).ok();
                    if var_fail {
                        self.last_status = 1;
                        return Err(String::new());
                    }
                }
                RedirectKind::OutputAll | RedirectKind::AppendAll => {
                    let raw_fd = self.open_target(&target_str, &redir.kind)?;
                    self.replace_both(raw_fd, saved)?;
                }
                RedirectKind::DupOutput => {
                    // For close operations ({v}>&-), read the variable's current
                    // value instead of allocating a new fd.
                    let fd = if target_str == "-" && is_var_fd(redir) {
                        match self.resolve_var_fd_for_close(&redir.fd) {
                            Ok(fd) => fd,
                            Err(name) => {
                                return Err(format!("{}: ambiguous redirect", name));
                            }
                        }
                    } else {
                        self.resolve_redir_fd(&redir.fd, 1).unwrap_or_else(|fd| fd)
                    };
                    // Empty target from expansion is ambiguous redirect
                    if target_str.is_empty() {
                        return Err(format!("{}: ambiguous redirect", raw_target));
                    }
                    if target_str == "-" {
                        // Save fd before closing so it can be restored
                        if !is_var_fd(redir) {
                            self.save_fd(fd, saved);
                        }
                        self.coproc_checkfd(fd);
                        nix::unistd::close(fd).ok();
                    } else if let Some(src_str) = target_str.strip_suffix('-') {
                        // Move fd: dup src to fd, then close src
                        if let Ok(src_fd) = src_str.parse::<i32>() {
                            if !is_var_fd(redir) {
                                self.save_fd(fd, saved);
                            }
                            nix::unistd::dup2(src_fd, fd)
                                .map_err(|e| Self::dup_error_message(&raw_target, &e))?;
                            self.coproc_checkfd(src_fd);
                            nix::unistd::close(src_fd).ok();
                        }
                    } else if let Ok(src_fd) = target_str.parse::<i32>() {
                        if src_fd < 0 {
                            return Err(format!("{}: ambiguous redirect", target_str));
                        }
                        // Validate the source fd exists BEFORE saving, so that
                        // the save (F_DUPFD_CLOEXEC) doesn't allocate the same
                        // fd number as src_fd, which would mask the error.
                        if nix::fcntl::fcntl(src_fd, nix::fcntl::FcntlArg::F_GETFD).is_err() {
                            return Err(Self::dup_error_message(&raw_target, &nix::Error::EBADF));
                        }
                        if !is_var_fd(redir) {
                            self.save_fd(fd, saved);
                        }
                        nix::unistd::dup2(src_fd, fd)
                            .map_err(|e| Self::dup_error_message(&raw_target, &e))?;
                    } else if redir.fd.is_none() {
                        // >&word where word is not a number and no explicit fd —
                        // redirect both stdout and stderr to the file
                        let raw_fd = self.open_target(&target_str, &RedirectKind::OutputAll)?;
                        self.replace_both(raw_fd, saved)?;
                    }
                }
                RedirectKind::DupInput => {
                    // For close operations ({v}<&-), read the variable's current
                    // value instead of allocating a new fd.
                    let fd = if target_str == "-" && is_var_fd(redir) {
                        match self.resolve_var_fd_for_close(&redir.fd) {
                            Ok(fd) => fd,
                            Err(name) => {
                                return Err(format!("{}: ambiguous redirect", name));
                            }
                        }
                    } else {
                        self.resolve_redir_fd(&redir.fd, 0).unwrap_or_else(|fd| fd)
                    };
                    if target_str.is_empty() {
                        return Err(format!("{}: ambiguous redirect", raw_target));
                    }
                    if target_str == "-" {
                        // Save fd before closing so it can be restored
                        if !is_var_fd(redir) {
                            self.save_fd(fd, saved);
                        }
                        self.coproc_checkfd(fd);
                        nix::unistd::close(fd).ok();
                    } else if let Some(src_str) = target_str.strip_suffix('-') {
                        if let Ok(src_fd) = src_str.parse::<i32>() {
                            if src_fd < 0 {
                                return Err(format!("{}: ambiguous redirect", target_str));
                            }
                            if !is_var_fd(redir) {
                                self.save_fd(fd, saved);
                            }
                            nix::unistd::dup2(src_fd, fd)
                                .map_err(|e| Self::dup_error_message(&raw_target, &e))?;
                            self.coproc_checkfd(src_fd);
                            nix::unistd::close(src_fd).ok();
                        }
                    } else if let Ok(src_fd) = target_str.parse::<i32>() {
                        if src_fd < 0 {
                            return Err(format!("{}: ambiguous redirect", target_str));
                        }
                        // Validate the source fd exists BEFORE saving (same
                        // reasoning as the DupOutput case above).
                        if nix::fcntl::fcntl(src_fd, nix::fcntl::FcntlArg::F_GETFD).is_err() {
                            return Err(Self::dup_error_message(&raw_target, &nix::Error::EBADF));
                        }
                        if !is_var_fd(redir) {
                            self.save_fd(fd, saved);
                        }
                        nix::unistd::dup2(src_fd, fd)
                            .map_err(|e| Self::dup_error_message(&raw_target, &e))?;
                    }
                }
                RedirectKind::HereDoc(_, _) | RedirectKind::HereString => {
                    let (fd, var_readonly) = match self.resolve_redir_fd(&redir.fd, 0) {
                        Ok(fd) => (fd, false),
                        Err(fd) => (fd, true),
                    };
                    if !is_var_fd(redir) {
                        self.save_fd(fd, saved);
                    }

                    // Check for incomplete comsub in heredoc body
                    let target_str = if let Some(marker_pos) =
                        target_str.find("\x00INCOMPLETE_COMSUB:")
                    {
                        let after = &target_str[marker_pos + "\x00INCOMPLETE_COMSUB:".len()..];
                        let file_line: usize = after
                            .chars()
                            .take_while(|c| c.is_ascii_digit())
                            .collect::<String>()
                            .parse()
                            .unwrap_or(0);
                        let name = self
                            .vars
                            .get("_BASH_SOURCE_FILE")
                            .or_else(|| self.positional.first())
                            .map(|s| s.as_str())
                            .unwrap_or("bash");
                        eprintln!(
                            "{}: command substitution: line {}: unexpected EOF while looking for matching `)'",
                            name, file_line
                        );
                        // Strip the marker, keep any content before it
                        target_str[..marker_pos].to_string()
                    } else {
                        target_str
                    };

                    // Use raw byte conversion for heredoc/herestring content
                    // so that chars like U+00CD (from $'\315') produce single bytes
                    let mut content_bytes = crate::builtins::string_to_raw_bytes(&target_str);
                    // For here-strings, always append a trailing newline.
                    // For here-documents, append a trailing newline only when
                    // the heredoc had at least one content line.  We detect
                    // this by checking if the redirect target word has any
                    // parts: an empty word (`[]`) means no body at all
                    // (delimiter on the first line or immediate EOF → 0-byte
                    // content), while a non-empty word (even `[Literal("")]`)
                    // means there was at least one content line and a trailing
                    // newline is needed.
                    let heredoc_had_body = !redir.target.is_empty();
                    if matches!(redir.kind, RedirectKind::HereString) || heredoc_had_body {
                        content_bytes.push(b'\n');
                    }

                    // Use an anonymous file (memfd) instead of a pipe to avoid
                    // blocking when heredoc content exceeds the pipe buffer
                    // size (~64KB).  The pipe approach would deadlock because
                    // write() blocks when the buffer is full and nobody is
                    // reading yet.  memfd_create gives us a seekable anonymous
                    // file with no filesystem footprint.
                    let memfd = nix::sys::memfd::memfd_create(
                        c"bash-heredoc",
                        nix::sys::memfd::MemFdCreateFlag::MFD_CLOEXEC,
                    )
                    .map_err(|e| e.to_string())?;
                    let mem_raw = memfd.as_raw_fd();
                    nix::unistd::write(&memfd, &content_bytes).map_err(|e| e.to_string())?;
                    nix::sys::stat::fstat(mem_raw).ok(); // no-op to keep borrow checker happy
                    // Seek back to the beginning so reads start from offset 0
                    nix::unistd::lseek(mem_raw, 0, nix::unistd::Whence::SeekSet)
                        .map_err(|e| e.to_string())?;
                    if mem_raw != fd {
                        nix::unistd::dup2(mem_raw, fd).map_err(|e| e.to_string())?;
                        drop(memfd);
                    } else {
                        // memfd is already the target fd — don't close it.
                        std::mem::forget(memfd);
                    }
                    if var_readonly {
                        self.last_status = 1;
                        return Err(String::new());
                    }
                }
                RedirectKind::ProcessSubIn | RedirectKind::ProcessSubOut => {
                    // Process substitution handled during word expansion
                }
            }
        }

        Ok(())
    }

    /// Standard output and standard error, for `&>` and the like.
    fn replace_both(&mut self, raw_fd: RawFd, saved: &mut SavedFds) -> Result<(), String> {
        for fd in [1, 2] {
            self.save_fd(fd, saved);
            nix::unistd::dup2(raw_fd, fd).map_err(|e| e.to_string())?;
        }
        if raw_fd > 2 {
            nix::unistd::close(raw_fd).ok();
        }
        Ok(())
    }

    /// Resolve the fd for a close operation (`{v}>&-` or `{v}<&-`).
    /// Reads the current value of the variable instead of allocating a new fd.
    /// Returns `Err(varname)` when the variable is unset (for "ambiguous redirect").
    #[cfg(unix)]
    fn resolve_var_fd_for_close(&self, fd: &Option<RedirFd>) -> Result<i32, String> {
        match fd {
            Some(RedirFd::Number(n)) => Ok(*n),
            Some(RedirFd::Var(name)) => {
                // Resolve namerefs first, then read the variable's current value
                let val = if let Some(bracket) = name.find('[') {
                    let base = &name[..bracket];
                    let resolved_base = self.resolve_nameref(base);
                    let subscript = &name[bracket + 1..name.len() - 1];
                    if let Ok(idx) = subscript.parse::<usize>() {
                        self.arrays
                            .get(&resolved_base)
                            .and_then(|arr| arr.get(idx))
                            .and_then(|v| v.as_ref())
                            .cloned()
                    } else {
                        self.assoc_arrays
                            .get(&resolved_base)
                            .and_then(|m| m.get(subscript))
                            .cloned()
                    }
                } else {
                    let resolved = self.resolve_nameref(name);
                    self.vars.get(&resolved).cloned()
                };
                match val.and_then(|s| s.parse::<i32>().ok()) {
                    Some(fd) => Ok(fd),
                    None => Err(name.clone()),
                }
            }
            None => Ok(1), // shouldn't happen for {var} close, but fallback
        }
    }

    /// Resolve the fd for a redirection. Returns `Ok(fd)` on success.
    /// Returns `Err(fd)` when the variable is readonly — the fd is still
    /// allocated (so the file open / dup2 can proceed and create files)
    /// but the variable won't be assigned, and the caller must treat
    /// the redirection as failed after the I/O operation completes.
    #[cfg(unix)]
    fn resolve_redir_fd(&mut self, fd: &Option<RedirFd>, default: i32) -> Result<i32, i32> {
        match fd {
            Some(RedirFd::Number(n)) => Ok(*n),
            Some(RedirFd::Var(name)) => {
                // Resolve namerefs: if name is a nameref, follow it to the
                // real variable name so we assign/check-readonly on the target.
                let resolved_name = if name.contains('[') {
                    // Array subscripts: resolve the base name through namerefs
                    let bracket = name.find('[').unwrap();
                    let base = &name[..bracket];
                    let resolved_base = self.resolve_nameref(base);
                    if resolved_base != base {
                        format!("{}{}", resolved_base, &name[bracket..])
                    } else {
                        name.clone()
                    }
                } else {
                    self.resolve_nameref(name)
                };

                // Check for nameref with empty target: if name is a nameref but
                // resolve_nameref returned the same name (empty target), then there
                // is no valid variable to assign to — emit exec error.
                let is_empty_nameref = self
                    .namerefs
                    .get(name.as_str())
                    .map(|t| t.is_empty())
                    .unwrap_or(false);

                // For array subscripts like fd[0], check readonly on the base name
                let base_name = if let Some(bracket) = resolved_name.find('[') {
                    &resolved_name[..bracket]
                } else {
                    resolved_name.as_str()
                };
                let is_readonly = self.readonly_vars.contains(base_name);
                // Auto-allocate fd >= 10 using F_DUPFD on a known-open fd.
                // This correctly respects ulimit -n (unlike scanning with dup).
                match nix::fcntl::fcntl(0, nix::fcntl::FcntlArg::F_DUPFD(10)) {
                    Ok(candidate) => {
                        // We got a valid fd >= 10.  Close it immediately — we
                        // only needed to discover the number.  The actual
                        // open/dup2 will happen in the caller.
                        nix::unistd::close(candidate).ok();

                        if is_empty_nameref {
                            eprintln!(
                                "{}: exec: `{}': not a valid identifier",
                                self.error_prefix(),
                                candidate
                            );
                            eprintln!(
                                "{}: {}: cannot assign fd to variable",
                                self.error_prefix(),
                                name
                            );
                            return Err(candidate);
                        }
                        if is_readonly {
                            eprintln!("{}: {}: readonly variable", self.error_prefix(), name);
                            eprintln!(
                                "{}: {}: cannot assign fd to variable",
                                self.error_prefix(),
                                name
                            );
                            return Err(candidate);
                        }
                        // Handle array subscript: {fd[0]} → set arrays["fd"][0]
                        if let Some(bracket) = resolved_name.find('[') {
                            let base = &resolved_name[..bracket];
                            let subscript = &resolved_name[bracket + 1..resolved_name.len() - 1];
                            if let Ok(idx) = subscript.parse::<usize>() {
                                let arr = self.arrays.entry(base.to_string()).or_default();
                                while arr.len() <= idx {
                                    arr.push(None);
                                }
                                arr[idx] = Some(candidate.to_string());
                            } else {
                                // Non-numeric subscript — treat as assoc array
                                let assoc = self.assoc_arrays.entry(base.to_string()).or_default();
                                assoc.insert(subscript.to_string(), candidate.to_string());
                            }
                        } else {
                            self.vars
                                .insert(resolved_name.clone(), candidate.to_string());
                        }
                        // Track this fd for varredir_close: if the shopt is
                        // enabled, non-exec redirections will close it when
                        // the command finishes.
                        if self
                            .shopt_options
                            .get("varredir_close")
                            .copied()
                            .unwrap_or(false)
                        {
                            self.varredir_close_fds.push(candidate);
                        }
                        Ok(candidate)
                    }
                    Err(e) => {
                        // F_DUPFD failed — likely ulimit too low for fd >= 10
                        if is_readonly {
                            eprintln!("{}: {}: readonly variable", self.error_prefix(), name);
                            eprintln!(
                                "{}: {}: cannot assign fd to variable",
                                self.error_prefix(),
                                name
                            );
                            Err(default)
                        } else {
                            let msg = match e {
                                nix::Error::EINVAL => "cannot duplicate fd: Invalid argument",
                                nix::Error::EMFILE => "cannot duplicate fd: Too many open files",
                                _ => "cannot duplicate fd: Bad file descriptor",
                            };
                            // Bash prints the "redirection error" without a line
                            // number, using just the script name prefix.
                            let script_name = self
                                .vars
                                .get("_BASH_SOURCE_FILE")
                                .or_else(|| self.positional.first())
                                .cloned()
                                .unwrap_or_else(|| "bash".to_string());
                            eprintln!("{}: redirection error: {}", script_name, msg);
                            // Return -1 so subsequent dup2 fails and produces
                            // the target-file error that bash emits.
                            self.redir_alloc_failed = true;
                            Err(-1)
                        }
                    }
                }
            }
            None => Ok(default),
        }
    }

    #[cfg(unix)]
    pub(super) fn restore_redirections(&mut self, saved: SavedFds) {
        // When varredir_close is enabled, close any fds that were allocated
        // by {var} redirections during this command's setup.
        let varredir_fds = std::mem::take(&mut self.varredir_close_fds);
        for fd in varredir_fds {
            nix::unistd::close(fd).ok();
        }
        for (fd, copy) in saved.into_iter().rev() {
            let number = copy.0.borrow().last().copied();
            match number {
                Some(number) => nix::unistd::dup2(number, fd).map(drop),
                None => nix::unistd::close(fd),
            }
            .ok();
            copy.close();
        }
    }
}
