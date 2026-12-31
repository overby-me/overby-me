use super::*;

impl Shell {
    pub(super) fn run_command(&mut self, cmd: &Command) -> i32 {
        match cmd {
            Command::Simple(simple) => self.run_simple_command(simple),
            Command::Compound(compound, redirections) => {
                self.run_compound_with_redirects(compound, redirections)
            }
            Command::FunctionDef {
                name,
                body,
                body_line,
                end_line,
                has_function_keyword,
                redirections,
            } => {
                // Set LINENO to end of function definition
                // Use end_line + 2 for POSIX errors (bash reports line after the complete command)
                self.vars.insert("LINENO".to_string(), end_line.to_string());
                // In POSIX mode, cannot define functions with names of special builtins
                if self.opt_posix
                    && matches!(
                        name.as_str(),
                        "break"
                            | "."
                            | "source"
                            | "continue"
                            | "eval"
                            | "exec"
                            | "exit"
                            | "export"
                            | "readonly"
                            | "return"
                            | "set"
                            | "shift"
                            | "trap"
                            | "unset"
                    )
                {
                    // For POSIX special builtin errors, bash reports LINENO at the
                    // end of the complete command (past the function body and newline)
                    let posix_line = end_line + 2;
                    self.vars
                        .insert("LINENO".to_string(), posix_line.to_string());
                    eprintln!("{}: `{}': is a special builtin", self.error_prefix(), name);
                    // Fatal error in POSIX mode — exit the shell/subshell
                    std::process::exit(2);
                }
                // Validate function name: reject names with variable expansions ($)
                // or other invalid chars
                let name_invalid = if *has_function_keyword {
                    // With 'function' keyword: reject names containing $ or backtick
                    // (these indicate variable expansion in the name)
                    name.contains('$') || name.contains('`')
                } else {
                    // Without 'function' keyword (name()): reject names with spaces
                    // or process substitution chars
                    name.contains(' ') || name.starts_with('<') || name.starts_with('>')
                };
                if name_invalid {
                    // Show the name with quotes if it contains spaces (matching bash)
                    let display_name = if name.contains(' ') {
                        format!("'{}'", name)
                    } else {
                        name.to_string()
                    };
                    eprintln!(
                        "{}: `{}': not a valid identifier",
                        self.error_prefix(),
                        display_name
                    );
                    return 1;
                }
                if self.readonly_funcs.contains(name) {
                    eprintln!("{}: {}: readonly function", self.error_prefix(), name);
                    1
                } else {
                    self.functions.insert(name.clone(), *body.clone());
                    self.func_body_lines.insert(name.clone(), *body_line);
                    if *has_function_keyword {
                        self.func_has_keyword.insert(name.clone());
                    }
                    if !redirections.is_empty() {
                        self.func_redirections
                            .insert(name.clone(), redirections.clone());
                    }
                    0
                }
            }
            Command::Coproc(name, inner_cmd) => self.run_coproc(name.as_deref(), inner_cmd),
        }
    }

    #[cfg(unix)]
    fn run_coproc(&mut self, name: Option<&str>, cmd: &Command) -> i32 {
        use nix::unistd::{ForkResult, dup2, fork, pipe};
        use std::os::unix::io::IntoRawFd;

        /// Move fd to highest available fd below maxfd, matching bash's
        /// move_to_high_fd(fd, 1, maxfd). Scans down from maxfd-1 for
        /// a free fd slot and dup2's to it, closing the original.
        fn move_to_high_fd(fd: i32, maxfd: i32) -> i32 {
            let mut nfds = maxfd - 1;
            while nfds > 3 {
                let ignore: i32 = 0;
                if unsafe { libc::fcntl(nfds, libc::F_GETFD, ignore) } == -1 {
                    break;
                }
                nfds -= 1;
            }
            if nfds > 3 && fd != nfds {
                let new_fd = unsafe { libc::dup2(fd, nfds) };
                if new_fd != -1 {
                    unsafe { libc::close(fd) };
                    return new_fd;
                }
            }
            fd
        }

        let coproc_name = name.unwrap_or("COPROC");

        // Validate coproc name is a valid identifier.
        // If the name is a nameref, also validate the resolved target.
        if !is_valid_identifier(coproc_name) {
            eprintln!(
                "{}: `{}': not a valid identifier",
                self.error_prefix(),
                coproc_name
            );
        } else if let Some(target) = self.namerefs.get(coproc_name) {
            if !target.is_empty() && !is_valid_identifier(target) {
                eprintln!(
                    "{}: `{}': not a valid identifier",
                    self.error_prefix(),
                    target
                );
            }
        }

        // If coproc name is a nameref with empty target, remove nameref
        // attribute — coproc needs to create an array variable.
        // Only for empty/unbound namerefs; namerefs with real targets
        // (like `ref=x`) should resolve through the nameref for coproc name.
        if let Some(target) = self.namerefs.get(coproc_name) {
            if target.is_empty() {
                eprintln!(
                    "{}: warning: {}: removing nameref attribute",
                    self.error_prefix(),
                    coproc_name
                );
                self.namerefs.remove(coproc_name);
            }
        }

        // Check if coproc name is readonly — bash emits "readonly variable"
        // at startup and "cannot unset" later during cleanup/reap.
        let coproc_readonly = self.readonly_vars.contains(coproc_name);
        if coproc_readonly {
            eprintln!(
                "{}: {}: readonly variable",
                self.error_prefix(),
                coproc_name
            );
        }

        // Close ALL previous coproc fds — bash only allows one active coproc
        // Collect all coproc-related array names and their fds
        let coproc_arrays: Vec<(String, Vec<i32>)> = self
            .arrays
            .iter()
            .filter(|(_, v)| {
                v.len() == 2
                    && v.iter()
                        .all(|s| s.as_deref().and_then(|s| s.parse::<i32>().ok()).is_some())
            })
            .filter(|(k, _)| {
                // Check if there's a corresponding _PID variable
                self.vars.contains_key(&format!("{}_PID", k))
            })
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.iter()
                        .filter_map(|s| s.as_deref().and_then(|s| s.parse().ok()))
                        .collect(),
                )
            })
            .collect();
        for (name, fds) in &coproc_arrays {
            for fd in fds {
                unsafe {
                    libc::close(*fd);
                }
            }
            if self.readonly_vars.contains(name.as_str()) {
                eprintln!(
                    "{}: {}: cannot unset: readonly variable",
                    self.error_prefix(),
                    name
                );
            } else {
                self.arrays.remove(name);
            }
            let pid_key = format!("{}_PID", name);
            if self.readonly_vars.contains(pid_key.as_str()) {
                // Don't try to remove readonly PID var
            } else {
                self.vars.remove(&pid_key);
            }
        }

        // Create two pipes and move all fds to high numbers BEFORE fork,
        // matching bash's sh_openpipe() which calls move_to_high_fd(fd, 1, 64).
        // Bash scans DOWN from (maxfd-1) for the highest free fd and dup2's to it.
        // Bash creates rpipe first (parent_read/child_write), then wpipe (child_read/parent_write).
        // This produces: rpipe = [63, 62], wpipe = [61, 60]
        // After fork, parent closes child ends (62, 61) keeping rfd=63, wfd=60.

        // rpipe: [0]=parent_read, [1]=child_write (child stdout → parent reads)
        let (parent_read, child_write) = match pipe() {
            Ok(p) => (p.0.into_raw_fd(), p.1.into_raw_fd()),
            Err(e) => {
                eprintln!("{}: coproc: {}", self.error_prefix(), e);
                return 1;
            }
        };
        // Move both ends of rpipe to high fds
        let parent_read = move_to_high_fd(parent_read, 64);
        let child_write = move_to_high_fd(child_write, 64);

        // wpipe: [0]=child_read, [1]=parent_write (parent writes → child stdin)
        let (child_read, parent_write) = match pipe() {
            Ok(p) => (p.0.into_raw_fd(), p.1.into_raw_fd()),
            Err(e) => {
                eprintln!("{}: coproc: {}", self.error_prefix(), e);
                return 1;
            }
        };
        // Move both ends of wpipe to high fds
        let child_read = move_to_high_fd(child_read, 64);
        let parent_write = move_to_high_fd(parent_write, 64);

        // Set close-on-exec on parent fds so they don't leak to children
        unsafe {
            libc::fcntl(parent_read, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(parent_write, libc::F_SETFD, libc::FD_CLOEXEC);
        }

        match unsafe { fork() } {
            Ok(ForkResult::Child) => {
                // Child: redirect stdin/stdout to pipes
                let _ = dup2(child_read, 0);
                let _ = dup2(child_write, 1);
                unsafe {
                    libc::close(parent_read);
                    libc::close(parent_write);
                    libc::close(child_read);
                    libc::close(child_write);
                }

                let status = self.run_command(cmd);
                std::process::exit(status);
            }
            Ok(ForkResult::Parent { child }) => {
                // Parent: close child ends, keep parent ends
                unsafe {
                    libc::close(child_read);
                    libc::close(child_write);
                }

                // Set COPROC array: [0]=read_fd, [1]=write_fd
                if !self.readonly_vars.contains(coproc_name) {
                    self.arrays.insert(
                        coproc_name.to_string(),
                        vec![
                            Some(parent_read.to_string()),
                            Some(parent_write.to_string()),
                        ],
                    );
                }

                // Set COPROC_PID (skip if coproc name was readonly —
                // bash doesn't try to set _PID when the main var failed)
                let pid = child.as_raw();
                if !coproc_readonly {
                    let pid_key = format!("{}_PID", coproc_name);
                    let pid_resolved = self.resolve_nameref(&pid_key);
                    if self.readonly_vars.contains(pid_resolved.as_str()) {
                        eprintln!(
                            "{}: {}: readonly variable",
                            self.error_prefix(),
                            pid_resolved
                        );
                    } else {
                        self.vars.insert(pid_key, pid.to_string());
                    }
                }

                // Track the background job
                self.last_bg_pid = pid;
                // Track coproc info for cleanup (even when readonly prevents
                // storing PID variable)
                self.coproc_info = Some((coproc_name.to_string(), pid));

                0
            }
            Err(e) => {
                eprintln!("{}: coproc: fork: {}", self.error_prefix(), e);
                1
            }
        }
    }

    #[cfg(not(unix))]
    fn run_coproc(&mut self, _name: Option<&str>, _cmd: &Command) -> i32 {
        eprintln!(
            "{}: coproc: not supported on this platform",
            self.error_prefix()
        );
        1
    }

    /// Apply ${var:=default} assignments from a word's param expansions.
    fn apply_assign_defaults(&mut self, word: &Word) {
        for part in word {
            match part {
                WordPart::Param(expr) => {
                    if let ParamOp::Assign(colon, default_word) = &expr.op {
                        let resolved = self.resolve_nameref(&expr.name);
                        // Check if this is an array element reference like a[42]
                        if let Some(bracket) = resolved.find('[') {
                            let base = resolved[..bracket].to_string();
                            let idx_str = if resolved.ends_with(']') {
                                resolved[bracket + 1..resolved.len() - 1].to_string()
                            } else {
                                resolved[bracket + 1..].to_string()
                            };
                            // Handle indexed array element
                            if self.arrays.contains_key(&base) {
                                // Evaluate subscript and look up element value
                                let raw_idx = self.eval_arith_expr(&idx_str);
                                let elem_val = self.arrays.get(&base).and_then(|arr| {
                                    let idx = if raw_idx < 0 {
                                        let len =
                                            crate::interpreter::array_effective_len(arr) as i64;
                                        (len + raw_idx).max(0) as usize
                                    } else {
                                        raw_idx as usize
                                    };
                                    arr.get(idx).and_then(|v| v.as_ref()).cloned()
                                });
                                let empty = if *colon {
                                    elem_val.as_deref().is_none_or(|v| v.is_empty())
                                } else {
                                    false
                                };
                                let unset = elem_val.is_none();
                                if unset || empty {
                                    let raw_val = self.expand_word_single(default_word);
                                    let default_val = self.tilde_expand_assign_default(&raw_val);
                                    // Apply integer attribute if set
                                    let default_val = if self.integer_vars.contains(&base) {
                                        self.eval_arith_expr(&default_val).to_string()
                                    } else {
                                        default_val
                                    };
                                    // Apply case-modification attributes
                                    let default_val =
                                        self.apply_case_attrs_to_value(&base, &default_val);
                                    let arr = self.arrays.entry(base.clone()).or_default();
                                    let idx = if raw_idx < 0 {
                                        let len =
                                            crate::interpreter::array_effective_len(arr) as i64;
                                        (len + raw_idx).max(0) as usize
                                    } else {
                                        raw_idx as usize
                                    };
                                    while arr.len() <= idx {
                                        arr.push(None);
                                    }
                                    arr[idx] = Some(default_val);
                                }
                            } else if self.assoc_arrays.contains_key(&base) {
                                // Expand command substitutions and variables in the subscript
                                // e.g. ${A[$(echo Darwin)]=foo} → key is "Darwin"
                                let expanded_key = self.expand_assoc_subscript(&idx_str);
                                let elem_val = self
                                    .assoc_arrays
                                    .get(&base)
                                    .and_then(|m| m.get(&expanded_key))
                                    .cloned();
                                let empty = if *colon {
                                    elem_val.as_deref().is_none_or(|v| v.is_empty())
                                } else {
                                    false
                                };
                                let unset = elem_val.is_none();
                                if unset || empty {
                                    let raw_val = self.expand_word_single(default_word);
                                    let default_val = self.tilde_expand_assign_default(&raw_val);
                                    // Apply case-modification attributes
                                    let default_val =
                                        self.apply_case_attrs_to_value(&base, &default_val);
                                    self.assoc_arrays
                                        .entry(base.clone())
                                        .or_default()
                                        .insert(expanded_key, default_val);
                                }
                            } else {
                                // Not yet an array — treat as scalar
                                let val = self.vars.get(&resolved).cloned().unwrap_or_default();
                                let empty = if *colon { val.is_empty() } else { false };
                                let unset = !self.vars.contains_key(&resolved);
                                if unset || empty {
                                    let raw_val = self.expand_word_single(default_word);
                                    let default_val = self.tilde_expand_assign_default(&raw_val);
                                    self.set_var(&expr.name, default_val);
                                }
                            }
                        } else {
                            // Plain scalar variable
                            let val = self.vars.get(&resolved).cloned().unwrap_or_default();
                            let empty = if *colon { val.is_empty() } else { false };
                            let unset = !self.vars.contains_key(&resolved);
                            if unset || empty {
                                let raw_val = self.expand_word_single(default_word);
                                let default_val = self.tilde_expand_assign_default(&raw_val);
                                self.set_var(&expr.name, default_val);
                            }
                        }
                    }
                }
                WordPart::DoubleQuoted(parts) => {
                    // Recurse into double-quoted parts
                    self.apply_assign_defaults(parts);
                }
                _ => {}
            }
        }
    }

    /// Helper: apply tilde expansion to assign-default values.
    fn tilde_expand_assign_default(&self, raw_val: &str) -> String {
        if let Some(rest) = raw_val.strip_prefix('~') {
            let home = self.vars.get("HOME").cloned().unwrap_or_default();
            if rest.is_empty() || rest.starts_with('/') {
                format!("{}{}", home, rest)
            } else {
                raw_val.to_string()
            }
        } else {
            raw_val.to_string()
        }
    }

    /// Helper: apply case-modification attributes (uppercase/lowercase/capitalize) to a value.
    fn apply_case_attrs_to_value(&self, name: &str, val: &str) -> String {
        if self.uppercase_vars.contains(name) {
            val.to_uppercase()
        } else if self.lowercase_vars.contains(name) {
            val.to_lowercase()
        } else if self.capitalize_vars.contains(name) {
            crate::interpreter::capitalize_string(val)
        } else {
            val.to_string()
        }
    }

    /// Expand `$((expr))` patterns within a string using the shell's
    /// arithmetic evaluator (which supports side effects like `count++`).
    fn expand_dollar_paren_paren(&mut self, s: &str) -> String {
        let mut result = String::new();
        let chars: Vec<char> = s.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if i + 2 < chars.len() && chars[i] == '$' && chars[i + 1] == '(' && chars[i + 2] == '('
            {
                // Found $(( — find matching ))
                let start = i + 3;
                let mut depth = 1i32;
                let mut j = start;
                while j < chars.len() && depth > 0 {
                    if j + 1 < chars.len() && chars[j] == '(' && chars[j + 1] == '(' {
                        depth += 1;
                        j += 2;
                        continue;
                    }
                    if j + 1 < chars.len() && chars[j] == ')' && chars[j + 1] == ')' {
                        depth -= 1;
                        if depth == 0 {
                            let inner: String = chars[start..j].iter().collect();
                            let val = self.eval_arith_expr(&inner);
                            result.push_str(&val.to_string());
                            j += 2; // skip ))
                            i = j;
                            break;
                        }
                        j += 2;
                        continue;
                    }
                    j += 1;
                }
                if depth > 0 {
                    // Unmatched $(( — output literally
                    result.push_str("$((");
                    i = start;
                }
            } else {
                result.push(chars[i]);
                i += 1;
            }
        }
        result
    }

    pub fn expand_word_fields(&mut self, word: &Word, ifs: &str) -> Vec<String> {
        self.sync_dynamic_assoc_arrays();
        self.apply_assign_defaults(word);
        let word = word.clone();
        let mut vars = self.vars.clone();
        self.inject_transform_attrs(&word, &mut vars);
        let assoc_arrays = self.assoc_arrays.clone();
        let namerefs = self.namerefs.clone();
        let positional = self.positional.clone();
        let last_status = self.last_status;
        let last_bg_pid = self.last_bg_pid;
        let top_pid = self.top_level_pid;
        let opt_flags = self.get_opt_flags();
        // Set error prefix for expansion error messages
        crate::expand::EXPAND_ERROR_PREFIX.with(|p| {
            *p.borrow_mut() = self.error_prefix();
        });
        // Set glob options for expansion
        crate::expand::set_dotglob(self.shopt_options.get("dotglob").copied().unwrap_or(false));
        crate::expand::set_globskipdots(
            self.shopt_options
                .get("globskipdots")
                .copied()
                .unwrap_or(true),
        );
        crate::expand::set_globstar(self.shopt_globstar);
        crate::expand::set_noglob(self.opt_noglob);
        crate::expand::set_nullglob(self.shopt_nullglob);
        crate::expand::set_nocasematch(self.shopt_nocasematch);
        crate::expand::set_posix_mode(self.opt_posix);
        crate::expand::set_array_expand_once(
            self.shopt_options
                .get("array_expand_once")
                .copied()
                .unwrap_or(false)
                || self
                    .shopt_options
                    .get("assoc_expand_once")
                    .copied()
                    .unwrap_or(false),
        );
        crate::expand::set_patsub_replacement(
            self.shopt_options
                .get("patsub_replacement")
                .copied()
                .unwrap_or(true),
        );
        crate::expand::set_globignore(
            self.vars
                .get("GLOBIGNORE")
                .map(|s| s.as_str())
                .unwrap_or(""),
        );
        // Register inline runner for process substitutions using raw pointer
        // Safety: the pointer is valid for the duration of this function call
        let self_ptr = self as *mut Shell;
        let mut procsub_runner = move |cmd: &str| -> i32 {
            let shell = unsafe { &mut *self_ptr };
            // Set comsub_line_offset so LINENO inside procsub reflects the script line.
            // Store actual 1-based LINENO; run_string uses set_line_number().
            let lineno: usize = shell
                .vars
                .get("LINENO")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1);
            shell.comsub_line_offset = lineno;
            shell.run_string(cmd)
        };
        crate::expand::set_procsub_runner(&mut procsub_runner as *mut dyn FnMut(&str) -> i32);
        // Register a command substitution runner for lookup_var to use when
        // expanding $(...) in nameref subscript targets.
        let self_ptr2 = self as *mut Shell;
        let mut cmd_sub_runner = move |cmd: &str| -> String {
            let shell = unsafe { &mut *self_ptr2 };
            shell.capture_output(cmd)
        };
        crate::expand::set_cmd_sub_runner(&mut cmd_sub_runner as *mut dyn FnMut(&str) -> String);
        let arrays = self.arrays.clone();
        let mut cmd_sub = |cmd: &str| -> String {
            if let Some(rest) = cmd.strip_prefix("\x01ARITH:") {
                let result = self.eval_arith_expr(rest);
                // Arithmetic with side effects (e.g. count++) modifies shell
                // variables — publish refreshed state so subsequent word parts
                // in the same expansion see the updated values.
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result.to_string()
            } else if let Some(rest) = cmd.strip_prefix("\x01ARITH_SUB:") {
                // Subscript arithmetic: may contain $((expr)) wrappers that
                // need expanding before evaluation (e.g. $((count++))).
                let expanded = if rest.contains("$((") {
                    self.expand_dollar_paren_paren(rest)
                } else {
                    rest.to_string()
                };
                let result = self.eval_arith_expr(&expanded);
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result.to_string()
            } else if let Some(rest) = cmd.strip_prefix("\x01FUNSUB:") {
                let result = self.capture_output_nofork(rest);
                // Funsub runs in current shell — publish refreshed state so
                // subsequent word parts in the same expansion see changes
                // (e.g. "$*${ set -- a b c;}$*" — second $* must see new params).
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result
            } else if let Some(rest) = cmd.strip_prefix("\x01VALUESUB:") {
                let result = self.capture_valuesub(rest);
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result
            } else {
                self.capture_output(cmd)
            }
        };
        let result = expand::expand_word(
            &word,
            &vars,
            &arrays,
            &assoc_arrays,
            &namerefs,
            &positional,
            last_status,
            last_bg_pid,
            top_pid,
            &opt_flags,
            ifs,
            &mut cmd_sub,
        );
        crate::expand::clear_procsub_runner();
        crate::expand::clear_cmd_sub_runner();
        result
    }

    /// Get the attribute string for a variable (for ${var@a})
    fn get_var_attrs(&self, name: &str) -> String {
        let resolved = self.resolve_nameref(name);
        let mut attrs = String::new();
        if self.arrays.contains_key(&resolved) {
            attrs.push('a');
        }
        if self.assoc_arrays.contains_key(&resolved) {
            attrs.push('A');
        }
        if self.integer_vars.contains(&resolved) {
            attrs.push('i');
        }
        if self.readonly_vars.contains(&resolved) {
            attrs.push('r');
        }
        if self.exports.contains_key(&resolved) {
            attrs.push('x');
        }
        if self.uppercase_vars.contains(&resolved) {
            attrs.push('u');
        }
        if self.lowercase_vars.contains(&resolved) {
            attrs.push('l');
        }
        if self.namerefs.contains_key(&resolved) {
            attrs.push('n');
        }
        attrs
    }

    /// Inject ${var@a} results into vars before expansion using special key.
    /// Also injects `__UNSET__name` markers for declared-but-unset variables
    /// so that `@A` can omit the `=''` suffix.
    fn inject_transform_attrs(&self, word: &Word, vars: &mut HashMap<String, String>) {
        fn scan_parts(
            parts: &[WordPart],
            shell: &crate::interpreter::Shell,
            vars: &mut HashMap<String, String>,
        ) {
            for part in parts {
                if let WordPart::Param(expr) = part
                    && let crate::ast::ParamOp::Transform(ch) = &expr.op
                    && *ch == 'P'
                {
                    // Inject line-editing flag for @P prompt expansion.
                    // When emacs or vi mode is enabled via `set -o emacs`/`set -o vi`,
                    // \[ and \] produce RL_PROMPT_START/END_IGNORE (0x01/0x02).
                    let emacs_on = shell.shopt_options.get("emacs").copied().unwrap_or(false);
                    let vi_on = shell.shopt_options.get("vi").copied().unwrap_or(false);
                    if emacs_on || vi_on {
                        vars.insert("__LINE_EDITING__".to_string(), "1".to_string());
                    }
                    // Inject POSIX flag for @P prompt expansion.
                    // In POSIX mode, `!` at the start of a prompt string means
                    // history number, and `!!` means literal `!`.
                    if shell.opt_posix {
                        vars.insert("__POSIX__".to_string(), "1".to_string());
                    }
                }
                if let WordPart::Param(expr) = part
                    && let crate::ast::ParamOp::Transform(ch) = &expr.op
                    && matches!(ch, 'a' | 'A')
                {
                    // Strip [@] or [*] subscripts to get the base variable name
                    let base_name = if let Some(bracket) = expr.name.find('[') {
                        &expr.name[..bracket]
                    } else {
                        &expr.name
                    };

                    // For indirect expansion (${!var@a}/${!var@A}), resolve the
                    // indirect target and inject attrs for the target variable.
                    // The AST stores the name as "!varname", so we strip the "!"
                    // prefix, look up the value of varname, and use that as the
                    // real target for attribute injection.
                    let (effective_name, effective_expr_name): (String, String) =
                        if let Some(indirect_name) = base_name.strip_prefix('!') {
                            // Resolve the indirect: look up the value of indirect_name
                            let target = shell.vars.get(indirect_name).cloned().unwrap_or_default();
                            if !target.is_empty() {
                                // Strip any [@]/[*] from the target for base name
                                let target_base = if let Some(b) = target.find('[') {
                                    target[..b].to_string()
                                } else {
                                    target.clone()
                                };
                                (target_base.clone(), target_base)
                            } else {
                                (base_name.to_string(), expr.name.to_string())
                            }
                        } else {
                            (base_name.to_string(), expr.name.to_string())
                        };

                    let attrs = shell.get_var_attrs(&effective_name);
                    // Inject attrs under both the full name (e.g. "VAR1[@]") and
                    // the base name (e.g. "VAR1") so lookups work from either path.
                    // Also inject under the original expr.name so the indirect
                    // expansion's recursive call can find them.
                    vars.insert(format!("__ATTRS__{}", effective_expr_name), attrs.clone());
                    vars.insert(format!("__ATTRS__{}", expr.name), attrs.clone());
                    if effective_name != effective_expr_name {
                        vars.insert(format!("__ATTRS__{}", effective_name), attrs.clone());
                    }
                    if base_name != expr.name.as_str() {
                        vars.insert(format!("__ATTRS__{}", base_name), attrs);
                    }
                    // Inject __UNSET__ marker for declared-but-unset variables
                    // so the @A handler can omit the ='...' suffix.
                    let resolved = shell.resolve_nameref(&effective_name);
                    if shell.declared_unset.contains(&resolved) {
                        vars.insert(format!("__UNSET__{}", effective_name), "1".to_string());
                        vars.insert(format!("__UNSET__{}", effective_expr_name), "1".to_string());
                        if base_name != expr.name.as_str() {
                            vars.insert(format!("__UNSET__{}", expr.name), "1".to_string());
                        }
                    }
                }
                if let WordPart::DoubleQuoted(inner) = part {
                    scan_parts(inner, shell, vars);
                }
            }
        }
        scan_parts(word, self, vars);
    }

    pub fn expand_word_single(&mut self, word: &Word) -> String {
        self.sync_dynamic_assoc_arrays();
        self.apply_assign_defaults(word);
        let word = word.clone();
        crate::expand::set_dotglob(self.shopt_options.get("dotglob").copied().unwrap_or(false));
        crate::expand::set_globskipdots(
            self.shopt_options
                .get("globskipdots")
                .copied()
                .unwrap_or(true),
        );
        crate::expand::set_globstar(self.shopt_globstar);
        crate::expand::set_noglob(self.opt_noglob);
        crate::expand::set_nullglob(self.shopt_nullglob);
        crate::expand::set_nocasematch(self.shopt_nocasematch);
        crate::expand::set_posix_mode(self.opt_posix);
        crate::expand::set_array_expand_once(
            self.shopt_options
                .get("array_expand_once")
                .copied()
                .unwrap_or(false)
                || self
                    .shopt_options
                    .get("assoc_expand_once")
                    .copied()
                    .unwrap_or(false),
        );
        crate::expand::set_patsub_replacement(
            self.shopt_options
                .get("patsub_replacement")
                .copied()
                .unwrap_or(true),
        );
        crate::expand::set_globignore(
            self.vars
                .get("GLOBIGNORE")
                .map(|s| s.as_str())
                .unwrap_or(""),
        );
        let mut vars = self.vars.clone();
        self.inject_transform_attrs(&word, &mut vars);
        let assoc_arrays = self.assoc_arrays.clone();
        let namerefs = self.namerefs.clone();
        let positional = self.positional.clone();
        let last_status = self.last_status;
        let last_bg_pid = self.last_bg_pid;
        let top_pid = self.top_level_pid;
        let opt_flags = self.get_opt_flags();
        crate::expand::EXPAND_ERROR_PREFIX.with(|p| {
            *p.borrow_mut() = self.error_prefix();
        });
        let self_ptr2 = self as *mut Shell;
        let mut procsub_runner = move |cmd: &str| -> i32 {
            let shell = unsafe { &mut *self_ptr2 };
            // Set comsub_line_offset so LINENO inside procsub reflects the script line.
            // Store actual 1-based LINENO; run_string uses set_line_number().
            let lineno: usize = shell
                .vars
                .get("LINENO")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1);
            shell.comsub_line_offset = lineno;
            shell.run_string(cmd)
        };
        crate::expand::set_procsub_runner(&mut procsub_runner as *mut dyn FnMut(&str) -> i32);
        let self_ptr2 = self as *mut Shell;
        let mut cmd_sub_runner = move |cmd: &str| -> String {
            let shell = unsafe { &mut *self_ptr2 };
            shell.capture_output(cmd)
        };
        crate::expand::set_cmd_sub_runner(&mut cmd_sub_runner as *mut dyn FnMut(&str) -> String);
        let arrays = self.arrays.clone();
        let mut cmd_sub = |cmd: &str| -> String {
            if let Some(rest) = cmd.strip_prefix("\x01ARITH:") {
                let result = self.eval_arith_expr(rest);
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result.to_string()
            } else if let Some(rest) = cmd.strip_prefix("\x01ARITH_SUB:") {
                let expanded = if rest.contains("$((") {
                    self.expand_dollar_paren_paren(rest)
                } else {
                    rest.to_string()
                };
                let result = self.eval_arith_expr(&expanded);
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result.to_string()
            } else if let Some(rest) = cmd.strip_prefix("\x01FUNSUB:") {
                let result = self.capture_output_nofork(rest);
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result
            } else if let Some(rest) = cmd.strip_prefix("\x01VALUESUB:") {
                let result = self.capture_valuesub(rest);
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result
            } else {
                self.capture_output(cmd)
            }
        };
        let result = expand::expand_word_nosplit(
            &word,
            &vars,
            &arrays,
            &assoc_arrays,
            &namerefs,
            &positional,
            last_status,
            last_bg_pid,
            top_pid,
            &opt_flags,
            &mut cmd_sub,
        );
        crate::expand::clear_procsub_runner();
        crate::expand::clear_cmd_sub_runner();
        result
    }

    /// Expand a word as a pattern (for case, [[ = ]]). Quoted glob chars are escaped.
    pub fn expand_word_pattern(&mut self, word: &Word) -> String {
        self.apply_assign_defaults(word);
        let word = word.clone();
        let vars = self.vars.clone();
        let assoc_arrays = self.assoc_arrays.clone();
        let namerefs = self.namerefs.clone();
        let positional = self.positional.clone();
        let last_status = self.last_status;
        let last_bg_pid = self.last_bg_pid;
        let top_pid = self.top_level_pid;
        let opt_flags = self.get_opt_flags();
        let arrays = self.arrays.clone();
        let mut cmd_sub = |cmd: &str| -> String {
            if let Some(rest) = cmd.strip_prefix("\x01ARITH:") {
                let result = self.eval_arith_expr(rest);
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result.to_string()
            } else if let Some(rest) = cmd.strip_prefix("\x01ARITH_SUB:") {
                let expanded = if rest.contains("$((") {
                    self.expand_dollar_paren_paren(rest)
                } else {
                    rest.to_string()
                };
                let result = self.eval_arith_expr(&expanded);
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result.to_string()
            } else if let Some(rest) = cmd.strip_prefix("\x01FUNSUB:") {
                let result = self.capture_output_nofork(rest);
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result
            } else if let Some(rest) = cmd.strip_prefix("\x01VALUESUB:") {
                let result = self.capture_valuesub(rest);
                crate::expand::set_funsub_state(crate::expand::FunsubState {
                    vars: self.vars.clone(),
                    arrays: self.arrays.clone(),
                    assoc_arrays: self.assoc_arrays.clone(),
                    namerefs: self.namerefs.clone(),
                    positional: self.positional.clone(),
                    last_status: self.last_status,
                    opt_flags: self.get_opt_flags(),
                });
                result
            } else {
                self.capture_output(cmd)
            }
        };
        expand::expand_word_pattern(
            &word,
            &vars,
            &arrays,
            &assoc_arrays,
            &namerefs,
            &positional,
            last_status,
            last_bg_pid,
            top_pid,
            &opt_flags,
            &mut cmd_sub,
        )
    }

    /// Expand tilde in assignment context: `~` at start and after `:` are expanded
    pub fn expand_assignment_tilde(&self, value: &str) -> String {
        if !value.contains('~') {
            return value.to_string();
        }
        let home = self.vars.get("HOME").cloned().unwrap_or_default();
        let mut result = String::new();
        let mut chars = value.chars().peekable();
        let mut at_start = true;
        while let Some(c) = chars.next() {
            if c == '~' && at_start {
                // Check what follows: must be / or : or end
                match chars.peek() {
                    None | Some('/') | Some(':') => {
                        result.push_str(&home);
                    }
                    _ => {
                        result.push('~');
                    }
                }
            } else if c == ':' {
                result.push(':');
                // After :, check for tilde
                if chars.peek() == Some(&'~') {
                    chars.next(); // consume ~
                    match chars.peek() {
                        None | Some('/') | Some(':') => {
                            result.push_str(&home);
                        }
                        _ => {
                            result.push('~');
                        }
                    }
                }
            } else {
                result.push(c);
            }
            at_start = false;
        }
        result
    }

    /// Write xtrace output to the appropriate fd (BASH_XTRACEFD or stderr)
    /// Get the expanded PS4 prompt for xtrace
    pub fn get_ps4(&self) -> String {
        let ps4 = self
            .vars
            .get("PS4")
            .cloned()
            .unwrap_or_else(|| "+ ".to_string());
        // Expand PS4 (simple variable expansion, mainly $LINENO)
        let mut result = String::new();
        let chars: Vec<char> = ps4.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '$' && i + 1 < chars.len() {
                if chars[i + 1] == '{' {
                    // ${VAR}
                    i += 2;
                    let mut name = String::new();
                    while i < chars.len() && chars[i] != '}' {
                        name.push(chars[i]);
                        i += 1;
                    }
                    if i < chars.len() {
                        i += 1;
                    }
                    result.push_str(
                        self.vars
                            .get(name.as_str())
                            .map(|s| s.as_str())
                            .unwrap_or(""),
                    );
                } else if chars[i + 1].is_alphabetic() || chars[i + 1] == '_' {
                    // $VAR
                    i += 1;
                    let mut name = String::new();
                    while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                        name.push(chars[i]);
                        i += 1;
                    }
                    result.push_str(
                        self.vars
                            .get(name.as_str())
                            .map(|s| s.as_str())
                            .unwrap_or(""),
                    );
                } else {
                    result.push(chars[i]);
                    i += 1;
                }
            } else if chars[i] == '\\' && i + 1 < chars.len() {
                result.push(chars[i + 1]);
                i += 2;
            } else {
                result.push(chars[i]);
                i += 1;
            }
        }
        result
    }

    pub fn xtrace_write(&self, msg: &str) {
        // Replace leading "+" prefix with expanded PS4
        // Bash replicates the first char of PS4 based on nesting depth
        let output = if msg.starts_with('+') {
            let ps4 = self.get_ps4();
            // Count leading '+' characters from the message
            let msg_depth = msg.chars().take_while(|&c| c == '+').count();
            // Add trap handler nesting depth
            let depth = msg_depth + self.in_trap_handler as usize;
            let rest = msg[msg_depth..].trim_start();
            if ps4.is_empty() {
                format!("{} {}", "+".repeat(depth), rest)
            } else {
                let first_char = ps4.chars().next().unwrap();
                let remainder = &ps4[first_char.len_utf8()..];
                format!(
                    "{}{}{}",
                    first_char.to_string().repeat(depth),
                    remainder,
                    rest
                )
            }
        } else {
            msg.to_string()
        };
        let fd = self
            .vars
            .get("BASH_XTRACEFD")
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or(2);
        // Use a single write_all call with the newline pre-appended so that
        // the entire xtrace line is emitted in one atomic write(2) syscall.
        // writeln! may split into multiple write calls (message + '\n'),
        // which lets concurrent pipeline children interleave on shared stderr.
        let mut buf = output;
        buf.push('\n');
        #[cfg(unix)]
        {
            use std::io::Write;
            if fd == 2 {
                let _ = std::io::stderr().write_all(buf.as_bytes());
            } else {
                use std::os::unix::io::FromRawFd;
                // Use ManuallyDrop to avoid closing the fd
                let mut f = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
                let _ = f.write_all(buf.as_bytes());
            }
        }
        #[cfg(not(unix))]
        {
            let _ = fd;
            let _ = std::io::Write::write_all(&mut std::io::stderr(), buf.as_bytes());
        }
    }

    /// Returns the error prefix for runtime error messages (no -c:).
    /// For scripts: "$0: line N:" ; for stdin/interactive: "bash:"
    /// Error prefix for arithmetic errors — uses _BASH_SOURCE_FILE if set.
    /// Returns the context prefix for arithmetic error messages
    pub(super) fn arith_cmd_prefix(&self) -> &str {
        if self.arith_is_command {
            "((: "
        } else if self.arith_is_let {
            "let: "
        } else {
            ""
        }
    }

    pub(super) fn arith_error_prefix(&self) -> String {
        let name = self
            .vars
            .get("_BASH_SOURCE_FILE")
            .or_else(|| self.positional.first())
            .map(|s| s.as_str())
            .unwrap_or("bash");
        let lineno = self
            .vars
            .get("LINENO")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        if let Some(ctx) = &self.arith_context {
            format!("{}: line {}: {}", name, lineno, ctx)
        } else {
            format!("{}: line {}", name, lineno)
        }
    }

    /// Check if the first argument to a builtin is `--help`, and if so,
    /// print the help text for that builtin (matching bash's CHECK_HELPOPT behavior).
    /// Returns true if `--help` was handled.
    fn check_builtin_help(command_name: &str, args: &[String]) -> bool {
        if args.first().map(|s| s.as_str()) == Some("--help") {
            // Look up help entry for this builtin
            use crate::builtins::help_data::HELP_ENTRIES;
            if let Some(entry) = HELP_ENTRIES.iter().find(|e| e.name == command_name) {
                // Print in the same format as `help <builtin>`
                eprintln!("{}: {}", entry.name, entry.synopsis);
                for line in entry.long_help.lines() {
                    eprintln!("    {}", line);
                }
                return true;
            }
        }
        false
    }

    pub fn error_prefix(&self) -> String {
        let name = self
            .positional
            .first()
            .map(|s| s.as_str())
            .unwrap_or("bash");
        let lineno = self
            .vars
            .get("LINENO")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        if name == "bash" || name.is_empty() {
            if self.dash_c_mode && lineno > 0 {
                return format!("bash: line {}", lineno);
            }
            "bash".to_string()
        } else {
            format!("{}: line {}", name, lineno)
        }
    }

    /// Returns the error prefix for syntax/parse errors (includes -c: in -c mode).
    pub fn syntax_error_prefix(&self) -> String {
        let name = self
            .positional
            .first()
            .map(|s| s.as_str())
            .unwrap_or("bash");
        let lineno = self
            .vars
            .get("LINENO")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        if self.dash_c_mode {
            format!("{}: -c: line {}", name, lineno)
        } else if name == "bash" || name.is_empty() {
            "bash".to_string()
        } else {
            format!("{}: line {}", name, lineno)
        }
    }

    pub(super) fn get_opt_flags(&self) -> String {
        let option = |name: &str| self.shopt_options.get(name).copied().unwrap_or(false);
        [
            ('a', self.opt_allexport),
            ('e', self.opt_errexit),
            ('f', self.opt_noglob),
            ('h', self.opt_hashall),
            ('k', self.opt_keyword),
            ('m', self.opt_monitor),
            ('n', self.opt_noexec),
            ('u', self.opt_nounset),
            ('x', self.opt_xtrace),
            ('B', true),
            ('C', self.opt_noclobber),
            ('E', option("errtrace")),
            ('P', self.opt_physical),
            ('T', option("functrace")),
            ('c', self.dash_c_mode),
        ]
        .iter()
        .filter(|(_, set)| *set)
        .map(|(flag, _)| flag)
        .collect()
    }

    /// Update the SHELLOPTS variable to reflect current set -o options
    pub fn update_shellopts(&mut self) {
        let mut opts = Vec::new();
        if self.opt_allexport {
            opts.push("allexport");
        }
        opts.push("braceexpand"); // always on
        if self.opt_errexit {
            opts.push("errexit");
        }
        opts.push("hashall"); // always on
        opts.push("interactive-comments"); // always on
        if self.opt_keyword {
            opts.push("keyword");
        }
        if self.opt_noclobber {
            opts.push("noclobber");
        }
        if self.opt_noexec {
            opts.push("noexec");
        }
        if self.opt_noglob {
            opts.push("noglob");
        }
        if self.opt_nounset {
            opts.push("nounset");
        }
        if self.opt_physical {
            opts.push("physical");
        }
        if self.opt_pipefail {
            opts.push("pipefail");
        }
        if self.opt_posix {
            opts.push("posix");
        }
        if self.opt_xtrace {
            opts.push("xtrace");
        }
        self.vars.insert("SHELLOPTS".to_string(), opts.join(":"));

        // Also update BASHOPTS (shopt options)
        let mut bashopts = Vec::new();
        // Check explicitly tracked options
        if self.shopt_expand_aliases {
            bashopts.push("expand_aliases");
        }
        if self.shopt_extglob {
            bashopts.push("extglob");
        }
        if self.shopt_globstar {
            bashopts.push("globstar");
        }
        if self.shopt_inherit_errexit {
            bashopts.push("inherit_errexit");
        }
        if self.shopt_lastpipe {
            bashopts.push("lastpipe");
        }
        if self.shopt_nocasematch {
            bashopts.push("nocasematch");
        }
        if self.shopt_nullglob {
            bashopts.push("nullglob");
        }
        // Include default-on options
        bashopts.extend_from_slice(&[
            "checkwinsize",
            "cmdhist",
            "extquote",
            "globasciiranges",
            "globskipdots",
            "interactive_comments",
            "patsub_replacement",
            "promptvars",
            "sourcepath",
        ]);
        bashopts.sort();
        self.vars.insert("BASHOPTS".to_string(), bashopts.join(":"));
    }

    fn run_simple_command(&mut self, cmd: &SimpleCommand) -> i32 {
        // Set BASH_COMMAND to the source text before expansion
        // Don't overwrite during DEBUG or ERR trap execution
        if !self.in_debug_trap && self.in_trap_handler == 0 {
            let mut parts = Vec::new();
            for a in &cmd.assignments {
                if a.append {
                    parts.push(format!("{}+=...", a.name));
                } else {
                    match &a.value {
                        AssignValue::Scalar(w) => {
                            parts.push(format!(
                                "{}={}",
                                a.name,
                                crate::ast::word_to_xtrace_string(w)
                            ));
                        }
                        _ => parts.push(format!("{}=...", a.name)),
                    }
                }
            }
            for w in &cmd.words {
                parts.push(crate::ast::word_to_xtrace_string(w));
            }
            if !parts.is_empty() {
                self.vars
                    .insert("BASH_COMMAND".to_string(), parts.join(" "));
            }
        }

        // Run DEBUG trap before command execution (after BASH_COMMAND is set)
        self.run_debug_trap();

        let ifs = self
            .vars
            .get("IFS")
            .cloned()
            .unwrap_or_else(|| " \t\n".to_string());

        // set -k: identify keyword-looking words in the AST BEFORE expansion.
        // We hold these back so that if no command remains after expansion,
        // we can expand them AFTER prefix assignments are applied (bash semantics:
        // `HOME=/a/b/c $EMPTY a=$HOME` → a gets the NEW HOME value).
        let mut keyword_ast_words: Vec<&crate::ast::Word> = Vec::new();
        let mut non_keyword_ast_indices: Vec<usize> = Vec::new();
        if self.opt_keyword {
            for (idx, word) in cmd.words.iter().enumerate() {
                let raw = crate::ast::word_to_string(word);
                if let Some(eq) = raw.find('=')
                    && eq > 0
                    && raw[..eq]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && raw
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                {
                    keyword_ast_words.push(word);
                } else {
                    non_keyword_ast_indices.push(idx);
                }
            }
        }

        // Check if first word is an assignment builtin (for tilde expansion)
        let words_to_expand: Vec<(usize, &crate::ast::Word)> = if self.opt_keyword {
            non_keyword_ast_indices
                .iter()
                .map(|&i| (i, &cmd.words[i]))
                .collect()
        } else {
            cmd.words.iter().enumerate().collect()
        };
        // Cache the first word expansion to avoid expanding it twice (which would
        // duplicate side effects like nounset error messages).
        let first_word_idx = words_to_expand.first().map(|&(i, _)| i);
        let first_word_expanded: Option<Vec<String>> = words_to_expand
            .first()
            .map(|&(_, w)| self.expand_word_fields(w, &ifs));
        let is_assignment_builtin = first_word_expanded.as_ref().is_some_and(|fields| {
            fields.first().is_some_and(|name| {
                matches!(
                    name.as_str(),
                    "export" | "declare" | "typeset" | "local" | "readonly"
                )
            })
        });
        // Track whether any command word has an unquoted `[` — used by
        // read/printf -v to decide bracket matching (rfind vs first-]).
        // This mimics bash's W_ARRAYREF flag set during word expansion.
        let has_unquoted_arrayref = words_to_expand.iter().any(|(_, word)| {
            word.iter()
                .any(|part| matches!(part, crate::ast::WordPart::Literal(s) if s.contains('[')))
        });
        crate::expand::set_unquoted_arrayref(has_unquoted_arrayref);
        // Expand words, applying assignment-context tilde expansion where appropriate
        let mut expanded_words: Vec<String> = Vec::new();
        for (idx, word) in words_to_expand {
            // For assignment builtins, arguments with = should not be split
            let is_assign_arg = is_assignment_builtin && idx > 0 && {
                let raw = crate::ast::word_to_string(word);
                raw.contains('=') || raw.starts_with('-') || raw.starts_with('+')
            };
            // Use cached expansion for the first word to avoid duplicate side effects
            let fields = if Some(idx) == first_word_idx {
                if let Some(ref cached) = first_word_expanded {
                    cached.clone()
                } else if is_assign_arg {
                    vec![self.expand_word_single(word)]
                } else {
                    self.expand_word_fields(word, &ifs)
                }
            } else if is_assign_arg {
                vec![self.expand_word_single(word)]
            } else {
                self.expand_word_fields(word, &ifs)
            };
            // Check for silent incomplete comsub — suppress without error
            if fields
                .iter()
                .any(|f| f == "SILENT_COMSUB" || f.contains("SILENT_COMSUB"))
            {
                return 1;
            }
            // Check for incomplete funsub (${ ... } without terminator)
            if fields.iter().any(|f| f.contains("INCOMPLETE_FUNSUB")) {
                eprintln!(
                    "{}: unexpected EOF while looking for matching `}}'",
                    self.error_prefix()
                );
                return 1;
            }
            // Check for error incomplete comsub — suppress with error message
            if fields
                .iter()
                .any(|f| f == "INCOMPLETE_COMSUB" || f.contains("INCOMPLETE_COMSUB"))
            {
                if self.dash_c_mode {
                    // In -c mode, report as syntax error near ')' with source line
                    let prefix = self.syntax_error_prefix();
                    eprintln!("{}: syntax error near unexpected token `)'", prefix);
                    // Show the source line from the original -c input
                    if let Some(src) = self.vars.get("_BASH_C_STRING") {
                        let lineno: usize = self
                            .vars
                            .get("LINENO")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(1);
                        let line = src.lines().nth(lineno.saturating_sub(1)).unwrap_or(src);
                        eprintln!("{}: `{}'", prefix, line);
                    }
                } else {
                    let name = self
                        .vars
                        .get("_BASH_SOURCE_FILE")
                        .or_else(|| self.positional.first())
                        .map(|s| s.as_str())
                        .unwrap_or("bash");
                    let lineno = self.vars.get("LINENO").map(|s| s.as_str()).unwrap_or("0");
                    eprintln!(
                        "{}: command substitution: line {}: unexpected EOF while looking for matching `)'",
                        name, lineno
                    );
                }
                return 1;
            }
            // Check if this word has unquoted tilde (for assignment tilde expansion)
            let has_unquoted_tilde = word.iter().any(|p| {
                matches!(p, crate::ast::WordPart::Literal(s) if s.contains('~'))
                    || matches!(p, crate::ast::WordPart::Tilde(_))
            });
            let should_tilde_expand =
                has_unquoted_tilde && (is_assignment_builtin && idx > 0 || !self.opt_posix);
            if should_tilde_expand {
                for mut field in fields {
                    if let Some(eq_pos) = field.find('=') {
                        let val = &field[eq_pos + 1..];
                        let expanded = self.expand_assignment_tilde(val);
                        field = format!("{}={}", &field[..eq_pos], expanded);
                    }
                    expanded_words.push(field);
                }
            } else {
                expanded_words.extend(fields);
            }
        }

        // Drain non-fatal arithmetic errors during word expansion
        // (e.g. "not a valid identifier" from empty subscripts in $(( a[""]=25 ))).
        // These print an error message but do NOT affect exit status or abort
        // subshells — bash treats them as informational warnings.
        crate::expand::take_arith_nonfatal_error();

        // Check for arithmetic errors during word expansion (e.g., echo $(( 1/0 )))
        let had_nounset = crate::expand::take_nounset_error();
        if crate::expand::take_arith_error() {
            self.last_status = 1;
            // Nounset errors are always fatal (exit the shell/subshell)
            if had_nounset {
                std::process::exit(if self.dash_c_mode { 127 } else { 1 });
            }
            // In POSIX mode, expansion errors are fatal
            if self.opt_posix {
                std::process::exit(1);
            }
            // In subshells, arithmetic errors during expansion are fatal
            // (bash aborts the subshell process)
            let in_subshell = self
                .vars
                .get("BASH_SUBSHELL")
                .and_then(|v| v.parse::<i32>().ok())
                .unwrap_or(0)
                > 0;
            if in_subshell {
                std::process::exit(1);
            }
            // Signal that subsequent commands on the same line should be
            // skipped (matching bash's DISCARD longjmp behavior).
            if let Some(lineno) = self
                .vars
                .get("LINENO")
                .and_then(|s| s.parse::<usize>().ok())
            {
                self.expansion_error_line = Some(lineno);
            }
            return 1;
        }

        // Check for incomplete comsub in assignment values
        for assign in &cmd.assignments {
            let incomplete_line = match &assign.value {
                AssignValue::Scalar(w) => w.iter().find_map(|p| match p {
                    crate::ast::WordPart::CommandSub(s) => s
                        .strip_prefix("\x00INCOMPLETE_COMSUB:")
                        .and_then(|n| n.parse::<usize>().ok()),
                    crate::ast::WordPart::FunSub(s) | crate::ast::WordPart::ValueSub(s) => {
                        s.strip_prefix("\x00INCOMPLETE_FUNSUB").map(|_| 0)
                    }
                    _ => None,
                }),
                _ => None,
            };
            if let Some(eof_line) = incomplete_line {
                let name = self
                    .vars
                    .get("_BASH_SOURCE_FILE")
                    .or_else(|| self.positional.first())
                    .map(|s| s.as_str())
                    .unwrap_or("bash");
                // Determine whether the incomplete marker was a funsub or comsub
                let is_funsub = match &assign.value {
                    AssignValue::Scalar(w) => w.iter().any(|p| {
                        matches!(
                            p,
                            crate::ast::WordPart::FunSub(s) | crate::ast::WordPart::ValueSub(s)
                            if s.starts_with("\x00INCOMPLETE_FUNSUB")
                        )
                    }),
                    _ => false,
                };
                if is_funsub {
                    eprintln!(
                        "{}: unexpected EOF while looking for matching `}}'",
                        self.error_prefix()
                    );
                } else {
                    eprintln!(
                        "{}: line {}: unexpected EOF while looking for matching `)'",
                        name, eof_line
                    );
                }
                return 2;
            }
        }

        // Handle assignments
        let saved_last_status = self.last_status;

        // set -k: we already separated keyword-looking words from the AST
        // before expansion.  Now we know whether a real command remains.
        // If no command remains, expand keyword words AFTER prefix assignments
        // so that e.g. `HOME=/a/b/c $EMPTY a=$HOME` expands $HOME to the new
        // value.  If a command remains, expand them now (before the command runs)
        // as temporary env.
        let mut keyword_assigns: Vec<(String, String)> = Vec::new();
        // We defer keyword expansion for the no-command case below.

        // Now we know whether there is a real command.  Permanently execute
        // prefix assignments only when there is NO command word left.
        if !cmd.assignments.is_empty() {
            for assign in &cmd.assignments {
                if expanded_words.is_empty() {
                    // Trace assignment
                    if self.opt_xtrace {
                        match &assign.value {
                            AssignValue::Array(elems) => {
                                let items: Vec<String> = elems
                                    .iter()
                                    .map(|e| crate::ast::word_to_xtrace_string(&e.value))
                                    .collect();
                                if assign.append {
                                    self.xtrace_write(&format!(
                                        "+ {}+=({})",
                                        assign.name,
                                        items.join(" ")
                                    ));
                                } else {
                                    self.xtrace_write(&format!(
                                        "+ {}=({})",
                                        assign.name,
                                        items.join(" ")
                                    ));
                                }
                            }
                            _ => {
                                let val = match &assign.value {
                                    AssignValue::Scalar(w) => self.expand_word_single(w),
                                    AssignValue::None => String::new(),
                                    _ => unreachable!(),
                                };
                                let qval = xtrace_quote(&val);
                                if assign.append {
                                    self.xtrace_write(&format!("+ {}+={}", assign.name, qval));
                                } else {
                                    self.xtrace_write(&format!("+ {}={}", assign.name, qval));
                                }
                            }
                        }
                    }
                    self.execute_assignment(assign);
                    // Check for arithmetic errors (e.g., declare -i i; i=0#4)
                    // In subshells, arithmetic errors during assignment are fatal
                    // (bash aborts the subshell).  In the main shell, just set
                    // exit status 1 and continue.
                    if crate::expand::take_arith_error() {
                        self.last_status = 1;
                        let in_subshell = self
                            .vars
                            .get("BASH_SUBSHELL")
                            .and_then(|v| v.parse::<i32>().ok())
                            .unwrap_or(0)
                            > 0;
                        if in_subshell {
                            std::process::exit(1);
                        }
                        // Signal that subsequent commands on the same line should be
                        // skipped (matching bash's DISCARD longjmp behavior).
                        if let Some(lineno) = self
                            .vars
                            .get("LINENO")
                            .and_then(|s| s.parse::<usize>().ok())
                        {
                            self.expansion_error_line = Some(lineno);
                        }
                        return 1;
                    }
                }
            }
        }

        if expanded_words.is_empty() {
            // No command — expand keyword AST words NOW, after prefix
            // assignments have been applied, so their values reflect the
            // new environment (e.g. a=$HOME sees the prefix HOME=/a/b/c).
            if self.opt_keyword {
                for kw_word in &keyword_ast_words {
                    let expanded = self.expand_word_single(kw_word);
                    if let Some(eq) = expanded.find('=') {
                        let name = &expanded[..eq];
                        let value = &expanded[eq + 1..];
                        self.set_var(name, value.to_string());
                    }
                }
            }
            // No command words — apply redirections for null commands (e.g., `> file`)
            if !cmd.redirections.is_empty() {
                match self.setup_redirections(&cmd.redirections) {
                    Ok(saved_fds) => {
                        self.restore_redirections(saved_fds);
                    }
                    Err(e) => {
                        if !e.is_empty() {
                            eprintln!("{}: {}", self.error_prefix(), e);
                        }
                        return 1;
                    }
                }
            }
            // For assignment-only commands, return the status of the last
            // command substitution (if any), not 0.
            // If no command substitution ran, last_status is unchanged from
            // before the assignment — return 0 for simple assignments.
            return if self.last_status != saved_last_status {
                self.last_status
            } else {
                0
            };
        }

        // Trace
        if self.opt_xtrace {
            // Trace prefix assignments on separate lines
            for assign in &cmd.assignments {
                let val = match &assign.value {
                    AssignValue::Scalar(w) => self.expand_word_single(w),
                    AssignValue::Array(_) => String::new(),
                    AssignValue::None => String::new(),
                };
                let qval = xtrace_quote(&val);
                if assign.append {
                    self.xtrace_write(&format!("+ {}+={}", assign.name, qval));
                } else {
                    self.xtrace_write(&format!("+ {}={}", assign.name, qval));
                }
            }
            let quoted: Vec<String> = expanded_words.iter().map(|w| xtrace_quote(w)).collect();
            self.xtrace_write(&format!("+ {}", quoted.join(" ")));
        }

        if let Some(last) = expanded_words.last() {
            self.vars.insert("_".to_string(), last.clone());
        }

        // Update $! if a process substitution was created during expansion
        if let Some(pid) = crate::expand::take_last_procsub_pid() {
            self.last_bg_pid = pid;
            self.vars.insert("!".to_string(), pid.to_string());
        }

        let command_name = &expanded_words[0];
        let args = &expanded_words[1..];

        // Set up redirections
        let saved_fds = match self.setup_redirections(&cmd.redirections) {
            Ok(fds) => fds,
            Err(e) => {
                if !e.is_empty() {
                    eprintln!("{}: {}", self.error_prefix(), e);
                }
                return 1;
            }
        };

        // Close procsub fds created during redirect expansion (e.g., heredoc
        // bodies with ${var#<(cmd)}). These aren't referenced in expanded_words.
        #[cfg(unix)]
        {
            let redir_fds = crate::expand::take_procsub_fds_not_in(&expanded_words);
            for fd in redir_fds {
                nix::unistd::close(fd).ok();
            }
        }

        // Check for function (but in POSIX mode, special builtins take precedence)
        let is_posix_special_builtin = self.opt_posix
            && matches!(
                command_name.as_str(),
                ":" | "break"
                    | "."
                    | "source"
                    | "continue"
                    | "eval"
                    | "exec"
                    | "exit"
                    | "export"
                    | "readonly"
                    | "return"
                    | "set"
                    | "shift"
                    | "times"
                    | "trap"
                    | "unset"
            );
        // set -k: expand keyword AST words now (with command context) and
        // temporarily apply them (save/restore around command execution).
        if self.opt_keyword {
            for kw_word in &keyword_ast_words {
                let expanded = self.expand_word_single(kw_word);
                if let Some(eq) = expanded.find('=')
                    && eq > 0
                    && expanded[..eq]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && expanded
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                {
                    let name = &expanded[..eq];
                    let value = &expanded[eq + 1..];
                    keyword_assigns.push((name.to_string(), value.to_string()));
                }
            }
        }
        let keyword_saves: Vec<(String, Option<String>, Option<String>)> = keyword_assigns
            .iter()
            .map(|(name, value)| {
                let resolved = self.resolve_nameref(name);
                let old_var = self.vars.get(&resolved).cloned();
                let old_export = self.exports.get(&resolved).cloned();
                self.vars.insert(resolved.clone(), value.clone());
                self.exports.insert(resolved.clone(), value.clone());
                unsafe { std::env::set_var(&resolved, value) };
                (resolved, old_var, old_export)
            })
            .collect();

        let status = if !is_posix_special_builtin
            && let Some(func_body) = self.functions.get(command_name).cloned()
        {
            // Apply prefix assignments temporarily for function calls
            // Save: (resolved_name, set_value, old_var, old_export)
            // Resolve namerefs so that `foo=two eval ...` where foo is a
            // nameref to bar temporarily sets bar=two.
            //
            // Validate prefix assignment names first: subscripted names like
            // `var[0]=X` are not valid as temporary environment variables.
            // Bash rejects them with "not a valid identifier".
            for a in &cmd.assignments {
                if a.name.contains('[') {
                    eprintln!(
                        "{}: `{}': not a valid identifier",
                        self.error_prefix(),
                        a.name
                    );
                }
            }
            #[allow(clippy::type_complexity)]
            let prefix_saves: Vec<(
                String,
                String,
                Option<String>,
                Option<String>,
                bool,
                bool,
                bool,
            )> = cmd
                .assignments
                .iter()
                .filter(|a| !a.name.contains('['))
                .map(|a| {
                    let resolved = self.resolve_nameref(&a.name);
                    let v = match &a.value {
                        AssignValue::Scalar(w) => self.expand_word_single(w),
                        _ => String::new(),
                    };
                    let old_var = self.vars.get(&resolved).cloned();
                    let old_export = self.exports.get(&resolved).cloned();
                    let old_readonly = self.readonly_vars.contains(&resolved);
                    let old_integer = self.integer_vars.contains(&resolved);
                    let old_declared_unset = self.declared_unset.contains(&resolved);
                    let final_val = if a.append {
                        if self.integer_vars.contains(&resolved) {
                            let existing = self.eval_arith_expr(old_var.as_deref().unwrap_or("0"));
                            let addend = self.eval_arith_expr(&v);
                            (existing + addend).to_string()
                        } else {
                            let existing = old_var.as_deref().unwrap_or("");
                            format!("{}{}", existing, v)
                        }
                    } else {
                        v
                    };
                    if !resolved.is_empty() {
                        self.vars.insert(resolved.clone(), final_val.clone());
                        // Export prefix assignments so printenv/child processes see them
                        self.exports.insert(resolved.clone(), final_val.clone());
                        unsafe { std::env::set_var(&resolved, &final_val) };
                    }
                    (
                        resolved,
                        final_val,
                        old_var,
                        old_export,
                        old_readonly,
                        old_integer,
                        old_declared_unset,
                    )
                })
                .collect();

            // Track which variables were set as temp env prefixes so that
            // `local VAR` (no `=`) inside the function inherits the value
            // instead of becoming declared-but-unset.
            let old_temp_env = std::mem::take(&mut self.temp_env_vars);
            for (k, _, _, _, _, _, _) in &prefix_saves {
                if !k.is_empty() {
                    self.temp_env_vars.insert(k.clone());
                }
            }

            let result = self.run_function(&func_body, command_name, args);

            // Restore previous temp_env_vars
            self.temp_env_vars = old_temp_env;

            // Restore prefix assignments (vars + exports + attributes)
            for (k, set_val, old_var, old_export, old_readonly, old_integer, old_declared_unset) in
                &prefix_saves
            {
                // In POSIX mode, if the variable was modified inside the function
                // (e.g., by special builtin prefix assignments that persist),
                // don't restore it
                if self.opt_posix {
                    let current = self.vars.get(k).cloned();
                    if current.as_deref() != Some(set_val.as_str()) {
                        continue; // variable was changed inside function, keep the change
                    }
                }
                if k.is_empty() {
                    continue;
                }
                match old_var {
                    Some(v) => {
                        self.vars.insert(k.clone(), v.clone());
                    }
                    None => {
                        self.vars.remove(k);
                    }
                }
                match old_export {
                    Some(v) => {
                        self.exports.insert(k.clone(), v.clone());
                        unsafe { std::env::set_var(k, v) };
                    }
                    None => {
                        self.exports.remove(k);
                        if !k.is_empty() {
                            unsafe { std::env::remove_var(k) };
                        }
                    }
                }
                // Restore variable attributes that may have been changed
                // inside the function (e.g., `readonly` applied to a temp
                // env variable should be undone when the function returns
                // in non-POSIX mode).
                if *old_readonly {
                    self.readonly_vars.insert(k.clone());
                } else {
                    self.readonly_vars.remove(k);
                }
                if *old_integer {
                    self.integer_vars.insert(k.clone());
                } else {
                    self.integer_vars.remove(k);
                }
                if *old_declared_unset {
                    self.declared_unset.insert(k.clone());
                } else {
                    self.declared_unset.remove(k);
                }
            }
            result
        } else if let Some(builtin) = self
            .builtins
            .get(command_name.as_str())
            .copied()
            .filter(|_| !self.disabled_builtins.contains(command_name.as_str()))
        {
            // For assignment builtins (readonly, export, declare, local), handle
            // compound array assignments: name=(val) — perform the assignment and
            // pass just the name to the builtin (bash parser-level assignment behavior)
            let is_assign_builtin = matches!(
                command_name.as_str(),
                "readonly" | "export" | "declare" | "typeset" | "local"
            );
            if is_assign_builtin {
                // Check if -a flag is present (affects error prefix for readonly errors)
                let has_array_flag = args
                    .iter()
                    .any(|a| a.starts_with('-') && a.len() > 1 && a.contains('a'));
                let has_assoc_flag = args
                    .iter()
                    .any(|a| a.starts_with('-') && a.len() > 1 && a.contains('A'));
                // Check if -g flag is present — when set, compound assignments
                // should NOT create local variables (they target the global scope).
                let has_global_flag = args
                    .iter()
                    .any(|a| a.starts_with('-') && a.len() > 1 && a.contains('g'));
                // Check case-modification flags for compound array assignments
                let has_uppercase_flag = args
                    .iter()
                    .any(|a| a.starts_with('-') && a.len() > 1 && a.contains('u'));
                let has_lowercase_flag = args
                    .iter()
                    .any(|a| a.starts_with('-') && a.len() > 1 && a.contains('l'));
                let has_capitalize_flag = args
                    .iter()
                    .any(|a| a.starts_with('-') && a.len() > 1 && a.contains('c'));
                // Check if -i flag is present (integer attribute — affects
                // compound assignment element evaluation)
                let has_integer_flag = args
                    .iter()
                    .any(|a| a.starts_with('-') && a.len() > 1 && a.contains('i'));
                // Check if -n (nameref) flag is present — when set, compound
                // assignment syntax like `declare -n array='(one two three)'`
                // should NOT be pre-processed as an array assignment. Instead,
                // the whole value `(one two three)` is passed to the builtin
                // as the nameref target (which will fail validation there).
                let has_nameref_flag = args.iter().any(|a| {
                    a.starts_with('-') && a.len() > 1 && !a.contains('=') && a.contains('n')
                });

                let mut new_args = Vec::new();
                let mut modified = false;
                for (arg_idx, arg) in args.iter().enumerate() {
                    // Check for name=(value) pattern from inline array parsing
                    // Only if the original word had unquoted array syntax (not from 'name=(val)')
                    // and NOT from variable/command expansion (e.g., declare e=$y where y="(abc)")
                    let word_idx = arg_idx + 1; // skip command name
                    // Check if the '(' after '=' was literally in the source code (not from expansion).
                    // When the parser handles `e=(one two three)`, it embeds the '(' into a Literal
                    // word part. When it handles `e=$y`, the value comes from Variable expansion
                    // and '(' is NOT in the literal parts.
                    let mut paren_from_single_quote = false;
                    let has_literal_paren = word_idx < cmd.words.len() && {
                        let word = &cmd.words[word_idx];
                        // Walk through literal parts to find '=' then check if '(' follows
                        let mut found_eq = false;
                        let mut eq_at_end = false; // '=' was at end of literal, need to check next part
                        let mut result = false;
                        for part in word.iter() {
                            if let WordPart::Literal(s) = part {
                                if !found_eq {
                                    if let Some(eq_idx) = s.find('=') {
                                        found_eq = true;
                                        // Check what's after '=' in this same literal
                                        let after_eq = &s[eq_idx + 1..];
                                        let after_eq =
                                            after_eq.strip_prefix('+').unwrap_or(after_eq);
                                        if after_eq.starts_with('(') {
                                            result = true;
                                        } else if after_eq.is_empty() {
                                            // '=' at end of this literal — check next part
                                            eq_at_end = true;
                                            continue;
                                        }
                                    }
                                } else if eq_at_end && s.starts_with('(') {
                                    // Literal '(' immediately after '=' from previous part
                                    result = true;
                                }
                            }
                            // Also check SingleQuoted content starting with '(' after '='
                            // This handles `declare -a f='("${d[@]}")'` where the '(' is
                            // inside a single-quoted string that follows '='.
                            if let WordPart::SingleQuoted(s) = part
                                && eq_at_end
                                && s.starts_with('(')
                            {
                                result = true;
                                paren_from_single_quote = true;
                            }
                            // If we found '=' and haven't yet confirmed a literal '(',
                            // and this isn't the part where we just found '=' at the end,
                            // then the '(' came from expansion — stop looking
                            if found_eq && !result && !eq_at_end {
                                break;
                            }
                            // After checking the part following eq_at_end, stop
                            if found_eq && eq_at_end && !result {
                                break;
                            }
                            if result {
                                break;
                            }
                        }
                        result
                    };
                    // Allow compound assignment when the '(' is literally in the
                    // source code.  There are three sub-cases:
                    //
                    // 1. '(' is a plain Literal (not from single quotes) — always
                    //    allow, even if the word also contains double-quoted parts
                    //    (e.g. `local a=("${!1}")`).  The is_quoted_arg guard is
                    //    irrelevant here because we verified via has_literal_paren
                    //    that the '(' itself is source-level, not from expansion.
                    //
                    // 2. '(' came from a single-quoted part (e.g. declare -a
                    //    f='("${d[@]}")') — treat as compound assignment if
                    //    -a or -A flag is present, OR if the variable is already
                    //    an array/assoc (bash behavior: `declare -a a; declare a='(1 2 3)'`
                    //    treats the value as compound because `a` is already an array,
                    //    but `export r='(5)'` without -a and not already an array

                    // Bash 5.3 deprecation warning: when a subscripted variable name
                    // has a quoted compound assignment value (e.g. `declare a[1]='(var)'`),
                    // warn about deprecated syntax.  Only warn when the variable is
                    // NOT already an array and no -a/-A flag is present — if the
                    // variable is already an array (or being declared as one), the
                    // quoted compound value is treated as a scalar assignment to the
                    // subscripted element, which is not deprecated.
                    if paren_from_single_quote
                        && !has_array_flag
                        && !has_assoc_flag
                        && let Some(eq_pos) = arg.find('=')
                    {
                        let lhs = &arg[..eq_pos];
                        if lhs.contains('[') && lhs.contains(']') {
                            // Extract the base variable name (before '[')
                            let base_for_warn = lhs.split('[').next().unwrap_or(lhs);
                            let resolved_for_warn = self.resolve_nameref(base_for_warn);
                            let already_array = self.arrays.contains_key(&resolved_for_warn)
                                || self.assoc_arrays.contains_key(&resolved_for_warn);
                            if !already_array {
                                let rhs = &arg[eq_pos + 1..];
                                let trimmed_rhs = rhs.trim();
                                if trimmed_rhs.starts_with('(') && trimmed_rhs.ends_with(')') {
                                    eprintln!(
                                        "{}: warning: {}={}: quoted compound array assignment deprecated",
                                        self.error_prefix(),
                                        lhs,
                                        trimmed_rhs
                                    );
                                }
                            }
                        }
                    }
                    //    is scalar assignment).
                    //
                    // 3. '(' came from expansion (has_literal_paren is false) —
                    //    never treat as compound assignment.
                    //
                    // For case 2, we need to peek at the variable name to check
                    // if it's already an array.
                    // Only declare/typeset/local trigger compound re-parsing
                    // when the variable is already an array.  export/readonly
                    // should NOT — e.g. `export r='(5)'` on an existing array
                    // assigns the literal string "(5)" to element [0].
                    let is_declare_family =
                        matches!(command_name.as_str(), "declare" | "typeset" | "local");
                    let var_already_array = if paren_from_single_quote && is_declare_family {
                        if let Some(eq_pos) = arg.find('=') {
                            let peek_name = &arg[..eq_pos];
                            self.arrays.contains_key(peek_name)
                                || self.assoc_arrays.contains_key(peek_name)
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if has_literal_paren
                        && (!has_nameref_flag || !paren_from_single_quote)
                        && (!paren_from_single_quote
                            || has_array_flag
                            || has_assoc_flag
                            || var_already_array)
                        && let Some(eq_pos) = arg.find('=')
                    {
                        let raw_name = &arg[..eq_pos];
                        // Handle += compound assignments: strip trailing '+'
                        let (name, is_append) = if let Some(stripped) = raw_name.strip_suffix('+') {
                            (stripped, true)
                        } else {
                            (raw_name, false)
                        };
                        let value = &arg[eq_pos + 1..];
                        if value.starts_with('(')
                            && value.ends_with(')')
                            && !name.is_empty()
                            && name.chars().all(|c| c.is_alphanumeric() || c == '_')
                            && !name.starts_with(|c: char| c.is_ascii_digit())
                        {
                            // When the variable is a nameref (and -n flag is NOT
                            // being set), resolve through the nameref so the
                            // compound assignment targets the nameref's target.
                            // e.g. `declare -n ref=var; declare ref=(X)` should
                            // create `var` as indexed array, not `ref`.
                            //
                            // When -g is set, use the GLOBAL scope's nameref
                            // (saved in local_scopes) instead of the local one.
                            // e.g. `declare -n ref=foo` (global); inside function
                            // `declare -n ref=var; declare -g ref=(X)` should
                            // resolve through the GLOBAL ref→foo, not local ref→var.
                            let resolved_through_nameref = if !has_nameref_flag
                                && self.namerefs.contains_key(name)
                            {
                                if has_global_flag && !self.local_scopes.is_empty() {
                                    // Look for the saved nameref in outer scopes
                                    // (the global value before it was localized).
                                    self.local_scopes
                                        .iter()
                                        .find_map(|s| s.get(name).and_then(|sv| sv.nameref.clone()))
                                        .and_then(|t| if t.is_empty() { None } else { Some(t) })
                                } else {
                                    Some(self.resolve_nameref(name))
                                }
                            } else if !has_nameref_flag && has_global_flag {
                                // No local nameref, but -g is set — check if
                                // a global nameref was saved in scopes.
                                self.local_scopes
                                    .iter()
                                    .find_map(|s| s.get(name).and_then(|sv| sv.nameref.clone()))
                                    .and_then(|t| if t.is_empty() { None } else { Some(t) })
                            } else {
                                None
                            };
                            let assign_target = resolved_through_nameref.as_deref().unwrap_or(name);
                            // Reject compound assignment through subscripted
                            // nameref targets (e.g. ref→XXX[0])
                            if let Some(ref target) = resolved_through_nameref
                                && target.contains('[')
                                && target.ends_with(']')
                            {
                                eprintln!(
                                    "{}: `{}': not a valid identifier",
                                    self.error_prefix(),
                                    target
                                );
                                self.last_status = 1;
                                new_args.push(name.to_string());
                                modified = true;
                                continue;
                            }
                            // For local/declare in function context, save the
                            // old value BEFORE we overwrite the array.  The
                            // builtin_local call later will see the name
                            // without '=' and call declare_local again, but
                            // that's a no-op because the scope already has it.
                            let make_local_here =
                                matches!(command_name.as_str(), "local" | "declare" | "typeset")
                                    && !self.local_scopes.is_empty()
                                    && !has_global_flag;
                            // For += with localvar_inherit, snapshot the
                            // inherited array/assoc BEFORE declare_local
                            // saves and potentially clears it, so that we
                            // can start the append from the inherited state.
                            let inherit_enabled =
                                *self.shopt_options.get("localvar_inherit").unwrap_or(&false);
                            let inherited_arr = if is_append && make_local_here && inherit_enabled {
                                self.arrays.get(assign_target).cloned()
                            } else {
                                None
                            };
                            let inherited_assoc = if is_append && make_local_here && inherit_enabled
                            {
                                self.assoc_arrays.get(assign_target).cloned()
                            } else {
                                None
                            };
                            let inherited_scalar =
                                if is_append && make_local_here && inherit_enabled {
                                    self.vars.get(assign_target).cloned()
                                } else {
                                    None
                                };
                            // Check readonly BEFORE declare_local removes the
                            // readonly flag.  This ensures `local qux=(one two)`
                            // when qux is globally readonly still errors.
                            // Use scope-aware check: allow shadowing when readonly
                            // comes from an outer function scope (not global, not
                            // current scope).  Same logic as builtin_local.
                            let is_readonly_blocking = if self.readonly_vars.contains(assign_target)
                            {
                                let in_current_scope = self
                                    .local_scopes
                                    .last()
                                    .is_some_and(|s| s.contains_key(assign_target));
                                let in_any_outer_scope = self.local_scopes.len() >= 2
                                    && self.local_scopes[..self.local_scopes.len() - 1]
                                        .iter()
                                        .any(|s| s.contains_key(assign_target));
                                if in_current_scope {
                                    // Already declared local in THIS function and readonly → error
                                    true
                                } else if in_any_outer_scope {
                                    // Readonly from an outer function scope → allow shadowing
                                    false
                                } else {
                                    // Globally readonly (not in any local scope) → error
                                    true
                                }
                            } else {
                                false
                            };
                            if make_local_here && !is_readonly_blocking {
                                self.declare_local(name);
                                // When assigning through a nameref, also
                                // declare_local the target so it gets
                                // saved/restored on scope exit.
                                if assign_target != name {
                                    self.declare_local(assign_target);
                                }
                            }
                            // Perform the array assignment
                            if is_readonly_blocking {
                                if paren_from_single_quote && has_array_flag {
                                    // Quoted compound like `readonly -a r='(7)'`
                                    // uses builtin name as error context (bash behavior)
                                    eprintln!(
                                        "{}: {}: {}: readonly variable",
                                        self.error_prefix(),
                                        command_name,
                                        assign_target
                                    );
                                } else if !paren_from_single_quote && has_array_flag {
                                    // Unquoted compound assignment like `readonly -a r=(6)`
                                    // uses function name as error context (bash behavior)
                                    if let Some(fname) = self.func_names.last() {
                                        eprintln!(
                                            "{}: {}: {}: readonly variable",
                                            self.error_prefix(),
                                            fname,
                                            assign_target
                                        );
                                    } else {
                                        eprintln!(
                                            "{}: {}: readonly variable",
                                            self.error_prefix(),
                                            assign_target
                                        );
                                    }
                                } else {
                                    // No -a flag: just `name: readonly variable`
                                    eprintln!(
                                        "{}: {}: readonly variable",
                                        self.error_prefix(),
                                        assign_target
                                    );
                                }
                                self.last_status = 1;
                                // For `local` compound assignments that hit readonly,
                                // push the bare name so builtin_local can also report
                                // its own error (bash prints two errors:
                                // "qux: readonly variable" + "local: qux: readonly variable").
                                // Since we skipped declare_local above, the readonly
                                // flag is still set and builtin_local will see it.
                                if make_local_here && matches!(command_name.as_str(), "local") {
                                    new_args.push(name.to_string());
                                    modified = true;
                                    continue;
                                }
                                // For declare/typeset (not local): fall through to
                                // push bare name below, matching old behavior where
                                // only ONE error is printed (from commands.rs).
                            } else if has_array_flag
                                && self.assoc_arrays.contains_key(assign_target)
                            {
                                // Cannot convert associative to indexed array.
                                // Don't perform the compound assignment — just
                                // push the bare name so the builtin can report
                                // the error and apply any other flags.
                                new_args.push(name.to_string());
                                modified = true;
                                continue;
                            } else if has_assoc_flag && self.arrays.contains_key(assign_target) {
                                // Cannot convert indexed to associative array.
                                // For LOCAL declarations (not -g), bash prints an
                                // error with the function name as context (e.g.
                                // "f: var: cannot convert ...") in addition to
                                // the builtin's own error later.  For -g (global),
                                // only the builtin prints the error.
                                if make_local_here && let Some(func) = self.func_names.last() {
                                    eprintln!(
                                        "{}: {}: {}: cannot convert indexed to associative array",
                                        self.error_prefix(),
                                        func,
                                        name
                                    );
                                }
                                // Push the bare name so the builtin can report
                                // the error and apply any other flags.
                                new_args.push(name.to_string());
                                modified = true;
                                continue;
                            } else if has_assoc_flag
                                || (!has_array_flag
                                    && self.assoc_arrays.contains_key(assign_target))
                            {
                                // When the compound value came from single quotes
                                // and contains $/ `, defer to the builtin so that
                                // earlier scalar assignments in the same command
                                // are visible during expansion.
                                let needs_deferred_expand = paren_from_single_quote
                                    && value.len() > 2
                                    && value.starts_with('(')
                                    && value.ends_with(')')
                                    && (value.contains('$') || value.contains('`'));
                                if needs_deferred_expand {
                                    // Pass the full arg through to the builtin
                                    new_args.push(arg.clone());
                                    modified = true;
                                    continue;
                                }
                                // Bash uses different hash bucket counts depending
                                // on how the assoc array is created:
                                // - 1024 (ASSOC_HASH_BUCKETS) for brand-new assoc
                                //   variables (make_new_assoc_variable)
                                // - 128 (DEFAULT_HASH_BUCKETS) when converting an
                                //   existing scalar/array to assoc
                                //   (convert_var_to_assoc → assoc_create(0))
                                // - existing nbuckets when re-assigning to an
                                //   already-assoc variable (bash flushes & reuses
                                //   the same hash table)
                                let nbuckets = if has_global_flag && !self.local_scopes.is_empty() {
                                    // For -g: check saved scope state for the
                                    // variable's type at global scope.
                                    let saved_is_assoc = self
                                        .local_scopes
                                        .iter()
                                        .find_map(|s| s.get(assign_target))
                                        .is_some_and(|sv| sv.assoc.is_some());
                                    let saved_is_scalar_or_array = self
                                        .local_scopes
                                        .iter()
                                        .find_map(|s| s.get(assign_target))
                                        .is_some_and(|sv| {
                                            sv.scalar.is_some() || sv.array.is_some()
                                        });
                                    if saved_is_assoc {
                                        // Re-assignment: use saved assoc's bucket count
                                        self.local_scopes
                                            .iter()
                                            .find_map(|s| s.get(assign_target))
                                            .and_then(|sv| sv.assoc.as_ref().map(|a| a.nbuckets()))
                                            .unwrap_or(1024)
                                    } else if saved_is_scalar_or_array
                                        || self.vars.contains_key(assign_target)
                                        || self.arrays.contains_key(assign_target)
                                    {
                                        128 // conversion from scalar/array
                                    } else {
                                        1024 // brand new
                                    }
                                } else if let Some(existing) = self.assoc_arrays.get(assign_target)
                                {
                                    existing.nbuckets() // re-assignment: keep existing bucket count
                                } else if self.vars.contains_key(assign_target)
                                    || self.arrays.contains_key(assign_target)
                                {
                                    128 // conversion from scalar/array
                                } else {
                                    1024 // brand new
                                };
                                let map = crate::builtins::parse_assoc_literal_with_buckets(
                                    value, nbuckets,
                                );
                                if has_global_flag
                                    && !self.local_scopes.is_empty()
                                    && self
                                        .local_scopes
                                        .iter()
                                        .any(|s| s.contains_key(assign_target))
                                {
                                    self.set_global_assoc(assign_target, map);
                                } else {
                                    if is_append {
                                        if let Some(mut existing) = inherited_assoc.clone() {
                                            for (k, v) in map.iter() {
                                                existing.insert(k.clone(), v.clone());
                                            }
                                            self.assoc_arrays
                                                .insert(assign_target.to_string(), existing);
                                        } else {
                                            self.assoc_arrays
                                                .insert(assign_target.to_string(), map);
                                        }
                                    } else {
                                        self.assoc_arrays.insert(assign_target.to_string(), map);
                                    }
                                    // An explicit compound assignment (even empty)
                                    // means the variable is no longer declared-but-unset.
                                    self.declared_unset.remove(assign_target);
                                }
                            } else {
                                // Check if the compound value came from a
                                // single-quoted word part AND contains shell
                                // expansions ($, `).  In that case, defer to the
                                // builtin so that earlier scalar assignments in
                                // the same declare command are visible during
                                // expansion (e.g. declare -a a=$x d='($a)' —
                                // $a must see the value from a=$x).
                                let needs_reexpand = paren_from_single_quote
                                    && value.len() > 2
                                    && value.starts_with('(')
                                    && value.ends_with(')')
                                    && (value.contains('$') || value.contains('`'));
                                if needs_reexpand {
                                    // Pass the full arg through to the builtin
                                    // for deferred expansion.
                                    new_args.push(arg.clone());
                                    modified = true;
                                    continue;
                                } else {
                                    // Re-expand compound assignment elements
                                    // from the original word parts so that
                                    // "$@"-like splitting (from "${!ref}" where
                                    // ref=arr[@]) produces separate array
                                    // elements.  Extract the word parts between
                                    // Literal("(") and Literal(")") and expand
                                    // them with expand_word_fields.
                                    let mut used_word_expand = false;
                                    if word_idx < cmd.words.len() {
                                        let orig_word = &cmd.words[word_idx];
                                        // Find the index of the Literal("(") part
                                        let paren_start = orig_word.iter().position(
                                            |p| matches!(p, WordPart::Literal(s) if s == "("),
                                        );
                                        // Find the index of the last Literal(")") part
                                        let paren_end = orig_word.iter().rposition(
                                            |p| matches!(p, WordPart::Literal(s) if s == ")"),
                                        );
                                        if let (Some(start), Some(end)) = (paren_start, paren_end)
                                            && end > start
                                        {
                                            let inner_parts = &orig_word[start + 1..end];
                                            // Always use word expansion when we have original
                                            // word parts — this ensures glob expansion, variable
                                            // expansion, tilde expansion, etc. all work for
                                            // `declare -a x=(*)` and similar constructs.
                                            if !inner_parts.is_empty() {
                                                let ifs = self
                                                    .vars
                                                    .get("IFS")
                                                    .cloned()
                                                    .unwrap_or_else(|| " \t\n".to_string());
                                                // Split on \x1F element separators first
                                                // (from parser's array element embedding),
                                                // then expand each sub-element.
                                                let mut elements: Vec<Vec<&WordPart>> =
                                                    vec![vec![]];
                                                for part in inner_parts {
                                                    if let WordPart::Literal(s) = part
                                                        && s.contains('\x1F')
                                                    {
                                                        // Split this literal on \x1F
                                                        let pieces: Vec<&str> =
                                                            s.split('\x1F').collect();
                                                        for (pi, _piece) in
                                                            pieces.iter().enumerate()
                                                        {
                                                            if pi > 0 {
                                                                elements.push(vec![]);
                                                            }
                                                        }
                                                        continue;
                                                    }
                                                    elements.last_mut().unwrap().push(part);
                                                }
                                                let mut arr: Vec<Option<String>> = if is_append
                                                    && inherited_arr.is_some()
                                                {
                                                    inherited_arr.clone().unwrap()
                                                } else if is_append && inherited_scalar.is_some() {
                                                    // Scalar → array conversion for +=
                                                    vec![inherited_scalar.clone()]
                                                } else {
                                                    Vec::new()
                                                };
                                                let mut next_idx: usize = if is_append
                                                    && (inherited_arr.is_some()
                                                        || inherited_scalar.is_some())
                                                {
                                                    crate::interpreter::array_effective_len(&arr)
                                                } else {
                                                    0
                                                };
                                                for elem_parts in &elements {
                                                    if elem_parts.is_empty() {
                                                        continue;
                                                    }
                                                    // Check if this element came entirely from
                                                    // a quoted context (DoubleQuoted or
                                                    // SingleQuoted).  If so, don't parse
                                                    // [idx]=val subscript syntax — the whole
                                                    // expansion is a single literal value.
                                                    // e.g. ("$b") where b='[0]=bar' should
                                                    // store "[0]=bar" literally, not parse as
                                                    // subscript 0.
                                                    let from_quoted = elem_parts.len() == 1
                                                        && matches!(
                                                            elem_parts[0],
                                                            WordPart::DoubleQuoted(_)
                                                                | WordPart::SingleQuoted(_)
                                                        );
                                                    let sub_word: Vec<WordPart> = elem_parts
                                                        .iter()
                                                        .map(|p| (*p).clone())
                                                        .collect();
                                                    // Check if this element had an explicit
                                                    // [subscript]= prefix in the source.  When
                                                    // the parser encounters [idx]=val it embeds
                                                    // Literal("[") ... Literal("]=") parts.
                                                    // If the source element is a bare word like
                                                    // `*`, its expansion results (e.g. a file
                                                    // named `[3]=abcde`) must NOT be parsed as
                                                    // subscript assignments.
                                                    let has_source_subscript = elem_parts
                                                        .first()
                                                        .is_some_and(|p| {
                                                            matches!(p, WordPart::Literal(s) if s == "[" || s.starts_with('['))
                                                        });
                                                    let fields =
                                                        self.expand_word_fields(&sub_word, &ifs);
                                                    for f in fields {
                                                        // Handle [subscript]=value format,
                                                        // but only when:
                                                        // 1. The element is not from a quoted expansion
                                                        // 2. The source element had an explicit [idx]=
                                                        //    prefix (not from glob/variable expansion)
                                                        if !from_quoted
                                                            && has_source_subscript
                                                            && f.starts_with('[')
                                                            && let Some(bracket_end) = f.find(']')
                                                            && f.as_bytes().get(bracket_end + 1)
                                                                == Some(&b'=')
                                                        {
                                                            let subscript = &f[1..bracket_end];
                                                            let value = &f[bracket_end + 2..];
                                                            // Evaluate subscript as arithmetic
                                                            // so that [foo] (undefined var) → 0,
                                                            // [1+2] → 3, etc., matching bash.
                                                            let raw_idx = self
                                                                .eval_arith_expr(subscript.trim());
                                                            if !crate::expand::take_arith_error() {
                                                                let idx = if raw_idx < 0 {
                                                                    let eff_len = crate::interpreter::array_effective_len(&arr) as i64;
                                                                    let computed =
                                                                        eff_len + raw_idx;
                                                                    if computed < 0 {
                                                                        0usize
                                                                    } else {
                                                                        computed as usize
                                                                    }
                                                                } else {
                                                                    raw_idx as usize
                                                                };
                                                                while arr.len() <= idx {
                                                                    arr.push(None);
                                                                }
                                                                arr[idx] = Some(value.to_string());
                                                                next_idx = idx + 1;
                                                                continue;
                                                            }
                                                        }
                                                        while arr.len() <= next_idx {
                                                            arr.push(None);
                                                        }
                                                        arr[next_idx] = Some(f);
                                                        next_idx += 1;
                                                    }
                                                }
                                                // Apply case-modification from declare flags
                                                if has_uppercase_flag
                                                    || has_lowercase_flag
                                                    || has_capitalize_flag
                                                {
                                                    for val in arr.iter_mut().flatten() {
                                                        *val = if has_uppercase_flag {
                                                            val.to_uppercase()
                                                        } else if has_lowercase_flag {
                                                            val.to_lowercase()
                                                        } else {
                                                            crate::interpreter::capitalize_string(
                                                                val,
                                                            )
                                                        };
                                                    }
                                                } else {
                                                    self.apply_case_attrs_to_array(
                                                        assign_target,
                                                        &mut arr,
                                                    );
                                                }
                                                if has_global_flag
                                                    && !self.local_scopes.is_empty()
                                                    && self
                                                        .local_scopes
                                                        .iter()
                                                        .any(|s| s.contains_key(assign_target))
                                                {
                                                    self.set_global_array(assign_target, arr);
                                                } else {
                                                    self.arrays
                                                        .insert(assign_target.to_string(), arr);
                                                }
                                                // An explicit compound assignment (even empty)
                                                // means the variable is no longer declared-but-unset.
                                                self.declared_unset.remove(assign_target);
                                                used_word_expand = true;
                                            }
                                        }
                                    }
                                    if !used_word_expand {
                                        let new_elems =
                                            crate::builtins::parse_indexed_compound_assignment(
                                                value,
                                            );
                                        let mut arr = if is_append && inherited_arr.is_some() {
                                            let mut base = inherited_arr.clone().unwrap();
                                            let start =
                                                crate::interpreter::array_effective_len(&base);
                                            for (i, elem) in new_elems.into_iter().enumerate() {
                                                let idx = start + i;
                                                while base.len() <= idx {
                                                    base.push(None);
                                                }
                                                base[idx] = elem;
                                            }
                                            base
                                        } else if is_append && inherited_scalar.is_some() {
                                            let mut base: Vec<Option<String>> =
                                                vec![inherited_scalar.clone()];
                                            let start =
                                                crate::interpreter::array_effective_len(&base);
                                            for (i, elem) in new_elems.into_iter().enumerate() {
                                                let idx = start + i;
                                                while base.len() <= idx {
                                                    base.push(None);
                                                }
                                                base[idx] = elem;
                                            }
                                            base
                                        } else {
                                            new_elems
                                        };
                                        // Apply case-modification from declare flags
                                        if has_uppercase_flag
                                            || has_lowercase_flag
                                            || has_capitalize_flag
                                        {
                                            for val in arr.iter_mut().flatten() {
                                                *val = if has_uppercase_flag {
                                                    val.to_uppercase()
                                                } else if has_lowercase_flag {
                                                    val.to_lowercase()
                                                } else {
                                                    crate::interpreter::capitalize_string(val)
                                                };
                                            }
                                        } else {
                                            self.apply_case_attrs_to_array(assign_target, &mut arr);
                                        }
                                        if has_global_flag
                                            && !self.local_scopes.is_empty()
                                            && self
                                                .local_scopes
                                                .iter()
                                                .any(|s| s.contains_key(assign_target))
                                        {
                                            self.set_global_array(assign_target, arr);
                                        } else {
                                            self.arrays.insert(assign_target.to_string(), arr);
                                        }
                                        // An explicit compound assignment (even empty)
                                        // means the variable is no longer declared-but-unset.
                                        self.declared_unset.remove(assign_target);
                                    }
                                }
                            }
                            // When -i flag is present, apply integer attribute
                            // to the target and evaluate array elements as arithmetic
                            if has_integer_flag {
                                self.integer_vars.insert(assign_target.to_string());
                                if let Some(arr) = self.arrays.get(assign_target).cloned() {
                                    let evaluated: Vec<Option<String>> = arr
                                        .into_iter()
                                        .map(|v| v.map(|s| self.eval_arith_expr(&s).to_string()))
                                        .collect();
                                    self.arrays.insert(assign_target.to_string(), evaluated);
                                }
                            }
                            new_args.push(name.to_string());
                            modified = true;
                            continue;
                        }
                    }
                    new_args.push(arg.clone());
                }
                if modified {
                    // Use the modified args with array assignments handled
                    let all_words: Vec<String> = std::iter::once(command_name.clone())
                        .chain(new_args)
                        .collect();
                    // Re-bind args to the new allocation
                    let args = &all_words[1..];
                    // Fall through to the builtin call below with the modified args
                    // (but we need to handle it inline since args lifetime changes)
                    let prefix_exports: Vec<(String, String)> = vec![];
                    let saved: Vec<(String, Option<String>)> = vec![];
                    self.current_builtin = Some(command_name.clone());
                    let result = if Self::check_builtin_help(command_name, args) {
                        2
                    } else {
                        builtin(self, args)
                    };
                    self.current_builtin = None;
                    for (k, old) in saved {
                        match old {
                            Some(v) => {
                                self.vars.insert(k, v);
                            }
                            None => {
                                self.vars.remove(&k);
                            }
                        }
                    }
                    drop(prefix_exports);
                    self.restore_redirections(saved_fds);
                    return result;
                }
            }
            let prefix_exports: Vec<(String, String)> = if !expanded_words.is_empty() {
                cmd.assignments
                    .iter()
                    .map(|a| {
                        let resolved = self.resolve_nameref(&a.name);
                        let v = match &a.value {
                            AssignValue::Scalar(w) => self.expand_word_single(w),
                            _ => String::new(),
                        };
                        let val = if a.append {
                            if self.integer_vars.contains(&resolved) {
                                let existing = self.eval_arith_expr(
                                    &self.vars.get(&resolved).cloned().unwrap_or_default(),
                                );
                                let addend = self.eval_arith_expr(&v);
                                (existing + addend).to_string()
                            } else {
                                let existing =
                                    self.vars.get(&resolved).cloned().unwrap_or_default();
                                format!("{}{}", existing, v)
                            }
                        } else {
                            v
                        };
                        (resolved, val)
                    })
                    .collect()
            } else {
                vec![]
            };

            // Check readonly for prefix assignments
            for (k, _) in &prefix_exports {
                if self.readonly_vars.contains(k) {
                    eprintln!("{}: {}: readonly variable", self.error_prefix(), k);
                    self.restore_redirections(saved_fds);
                    return 1;
                }
            }
            // Save old vars AND exports, then set prefix assignments.
            // For declaration builtins (declare/typeset/local) inside a function
            // scope, do NOT export — they create local variables and the prefix
            // should only affect the local scope.  For all other commands
            // (external commands, non-declaration builtins, export/readonly,
            // and declare at global scope), export so child processes / builtins
            // like `declare -p` see the -x flag during execution.
            //
            // EXCEPTION: if the declare has -x flag, the prefix SHOULD be
            // exported (the user explicitly requested export via declare -x).
            let has_export_flag = args.iter().any(|a| a.starts_with('-') && a.contains('x'));
            let is_declaration_in_func = !self.local_scopes.is_empty()
                && matches!(command_name.as_str(), "declare" | "typeset" | "local")
                && !has_export_flag;
            // When multiple prefix assignments resolve to the same key
            // (e.g. `var= ref=5 cmd` where ref is nameref to var), we must
            // save the ORIGINAL pre-prefix value for restore, not the value
            // set by an earlier prefix assignment.  Track which keys we've
            // already saved so duplicates reuse the first saved value.
            let mut prefix_seen: std::collections::HashMap<
                String,
                (Option<String>, Option<String>),
            > = std::collections::HashMap::new();
            let saved: Vec<(String, Option<String>, Option<String>)> = prefix_exports
                .iter()
                .filter(|(k, _)| !k.is_empty())
                .map(|(k, v)| {
                    let (old_var, old_export) = if let Some((ov, oe)) = prefix_seen.get(k) {
                        // Already saved the original value for this key;
                        // reuse it so the restore goes back to the true
                        // pre-prefix state.
                        (ov.clone(), oe.clone())
                    } else {
                        let ov = self.vars.get(k).cloned();
                        let oe = self.exports.get(k).cloned();
                        prefix_seen.insert(k.clone(), (ov.clone(), oe.clone()));
                        (ov, oe)
                    };
                    self.vars.insert(k.clone(), v.clone());
                    if !is_declaration_in_func {
                        self.exports.insert(k.clone(), v.clone());
                        unsafe { std::env::set_var(k, v) };
                    }
                    (k.clone(), old_var, old_export)
                })
                .collect();

            // For declaration builtins (declare/typeset/local), add prefix
            // assignment keys to temp_env_vars so that `local z` / `typeset z`
            // inside the builtin inherits the prefix assignment value.  E.g.
            // `z=y typeset z` — the prefix `z=y` is set, then `typeset z`
            // calls declare_local which would normally clear z.  But
            // because z is in temp_env_vars, the declare path keeps the
            // inherited value (matching bash behavior).
            // We ADD to the existing set (don't replace) because the function
            // call that contains this builtin may have its own temp_env_vars
            // (e.g. `x=12 fff4` where fff4 has `typeset x` — x must be in
            // temp_env_vars from the function call).
            let added_temp_env_keys: Vec<String> =
                if matches!(command_name.as_str(), "declare" | "typeset" | "local") {
                    let mut added = Vec::new();
                    for (k, _, _) in &saved {
                        if !k.is_empty() && !self.temp_env_vars.contains(k) {
                            self.temp_env_vars.insert(k.clone());
                            added.push(k.clone());
                        }
                    }
                    added
                } else {
                    Vec::new()
                };

            // For `unset` builtin: detect which arguments had their `[`
            // inside a quoted context in the AST (SingleQuoted or DoubleQuoted).
            // These "string" arguments need subscript re-expansion inside
            // builtin_unset, matching bash's behavior where quoted tokens are
            // not recognized as valid array references before word expansion.
            if command_name == "unset" {
                self.unset_quoted_subscript_args.clear();
                // args[i] corresponds to cmd.words[i+1] (skip command name)
                for (arg_idx, _) in args.iter().enumerate() {
                    let word_idx = arg_idx + 1; // +1 for command name
                    if word_idx < cmd.words.len() {
                        let word = &cmd.words[word_idx];
                        // Check if `[` appears in a quoted context (not as a bare Literal)
                        let has_literal_bracket = word.iter().any(
                            |p| matches!(p, crate::ast::WordPart::Literal(s) if s.contains('[')),
                        );
                        let has_bracket_in_quotes = word.iter().any(|p| {
                            match p {
                            crate::ast::WordPart::SingleQuoted(s) => s.contains('['),
                            crate::ast::WordPart::DoubleQuoted(parts) => parts.iter().any(|ip| {
                                matches!(ip, crate::ast::WordPart::Literal(s) if s.contains('['))
                            }),
                            _ => false,
                        }
                        });
                        // If the bracket is ONLY in quoted parts (not in any Literal),
                        // this is a "string" argument that needs re-expansion.
                        if has_bracket_in_quotes && !has_literal_bracket {
                            self.unset_quoted_subscript_args.insert(arg_idx);
                        }
                    }
                }
            }

            self.current_builtin = Some(command_name.clone());
            let result = if Self::check_builtin_help(command_name, args) {
                2
            } else {
                builtin(self, args)
            };
            // Clear unset metadata after use
            if command_name == "unset" {
                self.unset_quoted_subscript_args.clear();
            }
            self.current_builtin = None;

            // Remove the temp_env_vars keys we added for this builtin call
            for k in &added_temp_env_keys {
                self.temp_env_vars.remove(k);
            }

            // In POSIX mode, prefix assignments to special builtins persist
            let is_special = matches!(
                command_name.as_str(),
                ":" | "break"
                    | "."
                    | "source"
                    | "continue"
                    | "eval"
                    | "exec"
                    | "exit"
                    | "export"
                    | "readonly"
                    | "return"
                    | "set"
                    | "shift"
                    | "times"
                    | "trap"
                    | "unset"
            );
            // In POSIX mode, errors from special builtins are fatal (exit the shell)
            if self.opt_posix && is_special && result != 0 {
                // Determine if this error should be fatal
                let is_fatal = match command_name.as_str() {
                    // return: fatal only if not inside a function (invalid context)
                    "return" => !self.returning,
                    // break/continue: never fatal (silently ignored outside loops)
                    "break" | "continue" => false,
                    // shift: not fatal (shift count out of range)
                    "shift" => false,
                    // trap: not fatal (invalid signal)
                    "trap" => false,
                    // exit: never fatal (it's already exiting)
                    "exit" => false,
                    // . and source: fatal only on file error (not found etc.)
                    "." | "source" => self.source_file_error,
                    // All other special builtins: fatal
                    _ => true,
                };
                if is_fatal {
                    self.restore_redirections(saved_fds);
                    std::process::exit(result);
                }
            }
            // Prefix assignments to `export`/`readonly` and `declare -x`/`declare -r`
            // always persist (they are assignment-like builtins that absorb prefix
            // assignments). In POSIX mode, all special builtins persist prefix
            // assignments.  Bare `declare`/`typeset`/`local` without -x/-r do NOT
            // persist prefix assignments (bash behavior: "but not persist after
            // the command").
            //
            // IMPORTANT: `declare -r`/`declare -x`/`local -r`/`local -x` inside
            // a function scope create LOCAL variables.  Prefix assignments affect
            // the local only and should NOT persist to the global scope.  Only
            // `export`/`readonly` (which don't create locals) and `declare -r`/
            // `declare -x` at GLOBAL scope (no local_scopes) persist prefix
            // assignments and export them.
            let in_function_scope = !self.local_scopes.is_empty();
            let is_export_like = matches!(command_name.as_str(), "export" | "readonly")
                || (!in_function_scope
                    && matches!(command_name.as_str(), "declare" | "typeset")
                    && args
                        .iter()
                        .any(|a| a.starts_with('-') && (a.contains('x') || a.contains('r'))));
            // When prefix assignments persist (declaration builtins), re-apply
            // them after the builtin completes — but ONLY if the builtin
            // cleared the variable (via declare_local) without explicitly
            // setting a new value.  E.g. `z=y typeset z` — the prefix `z=y`
            // is set, then `typeset z` calls declare_local which saves z=y
            // and clears z.  We need to re-set z=y so it persists.
            // But `tempvar=bar declare -r tempvar=qux` — the explicit
            // assignment `tempvar=qux` inside declare should win over the
            // prefix `tempvar=bar`.
            // Re-apply for declaration builtins that persist (export/readonly/
            // declare -x/-r) where `declare_local` may have cleared the
            // variable that the prefix assignment set.  E.g. `z=y export z`
            // inside a function — export creates a local via declare_local
            // which clears z, but the prefix z=y should persist.
            // Do NOT re-apply for POSIX special builtins (., eval, unset,
            // etc.) — their bodies can legitimately modify variables.
            if is_export_like {
                for (k, old_var, _) in &saved {
                    if k.is_empty() {
                        continue;
                    }
                    // Find the prefix value that was set before the builtin ran
                    if let Some((_, prefix_val)) = prefix_exports.iter().find(|(pk, _)| pk == k) {
                        let current_val = self.vars.get(k).cloned();
                        // Only re-apply if the variable was cleared by
                        // declare_local (current value is None or empty and
                        // differs from both the prefix value and any value
                        // the builtin explicitly set).  If the current value
                        // differs from the prefix value AND is not what was
                        // there before the prefix was applied, the builtin
                        // explicitly set it — don't override.
                        let was_cleared = current_val.is_none()
                            || (self.declared_unset.contains(k)
                                && current_val.as_deref() != Some(prefix_val.as_str()));
                        let builtin_set_new_value = current_val.is_some()
                            && current_val.as_deref() != Some(prefix_val.as_str())
                            && current_val != *old_var;
                        if was_cleared && !builtin_set_new_value {
                            // Re-apply the prefix assignment value
                            self.vars.insert(k.clone(), prefix_val.clone());
                            self.declared_unset.remove(k);
                            // Keep the export attribute
                            self.exports.insert(k.clone(), prefix_val.clone());
                            unsafe { std::env::set_var(k, prefix_val) };
                        }
                    }
                }
            }
            if !(expanded_words.is_empty() || self.opt_posix && is_special || is_export_like) {
                for (k, old_var, old_export) in saved {
                    if k.is_empty() {
                        continue;
                    }
                    // If a local variable was declared for this name during a
                    // declaration builtin execution (e.g. `z=y typeset z` —
                    // typeset created a local via declare_local), don't restore
                    // the prefix assignment in the current maps — the local
                    // should keep whatever value it has (inherited from
                    // temp_env_vars).
                    // BUT we must update the saved scope entry to hold the
                    // PRE-prefix value (old_var) so that when the function
                    // exits and restores from the scope, the correct global
                    // state is restored (not the prefix value).
                    // Only check this for declaration builtins — other builtins
                    // like `unset` should NOT skip the restore even if the
                    // variable is localized.
                    let is_declaration_builtin = matches!(
                        command_name.as_str(),
                        "declare" | "typeset" | "local" | "export" | "readonly"
                    );
                    let was_localized = is_declaration_builtin
                        && self.local_scopes.last().is_some_and(|s| s.contains_key(&k));
                    if was_localized {
                        // Update the saved scope entry with the pre-prefix value
                        // AND the pre-prefix export state.  declare_local captured
                        // the state AFTER the prefix assignment was applied (which
                        // may have temporarily exported the variable).  We need
                        // the saved scope entry to reflect the state from BEFORE
                        // the prefix assignment so that when the function returns,
                        // the global state is correctly restored.
                        if let Some(scope) = self.local_scopes.last_mut()
                            && let Some(saved_entry) = scope.get_mut(&k)
                        {
                            saved_entry.scalar = old_var.clone();
                            saved_entry.was_exported = old_export.clone();
                        }
                        // Remove the export attribute from the current scope
                        // that was added by the prefix assignment, unless:
                        //   (a) the variable was already exported before, OR
                        //   (b) the builtin explicitly set -x (e.g. `declare -x var`)
                        //       — in that case the export is from the builtin,
                        //       not just from the prefix assignment.
                        if old_export.is_none() && !has_export_flag {
                            self.exports.remove(&k);
                            if !k.is_empty() {
                                unsafe { std::env::remove_var(&k) };
                            }
                        }
                        continue;
                    }
                    match old_var {
                        Some(v) => {
                            self.vars.insert(k.clone(), v);
                        }
                        None => {
                            self.vars.remove(&k);
                        }
                    }
                    match old_export {
                        Some(v) => {
                            self.exports.insert(k.clone(), v.clone());
                            unsafe { std::env::set_var(&k, &v) };
                        }
                        None => {
                            self.exports.remove(&k);
                            if !k.is_empty() {
                                unsafe { std::env::remove_var(&k) };
                            }
                        }
                    }
                }
            }

            result
        } else {
            self.run_external(command_name, &expanded_words, &cmd.assignments)
        };

        // Restore keyword assignments from set -k
        for (k, old_var, old_export) in keyword_saves {
            if k.is_empty() {
                continue;
            }
            match old_var {
                Some(v) => {
                    self.vars.insert(k.clone(), v);
                }
                None => {
                    self.vars.remove(&k);
                }
            }
            match old_export {
                Some(v) => {
                    self.exports.insert(k.clone(), v.clone());
                    unsafe { std::env::set_var(&k, &v) };
                }
                None => {
                    self.exports.remove(&k);
                    if !k.is_empty() {
                        unsafe { std::env::remove_var(&k) };
                    }
                }
            }
        }

        // For `exec` with no command args, don't restore redirections
        // (they should persist in the current shell).
        // Also handle `command exec` and `builtin exec` which delegate to exec.
        let is_exec_no_cmd = (command_name == "exec" && args.is_empty())
            || ((command_name == "command" || command_name == "builtin")
                && args.first().map(|s| s.as_str()) == Some("exec")
                && args.len() <= 1);
        if is_exec_no_cmd {
            // The old files would stay open under other numbers.
            #[cfg(unix)]
            for (_, saved) in saved_fds {
                nix::unistd::close(saved).ok();
            }
        } else {
            self.restore_redirections(saved_fds);
        }

        // Close any file descriptors opened by process substitutions
        // in THIS command (not in nested evals/subshells)
        #[cfg(unix)]
        {
            let fds = crate::expand::take_procsub_fds();
            for fd in fds {
                nix::unistd::close(fd).ok();
            }
        }

        self.last_status = status;
        status
    }

    /// Expand an associative array subscript with proper quote handling.
    ///
    /// - Single-quoted content is literal (no expansion).
    /// - Double-quoted content expands `$var`, `${var}`, `$(cmd)`, etc.
    /// - Unquoted content expands `$var`, `${var}`, `$(cmd)`, etc.
    ///
    /// This mirrors bash's behavior for `A[$key]=val`, `A['literal']=val`,
    /// `A["$key"]=val`.
    pub(crate) fn expand_assoc_subscript(&mut self, idx_str: &str) -> String {
        let chars: Vec<char> = idx_str.chars().collect();
        let mut result = String::new();
        let mut i = 0;

        // Tilde expansion at the start of the subscript key.
        // bash expands `~` (or `~user`) at the beginning of unquoted subscripts
        // in assignment context: `aa[~/path]=val` → key is `/home/user/path`.
        if !chars.is_empty()
            && chars[0] == '~'
            && (chars.len() == 1 || chars[1] != '\'' && chars[1] != '"')
        {
            i = 1; // skip ~
            let mut user = String::new();
            while i < chars.len()
                && chars[i] != '/'
                && chars[i] != '$'
                && chars[i] != '`'
                && chars[i] != '\''
                && chars[i] != '"'
                && chars[i] != '\\'
            {
                user.push(chars[i]);
                i += 1;
            }
            if user.is_empty() {
                // ~ alone or ~/ — expand to $HOME
                if let Some(home) = self.vars.get("HOME") {
                    result.push_str(home);
                } else {
                    result.push('~');
                }
            } else if user == "+" {
                if let Some(pwd) = self.vars.get("PWD") {
                    result.push_str(pwd);
                } else {
                    result.push('~');
                    result.push_str(&user);
                }
            } else if user == "-" {
                if let Some(oldpwd) = self.vars.get("OLDPWD") {
                    result.push_str(oldpwd);
                } else {
                    result.push('~');
                    result.push_str(&user);
                }
            } else {
                // ~user — look up user's home directory
                #[cfg(unix)]
                {
                    use std::ffi::CString;
                    if let Ok(cname) = CString::new(user.as_str()) {
                        let pw = unsafe { libc::getpwnam(cname.as_ptr()) };
                        if !pw.is_null() {
                            let dir = unsafe { std::ffi::CStr::from_ptr((*pw).pw_dir) };
                            result.push_str(&dir.to_string_lossy());
                        } else {
                            result.push('~');
                            result.push_str(&user);
                        }
                    } else {
                        result.push('~');
                        result.push_str(&user);
                    }
                }
                #[cfg(not(unix))]
                {
                    result.push('~');
                    result.push_str(&user);
                }
            }
        }

        while i < chars.len() {
            if chars[i] == '\'' {
                // Single-quoted region: everything is literal until closing '
                i += 1; // skip opening '
                while i < chars.len() && chars[i] != '\'' {
                    result.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() {
                    i += 1; // skip closing '
                }
            } else if chars[i] == '"' {
                // Double-quoted region: expand $var, ${var}, $(cmd) inside
                i += 1; // skip opening "
                let mut inner = String::new();
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        let next = chars[i + 1];
                        if matches!(next, '$' | '`' | '"' | '\\') {
                            inner.push(next);
                            i += 2;
                            continue;
                        }
                    }
                    inner.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() {
                    i += 1; // skip closing "
                }
                // Expand $references in the inner content
                let word = crate::lexer::parse_word_string(&inner);
                result.push_str(&self.expand_word_single(&word));
            } else if chars[i] == '$' {
                // Unquoted $var / ${var} / $(cmd) — collect and expand
                let start = i;
                if i + 1 < chars.len() && chars[i + 1] == '(' {
                    // $(cmd) or $((arith)) — find matching close paren
                    let is_arith = i + 2 < chars.len() && chars[i + 2] == '(';
                    i += 2; // skip $(
                    if is_arith {
                        i += 1; // skip second (
                    }
                    let mut depth = 1i32;
                    while i < chars.len() && depth > 0 {
                        if chars[i] == '(' {
                            depth += 1;
                        } else if chars[i] == ')' {
                            depth -= 1;
                        }
                        if depth > 0 {
                            i += 1;
                        }
                    }
                    if i < chars.len() {
                        i += 1; // skip closing )
                    }
                    if is_arith && i < chars.len() && chars[i] == ')' {
                        i += 1; // skip second )
                    }
                    let fragment: String = chars[start..i].iter().collect();
                    let word = crate::lexer::parse_word_string(&fragment);
                    result.push_str(&self.expand_word_single(&word));
                } else if i + 1 < chars.len() && chars[i + 1] == '{' {
                    // ${var} — find matching }
                    i += 2; // skip ${
                    let mut depth = 1i32;
                    while i < chars.len() && depth > 0 {
                        if chars[i] == '{' {
                            depth += 1;
                        } else if chars[i] == '}' {
                            depth -= 1;
                        }
                        if depth > 0 {
                            i += 1;
                        }
                    }
                    if i < chars.len() {
                        i += 1; // skip closing }
                    }
                    let fragment: String = chars[start..i].iter().collect();
                    let word = crate::lexer::parse_word_string(&fragment);
                    result.push_str(&self.expand_word_single(&word));
                } else if i + 1 < chars.len()
                    && (chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_')
                {
                    // $name — collect identifier
                    i += 1;
                    let name_start = i;
                    while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                        i += 1;
                    }
                    let var_name: String = chars[name_start..i].iter().collect();
                    let val = self.vars.get(&var_name).cloned().unwrap_or_default();
                    result.push_str(&val);
                } else if i + 1 < chars.len()
                    && matches!(chars[i + 1], '#' | '?' | '$' | '!' | '-' | '@' | '*')
                {
                    // Special parameter $#, $?, $$, etc.
                    let fragment: String = chars[start..start + 2].iter().collect();
                    let word = crate::lexer::parse_word_string(&fragment);
                    result.push_str(&self.expand_word_single(&word));
                    i += 2;
                } else {
                    result.push(chars[i]);
                    i += 1;
                }
            } else if chars[i] == '`' {
                // Backtick command substitution
                let start = i;
                i += 1;
                while i < chars.len() && chars[i] != '`' {
                    if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '`' {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if i < chars.len() {
                    i += 1; // skip closing `
                }
                let fragment: String = chars[start..i].iter().collect();
                let word = crate::lexer::parse_word_string(&fragment);
                result.push_str(&self.expand_word_single(&word));
            } else if chars[i] == '\\' && i + 1 < chars.len() {
                // Escaped character — keep the next char literally
                result.push(chars[i + 1]);
                i += 2;
            } else {
                result.push(chars[i]);
                i += 1;
            }
        }
        result
    }

    pub fn execute_assignment(&mut self, assign: &Assignment) {
        // Extract base name (before [subscript])
        let base_name = if let Some(bracket) = assign.name.find('[') {
            &assign.name[..bracket]
        } else {
            &assign.name
        };
        let resolved_base_raw = self.resolve_nameref(base_name);
        // When the name is a nameref with an empty target and the assignment
        // has a subscript (e.g. `ref[0]=foo` where ref is an empty nameref),
        // bash errors with "`': not a valid identifier".  Note: resolve_nameref
        // returns the original name (not empty) when the target is empty, so
        // we check the target directly via namerefs.get().
        if let Some(target) = self.namerefs.get(base_name)
            && target.is_empty()
            && assign.name.contains('[')
        {
            eprintln!(
                "{}: `{}': not a valid identifier",
                self.error_prefix(),
                target
            );
            self.last_status = 1;
            return;
        }
        // When the resolved name contains a subscript (from a nameref target
        // like `declare -n b='a[0]'`), decompose it: the real base is the
        // part before `[` and the subscript comes from the nameref target.
        // This allows assignments through subscripted namerefs to correctly
        // modify array elements instead of creating scalars named "a[0]".
        let nameref_subscript: Option<String>;
        let resolved_base: String;
        if assign.name.find('[').is_none() {
            // The original assignment has no subscript — check if the nameref
            // target introduced one.
            if let Some(bracket) = resolved_base_raw.find('[') {
                if resolved_base_raw.ends_with(']') {
                    let rb = resolved_base_raw[..bracket].to_string();
                    let sub =
                        resolved_base_raw[bracket + 1..resolved_base_raw.len() - 1].to_string();
                    // Only decompose when the base actually exists as an array
                    // or assoc array. Otherwise, fall through so that bash
                    // creates a scalar named "var[123]" (matching nix bash
                    // behavior for non-existent array targets).
                    if self.arrays.contains_key(&rb) || self.assoc_arrays.contains_key(&rb) {
                        nameref_subscript = Some(sub);
                        resolved_base = rb;
                    } else {
                        nameref_subscript = None;
                        resolved_base = resolved_base_raw;
                    }
                } else {
                    nameref_subscript = None;
                    resolved_base = resolved_base_raw;
                }
            } else {
                nameref_subscript = None;
                resolved_base = resolved_base_raw;
            }
        } else {
            // When the original assignment has a subscript AND the nameref
            // target is also subscripted, reject: `ref[foo]=bar` where
            // ref→XXX[0] would produce `XXX[0][foo]` which is invalid.
            if self.namerefs.contains_key(base_name)
                && resolved_base_raw.contains('[')
                && resolved_base_raw.ends_with(']')
            {
                eprintln!(
                    "{}: `{}': not a valid identifier",
                    self.error_prefix(),
                    resolved_base_raw
                );
                self.last_status = 1;
                return;
            }
            nameref_subscript = None;
            resolved_base = resolved_base_raw;
        }
        // Noassign variables: silently ignore assignments
        if matches!(resolved_base.as_str(), "GROUPS" | "FUNCNAME") {
            return;
        }
        // DIRSTACK[N]=value: modify dir_stack accordingly
        if resolved_base == "DIRSTACK" {
            if let Some(bracket) = assign.name.find('[')
                && let Some(end) = assign.name.find(']')
                && let Ok(idx) = assign.name[bracket + 1..end].parse::<usize>()
                && let AssignValue::Scalar(w) = &assign.value
            {
                let val = self.expand_word_single(w);
                if idx == 0 {
                    // DIRSTACK[0] = PWD; assignment doesn't change directory
                    // (per bash manual), but we update the array
                } else {
                    let stack_idx = idx - 1;
                    if stack_idx < self.dir_stack.len() {
                        self.dir_stack[stack_idx] = val;
                    }
                }
                // Sync the DIRSTACK array
                crate::builtins::fs::sync_dirstack(self);
            }
            return;
        }
        // For array assignments with negative subscripts, check bounds BEFORE
        // the readonly check — bash reports "bad array subscript" first.
        if nameref_subscript.is_some() {
            // Subscript comes from nameref target — bounds checking will be
            // done during actual assignment below.
        } else if let Some(bracket) = assign.name.find('[') {
            let raw_idx_str = &assign.name[bracket + 1..assign.name.len() - 1];
            // Dequote the subscript: the AST stores shell-level quoting
            // (e.g. `'\"' \"` for source `\" \"`), but arithmetic evaluation
            // needs the dequoted form (e.g. `" "`).
            // Only set arith_skip_quote_strip when single quotes were actually
            // removed — bare `"` in subscripts like `a[" "]` are arithmetic-
            // level quoting that strip_arith_quotes should handle normally.
            let had_single_quotes = raw_idx_str.contains('\'');
            let idx_str_owned = Self::dequote_subscript(raw_idx_str);
            let idx_str = if had_single_quotes {
                idx_str_owned.as_str()
            } else {
                raw_idx_str
            };
            // Only check indexed (non-assoc) arrays with numeric subscripts
            if !self.assoc_arrays.contains_key(&resolved_base)
                && idx_str != "*"
                && idx_str != "@"
                && !idx_str.is_empty()
            {
                if had_single_quotes {
                    self.arith_skip_quote_strip = true;
                }
                // Pre-expand $(...) and $((...)) in the subscript before
                // arithmetic evaluation — the arithmetic evaluator doesn't
                // handle these word-level expansions.
                // BUT: when array_expand_once (or assoc_expand_once) is set,
                // do NOT expand $(...) — the subscript should be used as-is
                // (preventing injection via command substitution in subscripts).
                let aeo = self.is_array_expand_once();
                let expanded_idx;
                let eval_str = if !aeo && (idx_str.contains('$') || idx_str.contains('`')) {
                    expanded_idx = self.expand_comsubs_in_arith(idx_str);
                    expanded_idx.as_str()
                } else {
                    idx_str
                };
                if aeo {
                    self.arith_skip_comsub_expand = true;
                }
                let raw_idx = self.eval_arith_expr(eval_str);
                self.arith_skip_comsub_expand = false;
                self.arith_skip_quote_strip = false;
                // If the subscript itself was a syntax error (e.g. b[c]d),
                // the error was already printed — bail out to avoid duplicates.
                // Re-set the flag so run_simple_command can detect it for
                // subshell abort.
                if crate::expand::take_arith_error() {
                    crate::expand::set_arith_error();
                    return;
                }
                if raw_idx < 0 {
                    let arr_len = self
                        .arrays
                        .get(&resolved_base)
                        .map(|a| crate::interpreter::array_effective_len(a) as i64)
                        .unwrap_or(0);
                    if arr_len + raw_idx < 0 {
                        let name = self
                            .vars
                            .get("_BASH_SOURCE_FILE")
                            .or_else(|| self.positional.first())
                            .map(|s| s.as_str())
                            .unwrap_or("bash");
                        let lineno = self.vars.get("LINENO").map(|s| s.as_str()).unwrap_or("0");
                        eprintln!(
                            "{}: line {}: {}[{}]: bad array subscript",
                            name, lineno, base_name, idx_str
                        );
                        return;
                    }
                }
            }
        }
        if self.readonly_vars.contains(&resolved_base) {
            let name = self
                .vars
                .get("_BASH_SOURCE_FILE")
                .or_else(|| self.positional.first())
                .map(|s| s.as_str())
                .unwrap_or("bash");
            let lineno = self.vars.get("LINENO").map(|s| s.as_str()).unwrap_or("0");
            eprintln!(
                "{}: line {}: {}: readonly variable",
                name, lineno, resolved_base
            );
            self.last_status = 1;
            // DISCARD: skip remaining commands on this line
            if let Ok(ln) = lineno.parse::<usize>() {
                self.expansion_error_line = Some(ln);
            }
            return;
        }
        // Reject compound assignment through subscripted nameref targets
        // (e.g. ref+=([2]=x) where ref→XXX[0])
        if matches!(&assign.value, AssignValue::Array(_))
            && self.namerefs.contains_key(base_name)
            && resolved_base.contains('[')
            && resolved_base.ends_with(']')
        {
            eprintln!(
                "{}: `{}': not a valid identifier",
                self.error_prefix(),
                resolved_base
            );
            self.last_status = 1;
            return;
        }

        match &assign.value {
            AssignValue::None => {
                if let Some(ref sub) = nameref_subscript {
                    // Nameref target has subscript — ensure array element exists
                    if self.assoc_arrays.contains_key(&resolved_base) {
                        self.assoc_arrays
                            .entry(resolved_base.clone())
                            .or_default()
                            .entry(sub.clone())
                            .or_default();
                    } else {
                        let aeo = self.is_array_expand_once();
                        let expanded_sub;
                        let eval_str = if !aeo && (sub.contains('$') || sub.contains('`')) {
                            expanded_sub = self.expand_comsubs_in_arith(sub);
                            expanded_sub.as_str()
                        } else {
                            sub.as_str()
                        };
                        let idx = self.eval_arith_expr(eval_str) as usize;
                        let arr = self.arrays.entry(resolved_base.clone()).or_default();
                        while arr.len() <= idx {
                            arr.push(None);
                        }
                        if arr[idx].is_none() {
                            arr[idx] = Some(String::new());
                        }
                    }
                } else {
                    let resolved = self.resolve_nameref(&assign.name);
                    self.vars.entry(resolved).or_default();
                }
            }
            AssignValue::Scalar(w) => {
                let raw_value = self.expand_word_single(w);
                // Only apply assignment tilde expansion if word has unquoted content
                let has_unquoted_tilde = w.iter().any(|p| {
                    matches!(p, crate::ast::WordPart::Literal(s) if s.contains('~'))
                        || matches!(p, crate::ast::WordPart::Tilde(_))
                });
                let value = if has_unquoted_tilde {
                    self.expand_assignment_tilde(&raw_value)
                } else {
                    raw_value
                };
                if assign.append {
                    let resolved = self.resolve_nameref(base_name);
                    // When appending through a circular nameref in function scope,
                    // read the existing value from the enclosing scope, append,
                    // and write the result back to the enclosing scope.
                    // E.g. `function f { typeset -n ref=$1; ref+=X; }; ref=; f ref`
                    // should append X to the enclosing scope's ref variable.
                    if resolved == base_name
                        && self.namerefs.contains_key(base_name)
                        && self.is_circular_nameref(base_name)
                        && !self.local_scopes.is_empty()
                    {
                        // Emit depth-exceeded warning (circular warning already
                        // emitted at declaration time)
                        self.resolve_nameref_warn_depth_only(base_name);
                        // Compute final value with integer/case transforms
                        let mut existing = String::new();
                        for scope in self.local_scopes.iter().rev() {
                            if let Some(saved) = scope.get(base_name) {
                                existing = saved.scalar.clone().unwrap_or_default();
                                break;
                            }
                        }
                        let final_value = if self.integer_vars.contains(base_name) {
                            let e = self.eval_arith_expr(&existing);
                            let a = self.eval_arith_expr(&value);
                            (e + a).to_string()
                        } else {
                            format!("{}{}", existing, value)
                        };
                        // Write back to enclosing scope
                        let has_export = self.exports.contains_key(base_name);
                        for scope in self.local_scopes.iter_mut().rev() {
                            if let Some(saved) = scope.get_mut(base_name) {
                                saved.scalar = Some(final_value.clone());
                                if saved.was_exported.is_some() {
                                    saved.was_exported = Some(final_value.clone());
                                }
                                break;
                            }
                        }
                        // Also update self.vars so that reads within the
                        // function (via ctx.vars.get in expansion code) see
                        // the updated value immediately.
                        self.vars.insert(base_name.to_string(), final_value.clone());
                        if has_export {
                            self.exports
                                .insert(base_name.to_string(), final_value.clone());
                            unsafe { std::env::set_var(base_name, &final_value) };
                        }
                    }
                    // Check if nameref target has subscript (e.g. b+=1 where b -> a[0])
                    else if let Some(ref nref_sub) = nameref_subscript {
                        // Append through subscripted nameref target
                        if self.assoc_arrays.contains_key(&resolved_base) {
                            let is_int = self.integer_vars.contains(&resolved_base);
                            if is_int {
                                let addend = self.eval_arith_expr(&value);
                                let default_val = addend.to_string();
                                self.declared_unset.remove(&resolved_base);
                                self.assoc_arrays
                                    .entry(resolved_base.clone())
                                    .or_default()
                                    .entry(nref_sub.clone())
                                    .and_modify(|v| {
                                        let existing: i64 = v.parse().unwrap_or(0);
                                        *v = (existing + addend).to_string();
                                    })
                                    .or_insert(default_val);
                            } else {
                                self.declared_unset.remove(&resolved_base);
                                self.assoc_arrays
                                    .entry(resolved_base.clone())
                                    .or_default()
                                    .entry(nref_sub.clone())
                                    .and_modify(|v| v.push_str(&value))
                                    .or_insert(value.clone());
                            }
                        } else {
                            // Indexed array
                            let aeo = self.is_array_expand_once();
                            let expanded_sub;
                            let eval_str =
                                if !aeo && (nref_sub.contains('$') || nref_sub.contains('`')) {
                                    expanded_sub = self.expand_comsubs_in_arith(nref_sub);
                                    expanded_sub.as_str()
                                } else {
                                    nref_sub.as_str()
                                };
                            let raw_idx = self.eval_arith_expr(eval_str);
                            if crate::expand::take_arith_error() {
                                crate::expand::set_arith_error();
                                return;
                            }
                            let is_int = self.integer_vars.contains(&resolved_base);
                            self.declared_unset.remove(&resolved_base);
                            let addend = if is_int {
                                self.eval_arith_expr(&value)
                            } else {
                                0
                            };
                            let arr = self.arrays.entry(resolved_base.clone()).or_default();
                            let idx = if raw_idx < 0 {
                                let len = crate::interpreter::array_effective_len(arr) as i64;
                                (len + raw_idx).max(0) as usize
                            } else {
                                raw_idx as usize
                            };
                            while arr.len() <= idx {
                                arr.push(None);
                            }
                            if is_int {
                                let existing: i64 = arr[idx]
                                    .as_deref()
                                    .and_then(|v| v.parse().ok())
                                    .unwrap_or(0);
                                arr[idx] = Some((existing + addend).to_string());
                            } else {
                                match &mut arr[idx] {
                                    Some(s) => s.push_str(&value),
                                    None => arr[idx] = Some(value.clone()),
                                }
                            }
                        }
                    }
                    // Check if it's an array element append (x[n]+=val)
                    else if let Some(bracket) = assign.name.find('[') {
                        let raw_idx_str = &assign.name[bracket + 1..assign.name.len() - 1];
                        let had_single_quotes = raw_idx_str.contains('\'');
                        let idx_str_owned = Self::dequote_subscript(raw_idx_str);
                        let idx_str = if had_single_quotes {
                            idx_str_owned.as_str()
                        } else {
                            raw_idx_str
                        };
                        // Check for assoc array FIRST — use string key, not arithmetic
                        // Use raw_idx_str for assoc subscript expansion (it handles
                        // single-quote stripping internally).
                        if self.assoc_arrays.contains_key(&resolved) {
                            let is_int = self.integer_vars.contains(&resolved);
                            let key = self.expand_assoc_subscript(raw_idx_str);
                            if is_int {
                                let addend = self.eval_arith_expr(&value);
                                self.declared_unset.remove(&resolved);
                                self.assoc_arrays
                                    .entry(resolved)
                                    .or_default()
                                    .entry(key)
                                    .and_modify(|v| {
                                        let existing: i64 = v.parse().unwrap_or(0);
                                        *v = (existing + addend).to_string();
                                    })
                                    .or_insert(addend.to_string());
                            } else {
                                self.declared_unset.remove(&resolved);
                                self.assoc_arrays
                                    .entry(resolved)
                                    .or_default()
                                    .entry(key)
                                    .and_modify(|v| v.push_str(&value))
                                    .or_insert(value.clone());
                            }
                        } else {
                            // Validate array subscript for indexed arrays
                            if idx_str.is_empty() {
                                eprintln!(
                                    "{}: {}[]: bad array subscript",
                                    self.error_prefix(),
                                    base_name
                                );
                                self.last_status = 1;
                                return;
                            }
                            if idx_str == "*" || idx_str == "@" {
                                eprintln!(
                                    "{}: {}[{}]: bad array subscript",
                                    self.error_prefix(),
                                    base_name,
                                    idx_str
                                );
                                self.last_status = 1;
                                return;
                            }
                            if had_single_quotes {
                                self.arith_skip_quote_strip = true;
                            }
                            // Pre-expand $(...) and $((...)) in subscript
                            // Skip when array_expand_once/assoc_expand_once is set
                            let aeo = self.is_array_expand_once();
                            let expanded_idx;
                            let eval_str =
                                if !aeo && (idx_str.contains('$') || idx_str.contains('`')) {
                                    expanded_idx = self.expand_comsubs_in_arith(idx_str);
                                    expanded_idx.as_str()
                                } else {
                                    idx_str
                                };
                            if aeo {
                                self.arith_skip_comsub_expand = true;
                            }
                            let raw_idx = self.eval_arith_expr(eval_str);
                            self.arith_skip_comsub_expand = false;
                            self.arith_skip_quote_strip = false;
                            let is_int = self.integer_vars.contains(&resolved);
                            let addend = if is_int {
                                self.eval_arith_expr(&value)
                            } else {
                                0
                            };
                            // If the variable exists as a scalar but not as an array,
                            // convert scalar to array[0] first (bash behavior)
                            if !self.arrays.contains_key(&resolved)
                                && let Some(scalar_val) = self.vars.remove(&resolved)
                            {
                                self.arrays.insert(resolved.clone(), vec![Some(scalar_val)]);
                            }
                            self.declared_unset.remove(&resolved);
                            if let Some(arr) = self.arrays.get_mut(&resolved) {
                                // Handle negative indices
                                let idx = if raw_idx < 0 {
                                    let len = crate::interpreter::array_effective_len(arr) as i64;
                                    (len + raw_idx).max(0) as usize
                                } else {
                                    raw_idx as usize
                                };
                                while arr.len() <= idx {
                                    arr.push(None);
                                }
                                if is_int {
                                    let existing: i64 = arr[idx]
                                        .as_deref()
                                        .and_then(|v| v.parse().ok())
                                        .unwrap_or(0);
                                    arr[idx] = Some((existing + addend).to_string());
                                } else {
                                    match &mut arr[idx] {
                                        Some(s) => s.push_str(&value),
                                        None => arr[idx] = Some(value.clone()),
                                    }
                                }
                            }
                        }
                    } else if self.assoc_arrays.contains_key(&resolved) {
                        // Associative array: foo+=val adds [0]=val
                        self.declared_unset.remove(&resolved);
                        self.assoc_arrays
                            .entry(resolved)
                            .or_default()
                            .entry("0".to_string())
                            .and_modify(|v| v.push_str(&value))
                            .or_insert(value);
                    } else if self.arrays.contains_key(&resolved) {
                        let is_int = self.integer_vars.contains(&resolved);
                        self.declared_unset.remove(&resolved);
                        if is_int {
                            // Integer array: arr+=val adds to element 0
                            let n = self.eval_arith_expr(&value);
                            let arr = self.arrays.entry(resolved).or_default();
                            if arr.is_empty() {
                                arr.push(Some(n.to_string()));
                            } else {
                                let existing: i64 =
                                    arr[0].as_deref().and_then(|v| v.parse().ok()).unwrap_or(0);
                                arr[0] = Some((existing + n).to_string());
                            }
                        } else {
                            // String array: arr+=val appends to element 0
                            let arr = self.arrays.entry(resolved).or_default();
                            if arr.is_empty() {
                                arr.push(Some(value));
                            } else {
                                match &mut arr[0] {
                                    Some(s) => s.push_str(&value),
                                    None => arr[0] = Some(value.clone()),
                                }
                            }
                        }
                    } else if self.integer_vars.contains(&resolved) {
                        // Integer append: arithmetic addition
                        let existing_str = self.vars.get(&resolved).cloned().unwrap_or_default();
                        let existing = self.eval_arith_expr(&existing_str);
                        // If evaluating the existing value caused an arith error
                        // (e.g. x=4+; declare -i x; x+=7), bail out without
                        // modifying the variable — matching bash behavior.
                        if crate::expand::get_arith_error() {
                            return;
                        }
                        let addend = self.eval_arith_expr(&value);
                        if crate::expand::get_arith_error() {
                            return;
                        }
                        self.set_var(&assign.name, (existing + addend).to_string());
                    } else {
                        let existing = self.vars.get(&resolved).cloned().unwrap_or_default();
                        self.set_var(&assign.name, format!("{}{}", existing, value));
                    }
                } else if let Some(ref nref_sub) = nameref_subscript {
                    // Non-append assignment through subscripted nameref target
                    // (e.g. `b=X` where `declare -n b='a[0]'`)
                    // Check for subscript-circular namerefs in function scope.
                    // Only reject when the target variable existed in the outer scope
                    // (genuine circular reference). If the outer scope doesn't have
                    // the variable, the nameref creates a new one (not circular).
                    if self.namerefs.contains_key(&assign.name)
                        && !self.local_scopes.is_empty()
                        && matches!(
                            self.resolve_nameref_for_assign(&assign.name),
                            NamerefResolveResult::CircularSubscript(_)
                        )
                    {
                        // Check if the target variable existed in the saved scope
                        let target_existed_in_outer = self.local_scopes.iter().any(|scope| {
                            if let Some(saved) = scope.get(&assign.name) {
                                saved.scalar.is_some()
                                    || saved.array.is_some()
                                    || saved.assoc.is_some()
                            } else {
                                false
                            }
                        });
                        if target_existed_in_outer {
                            let target =
                                self.namerefs.get(&assign.name).cloned().unwrap_or_default();
                            eprintln!(
                                "{}: `{}': not a valid identifier",
                                self.error_prefix(),
                                target
                            );
                            self.last_status = 1;
                            return;
                        }
                    }
                    if self.assoc_arrays.contains_key(&resolved_base) {
                        let is_int = self.integer_vars.contains(&resolved_base);
                        let final_val = if is_int {
                            self.eval_arith_expr(&value).to_string()
                        } else {
                            value.clone()
                        };
                        self.declared_unset.remove(&resolved_base);
                        self.assoc_arrays
                            .entry(resolved_base.clone())
                            .or_default()
                            .insert(nref_sub.clone(), final_val);
                    } else {
                        // Indexed array
                        let aeo = self.is_array_expand_once();
                        let expanded_sub;
                        let eval_str = if !aeo && (nref_sub.contains('$') || nref_sub.contains('`'))
                        {
                            expanded_sub = self.expand_comsubs_in_arith(nref_sub);
                            expanded_sub.as_str()
                        } else {
                            nref_sub.as_str()
                        };
                        let raw_idx = self.eval_arith_expr(eval_str);
                        if crate::expand::take_arith_error() {
                            crate::expand::set_arith_error();
                            return;
                        }
                        let is_int = self.integer_vars.contains(&resolved_base);
                        let final_val = if is_int {
                            self.eval_arith_expr(&value).to_string()
                        } else {
                            value.clone()
                        };
                        self.declared_unset.remove(&resolved_base);
                        let arr = self.arrays.entry(resolved_base.clone()).or_default();
                        let idx = if raw_idx < 0 {
                            let len = crate::interpreter::array_effective_len(arr) as i64;
                            (len + raw_idx).max(0) as usize
                        } else {
                            raw_idx as usize
                        };
                        while arr.len() <= idx {
                            arr.push(None);
                        }
                        arr[idx] = Some(final_val);
                    }
                } else {
                    // Check for arr[n]=value or map[key]=value
                    if let Some(bracket) = assign.name.find('[') {
                        let base = &assign.name[..bracket];
                        let raw_idx_str = &assign.name[bracket + 1..assign.name.len() - 1];
                        let had_single_quotes = raw_idx_str.contains('\'');
                        let idx_str_owned = Self::dequote_subscript(raw_idx_str);
                        let idx_str = if had_single_quotes {
                            idx_str_owned.as_str()
                        } else {
                            raw_idx_str
                        };

                        // BASH_ALIASES[key]=value → alias key=value
                        if base == "BASH_ALIASES" {
                            let alias_name = self.expand_assoc_subscript(raw_idx_str);
                            let invalid = alias_name.is_empty()
                                || alias_name.chars().any(|c| {
                                    matches!(
                                        c,
                                        '/' | '$'
                                            | '`'
                                            | '='
                                            | '\\'
                                            | '\''
                                            | '"'
                                            | '&'
                                            | '|'
                                            | ';'
                                            | '('
                                            | ')'
                                            | '<'
                                            | '>'
                                    )
                                });
                            if invalid {
                                eprintln!(
                                    "{}: `{}': invalid alias name",
                                    self.error_prefix(),
                                    alias_name
                                );
                            } else {
                                self.aliases.insert(alias_name, value);
                                self.bash_aliases_dirty = true;
                            }
                        } else if base == "BASH_CMDS" {
                            // BASH_CMDS[key]=value → hash -p value key
                            let cmd_name = self.expand_assoc_subscript(raw_idx_str);
                            // Update the hash table (backing store); assoc rebuilt on access
                            if !self.hash_table.contains_key(&cmd_name) {
                                self.hash_order.push(cmd_name.clone());
                            }
                            self.hash_table.insert(cmd_name, (value, 0));
                            self.bash_cmds_dirty = true;
                        } else {
                            let resolved = self.resolve_nameref(base);
                            // Check if it's an associative array
                            if self.assoc_arrays.contains_key(&resolved) {
                                let key = self.expand_assoc_subscript(raw_idx_str);
                                self.declared_unset.remove(&resolved);
                                self.assoc_arrays
                                    .entry(resolved)
                                    .or_default()
                                    .insert(key, value);
                            } else {
                                // Validate array subscript for indexed arrays
                                if idx_str.is_empty() {
                                    eprintln!(
                                        "{}: {}[]: bad array subscript",
                                        self.error_prefix(),
                                        base
                                    );
                                    self.last_status = 1;
                                    return;
                                }
                                if idx_str == "*" || idx_str == "@" {
                                    eprintln!(
                                        "{}: {}[{}]: bad array subscript",
                                        self.error_prefix(),
                                        base,
                                        idx_str
                                    );
                                    self.last_status = 1;
                                    return;
                                }
                                if had_single_quotes {
                                    self.arith_skip_quote_strip = true;
                                }
                                // Pre-expand $(...) and $((...)) in subscript
                                // Skip when array_expand_once/assoc_expand_once is set
                                let aeo = self.is_array_expand_once();
                                let expanded_idx;
                                let eval_str =
                                    if !aeo && (idx_str.contains('$') || idx_str.contains('`')) {
                                        expanded_idx = self.expand_comsubs_in_arith(idx_str);
                                        expanded_idx.as_str()
                                    } else {
                                        idx_str
                                    };
                                if aeo {
                                    self.arith_skip_comsub_expand = true;
                                }
                                let raw_idx = self.eval_arith_expr(eval_str);
                                self.arith_skip_comsub_expand = false;
                                self.arith_skip_quote_strip = false;
                                if raw_idx < 0 && !self.arrays.contains_key(&resolved) {
                                    eprintln!(
                                        "{}: {}[{}]: bad array subscript",
                                        self.error_prefix(),
                                        base,
                                        idx_str
                                    );
                                    self.last_status = 1;
                                    return;
                                }
                                // Integer arrays: evaluate value as arithmetic
                                // (must be done before taking mutable borrow of arrays)
                                let final_value = if self.integer_vars.contains(&resolved) {
                                    self.eval_arith_expr(&value).to_string()
                                } else {
                                    value
                                };
                                // If the variable exists as a scalar but not as an array,
                                // convert scalar to array[0] first (bash behavior:
                                // a=abcde; a[2]=bdef → a=([0]="abcde" [2]="bdef"))
                                if !self.arrays.contains_key(&resolved)
                                    && let Some(scalar_val) = self.vars.remove(&resolved)
                                {
                                    self.arrays.insert(resolved.clone(), vec![Some(scalar_val)]);
                                }
                                self.declared_unset.remove(&resolved);
                                let arr = self.arrays.entry(resolved).or_default();
                                let idx = if raw_idx < 0 {
                                    let len = crate::interpreter::array_effective_len(arr) as i64;
                                    let computed = len + raw_idx;
                                    if computed < 0 {
                                        eprintln!(
                                            "{}: {}[{}]: bad array subscript",
                                            self.error_prefix(),
                                            base,
                                            idx_str
                                        );
                                        self.last_status = 1;
                                        return;
                                    }
                                    computed as usize
                                } else {
                                    raw_idx as usize
                                };
                                while arr.len() <= idx {
                                    arr.push(None);
                                }
                                arr[idx] = Some(final_value);
                            }
                        }
                    } else {
                        // Scalar assignment to assoc array → assign to key "0"
                        let resolved = self.resolve_nameref(&assign.name);
                        if self.assoc_arrays.contains_key(&resolved) {
                            let final_value = if self.integer_vars.contains(&resolved) {
                                self.eval_arith_expr(&value).to_string()
                            } else {
                                value.clone()
                            };
                            self.declared_unset.remove(&resolved);
                            self.assoc_arrays
                                .entry(resolved)
                                .or_default()
                                .insert("0".to_string(), final_value);
                        } else if self.arrays.contains_key(&resolved) {
                            // Scalar assignment to indexed array → assign to element [0]
                            // Check for circular namerefs in function scope
                            if self.namerefs.contains_key(&assign.name)
                                && !self.local_scopes.is_empty()
                            {
                                match self.resolve_nameref_for_assign(&assign.name) {
                                    NamerefResolveResult::CircularSubscript(target) => {
                                        // Subscript-circular (e.g. local -n a=a[0]; a=X)
                                        // Reject with "not a valid identifier"
                                        eprintln!(
                                            "{}: `{}': not a valid identifier",
                                            self.error_prefix(),
                                            target
                                        );
                                        self.last_status = 1;
                                        return;
                                    }
                                    NamerefResolveResult::CircularExact => {
                                        // Self-referential (e.g. local -n a=a; a=X)
                                        // Emit depth-exceeded warning and assign to both
                                        // current array AND saved scope
                                        self.resolve_nameref_warn_depth_only(&assign.name);
                                        let final_value = if self.integer_vars.contains(&resolved) {
                                            self.eval_arith_expr(&value).to_string()
                                        } else {
                                            value
                                        };
                                        // Assign to current array
                                        self.declared_unset.remove(&resolved);
                                        let arr = self.arrays.entry(resolved.clone()).or_default();
                                        if arr.is_empty() {
                                            arr.push(Some(final_value.clone()));
                                        } else {
                                            arr[0] = Some(final_value.clone());
                                        }
                                        // Also update the saved scope so the value
                                        // persists after function return
                                        for scope in self.local_scopes.iter_mut().rev() {
                                            if let Some(saved) = scope.get_mut(&resolved) {
                                                if let Some(ref mut arr) = saved.array {
                                                    if arr.is_empty() {
                                                        arr.push(Some(final_value));
                                                    } else {
                                                        arr[0] = Some(final_value);
                                                    }
                                                } else {
                                                    saved.array = Some(vec![Some(final_value)]);
                                                }
                                                break;
                                            }
                                        }
                                        return;
                                    }
                                    NamerefResolveResult::Resolved => {}
                                }
                            }
                            let final_value = if self.integer_vars.contains(&resolved) {
                                self.eval_arith_expr(&value).to_string()
                            } else {
                                value
                            };
                            self.declared_unset.remove(&resolved);
                            let arr = self.arrays.entry(resolved).or_default();
                            if arr.is_empty() {
                                arr.push(Some(final_value));
                            } else {
                                arr[0] = Some(final_value);
                            }
                        } else {
                            self.set_var(&assign.name, value);
                        }
                    }
                }
            }
            AssignValue::Array(elements) => {
                // Cannot assign list to array member: d[7]=(...)
                if assign.name.contains('[') {
                    let base = assign.name.split('[').next().unwrap_or(&assign.name);
                    eprintln!(
                        "{}: {}[{}]: cannot assign list to array member",
                        self.error_prefix(),
                        base,
                        &assign.name[base.len() + 1..assign.name.len() - 1]
                    );
                    self.last_status = 1;
                    return;
                }
                let resolved = self.resolve_nameref(&assign.name);
                // Check if this is an associative array
                if self.assoc_arrays.contains_key(&resolved) {
                    let map = if assign.append {
                        self.assoc_arrays
                            .get(&resolved)
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        AssocArray::default()
                    };
                    let mut map = map;
                    let is_integer = self.integer_vars.contains(&resolved);
                    // Bash 5.3: when ALL elements are bare (no [key]=val
                    // subscripts), treat them as alternating key-value pairs.
                    // E.g. `foo=(a 1 b 2)` assigns foo[a]=1, foo[b]=2.
                    // But if ANY element has a [key]=val subscript, bare
                    // elements are errors ("must use subscript").
                    let has_subscripted = elements.iter().any(|e| e.index.is_some());
                    let mut pending_key: Option<String> = None;
                    for elem in elements {
                        let raw = self.expand_word_single(&elem.value);
                        let value = if is_integer {
                            self.eval_arith_expr(&raw).to_string()
                        } else {
                            raw
                        };
                        if let Some(idx_word) = &elem.index {
                            let key = self.expand_word_single(idx_word);
                            if elem.append {
                                map.entry(key)
                                    .and_modify(|v| {
                                        if is_integer {
                                            let existing: i64 = v.parse().unwrap_or(0);
                                            let addend: i64 = value.parse().unwrap_or(0);
                                            *v = (existing + addend).to_string();
                                        } else {
                                            v.push_str(&value);
                                        }
                                    })
                                    .or_insert(value);
                            } else {
                                map.insert(key, value);
                            }
                        } else if has_subscripted {
                            // Mixed mode: subscripted elements present but
                            // this element is bare → error (bash behavior).
                            let val_str = self.expand_word_single(&elem.value);
                            let name = self
                                .vars
                                .get("_BASH_SOURCE_FILE")
                                .or_else(|| self.positional.first())
                                .cloned()
                                .unwrap_or_else(|| "bash".to_string());
                            let lineno = self
                                .vars
                                .get("LINENO")
                                .cloned()
                                .unwrap_or_else(|| "0".to_string());
                            eprintln!(
                                "{}: line {}: {}: {}: must use subscript when assigning associative array",
                                name, lineno, resolved, val_str
                            );
                        } else if let Some(key) = pending_key.take() {
                            // All-bare mode: this element is the value for
                            // the previous bare key.
                            if key.is_empty() {
                                // Bash rejects empty string as assoc array key
                                eprintln!("{}: \"\": bad array subscript", self.error_prefix());
                            } else {
                                map.insert(key, value);
                            }
                        } else {
                            // All-bare mode: this element is a key — store
                            // it and wait for the next element as its value.
                            pending_key = Some(value);
                        }
                    }
                    // If there's a trailing bare key with no value, assign "".
                    if let Some(key) = pending_key.take() {
                        if key.is_empty() {
                            eprintln!("{}: \"\": bad array subscript", self.error_prefix());
                        } else {
                            map.insert(key, String::new());
                        }
                    }
                    self.declared_unset.remove(&resolved);
                    // Remove any scalar entry so that `$var` resolves through
                    // the assoc array, not a stale scalar value.
                    self.vars.remove(&resolved);
                    self.assoc_arrays.insert(resolved, map);
                } else {
                    let mut arr = if assign.append {
                        self.arrays.get(&resolved).cloned().unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let is_integer = self.integer_vars.contains(&resolved);
                    let mut next_idx = crate::interpreter::array_effective_len(&arr);
                    let ifs = self
                        .vars
                        .get("IFS")
                        .cloned()
                        .unwrap_or_else(|| " \t\n".to_string());
                    for elem in elements {
                        if let Some(idx_word) = &elem.index {
                            // Subscripted element: [n]=value — no word splitting
                            let idx_str = self.expand_word_single(idx_word);

                            // Validate subscript for indexed arrays
                            if idx_str.is_empty() {
                                // []=value → bad array subscript
                                eprintln!(
                                    "{}: []={}: bad array subscript",
                                    self.error_prefix(),
                                    self.expand_word_single(&elem.value)
                                );
                                self.last_status = 1;
                                // Bash keeps valid elements assigned before the error
                                self.arrays.insert(resolved, arr);
                                return;
                            }
                            if idx_str == "*" || idx_str == "@" {
                                // [*]=value or [@]=value → cannot assign to non-numeric index
                                eprintln!(
                                    "{}: [{}]={}: cannot assign to non-numeric index",
                                    self.error_prefix(),
                                    idx_str,
                                    self.expand_word_single(&elem.value)
                                );
                                self.last_status = 1;
                                self.arrays.insert(resolved, arr);
                                return;
                            }
                            // Pre-expand $(...) and $((...)) in subscript
                            // Skip when array_expand_once/assoc_expand_once is set
                            let aeo = self.is_array_expand_once();
                            let expanded_idx;
                            let eval_str =
                                if !aeo && (idx_str.contains('$') || idx_str.contains('`')) {
                                    expanded_idx = self.expand_comsubs_in_arith(&idx_str);
                                    &expanded_idx
                                } else {
                                    &idx_str
                                };
                            if aeo {
                                self.arith_skip_comsub_expand = true;
                            }
                            let raw_idx = self.eval_arith_expr(eval_str);
                            self.arith_skip_comsub_expand = false;
                            // If the subscript evaluation had an arithmetic error
                            // (e.g. $(echo ...) with array_expand_once), skip
                            // this element assignment — bash produces an empty
                            // array when subscript evaluation fails in compound
                            // assignments.
                            if crate::expand::take_arith_error() {
                                // Don't abort — just skip this element.
                                // Continue processing remaining elements (if any).
                                continue;
                            }
                            if raw_idx < 0 {
                                // Negative index in compound assignment — resolve
                                // relative to effective array length (max_assigned + 1)
                                let eff_len = crate::interpreter::array_effective_len(&arr) as i64;
                                let computed = eff_len + raw_idx;
                                if computed < 0 {
                                    eprintln!(
                                        "{}: [{}]={}: bad array subscript",
                                        self.error_prefix(),
                                        idx_str,
                                        self.expand_word_single(&elem.value)
                                    );
                                    self.last_status = 1;
                                    self.arrays.insert(resolved, arr);
                                    return;
                                }
                            }

                            let raw = self.expand_word_single(&elem.value);
                            let value = if is_integer {
                                self.eval_arith_expr(&raw).to_string()
                            } else {
                                raw
                            };
                            let idx = if raw_idx < 0 {
                                let eff_len = crate::interpreter::array_effective_len(&arr) as i64;
                                (eff_len + raw_idx) as usize
                            } else {
                                raw_idx as usize
                            };
                            while arr.len() <= idx {
                                arr.push(None);
                            }
                            if elem.append {
                                if is_integer {
                                    let existing: i64 = arr[idx]
                                        .as_deref()
                                        .and_then(|v| v.parse().ok())
                                        .unwrap_or(0);
                                    let addend: i64 = value.parse().unwrap_or(0);
                                    arr[idx] = Some((existing + addend).to_string());
                                } else {
                                    match &mut arr[idx] {
                                        Some(s) => s.push_str(&value),
                                        None => arr[idx] = Some(value.clone()),
                                    }
                                }
                            } else {
                                arr[idx] = Some(value);
                            }
                            next_idx = idx + 1;
                        } else {
                            // Bare element (no subscript): word-split to allow
                            // `arr=( $x )` where $x="a b c" to produce 3 elements
                            let fields = self.expand_word_fields(&elem.value, &ifs);
                            for field in fields {
                                let value = if is_integer {
                                    self.eval_arith_expr(&field).to_string()
                                } else {
                                    field
                                };
                                while arr.len() <= next_idx {
                                    arr.push(None);
                                }
                                arr[next_idx] = Some(value);
                                next_idx += 1;
                            }
                        }
                    }
                    self.declared_unset.remove(&resolved);
                    // Remove any scalar entry so that `$var` (without subscript)
                    // resolves to element [0] of the array, not the stale scalar.
                    // E.g. `bar=4; bar=(one two three)` — `$bar` should give "one".
                    self.vars.remove(&resolved);
                    self.arrays.insert(resolved, arr);
                }
            }
        }
    }

    fn run_function(&mut self, body: &CompoundCommand, name: &str, args: &[String]) -> i32 {
        // Check FUNCNEST limit
        if let Some(limit_str) = self.vars.get("FUNCNEST")
            && let Ok(limit) = limit_str.parse::<usize>()
            && limit > 0
            && self.func_names.len() >= limit
        {
            eprintln!(
                "{}: {}: maximum function nesting level exceeded ({})",
                self.error_prefix(),
                name,
                limit
            );
            return 1;
        }

        let saved_positional = self.positional.clone();
        let prog = self.positional.first().cloned().unwrap_or_default();
        self.positional = vec![prog];
        self.positional.extend_from_slice(args);
        self.func_names.push(name.to_string());
        self.local_scopes.push(HashMap::new());
        self.saved_opts_stack.push(None); // Will be set by `local -`
        self.arrays.insert(
            "FUNCNAME".to_string(),
            self.func_names
                .iter()
                .rev()
                .map(|s| Some(s.clone()))
                .collect(),
        );
        // Set BASH_SOURCE to current source file
        let source_file = self
            .vars
            .get("_BASH_SOURCE_FILE")
            .or_else(|| self.positional.first())
            .cloned()
            .unwrap_or_default();
        let mut bash_source = vec![source_file; self.func_names.len()];
        if bash_source.is_empty() {
            bash_source.push(String::new());
        }
        self.arrays.insert(
            "BASH_SOURCE".to_string(),
            bash_source.into_iter().map(Some).collect(),
        );
        // Set BASH_LINENO
        let lineno = self
            .vars
            .get("LINENO")
            .cloned()
            .unwrap_or_else(|| "0".to_string());
        let bash_lineno = vec![lineno; self.func_names.len()];
        self.arrays.insert(
            "BASH_LINENO".to_string(),
            bash_lineno.into_iter().map(Some).collect(),
        );

        // Save procsub fds so inner commands don't close them
        let saved_fds = crate::expand::take_procsub_fds();

        // Save LINENO so ERR trap after function sees the call-site line
        let saved_lineno = self.vars.get("LINENO").cloned();

        // ERR trap is not inherited by functions unless errtrace is set
        let saved_err_trap = if !self.shopt_options.get("errtrace").copied().unwrap_or(false) {
            self.traps.remove("ERR")
        } else {
            None
        };
        // Not inherited either, but one that the function sets runs when it returns, and stays.
        let saved_return_trap = if self
            .shopt_options
            .get("functrace")
            .copied()
            .unwrap_or(false)
            || self.traced_funcs.contains(name)
        {
            None
        } else {
            self.traps.remove("RETURN")
        };
        // DEBUG trap: not inherited unless functrace is set OR function is traced
        let is_traced = self.traced_funcs.contains(name);
        let inherit_debug = self
            .shopt_options
            .get("functrace")
            .copied()
            .unwrap_or(false)
            || is_traced;
        let saved_debug_trap = if !inherit_debug {
            self.traps.remove("DEBUG")
        } else {
            None
        };
        // Without functrace, the function doesn't inherit the parent's DEBUG trap,
        // but any trap set inside the function IS visible after the function returns.

        // Fire DEBUG trap at function entry (bash fires it once at the call site
        // and once at the start of the function body for traced functions)
        if inherit_debug {
            // Set LINENO to the function body start line (where { is)
            if let Some(&body_line) = self.func_body_lines.get(name) {
                self.vars
                    .insert("LINENO".to_string(), body_line.to_string());
            }
            self.run_debug_trap();
        }

        // Apply function-level redirections (from f() { ... } >>file)
        let func_redirs = self.func_redirections.get(name).cloned();
        let func_saved_fds = if let Some(ref redirs) = func_redirs {
            self.setup_redirections(redirs).ok()
        } else {
            None
        };

        let mut status = self.run_compound_command(body);
        // If returning was set (by builtin_return or a trap handler), use last_status
        if self.returning {
            status = self.last_status;
        }

        // Restore function-level redirections
        if let Some(fds) = func_saved_fds {
            self.restore_redirections(fds);
        }

        // Restore ERR and DEBUG traps and LINENO
        if let Some(err_trap) = saved_err_trap {
            self.traps.insert("ERR".to_string(), err_trap);
        }
        // Only restore DEBUG trap if the function didn't set a new one
        if let Some(debug_trap) = saved_debug_trap
            && !self.traps.contains_key("DEBUG")
        {
            self.traps.insert("DEBUG".to_string(), debug_trap);
        }
        if let Some(ln) = saved_lineno {
            self.vars.insert("LINENO".to_string(), ln);
        }

        // Run RETURN trap before restoring scope
        self.run_return_trap();
        if let Some(trap) = saved_return_trap
            && !self.traps.contains_key("RETURN")
        {
            self.traps.insert("RETURN".to_string(), trap);
        }

        // Restore procsub fds
        for fd in saved_fds {
            crate::expand::register_procsub_fd_pub(fd);
        }

        // Restore shell options if `local -` was used
        if let Some(Some(saved_opts)) = self.saved_opts_stack.pop() {
            saved_opts.restore(self);
        }

        // Restore local variables
        if let Some(scope) = self.local_scopes.pop() {
            for (var_name, saved) in scope {
                // Restore scalar
                match saved.scalar {
                    Some(val) => {
                        self.vars.insert(var_name.clone(), val);
                    }
                    None => {
                        self.vars.remove(&var_name);
                    }
                }
                // Restore array
                match saved.array {
                    Some(arr) => {
                        self.arrays.insert(var_name.clone(), arr);
                    }
                    None => {
                        self.arrays.remove(&var_name);
                    }
                }
                // Restore assoc array
                match saved.assoc {
                    Some(assoc) => {
                        self.assoc_arrays.insert(var_name.clone(), assoc);
                    }
                    None => {
                        self.assoc_arrays.remove(&var_name);
                    }
                }
                // Restore integer attribute
                if saved.was_integer {
                    self.integer_vars.insert(var_name.clone());
                } else {
                    self.integer_vars.remove(&var_name);
                }
                // Restore readonly attribute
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
                // Restore export state from saved scope.
                // When `typeset +x var` or similar removed the export
                // attribute locally, the saved state records that the
                // variable WAS exported before the local was created.
                // Restore the export attribute and re-sync the process
                // environment so that the global state is correct after
                // the function returns.
                match &saved.was_exported {
                    Some(export_val) => {
                        // Variable was exported before the local — restore it.
                        // Use the restored scalar value for the export/env.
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
                        // Variable was NOT exported before the local.
                        // If the function added an export on the local
                        // variable, remove it now so the global state
                        // is restored to non-exported.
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
        self.func_names.pop();
        if self.func_names.is_empty() {
            self.arrays.remove("FUNCNAME");
        } else {
            self.arrays.insert(
                "FUNCNAME".to_string(),
                self.func_names
                    .iter()
                    .rev()
                    .map(|s| Some(s.clone()))
                    .collect(),
            );
        }
        // Restore positional params but preserve $0 (BASH_ARGV0 may have changed it)
        let current_zero = self.positional.first().cloned().unwrap_or_default();
        self.positional = saved_positional;
        if !self.positional.is_empty() {
            self.positional[0] = current_zero;
        }
        self.returning = false;
        self.return_explicit_arg = false;
        status
    }

    fn run_external(&mut self, name: &str, args: &[String], assignments: &[Assignment]) -> i32 {
        #[cfg(unix)]
        {
            use std::ffi::CString;

            // Flush stdout before forking to prevent buffered builtin output
            // from appearing after the external command's output
            std::io::Write::flush(&mut std::io::stdout()).ok();

            // Check hash table first, then PATH lookup.
            // Only use existing hash entries (populated by `hash` builtin
            // or previous PATH lookups via `hash`).  Do NOT auto-populate
            // the hash table here — bash only caches on explicit `hash`
            // or when hashall (set -h) is active.
            let mut from_hash_table = false;
            let path = if !name.contains('/') {
                if let Some((hpath, hits)) = self.hash_table.get_mut(name) {
                    *hits += 1;
                    let hpath = hpath.clone();
                    // When checkhash is enabled, verify the hashed path still
                    // exists.  If not, remove the stale entry and fall back to
                    // PATH lookup.  If the PATH lookup succeeds, re-add the
                    // new path to the hash table (matching bash behavior so
                    // that subsequent `hash -t` lookups work).
                    if self
                        .shopt_options
                        .get("checkhash")
                        .copied()
                        .unwrap_or(false)
                        && !std::path::Path::new(&hpath).exists()
                    {
                        let name_owned = name.to_string();
                        self.hash_table.remove(&name_owned);
                        self.hash_order.retain(|n| n != &name_owned);
                        self.bash_cmds_dirty = true;
                        let new_path = builtins::find_executable(name);
                        // Re-add to hash table if found via PATH
                        if !new_path.is_empty() && new_path != name {
                            if !self.hash_table.contains_key(&name_owned) {
                                self.hash_order.push(name_owned.clone());
                            }
                            self.hash_table
                                .insert(name_owned.clone(), (new_path.clone(), 0));
                            self.bash_cmds_dirty = true;
                        }
                        new_path
                    } else {
                        from_hash_table = true;
                        hpath
                    }
                } else {
                    builtins::find_executable(name)
                }
            } else {
                builtins::find_executable(name)
            };

            match unsafe { nix::unistd::fork() } {
                Ok(nix::unistd::ForkResult::Child) => {
                    // Export shell variables to the environment
                    for (key, export_val) in &self.exports {
                        // Use current shell var value if set (more up-to-date than
                        // the export snapshot), fall back to export value
                        let value = self.vars.get(key).unwrap_or(export_val);
                        unsafe { std::env::set_var(key, value) };
                    }

                    // Apply prefix assignments AFTER exports so they take
                    // precedence over any exported values
                    for assign in assignments {
                        // Resolve namerefs so that `ref=foo printenv ref`
                        // where ref is a nameref to var sets env var `var=foo`
                        // without overwriting the exported nameref `ref=var`.
                        let resolved = self.resolve_nameref(&assign.name);
                        let v = match &assign.value {
                            AssignValue::Scalar(w) => self.expand_word_single(w),
                            _ => String::new(),
                        };
                        let value = if assign.append {
                            let existing_str = self
                                .vars
                                .get(&resolved)
                                .cloned()
                                .or_else(|| std::env::var(&resolved).ok())
                                .unwrap_or_default();
                            if self.integer_vars.contains(&resolved) {
                                let existing = self.eval_arith_expr(&existing_str);
                                let addend = self.eval_arith_expr(&v);
                                (existing + addend).to_string()
                            } else {
                                format!("{}{}", existing_str, v)
                            }
                        } else {
                            v
                        };
                        unsafe { std::env::set_var(&resolved, &value) };
                    }

                    let c_prog = match CString::new(path.as_bytes()) {
                        Ok(c) => c,
                        Err(_) => {
                            eprintln!("bash: {}: argument list contains NUL byte", name);
                            std::process::exit(1);
                        }
                    };
                    let c_args: Vec<CString> = args
                        .iter()
                        .map(|a| {
                            // Convert to raw bytes: chars U+0080..U+00FF become
                            // single bytes (matching bash's raw byte handling)
                            let raw = crate::builtins::string_to_raw_bytes(a);
                            // Strip NUL bytes (bash truncates at first NUL)
                            let truncated = match raw.iter().position(|&b| b == 0) {
                                Some(pos) => &raw[..pos],
                                None => &raw[..],
                            };
                            CString::new(truncated).unwrap_or_else(|_| CString::default())
                        })
                        .collect();

                    // Reset SIGPIPE to default before exec so external
                    // commands get the standard signal behavior
                    unsafe {
                        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                    }

                    // Check if this is a script without shebang — run with ourselves
                    // instead of letting execvp fall back to /bin/sh
                    if name.contains('/')
                        && let Ok(mut f) = std::fs::File::open(name)
                    {
                        use std::io::Read;
                        let mut header = [0u8; 4];
                        if nix::unistd::access(name, nix::unistd::AccessFlags::X_OK).is_ok()
                                && f.read(&mut header).unwrap_or(0) >= 2
                                && header[0] != 0x7f // not ELF
                                && !(header[0] == b'#' && header[1] == b'!')
                        // no shebang
                        {
                            // Text file without shebang — run with ourselves
                            // Try multiple paths: current_exe, /proc/self/exe, argv[0]
                            let exe_path = std::env::current_exe()
                                .map(|p| p.to_string_lossy().to_string())
                                .or_else(|_| {
                                    std::fs::read_link("/proc/self/exe")
                                        .map(|p| p.to_string_lossy().to_string())
                                })
                                .unwrap_or_else(|_| {
                                    std::env::args()
                                        .next()
                                        .unwrap_or_else(|| "bash".to_string())
                                });
                            let self_exe = std::ffi::CString::new(exe_path.as_str()).unwrap();
                            let mut new_args = vec![self_exe.clone()];
                            new_args.extend(c_args.iter().cloned());
                            nix::unistd::execvp(&self_exe, &new_args).ok();
                        }
                    }

                    match nix::unistd::execvp(&c_prog, &c_args) {
                        Ok(_) => unreachable!(),
                        Err(e) => {
                            let msg = match e {
                                nix::errno::Errno::ENOENT => {
                                    // For commands without path separator, report "command not found"
                                    // BUT if the path came from the hash table, report the
                                    // actual hashed path with "No such file or directory"
                                    // (matching bash behavior for `hash -p /bad/path cmd; cmd`).
                                    if !name.contains('/') && !from_hash_table {
                                        eprintln!(
                                            "{}: {}: command not found",
                                            self.error_prefix(),
                                            name
                                        );
                                        std::process::exit(127);
                                    }
                                    // For explicit paths, check if the file exists but has a
                                    // bad interpreter (shebang pointing to nonexistent file).
                                    // Bash reports: "cmd: interp: bad interpreter: ..."
                                    if let Ok(mut f) = std::fs::File::open(name) {
                                        use std::io::Read;
                                        let mut header = [0u8; 256];
                                        let n = f.read(&mut header).unwrap_or(0);
                                        if n >= 2 && header[0] == b'#' && header[1] == b'!' {
                                            let line_end = header[2..n]
                                                .iter()
                                                .position(|&b| b == b'\n')
                                                .unwrap_or(n - 2);
                                            let interp_line =
                                                String::from_utf8_lossy(&header[2..2 + line_end])
                                                    .trim()
                                                    .to_string();
                                            // Extract just the interpreter path (before any args)
                                            let interp = interp_line
                                                .split_whitespace()
                                                .next()
                                                .unwrap_or(&interp_line);
                                            eprintln!(
                                                "{}: {}: {}: bad interpreter: No such file or directory",
                                                self.error_prefix(),
                                                name,
                                                interp
                                            );
                                            std::process::exit(127);
                                        }
                                    }
                                    "No such file or directory"
                                }
                                nix::errno::Errno::EACCES => "Permission denied",
                                nix::errno::Errno::ENOEXEC => {
                                    // Fall back to running script with ourselves
                                    // (like bash does for scripts without shebang)
                                    use std::ffi::CString;
                                    // Try current_exe first, fall back to /proc/self/exe
                                    let exe_path = std::env::current_exe()
                                        .map(|p| p.to_string_lossy().to_string())
                                        .unwrap_or_else(|_| "/proc/self/exe".to_string());
                                    let self_exe = CString::new(exe_path.as_str()).unwrap();
                                    let mut new_args = vec![self_exe.clone()];
                                    new_args.extend(c_args.iter().cloned());
                                    nix::unistd::execvp(&self_exe, &new_args).ok();
                                    "Exec format error"
                                }
                                _ => "command not found",
                            };
                            let display_name = if from_hash_table { &path } else { name };
                            eprintln!("{}: {}: {}", self.error_prefix(), display_name, msg);
                            std::process::exit(if e == nix::errno::Errno::ENOENT {
                                127
                            } else {
                                126
                            });
                        }
                    }
                }
                Ok(nix::unistd::ForkResult::Parent { child }) => {
                    // Wait for child, but check for pending signals on EINTR
                    self.in_foreground_wait = true;
                    let result = loop {
                        match nix::sys::wait::waitpid(
                            child,
                            Some(nix::sys::wait::WaitPidFlag::WNOHANG),
                        ) {
                            Ok(nix::sys::wait::WaitStatus::Exited(_, code)) => break code,
                            Ok(nix::sys::wait::WaitStatus::Signaled(_, sig, _)) => {
                                break 128 + sig as i32;
                            }
                            Ok(nix::sys::wait::WaitStatus::StillAlive) => {
                                // Child still running — check signals
                                self.check_pending_signals();
                                if self.returning || self.breaking > 0 {
                                    // Signal handler requested return — leave child running
                                    break 128;
                                }
                                // Brief sleep to avoid busy-waiting
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                            Err(_) => break 1,
                            _ => break 1,
                        }
                    };
                    self.in_foreground_wait = false;
                    result
                }
                Err(e) => {
                    eprintln!("bash: fork: {}", e);
                    1
                }
            }
        }

        #[cfg(not(unix))]
        {
            match std::process::Command::new(name).args(&args[1..]).status() {
                Ok(status) => status.code().unwrap_or(1),
                Err(e) => {
                    eprintln!("bash: {}: {}", name, e);
                    127
                }
            }
        }
    }

    fn run_compound_with_redirects(
        &mut self,
        compound: &CompoundCommand,
        redirections: &[Redirection],
    ) -> i32 {
        // For redirect errors in pre-parsed programs (subshells/functions),
        // use end_line because cmd.line is the start, not the post-parse position.
        // This is only needed when NOT running from run_string (which sets LINENO
        // from the parser's current position before each command).
        let saved_lineno = if !redirections.is_empty()
            && let Some(end_line) = self.cmd_end_line
            && self.in_preparsed_program
        {
            let old = self.vars.get("LINENO").cloned();
            self.vars.insert("LINENO".to_string(), end_line.to_string());
            old
        } else {
            None
        };
        let saved_fds = match self.setup_redirections(redirections) {
            Ok(fds) => fds,
            Err(e) => {
                if !e.is_empty() {
                    eprintln!("{}: {}", self.error_prefix(), e);
                }
                // Restore LINENO
                if let Some(ln) = saved_lineno {
                    self.vars.insert("LINENO".to_string(), ln);
                }
                self.redirection_failed = true;
                return 1;
            }
        };
        // Restore LINENO after redirect setup (it was only temporarily changed for error reporting)
        if let Some(ln) = saved_lineno {
            self.vars.insert("LINENO".to_string(), ln);
        }

        let status = self.run_compound_command(compound);

        self.restore_redirections(saved_fds);
        status
    }

    fn run_compound_command(&mut self, cmd: &CompoundCommand) -> i32 {
        match cmd {
            CompoundCommand::BraceGroup(program) => self.run_program(program),
            CompoundCommand::Subshell(program) => {
                #[cfg(unix)]
                {
                    // Flush stdout before forking to prevent buffered data from
                    // being duplicated in the child's output.
                    std::io::Write::flush(&mut std::io::stdout()).ok();
                    match unsafe { nix::unistd::fork() } {
                        Ok(nix::unistd::ForkResult::Child) => {
                            // Increment BASH_SUBSHELL in subshell
                            let subshell: i32 = self
                                .vars
                                .get("BASH_SUBSHELL")
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0);
                            self.vars
                                .insert("BASH_SUBSHELL".to_string(), (subshell + 1).to_string());
                            // Clear inherited traps (subshells don't inherit EXIT/ERR traps)
                            self.leave_traps_behind();
                            if !self.shopt_options.get("errtrace").copied().unwrap_or(false) {
                                self.traps.remove("ERR");
                            }
                            let status = self.run_program(program);
                            self.last_status = status;
                            // Run EXIT trap in subshell before exiting
                            self.run_exit_trap();
                            std::io::stdout().flush().ok();
                            std::io::stderr().flush().ok();
                            std::process::exit(status);
                        }
                        Ok(nix::unistd::ForkResult::Parent { child }) => {
                            match nix::sys::wait::waitpid(child, None) {
                                Ok(nix::sys::wait::WaitStatus::Exited(_, code)) => code,
                                Ok(nix::sys::wait::WaitStatus::Signaled(_, sig, _)) => {
                                    128 + sig as i32
                                }
                                _ => 1,
                            }
                        }
                        Err(e) => {
                            eprintln!("bash: fork: {}", e);
                            1
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    self.run_program(program)
                }
            }
            CompoundCommand::If(clause) => self.run_if(clause),
            CompoundCommand::For(clause) => self.run_for(clause),
            CompoundCommand::ArithFor(clause) => self.run_arith_for(clause),
            CompoundCommand::While(clause) => self.run_while(clause),
            CompoundCommand::Until(clause) => self.run_until(clause),
            CompoundCommand::Case(clause) => self.run_case(clause),
            CompoundCommand::Conditional(expr) => self.run_conditional(expr),
            CompoundCommand::Arithmetic(expr) => self.run_arithmetic(expr),
        }
    }

    fn run_condition(&mut self, program: &Program) -> i32 {
        let saved = self.in_condition;
        self.in_condition = true;
        let status = self.run_program(program);
        self.in_condition = saved;
        status
    }

    fn run_if(&mut self, clause: &IfClause) -> i32 {
        let cond_status = self.run_condition(&clause.condition);
        if cond_status == 0 {
            return self.run_program(&clause.then_body);
        }

        for (elif_cond, elif_body) in &clause.elif_parts {
            let elif_status = self.run_condition(elif_cond);
            if elif_status == 0 {
                return self.run_program(elif_body);
            }
        }

        if let Some(else_body) = &clause.else_body {
            return self.run_program(else_body);
        }

        0
    }

    fn run_for(&mut self, clause: &ForClause) -> i32 {
        // Validate variable name using raw form if available
        let check_name = clause.var_raw.as_deref().unwrap_or(&clause.var);
        if !is_valid_identifier(check_name) {
            // In bash, select/for identifier errors inside functions use the
            // function body start line for LINENO
            if let Some(fname) = self.func_names.last()
                && let Some(&body_line) = self.func_body_lines.get(fname.as_str())
            {
                self.vars
                    .insert("LINENO".to_string(), body_line.to_string());
            }
            eprintln!(
                "{}: `{}': not a valid identifier",
                self.error_prefix(),
                check_name
            );
            // In POSIX mode, invalid for/select variable is a fatal error
            if self.opt_posix {
                std::process::exit(1);
            }
            return 1;
        }
        self.loop_depth += 1;
        let status = self.run_for_inner(clause);
        self.loop_depth -= 1;
        status
    }

    fn run_select_inner(&mut self, clause: &ForClause, items: &[String]) -> i32 {
        use std::io::Write;

        if items.is_empty() {
            return 0;
        }

        let ps3 = self
            .vars
            .get("PS3")
            .cloned()
            .unwrap_or_else(|| "#? ".to_string());

        let mut status = 0;
        let mut print_menu = true;

        loop {
            if self.breaking > 0 {
                self.breaking -= 1;
                break;
            }

            if print_menu {
                // Print numbered menu to stderr
                for (i, item) in items.iter().enumerate() {
                    eprintln!("{}) {}", i + 1, item);
                }
                print_menu = false;
            }

            // Read first byte to check for EOF before printing prompt.
            // This avoids printing "#? " right before EOF on here-strings.
            let mut first_buf = [0u8; 1];
            let first_n = unsafe { libc::read(0, first_buf.as_mut_ptr() as *mut _, 1) };
            if first_n <= 0 {
                return status; // EOF
            }

            // Print prompt to stderr (after confirming input is available)
            eprint!("{}", ps3);
            let _ = std::io::stderr().flush();

            // Build the line from the first byte + remaining
            let mut line = String::new();
            let ch = first_buf[0] as char;
            if ch != '\n' {
                line.push(ch);
                let mut buf = [0u8; 1];
                loop {
                    let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut _, 1) };
                    if n <= 0 {
                        break; // EOF mid-line
                    }
                    let ch = buf[0] as char;
                    if ch == '\n' {
                        break;
                    }
                    line.push(ch);
                }
            }

            // Set REPLY to the input line
            self.set_var("REPLY", line.trim().to_string());

            // Determine which item was selected
            let selected = if let Ok(n) = line.trim().parse::<usize>() {
                if n >= 1 && n <= items.len() {
                    items[n - 1].clone()
                } else {
                    String::new()
                }
            } else if line.trim().is_empty() {
                // Empty line: reprint menu
                print_menu = true;
                continue;
            } else {
                String::new()
            };

            // Set the loop variable
            if self.namerefs.contains_key(&clause.var) {
                if self.readonly_vars.contains(&clause.var) {
                    eprintln!("{}: {}: readonly variable", self.error_prefix(), clause.var);
                    return 1;
                }
                if !selected.is_empty() && !is_valid_identifier(&selected) {
                    eprintln!(
                        "{}: `{}': not a valid identifier",
                        self.error_prefix(),
                        selected
                    );
                    self.last_status = 1;
                    continue;
                }
                self.namerefs.insert(clause.var.clone(), selected);
            } else {
                self.set_var(&clause.var, selected);
            }

            // Run the body
            status = self.run_program(&clause.body);

            if self.continuing > 0 {
                self.continuing -= 1;
                continue;
            }
        }
        status
    }

    fn run_for_inner(&mut self, clause: &ForClause) -> i32 {
        let ifs = self
            .vars
            .get("IFS")
            .cloned()
            .unwrap_or_else(|| " \t\n".to_string());

        let items: Vec<String> = if let Some(words) = &clause.words {
            let mut items = Vec::new();
            for word in words {
                items.extend(self.expand_word_fields(word, &ifs));
            }
            items
        } else if self.positional.len() > 1 {
            self.positional[1..].to_vec()
        } else {
            vec![]
        };

        let mut status = 0;

        // Select loop: print menu, read selection from stdin, loop
        if clause.is_select {
            return self.run_select_inner(clause, &items);
        }

        for item in items {
            if self.breaking > 0 {
                self.breaking -= 1;
                break;
            }

            // Bash's execute_for_command does `line_number = for_command->line`
            // before each iteration body.  Combined with YACC look-ahead the
            // net effect is that LINENO for body commands equals
            // for_keyword_line + 1.  This only matters inside comsub/funsub
            // contexts where bash's buffer-refill counting diverges from our
            // character-level parser.  In regular scripts the parser-assigned
            // cmd.line is already correct.
            // `in_comsub` covers regular $(...) comsubs (forked),
            // `in_funsub` covers funsubs (${ ... }) and valuesubs (${| ... }).
            let in_substitution = self.in_comsub || self.in_funsub;
            self.for_line_adjust = if clause.line > 0 && in_substitution {
                1
            } else {
                0
            };

            // Trace for loop iteration
            if self.opt_xtrace
                && let Some(words) = &clause.words
            {
                let expanded_items: Vec<String> = words
                    .iter()
                    .flat_map(|w| self.expand_word_fields(w, &ifs))
                    .collect();
                self.xtrace_write(&format!(
                    "+ for {} in {}",
                    clause.var,
                    expanded_items.join(" ")
                ));
            }
            // Nameref handling: if the for loop variable is a nameref, update
            // the nameref target (change what it points to) rather than
            // assigning through the nameref chain. This matches bash's
            // execute_for_command which does `nameref_cell(v) = savestring(val)`
            // when the loop variable is a nameref.
            if self.namerefs.contains_key(&clause.var) {
                // Check if the nameref itself is readonly
                if self.readonly_vars.contains(&clause.var) {
                    eprintln!("{}: {}: readonly variable", self.error_prefix(), clause.var);
                    return 1;
                }
                // Validate that the loop item is a valid nameref target.
                // Bash checks valid_nameref_value and reports "invalid variable name"
                // if the item can't be used as a variable name (allowing subscripts
                // like "arr[0]" as valid nameref targets).
                let target_name = if item.contains('[') {
                    // Array subscript reference like "arr[0]" — extract base name
                    item.split('[').next().unwrap_or(&item)
                } else {
                    &item
                };
                if !item.is_empty() && !is_valid_identifier(target_name) {
                    eprintln!(
                        "{}: `{}': not a valid identifier",
                        self.error_prefix(),
                        item
                    );
                    self.last_status = 1;
                    continue;
                }
                // Update the nameref to point to the new target
                self.namerefs.insert(clause.var.clone(), item);
            } else {
                // Regular (non-nameref) variable: check readonly and assign
                if self.readonly_vars.contains(&clause.var) {
                    eprintln!("{}: {}: readonly variable", self.error_prefix(), clause.var);
                    return 1;
                }
                // Use set_var for proper handling of integer attributes, exports,
                // uppercase/lowercase transforms, array element [0] assignment, etc.
                // But first check if this would resolve through a nameref chain
                // (shouldn't happen since we checked namerefs above, but be safe).
                self.set_var(&clause.var, item);
            }
            status = self.run_program(&clause.body);

            if self.returning {
                break;
            }
            if self.continuing > 0 {
                self.continuing -= 1;
                if self.continuing > 0 {
                    // Still more levels to continue — break out of this loop
                    break;
                }
                // continuing == 0: continue to next iteration of this loop
            }
        }

        self.for_line_adjust = 0;
        status
    }

    fn run_arith_for(&mut self, clause: &ArithForClause) -> i32 {
        self.loop_depth += 1;
        self.arith_is_command = true;
        let status = self.run_arith_for_inner(clause);
        self.arith_is_command = false;
        self.loop_depth -= 1;
        status
    }

    fn run_arith_for_inner(&mut self, clause: &ArithForClause) -> i32 {
        if !clause.init.is_empty() {
            if self.opt_xtrace {
                let trace_expr = if clause.init.contains('$') || clause.init.contains('`') {
                    self.expand_comsubs_in_arith(&clause.init)
                } else {
                    clause.init.clone()
                };
                self.xtrace_write(&format!("+ (( {} ))", trace_expr));
            }
            self.eval_arith_expr(&clause.init);
            if crate::expand::take_arith_error() {
                return 1;
            }
        }

        let mut status = 0;
        loop {
            if self.breaking > 0 {
                self.breaking -= 1;
                break;
            }

            if !clause.cond.is_empty() {
                if self.opt_xtrace {
                    let trace_expr = if clause.cond.contains('$') || clause.cond.contains('`') {
                        self.expand_comsubs_in_arith(&clause.cond)
                    } else {
                        clause.cond.clone()
                    };
                    self.xtrace_write(&format!("+ (( {} ))", trace_expr));
                }
                let cond_val = self.eval_arith_expr(&clause.cond);
                if crate::expand::take_arith_error() {
                    break;
                }
                if cond_val == 0 {
                    break;
                }
            }

            status = self.run_program(&clause.body);
            if self.returning {
                break;
            }

            // Handle continue: decrement counter and skip to step
            if self.continuing > 0 {
                self.continuing -= 1;
                if self.continuing > 0 {
                    break;
                }
            }

            if !clause.step.is_empty() {
                if self.opt_xtrace {
                    let trace_expr = if clause.step.contains('$') || clause.step.contains('`') {
                        self.expand_comsubs_in_arith(&clause.step)
                    } else {
                        clause.step.clone()
                    };
                    self.xtrace_write(&format!("+ (( {} ))", trace_expr));
                }
                self.eval_arith_expr(&clause.step);
                // Break if step expression had an error (e.g., 7++)
                if crate::expand::take_arith_error() {
                    break;
                }
            }
        }
        status
    }

    fn run_while(&mut self, clause: &WhileClause) -> i32 {
        self.loop_depth += 1;
        let mut status = 0;
        loop {
            if self.breaking > 0 {
                self.breaking -= 1;
                break;
            }

            // Check for pending signals (allows trap handlers to break loops)
            self.check_pending_signals();
            if self.returning || self.breaking > 0 {
                if self.breaking > 0 {
                    self.breaking -= 1;
                }
                break;
            }

            let cond_status = self.run_condition(&clause.condition);
            if self.returning || self.breaking > 0 {
                if self.breaking > 0 {
                    self.breaking -= 1;
                }
                break;
            }
            if cond_status != 0 {
                break;
            }

            status = self.run_program(&clause.body);

            if self.returning {
                break;
            }
            if self.continuing > 0 {
                self.continuing -= 1;
                if self.continuing > 0 {
                    break;
                }
            }

            // Check signals at the end of each loop iteration too
            if self.in_trap_handler == 0 {
                self.check_pending_signals();
                if self.returning || self.breaking > 0 {
                    if self.breaking > 0 {
                        self.breaking -= 1;
                    }
                    break;
                }
            }
        }
        self.loop_depth -= 1;
        status
    }

    fn run_until(&mut self, clause: &WhileClause) -> i32 {
        self.loop_depth += 1;
        let mut status = 0;
        loop {
            if self.breaking > 0 {
                self.breaking -= 1;
                break;
            }

            let cond_status = self.run_condition(&clause.condition);
            if cond_status == 0 {
                break;
            }

            if self.continuing > 0 {
                self.continuing -= 1;
                if self.continuing > 0 {
                    break;
                }
                continue;
            }

            status = self.run_program(&clause.body);

            if self.returning {
                break;
            }
        }
        self.loop_depth -= 1;
        status
    }

    fn run_case(&mut self, clause: &CaseClause) -> i32 {
        crate::expand::set_nocasematch(self.shopt_nocasematch);
        let ifs = self
            .vars
            .get("IFS")
            .cloned()
            .unwrap_or_else(|| " \t\n".to_string());

        let _ = ifs;
        let saved_status = self.last_status;
        let word_expanded = self.expand_word_single(&clause.word);

        if self.opt_xtrace {
            self.xtrace_write(&format!("+ case {} in", word_expanded));
        }

        let mut i = 0;
        while i < clause.items.len() {
            let item = &clause.items[i];
            let saved_pat_status = self.last_status;
            let matched = item.patterns.iter().any(|pattern| {
                let pat_expanded = self.expand_word_pattern(pattern);
                case_pattern_match(&word_expanded, &pat_expanded)
            });

            // If expansion caused a readonly/error, skip case body
            if self.last_status != 0 && self.last_status != saved_pat_status && saved_status == 0 {
                return self.last_status;
            }

            if matched {
                let status = self.run_program(&item.body);
                match item.terminator {
                    CaseTerminator::Break => return status,
                    CaseTerminator::FallThrough => {
                        // Execute next clause(s) unconditionally (;& chains)
                        i += 1;
                        while i < clause.items.len() {
                            let next_status = self.run_program(&clause.items[i].body);
                            match clause.items[i].terminator {
                                CaseTerminator::Break => return next_status,
                                CaseTerminator::FallThrough => {
                                    i += 1;
                                    continue;
                                }
                                CaseTerminator::TestNext => {
                                    i += 1;
                                    break; // resume pattern testing
                                }
                            }
                        }
                        if i >= clause.items.len() {
                            return status;
                        }
                        continue;
                    }
                    CaseTerminator::TestNext => {
                        // Continue testing next patterns
                        i += 1;
                        continue;
                    }
                }
            }
            i += 1;
        }

        0
    }

    /// Execute `[[ conditional expression ]]`
    /// Format conditional expression using raw source text (for BASH_COMMAND)
    fn format_cond_raw_helper(expr: &CondExpr) -> String {
        match expr {
            CondExpr::Word(w) => crate::ast::word_to_string(w),
            CondExpr::Unary(op, w) => {
                format!("{} {}", op, crate::ast::word_to_string(w))
            }
            CondExpr::Binary(l, op, r) => {
                format!(
                    "{} {} {}",
                    crate::ast::word_to_string(l),
                    op,
                    crate::ast::word_to_string(r)
                )
            }
            CondExpr::Not(e) => format!("! {}", Self::format_cond_raw_helper(e)),
            CondExpr::And(a, b) => format!(
                "{} && {}",
                Self::format_cond_raw_helper(a),
                Self::format_cond_raw_helper(b)
            ),
            CondExpr::Or(a, b) => format!(
                "{} || {}",
                Self::format_cond_raw_helper(a),
                Self::format_cond_raw_helper(b)
            ),
        }
    }

    fn format_cond_for_xtrace(&mut self, expr: &CondExpr) -> String {
        let quote_empty = |s: String| -> String { if s.is_empty() { "''".to_string() } else { s } };
        match expr {
            CondExpr::Word(w) => quote_empty(self.expand_word_single(w)),
            CondExpr::Unary(op, w) => {
                let val = quote_empty(self.expand_word_single(w));
                format!("{} {}", op, val)
            }
            CondExpr::Binary(l, op, r) => {
                let lv = quote_empty(self.expand_word_single(l));
                let rv = quote_empty(self.expand_word_single(r));
                format!("{} {} {}", lv, op, rv)
            }
            CondExpr::Not(e) => {
                let inner = self.format_cond_for_xtrace(e);
                format!("! {}", inner)
            }
            CondExpr::And(a, b) => {
                let av = self.format_cond_for_xtrace(a);
                let bv = self.format_cond_for_xtrace(b);
                format!("{} && {}", av, bv)
            }
            CondExpr::Or(a, b) => {
                let av = self.format_cond_for_xtrace(a);
                let bv = self.format_cond_for_xtrace(b);
                format!("{} || {}", av, bv)
            }
        }
    }

    /// Expand a word for use as a regex pattern in [[ =~ ]].
    /// Unlike expand_word_single, this preserves backslashes from
    /// SingleQuoted parts (which come from \x in the source).
    fn expand_regex_pattern(&mut self, word: &Word) -> String {
        let mut result = String::new();
        for part in word {
            match part {
                WordPart::Literal(s) => result.push_str(s),
                WordPart::SingleQuoted(s) => {
                    if s.len() == 1 {
                        // Single char from backslash escaping — preserve: \. -> \.
                        result.push('\\');
                    }
                    result.push_str(s);
                }
                WordPart::Variable(name) => {
                    let val = self.vars.get(name.as_str()).cloned().unwrap_or_default();
                    result.push_str(&val);
                }
                WordPart::DoubleQuoted(parts) => {
                    for p in parts {
                        match p {
                            WordPart::Literal(s) => result.push_str(s),
                            WordPart::Variable(name) => {
                                let val = self.vars.get(name.as_str()).cloned().unwrap_or_default();
                                result.push_str(&val);
                            }
                            _ => {
                                result.push_str(&self.expand_word_single(&vec![p.clone()]));
                            }
                        }
                    }
                }
                _ => {
                    result.push_str(&self.expand_word_single(&vec![part.clone()]));
                }
            }
        }
        result
    }

    /// Expand a regex pattern with mixed quoted/unquoted parts.
    /// Unquoted parts are treated as regex. Quoted parts have regex metacharacters escaped.
    fn expand_regex_pattern_mixed(&mut self, word: &Word) -> String {
        let mut result = String::new();
        for part in word {
            match part {
                WordPart::Literal(s) => result.push_str(s),
                WordPart::SingleQuoted(s) => {
                    if s.len() == 1 {
                        // Backslash escape from \x — preserve as regex escape
                        result.push('\\');
                        result.push_str(s);
                    } else {
                        // Quoted string — escape regex metacharacters except [ and ]
                        // because escaping ] changes bracket expression semantics
                        // in regex_lite (where \] inside [...] is literal ], extending the bracket)
                        for ch in s.chars() {
                            if "\\(){}.*+?|^$".contains(ch) {
                                result.push('\\');
                            }
                            result.push(ch);
                        }
                    }
                }
                WordPart::Variable(name) => {
                    let val = self.vars.get(name.as_str()).cloned().unwrap_or_default();
                    result.push_str(&val);
                }
                WordPart::DoubleQuoted(parts) => {
                    // Quoted — escape regex metacharacters (except [ and ])
                    let mut expanded = String::new();
                    for p in parts {
                        match p {
                            WordPart::Literal(s) => expanded.push_str(s),
                            WordPart::Variable(name) => {
                                let val = self.vars.get(name.as_str()).cloned().unwrap_or_default();
                                expanded.push_str(&val);
                            }
                            _ => {
                                expanded.push_str(&self.expand_word_single(&vec![p.clone()]));
                            }
                        }
                    }
                    for ch in expanded.chars() {
                        if "\\(){}.*+?|^$".contains(ch) {
                            result.push('\\');
                        }
                        result.push(ch);
                    }
                }
                _ => {
                    result.push_str(&self.expand_word_single(&vec![part.clone()]));
                }
            }
        }
        result
    }

    /// Check if any coproc process has exited and clean up its fds/variables
    #[cfg(unix)]
    pub fn reap_coprocs(&mut self) {
        use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
        use nix::unistd::Pid;

        // Find coproc arrays (they have corresponding _PID variables)
        let coproc_names: Vec<String> = self
            .vars
            .keys()
            .filter(|k| k.ends_with("_PID"))
            .map(|k| k[..k.len() - 4].to_string())
            .filter(|name| self.arrays.contains_key(name))
            .collect();

        for name in coproc_names {
            let pid_key = format!("{}_PID", name);
            if let Some(pid_str) = self.vars.get(&pid_key)
                && let Ok(pid) = pid_str.parse::<i32>()
            {
                // Check if the process has exited via waitpid (non-blocking)
                // or is already gone (kill check)
                let exited = matches!(
                    waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG)),
                    Ok(WaitStatus::Exited(_, _)) | Ok(WaitStatus::Signaled(_, _, _))
                );
                if exited {
                    // Process has exited — clean up array and PID.
                    if self.readonly_vars.contains(name.as_str()) {
                        eprintln!(
                            "{}: {}: cannot unset: readonly variable",
                            self.error_prefix(),
                            name
                        );
                    } else if let Some(files) = self.arrays.remove(&name) {
                        for file in files.iter().flatten().filter_map(|file| file.parse().ok()) {
                            nix::unistd::close(file).ok();
                        }
                    }
                    if !self.readonly_vars.contains(pid_key.as_str()) {
                        self.vars.remove(&pid_key);
                    }
                }
            }
        }

        // Also check coproc_info for cases where readonly prevented
        // storing the PID variable
        if let Some((ref name, pid)) = self.coproc_info {
            let exited = matches!(
                waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG)),
                Ok(WaitStatus::Exited(_, _)) | Ok(WaitStatus::Signaled(_, _, _))
            ) || nix::sys::signal::kill(Pid::from_raw(pid), None).is_err();
            if exited && self.readonly_vars.contains(name.as_str()) {
                eprintln!(
                    "{}: {}: cannot unset: readonly variable",
                    self.error_prefix(),
                    name
                );
            }
            if exited {
                // Clean up _PID variable (force remove even if readonly)
                let pid_key = format!("{}_PID", name);
                self.vars.remove(&pid_key);
                self.readonly_vars.remove(&pid_key);
                self.declared_unset.remove(&pid_key);
                self.coproc_info = None;
            }
        }
    }

    /// Check if a closed fd matches a coproc fd and update the COPROC array.
    /// Like bash's coproc_checkfd().
    pub(super) fn coproc_checkfd(&mut self, fd: i32) {
        let fd_str = fd.to_string();
        let coproc_names: Vec<String> = self
            .vars
            .keys()
            .filter(|k| k.ends_with("_PID"))
            .map(|k| k[..k.len() - 4].to_string())
            .filter(|name| self.arrays.contains_key(name))
            .collect();
        for name in coproc_names {
            if let Some(arr) = self.arrays.get_mut(&name) {
                let mut updated = false;
                for elem in arr.iter_mut() {
                    if elem.as_deref() == Some(&*fd_str) {
                        *elem = Some("-1".to_string());
                        updated = true;
                    }
                }
                if updated {
                    // Re-export the array variable (COPROC[0], COPROC[1])
                    // This is implicit since we modified the array in place
                }
            }
        }
    }

    fn run_conditional(&mut self, expr: &CondExpr) -> i32 {
        crate::expand::set_nocasematch(self.shopt_nocasematch);
        // Set BASH_COMMAND for the conditional (using raw source text, not expanded)
        if !self.in_debug_trap && self.in_trap_handler == 0 {
            let raw = Self::format_cond_raw_helper(expr);
            self.vars
                .insert("BASH_COMMAND".to_string(), format!("[[ {} ]]", raw));
        }
        // For And/Or, xtrace is output per sub-expression during eval_cond
        if self.opt_xtrace && !matches!(expr, CondExpr::And(_, _) | CondExpr::Or(_, _)) {
            let trace = self.format_cond_for_xtrace(expr);
            self.xtrace_write(&format!("+ [[ {} ]]", trace));
        }
        match self.eval_cond(expr) {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(_) => 2,
        }
    }

    fn eval_cond(&mut self, expr: &CondExpr) -> Result<bool, ()> {
        match expr {
            CondExpr::Word(w) => {
                let s = self.expand_word_single(w);
                Ok(!s.is_empty())
            }
            CondExpr::Not(e) => self.eval_cond(e).map(|v| !v),
            CondExpr::And(a, b) => {
                if self.opt_xtrace {
                    let trace = self.format_cond_for_xtrace(a);
                    self.xtrace_write(&format!("+ [[ {} ]]", trace));
                }
                let av = self.eval_cond(a)?;
                if !av {
                    return Ok(false);
                }
                if self.opt_xtrace {
                    let trace = self.format_cond_for_xtrace(b);
                    self.xtrace_write(&format!("+ [[ {} ]]", trace));
                }
                self.eval_cond(b)
            }
            CondExpr::Or(a, b) => {
                if self.opt_xtrace {
                    let trace = self.format_cond_for_xtrace(a);
                    self.xtrace_write(&format!("+ [[ {} ]]", trace));
                }
                let av = self.eval_cond(a)?;
                if av {
                    return Ok(true);
                }
                if self.opt_xtrace {
                    let trace = self.format_cond_for_xtrace(b);
                    self.xtrace_write(&format!("+ [[ {} ]]", trace));
                }
                self.eval_cond(b)
            }
            CondExpr::Unary(op, w) => {
                let val = self.expand_word_single(w);
                // -t with non-integer returns error (status 2)
                if op == "-t" && val.parse::<i32>().is_err() {
                    eprintln!("{}: [[: {}: integer expected", self.error_prefix(), val);
                    return Err(());
                }
                Ok(self.eval_cond_unary(op, &val))
            }
            CondExpr::Binary(left, op, right) => {
                // For arithmetic comparison operators, try to resolve array
                // references directly from word parts before expanding.  This
                // prevents injection when the subscript key (after $var
                // expansion) contains `]`, `,`, `$(...)` or other chars that
                // would confuse the arithmetic evaluator's bracket/operator
                // scanning.  E.g. `[[ assoc[$key] -eq 42 ]]` where
                // $key='x],b[$(echo uname >&2)' must NOT execute the comsub.
                let is_arith_op =
                    matches!(op.as_str(), "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge");
                let lval = if is_arith_op {
                    self.resolve_cond_array_ref(left)
                        .unwrap_or_else(|| self.expand_word_single(left))
                } else {
                    self.expand_word_single(left)
                };
                // For = and != operators, the right side is a pattern
                if op == "=~" {
                    // Check if the ENTIRE pattern is quoted (all parts are quoted/backslash-escaped).
                    // If entirely quoted, do literal string match.
                    // If mixed (some quoted, some not), build regex with quoted parts escaped.
                    let has_unquoted = right
                        .iter()
                        .any(|p| matches!(p, WordPart::Literal(_) | WordPart::Variable(_)));
                    let has_quoted = right.iter().any(|p| match p {
                        WordPart::DoubleQuoted(_) => true,
                        WordPart::SingleQuoted(s) => s.len() > 1,
                        _ => false,
                    });
                    let is_fully_quoted = has_quoted && !has_unquoted;
                    if is_fully_quoted {
                        // Fully quoted: literal string match (not regex)
                        let rval = self.expand_regex_pattern(right);
                        let matched = if self.shopt_nocasematch {
                            lval.to_lowercase().contains(&rval.to_lowercase())
                        } else {
                            lval.contains(&rval)
                        };
                        if matched {
                            self.arrays
                                .insert("BASH_REMATCH".to_string(), vec![Some(rval.clone())]);
                        } else {
                            self.arrays.insert("BASH_REMATCH".to_string(), Vec::new());
                        }
                        return Ok(matched);
                    }
                    if has_quoted && has_unquoted {
                        // Mixed: build regex with quoted parts having metacharacters escaped
                        let rval = self.expand_regex_pattern_mixed(right);
                        return self.eval_cond_binary(&lval, op, &rval);
                    }
                    // Fully unquoted: treat as regex
                    let rval = self.expand_regex_pattern(right);
                    return self.eval_cond_binary(&lval, op, &rval);
                }
                let rval = if matches!(op.as_str(), "=" | "==" | "!=") {
                    self.expand_word_pattern(right)
                } else if is_arith_op {
                    self.resolve_cond_array_ref(right)
                        .unwrap_or_else(|| self.expand_word_single(right))
                } else {
                    self.expand_word_single(right)
                };
                self.eval_cond_binary(&lval, op, &rval)
            }
        }
    }

    fn eval_cond_unary(&self, op: &str, val: &str) -> bool {
        match op {
            "-n" => !val.is_empty(),
            "-z" => val.is_empty(),
            "-e" | "-a" => std::path::Path::new(val).exists(),
            "-f" => std::path::Path::new(val).is_file(),
            "-d" => std::path::Path::new(val).is_dir(),
            "-L" | "-h" => std::fs::symlink_metadata(val)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false),
            "-r" => {
                #[cfg(unix)]
                {
                    nix::unistd::access(val, nix::unistd::AccessFlags::R_OK).is_ok()
                }
                #[cfg(not(unix))]
                std::path::Path::new(val).exists()
            }
            "-w" => {
                #[cfg(unix)]
                {
                    nix::unistd::access(val, nix::unistd::AccessFlags::W_OK).is_ok()
                }
                #[cfg(not(unix))]
                std::path::Path::new(val).exists()
            }
            "-x" => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::metadata(val)
                        .map(|m| m.permissions().mode() & 0o111 != 0)
                        .unwrap_or(false)
                }
                #[cfg(not(unix))]
                false
            }
            "-s" => std::fs::metadata(val).map(|m| m.len() > 0).unwrap_or(false),
            #[cfg(unix)]
            "-b" => {
                use std::os::unix::fs::FileTypeExt;
                std::fs::metadata(val).is_ok_and(|m| m.file_type().is_block_device())
            }
            #[cfg(unix)]
            "-c" => {
                use std::os::unix::fs::FileTypeExt;
                std::fs::metadata(val).is_ok_and(|m| m.file_type().is_char_device())
            }
            #[cfg(unix)]
            "-p" => {
                use std::os::unix::fs::FileTypeExt;
                std::fs::metadata(val).is_ok_and(|m| m.file_type().is_fifo())
            }
            #[cfg(unix)]
            "-S" => {
                use std::os::unix::fs::FileTypeExt;
                std::fs::metadata(val).is_ok_and(|m| m.file_type().is_socket())
            }
            #[cfg(unix)]
            "-u" => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(val).is_ok_and(|m| m.permissions().mode() & 0o4000 != 0)
            }
            #[cfg(unix)]
            "-g" => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(val).is_ok_and(|m| m.permissions().mode() & 0o2000 != 0)
            }
            #[cfg(unix)]
            "-k" => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(val).is_ok_and(|m| m.permissions().mode() & 0o1000 != 0)
            }
            #[cfg(unix)]
            "-O" => {
                use std::os::unix::fs::MetadataExt;
                std::fs::metadata(val).is_ok_and(|m| m.uid() == unsafe { libc::getuid() })
            }
            #[cfg(unix)]
            "-G" => {
                use std::os::unix::fs::MetadataExt;
                std::fs::metadata(val).is_ok_and(|m| m.gid() == unsafe { libc::getgid() })
            }
            "-t" => {
                if let Ok(fd) = val.parse::<i32>() {
                    #[cfg(unix)]
                    {
                        nix::unistd::isatty(fd).unwrap_or(false)
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = fd;
                        false
                    }
                } else {
                    false // Error already handled by caller
                }
            }
            "-N" => std::path::Path::new(val).exists(),
            "-v" => {
                // Variable is set — handle name[@], name[*], name[n]
                if let Some(bracket) = val.find('[') {
                    let base = &val[..bracket];
                    let idx = &val[bracket + 1..val.len() - 1];
                    if idx == "@" || idx == "*" {
                        // For assoc arrays: check if literal "@"/"*" key exists
                        // For indexed arrays: check if any element is set
                        // For scalars: check if the variable is set
                        if self.assoc_arrays.contains_key(base) {
                            self.assoc_arrays
                                .get(base)
                                .is_some_and(|a| a.contains_key(idx))
                        } else if let Some(a) = self.arrays.get(base) {
                            a.iter().any(|v| v.is_some())
                        } else {
                            self.vars.contains_key(base)
                        }
                    } else if let Ok(n) = idx.parse::<usize>() {
                        self.arrays.get(base).is_some_and(|a| {
                            n < a.len() && a[n].as_ref().is_some_and(|s| !s.is_empty())
                        })
                    } else {
                        self.assoc_arrays
                            .get(base)
                            .is_some_and(|a| a.get(idx).is_some())
                    }
                } else {
                    // For bare variable names (no subscript), bash checks if
                    // element [0] is set for arrays — NOT just array existence.
                    // An array declared but with no element 0 returns false.
                    if let Some(arr) = self.arrays.get(val) {
                        arr.first().is_some_and(|v| v.is_some())
                    } else if self.assoc_arrays.contains_key(val) {
                        // For assoc arrays, bare name checks key "0"
                        self.assoc_arrays
                            .get(val)
                            .is_some_and(|a| a.contains_key("0"))
                    } else {
                        self.vars.contains_key(val)
                    }
                }
            }
            "-R" => {
                // Variable is nameref
                self.namerefs.contains_key(val)
            }
            _ => false,
        }
    }

    /// Try to resolve `name[subscript]` array references directly from word
    /// parts, returning the looked-up value as a string.  This avoids
    /// expanding the subscript into the arithmetic expression string where
    /// special characters (`]`, `,`, `$(...)`) could cause injection or
    /// misparsing.
    ///
    /// Returns `Some(value_string)` if the word is a simple `name[sub]`
    /// array reference (with the subscript coming from variable expansion),
    /// or `None` if the word doesn't match that pattern.
    fn resolve_cond_array_ref(&mut self, word: &[WordPart]) -> Option<String> {
        // We're looking for the pattern:
        //   Literal("name[") + <one or more expansion parts> + Literal("]")
        // where "name" is a known array/assoc_array variable.
        if word.len() < 2 {
            return None;
        }
        // First part must be a Literal ending with '['
        let first_lit = match &word[0] {
            WordPart::Literal(s) => s.as_str(),
            _ => return None,
        };
        let bracket_pos = first_lit.find('[')?;
        let base_name = &first_lit[..bracket_pos];
        if base_name.is_empty() {
            return None;
        }
        // Verify it's a known array
        let resolved_base = self.resolve_nameref(base_name);
        let is_assoc = self.assoc_arrays.contains_key(&resolved_base);
        let is_indexed = self.arrays.contains_key(&resolved_base);
        if !is_assoc && !is_indexed {
            // Also accept declared-but-empty arrays and scalar variables
            // (scalars get a[0] treatment in arithmetic)
            if !self.vars.contains_key(&resolved_base) {
                return None;
            }
        }
        // Last part must be a Literal that ends with ']'
        let last_lit = match word.last()? {
            WordPart::Literal(s) => s.as_str(),
            _ => return None,
        };
        if !last_lit.ends_with(']') {
            return None;
        }
        // Build the subscript key from the parts between the opening '['
        // and the closing ']'.  The opening '[' prefix is in first_lit,
        // the closing ']' suffix is in last_lit.
        let after_bracket = &first_lit[bracket_pos + 1..];
        let before_close = &last_lit[..last_lit.len() - 1];
        // Expand the middle parts to get the full subscript key.
        // Process substitutions (<(cmd) / >(cmd)) inside array subscripts
        // in [[ ]] context should NOT be expanded as process substitutions —
        // they are arithmetic operators.  E.g. `[[ index[7<(4+2)] -le 0 ]]`
        // means subscript `7<(4+2)` = `7 < 6` = 0, not a /dev/fd path.
        // Convert ProcessSub parts back to literal text.
        let mut sub_parts: Vec<WordPart> = Vec::new();
        if !after_bracket.is_empty() {
            sub_parts.push(WordPart::Literal(after_bracket.to_string()));
        }
        // Add all middle parts (between first and last)
        if word.len() > 2 {
            for part in &word[1..word.len() - 1] {
                match part {
                    WordPart::ProcessSub(kind, cmd) => {
                        // Convert back to literal: <(cmd) or >(cmd)
                        let op = match kind {
                            crate::ast::ProcessSubKind::Input => "<",
                            crate::ast::ProcessSubKind::Output => ">",
                        };
                        sub_parts.push(WordPart::Literal(format!("{}({})", op, cmd)));
                    }
                    _ => sub_parts.push(part.clone()),
                }
            }
        }
        if !before_close.is_empty() {
            sub_parts.push(WordPart::Literal(before_close.to_string()));
        }
        let subscript_key = self.expand_word_single(&sub_parts);
        // Now look up the value
        if is_assoc {
            let val = self
                .assoc_arrays
                .get(&resolved_base)
                .and_then(|m| m.get(&subscript_key))
                .cloned()
                .unwrap_or_default();
            Some(val)
        } else if is_indexed {
            // Evaluate the subscript as arithmetic to get the index
            let idx = self.eval_arith_expr(&subscript_key) as usize;
            if crate::expand::take_arith_error() {
                return Some("0".to_string());
            }
            let val = self
                .arrays
                .get(&resolved_base)
                .and_then(|a| a.get(idx))
                .and_then(|v| v.as_ref())
                .cloned()
                .unwrap_or_default();
            Some(val)
        } else {
            // Scalar — a[0] treatment: just return the scalar value
            let val = self.vars.get(&resolved_base).cloned().unwrap_or_default();
            Some(val)
        }
    }

    fn eval_cond_binary(&mut self, left: &str, op: &str, right: &str) -> Result<bool, ()> {
        match op {
            "=" | "==" => {
                // Pattern matching (right side is a glob pattern)
                Ok(case_pattern_match(left, right))
            }
            "!=" => Ok(!case_pattern_match(left, right)),
            "<" => Ok(left < right),
            ">" => Ok(left > right),
            "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
                fn parse_cond_int(s: &str) -> Option<i64> {
                    if s.is_empty() {
                        return Some(0);
                    }
                    s.parse::<i64>().ok()
                }
                let a = match parse_cond_int(left) {
                    Some(n) => n,
                    None => {
                        // Try arithmetic evaluation with [[ context
                        self.arith_context = Some("[[".to_string());
                        let n = self.eval_arith_expr(left);
                        self.arith_context = None;
                        if crate::expand::take_arith_error() {
                            return Ok(false);
                        }
                        n
                    }
                };
                let b = match parse_cond_int(right) {
                    Some(n) => n,
                    None => {
                        self.arith_context = Some("[[".to_string());
                        let n = self.eval_arith_expr(right);
                        self.arith_context = None;
                        if crate::expand::take_arith_error() {
                            return Ok(false);
                        }
                        n
                    }
                };
                Ok(match op {
                    "-eq" => a == b,
                    "-ne" => a != b,
                    "-lt" => a < b,
                    "-le" => a <= b,
                    "-gt" => a > b,
                    "-ge" => a >= b,
                    _ => unreachable!(),
                })
            }
            "-nt" => {
                let a = std::fs::metadata(left).and_then(|m| m.modified()).ok();
                let b = std::fs::metadata(right).and_then(|m| m.modified()).ok();
                Ok(matches!((a, b), (Some(a), Some(b)) if a > b))
            }
            "-ot" => {
                let a = std::fs::metadata(left).and_then(|m| m.modified()).ok();
                let b = std::fs::metadata(right).and_then(|m| m.modified()).ok();
                Ok(matches!((a, b), (Some(a), Some(b)) if a < b))
            }
            "-ef" => {
                // Same device and inode
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let a = std::fs::metadata(left).ok();
                    let b = std::fs::metadata(right).ok();
                    Ok(
                        matches!((a, b), (Some(a), Some(b)) if a.dev() == b.dev() && a.ino() == b.ino()),
                    )
                }
                #[cfg(not(unix))]
                Ok(false)
            }
            "=~" => {
                // Regex matching with BASH_REMATCH capture groups
                // Preprocess: convert \X (non-special escapes) to X for regex_lite
                let fixed_pattern = Self::fix_regex_escapes(right);
                let right_pat = &fixed_pattern;
                // When nocasematch is enabled, wrap pattern in case-insensitive flag
                let ci_pattern;
                let right = if self.shopt_nocasematch {
                    ci_pattern = format!("(?i){}", right_pat);
                    &ci_pattern
                } else {
                    right_pat
                };
                match regex_lite::Regex::new(right) {
                    Ok(re) => {
                        if let Some(caps) = re.captures(left) {
                            let mut rematch = Vec::new();
                            for i in 0..caps.len() {
                                rematch.push(
                                    caps.get(i)
                                        .map(|m| Some(m.as_str().to_string()))
                                        .unwrap_or(Some(String::new())),
                                );
                            }
                            self.arrays.insert("BASH_REMATCH".to_string(), rematch);
                            Ok(true)
                        } else {
                            self.arrays.insert("BASH_REMATCH".to_string(), Vec::new());
                            Ok(false)
                        }
                    }
                    Err(e) => {
                        eprintln!(
                            "{}: conditional binary operator: {}: {}",
                            self.error_prefix(),
                            right,
                            e
                        );
                        self.arrays.insert("BASH_REMATCH".to_string(), Vec::new());
                        Err(())
                    }
                }
            }
            _ => Ok(false),
        }
    }

    /// Convert POSIX bracket expression classes for regex_lite.
    /// In C locale: [[=X=]] → X, [[.X.]] → X (inside bracket expressions)
    fn fix_posix_bracket_classes(pattern: &str) -> String {
        let mut result = String::with_capacity(pattern.len());
        let chars: Vec<char> = pattern.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            // Look for [= or [. (POSIX class inside bracket expression)
            if i + 3 < chars.len()
                && chars[i] == '['
                && (chars[i + 1] == '=' || chars[i + 1] == '.')
            {
                let delim = chars[i + 1];
                // Find closing =] or .]
                let mut found = None;
                for j in (i + 2)..chars.len().saturating_sub(1) {
                    if chars[j] == delim && chars[j + 1] == ']' {
                        found = Some(j);
                        break;
                    }
                }
                if let Some(close) = found {
                    // Extract the element name between [= and =]
                    let elem: String = chars[i + 2..close].iter().collect();
                    result.push_str(&elem);
                    i = close + 2; // skip past =] or .]
                    continue;
                }
            }
            result.push(chars[i]);
            i += 1;
        }
        result
    }

    /// Fix regex escape sequences for regex_lite compatibility.
    /// POSIX/bash regex treats `\X` where X is non-special as literal X.
    /// regex_lite rejects unknown escapes, so convert them to literal chars.
    fn fix_regex_escapes(pattern: &str) -> String {
        // First pass: convert POSIX collating elements and equivalence classes
        // In C locale: [[=X=]] → X, [[.X.]] → X
        let pattern = Self::fix_posix_bracket_classes(pattern);
        let mut result = String::with_capacity(pattern.len());
        let chars: Vec<char> = pattern.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '\\' && i + 1 < chars.len() {
                let next = chars[i + 1];
                let keep = match next {
                    // Regex metacharacters — keep escaped
                    '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$'
                    | '\\' | '/' => true,
                    // Note: \d, \w, \s etc. are NOT POSIX regex — they're Perl extensions.
                    // In bash's POSIX regex, \d means literal 'd'. Don't keep these.
                    // Whitespace escapes
                    'n' | 'r' | 't' | 'a' | 'f' | 'v' => true,
                    // Backreferences
                    '0'..='9' => true,
                    // \x only valid with following hex digits
                    'x' => i + 2 < chars.len() && chars[i + 2].is_ascii_hexdigit(),
                    // \p only valid with following { for unicode properties
                    'p' | 'P' => i + 2 < chars.len() && chars[i + 2] == '{',
                    _ => false,
                };
                if keep {
                    result.push('\\');
                    result.push(next);
                } else {
                    // Convert to literal char (escape it if it's a regex metachar)
                    result.push(next);
                }
                i += 2;
            } else {
                result.push(chars[i]);
                i += 1;
            }
        }
        result
    }

    /// Execute `(( arithmetic expression ))` — exit status 0 if result != 0.
    fn run_arithmetic(&mut self, expr: &str) -> i32 {
        if self.opt_xtrace {
            // Expand $var references for the trace (bash shows expanded values).
            // The expression preserves its original leading whitespace from the
            // parser, so the trace naturally matches bash's format.
            let trace_expr = if expr.contains('$') || expr.contains('`') {
                self.expand_comsubs_in_arith(expr)
            } else {
                expr.to_string()
            };
            self.xtrace_write(&format!("+ (( {} ))", trace_expr));
        }
        self.arith_is_command = true;
        let result = self.eval_arith_expr(expr);
        self.arith_is_command = false;
        // Drain any non-fatal arithmetic error flag (e.g. "not a valid identifier"
        // from empty subscripts).  These are informational — they don't affect
        // the exit status of (( )).  Bash returns 0 for `(( a[""]=25 ))`.
        let had_nonfatal = crate::expand::take_arith_nonfatal_error();
        // Drain any (fatal) arithmetic error flag — (( )) errors are handled by exit status
        let had_error = crate::expand::take_arith_error();
        if had_error && !had_nonfatal {
            1
        } else if had_nonfatal {
            // Non-fatal errors: treat as if the expression evaluated to non-zero
            // (exit 0), matching bash behavior where (( a[""]=25 )) returns 0.
            0
        } else if result != 0 {
            0
        } else {
            1
        }
    }

    pub(crate) fn io_error_message(e: &std::io::Error) -> &'static str {
        match e.kind() {
            std::io::ErrorKind::NotFound => "No such file or directory",
            std::io::ErrorKind::PermissionDenied => "Permission denied",
            std::io::ErrorKind::AlreadyExists => "File exists",
            std::io::ErrorKind::BrokenPipe => "Broken pipe",
            _ => {
                // Check raw OS error for more specific messages
                #[cfg(unix)]
                if let Some(errno) = e.raw_os_error() {
                    match errno {
                        libc::EBADF => return "Bad file descriptor",
                        libc::ENOENT => return "No such file or directory",
                        libc::EACCES => return "Permission denied",
                        libc::EISDIR => return "Is a directory",
                        libc::ENOTDIR => return "Not a directory",
                        libc::ENODEV => return "No such device or address",
                        libc::ENXIO => return "No such device or address",
                        _ => {}
                    }
                }
                "No such file or directory"
            }
        }
    }
}

pub fn case_pattern_match(text: &str, pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    shell_pattern_match(text, pattern)
}

/// Decode a PUA-encoded raw byte character (U+E000..U+E0FF) back to its
/// original byte value (U+0000..U+00FF).  Non-PUA characters are returned
/// as-is.  This allows pattern matching to treat escape-derived bytes
/// (e.g. `$'\001'` → PUA U+E001) the same as source-literal bytes
/// (literal 0x01 in the file).
#[inline]
fn decode_pua(c: char) -> char {
    let v = c as u32;
    if (0xE000..=0xE0FF).contains(&v) {
        char::from_u32(v - 0xE000).unwrap_or(c)
    } else {
        c
    }
}

/// Case-insensitive character comparison for nocasematch (commands.rs copy).
/// Also decodes PUA-encoded raw bytes before comparison.
#[inline]
fn chars_eq_nocase(a: char, b: char, nocase: bool) -> bool {
    if a == b {
        return true;
    }
    // Compare after decoding PUA-encoded raw bytes so that
    // escape-derived \001 (PUA U+E001) matches source-literal \001 (U+0001).
    let da = decode_pua(a);
    let db = decode_pua(b);
    if da == db {
        return true;
    }
    if nocase {
        let mut la = da.to_lowercase();
        let mut lb = db.to_lowercase();
        loop {
            match (la.next(), lb.next()) {
                (Some(x), Some(y)) if x == y => continue,
                (None, None) => return true,
                _ => return false,
            }
        }
    }
    false
}

/// Case-insensitive range check for nocasematch (commands.rs copy).
#[inline]
fn char_in_range_nocase(ch: char, lo: char, hi: char, nocase: bool) -> bool {
    // Decode PUA before range comparison
    let ch = decode_pua(ch);
    let lo = decode_pua(lo);
    let hi = decode_pua(hi);
    if ch >= lo && ch <= hi {
        return true;
    }
    if nocase {
        for lc in ch.to_lowercase() {
            if lc >= lo.to_lowercase().next().unwrap_or(lo)
                && lc <= hi.to_lowercase().next().unwrap_or(hi)
            {
                return true;
            }
        }
        for uc in ch.to_uppercase() {
            if uc >= lo.to_uppercase().next().unwrap_or(lo)
                && uc <= hi.to_uppercase().next().unwrap_or(hi)
            {
                return true;
            }
        }
    }
    false
}

fn shell_pattern_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    pattern_match_impl(&t, 0, &p, 0)
}

/// Match *(alt1|alt2|...) — zero or more matches of any alternative
fn extglob_star_match(
    text: &[char],
    ti: usize,
    alts: &[Vec<char>],
    pattern: &[char],
    rest_pi: usize,
) -> bool {
    // Try matching rest directly (zero matches)
    if pattern_match_impl(text, ti, pattern, rest_pi) {
        return true;
    }
    // Try each alternative consuming some text, then recurse
    for alt in alts {
        for end in ti + 1..=text.len() {
            if pattern_match_impl(&text[ti..end], 0, alt, 0) {
                // Matched alt from ti..end, now try * again from end
                if extglob_star_match(text, end, alts, pattern, rest_pi) {
                    return true;
                }
            }
        }
    }
    false
}

/// Match +(alt1|alt2|...) — one or more matches of any alternative
fn extglob_plus_match(
    text: &[char],
    ti: usize,
    alts: &[Vec<char>],
    pattern: &[char],
    rest_pi: usize,
) -> bool {
    // Must match at least one alternative
    for alt in alts {
        for end in ti + 1..=text.len() {
            if pattern_match_impl(&text[ti..end], 0, alt, 0) {
                // After one match, try rest (like * from here)
                if pattern_match_impl(text, end, pattern, rest_pi) {
                    return true;
                }
                // Or try more matches
                if extglob_star_match(text, end, alts, pattern, rest_pi) {
                    return true;
                }
            }
        }
    }
    false
}

/// Find the matching closing ')' for an extglob pattern, handling nesting.
fn find_extglob_close(pattern: &[char], start: usize) -> Option<usize> {
    let mut depth = 1;
    let mut i = start;
    while i < pattern.len() {
        if pattern[i] == '(' && i > 0 && matches!(pattern[i - 1], '@' | '?' | '*' | '+' | '!') {
            depth += 1;
        } else if pattern[i] == ')' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Split extglob alternatives at top-level '|' characters.
fn split_extglob_alts(pattern: &[char]) -> Vec<Vec<char>> {
    let mut alts = Vec::new();
    let mut current = Vec::new();
    let mut depth = 0;
    for &ch in pattern {
        if ch == '(' {
            depth += 1;
            current.push(ch);
        } else if ch == ')' {
            depth -= 1;
            current.push(ch);
        } else if ch == '|' && depth == 0 {
            alts.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    alts.push(current);
    alts
}

fn pattern_match_impl(text: &[char], ti: usize, pattern: &[char], pi: usize) -> bool {
    let nocase = crate::expand::get_nocasematch();
    let mut ti = ti;
    let mut pi = pi;

    while pi < pattern.len() {
        // Extglob: @(...), ?(...), *(...), +(...), !(...)
        if pi + 1 < pattern.len()
            && pattern[pi + 1] == '('
            && matches!(pattern[pi], '@' | '?' | '*' | '+' | '!')
        {
            let op = pattern[pi];
            if let Some(close) = find_extglob_close(pattern, pi + 2) {
                let inner: Vec<char> = pattern[pi + 2..close].to_vec();
                let rest_pi = close + 1;
                let alts = split_extglob_alts(&inner);

                // Check for incomplete bracket expressions in alternatives
                // If any alternative has '[' without matching ']', the entire
                // extglob is malformed and should be treated as literal
                let has_incomplete_bracket = alts.iter().any(|alt| {
                    let mut i = 0;
                    while i < alt.len() {
                        if alt[i] == '[' {
                            let start = i + 1;
                            // Skip ! or ^ at start
                            let mut j = start;
                            if j < alt.len() && (alt[j] == '!' || alt[j] == '^') {
                                j += 1;
                            }
                            // Skip ] at first position (literal)
                            if j < alt.len() && alt[j] == ']' {
                                j += 1;
                            }
                            let mut found_close = false;
                            while j < alt.len() {
                                if alt[j] == ']' {
                                    found_close = true;
                                    break;
                                }
                                j += 1;
                            }
                            if !found_close {
                                return true;
                            }
                            i = j + 1;
                        } else {
                            i += 1;
                        }
                    }
                    false
                });

                if has_incomplete_bracket {
                    // Malformed extglob — fall through to literal matching
                    // (the `*(` is not treated as extglob syntax)
                } else {
                    match op {
                        '@' => {
                            // Exactly one match of the alternatives
                            for alt in &alts {
                                let mut combined = alt.clone();
                                combined.extend_from_slice(&pattern[rest_pi..]);
                                if pattern_match_impl(text, ti, &combined, 0) {
                                    return true;
                                }
                            }
                            return false;
                        }
                        '?' => {
                            // Zero or one match
                            // Try with zero matches (skip the extglob)
                            if pattern_match_impl(text, ti, pattern, rest_pi) {
                                return true;
                            }
                            // Try with one match
                            for alt in &alts {
                                let mut combined = alt.clone();
                                combined.extend_from_slice(&pattern[rest_pi..]);
                                if pattern_match_impl(text, ti, &combined, 0) {
                                    return true;
                                }
                            }
                            return false;
                        }
                        '*' => {
                            return extglob_star_match(text, ti, &alts, pattern, rest_pi);
                        }
                        '+' => {
                            return extglob_plus_match(text, ti, &alts, pattern, rest_pi);
                        }
                        '!' => {
                            // Anything that doesn't match any of the alternatives
                            // Try all possible lengths of text
                            for end in ti..=text.len() {
                                let mut any_match = false;
                                for alt in &alts {
                                    if pattern_match_impl(&text[ti..end], 0, alt, 0) {
                                        any_match = true;
                                        break;
                                    }
                                }
                                if !any_match && pattern_match_impl(text, end, pattern, rest_pi) {
                                    return true;
                                }
                            }
                            return false;
                        }
                        _ => unreachable!(),
                    }
                } // end else (not has_incomplete_bracket)
            }
        }

        match pattern[pi] {
            // \x00 prefix means the next char is quoted (literal, not a glob char)
            '\x00' => {
                pi += 1;
                if pi >= pattern.len() {
                    return false;
                }
                if ti >= text.len() || !chars_eq_nocase(text[ti], pattern[pi], nocase) {
                    return false;
                }
                ti += 1;
                pi += 1;
            }
            '*' => {
                pi += 1;
                // Skip consecutive '*' but NOT if the next '*' starts an extglob '*(...)'
                while pi < pattern.len()
                    && pattern[pi] == '*'
                    && !(pi + 1 < pattern.len() && pattern[pi + 1] == '(')
                {
                    pi += 1;
                }
                if pi == pattern.len() {
                    return true;
                }
                for i in ti..=text.len() {
                    if pattern_match_impl(text, i, pattern, pi) {
                        return true;
                    }
                }
                return false;
            }
            '?' => {
                if ti >= text.len() {
                    return false;
                }
                ti += 1;
                pi += 1;
            }
            '[' => {
                if ti >= text.len() {
                    return false;
                }
                let bracket_start = pi;
                pi += 1;
                let negate = pi < pattern.len() && (pattern[pi] == '!' || pattern[pi] == '^');
                if negate {
                    pi += 1;
                }
                let mut matched = false;
                let ch = text[ti];
                // In POSIX, ] at the start of a bracket expression is a literal
                let bracket_first = pi;
                while pi < pattern.len() && (pattern[pi] != ']' || pi == bracket_first) {
                    // Handle backslash or \x00 escape inside bracket
                    if (pattern[pi] == '\\' || pattern[pi] == '\x00') && pi + 1 < pattern.len() {
                        pi += 1; // skip backslash
                        if chars_eq_nocase(ch, pattern[pi], nocase) {
                            matched = true;
                        }
                        pi += 1;
                        continue;
                    }
                    // POSIX character class: [:class:]
                    if pi + 1 < pattern.len() && pattern[pi] == '[' && pattern[pi + 1] == ':' {
                        // Find closing :]
                        if let Some(end) =
                            pattern[pi + 2..]
                                .iter()
                                .position(|&c| c == ':')
                                .filter(|&pos| {
                                    pi + 2 + pos + 1 < pattern.len()
                                        && pattern[pi + 2 + pos + 1] == ']'
                                })
                        {
                            let class_name: String = pattern[pi + 2..pi + 2 + end].iter().collect();
                            let in_class = crate::expand::pattern_char_in_class(ch, &class_name);
                            if in_class {
                                matched = true;
                            }
                            pi = pi + 2 + end + 2; // skip past :]
                            continue;
                        }
                    }
                    // POSIX equivalence class: [=x=]
                    if pi + 1 < pattern.len()
                        && pattern[pi] == '['
                        && pattern[pi + 1] == '='
                        && let Some(end) =
                            pattern[pi + 2..]
                                .iter()
                                .position(|&c| c == '=')
                                .filter(|&pos| {
                                    pi + 2 + pos + 1 < pattern.len()
                                        && pattern[pi + 2 + pos + 1] == ']'
                                })
                    {
                        let equiv: String = pattern[pi + 2..pi + 2 + end].iter().collect();
                        if equiv.len() == 1
                            && chars_eq_nocase(ch, equiv.chars().next().unwrap(), nocase)
                        {
                            matched = true;
                        }
                        pi = pi + 2 + end + 2;
                        continue;
                    }
                    // POSIX collating symbol: [.x.] or [.name.]
                    if pi + 1 < pattern.len()
                        && pattern[pi] == '['
                        && pattern[pi + 1] == '.'
                        && let Some(end) =
                            pattern[pi + 2..]
                                .iter()
                                .position(|&c| c == '.')
                                .filter(|&pos| {
                                    pi + 2 + pos + 1 < pattern.len()
                                        && pattern[pi + 2 + pos + 1] == ']'
                                })
                    {
                        // Extract the collating element name
                        let elem: String = pattern[pi + 2..pi + 2 + end].iter().collect();
                        // For single-char elements, match directly
                        // For multi-char or named elements, use lookup
                        let collating_char = match elem.as_str() {
                            "hyphen" | "-" => Some('-'),
                            "space" | " " => Some(' '),
                            "tab" => Some('\t'),
                            "newline" => Some('\n'),
                            "grave-accent" | "`" => Some('`'),
                            s if s.len() == 1 => s.chars().next(),
                            _ => None, // multi-char collating elements not fully supported
                        };
                        // Check if this is part of a range: [.a.]-[.z.]
                        let collating_end_pi = pi + 2 + end + 2;
                        if collating_end_pi + 1 < pattern.len()
                            && pattern[collating_end_pi] == '-'
                            && pattern[collating_end_pi + 1] != ']'
                        {
                            // Check if range end is another collating symbol or a literal
                            if collating_end_pi + 2 < pattern.len()
                                && pattern[collating_end_pi + 1] == '['
                                && pattern[collating_end_pi + 2] == '.'
                            {
                                // Range: [.x.]-[.y.]
                                if let Some(end2) = pattern[collating_end_pi + 3..]
                                    .iter()
                                    .position(|&c| c == '.')
                                    .filter(|&pos| {
                                        collating_end_pi + 3 + pos + 1 < pattern.len()
                                            && pattern[collating_end_pi + 3 + pos + 1] == ']'
                                    })
                                {
                                    let elem2: String = pattern
                                        [collating_end_pi + 3..collating_end_pi + 3 + end2]
                                        .iter()
                                        .collect();
                                    let range_start = match elem.as_str() {
                                        s if s.len() == 1 => s.chars().next(),
                                        _ => collating_char,
                                    };
                                    let range_end = match elem2.as_str() {
                                        s if s.len() == 1 => s.chars().next(),
                                        _ => None,
                                    };
                                    if let (Some(rs), Some(re)) = (range_start, range_end)
                                        && char_in_range_nocase(ch, rs, re, nocase)
                                    {
                                        matched = true;
                                    }
                                    pi = collating_end_pi + 3 + end2 + 2;
                                    continue;
                                }
                            } else {
                                // Range: [.x.]-y (collating start, literal end)
                                let range_end = pattern[collating_end_pi + 1];
                                if let Some(rs) = collating_char
                                    && char_in_range_nocase(ch, rs, range_end, nocase)
                                {
                                    matched = true;
                                }
                                pi = collating_end_pi + 2;
                                continue;
                            }
                        }
                        if let Some(cc) = collating_char
                            && chars_eq_nocase(ch, cc, nocase)
                        {
                            matched = true;
                        }
                        pi = collating_end_pi;
                        continue;
                    }
                    if pi + 2 < pattern.len() && pattern[pi + 1] == '-' && pattern[pi + 2] != ']' {
                        if char_in_range_nocase(ch, pattern[pi], pattern[pi + 2], nocase) {
                            matched = true;
                        }
                        pi += 3;
                    } else {
                        if chars_eq_nocase(ch, pattern[pi], nocase) {
                            matched = true;
                        }
                        pi += 1;
                    }
                }
                if pi < pattern.len() {
                    pi += 1; // skip closing ]
                } else {
                    // Unclosed bracket expression — treat [ as literal
                    if ti >= text.len() || text[ti] != '[' {
                        return false;
                    }
                    ti += 1;
                    pi = bracket_start + 1;
                    continue;
                }
                if matched == negate {
                    return false;
                }
                ti += 1;
            }
            '\\' => {
                pi += 1;
                if pi >= pattern.len()
                    || ti >= text.len()
                    || !chars_eq_nocase(text[ti], pattern[pi], nocase)
                {
                    return false;
                }
                ti += 1;
                pi += 1;
            }
            ch => {
                if ti >= text.len() || !chars_eq_nocase(text[ti], ch, nocase) {
                    return false;
                }
                ti += 1;
                pi += 1;
            }
        }
    }

    ti == text.len()
}
