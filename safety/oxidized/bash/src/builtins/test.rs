use super::*;

pub(super) fn builtin_test(shell: &mut Shell, args: &[String]) -> i32 {
    eval_test_expr(args, shell, "test", false)
}

pub(super) fn builtin_test_bracket(shell: &mut Shell, args: &[String]) -> i32 {
    // Remove trailing ]
    let args = if args.last().map(|s| s.as_str()) == Some("]") {
        &args[..args.len() - 1]
    } else {
        eprintln!("{}: [: missing `]'", shell.error_prefix());
        return 2;
    };
    eval_test_expr(args, shell, "[", false)
}

pub(super) fn test_paren_error(shell: &Shell, cmd_name: &str) {
    if cmd_name == "[" {
        eprintln!(
            "{}: {}: `)' expected, found ]",
            shell.error_prefix(),
            cmd_name
        );
    } else {
        eprintln!("{}: {}: `)' expected", shell.error_prefix(), cmd_name);
    }
}

pub(super) fn eval_test_expr(
    args: &[String],
    shell: &mut Shell,
    cmd_name: &str,
    sub_expr: bool,
) -> i32 {
    if args.is_empty() {
        return 1; // Empty test is false
    }

    if args.len() == 1 {
        // Single arg: true if non-empty
        return if args[0].is_empty() { 1 } else { 0 };
    }

    if args.len() == 2 {
        if let Some(answer) = file_test(&args[0], &args[1]) {
            return if answer { 0 } else { 1 };
        }
        match args[0].as_str() {
            "!" => {
                return if eval_test_expr(&args[1..], shell, cmd_name, true) == 0 {
                    1
                } else {
                    0
                };
            }
            "-n" => return if !args[1].is_empty() { 0 } else { 1 },
            "-z" => return if args[1].is_empty() { 0 } else { 1 },
            "-v" => {
                let name = &args[1];
                let is_set = if let Some(bracket) = name.find('[') {
                    let base = &name[..bracket];
                    let idx = &name[bracket + 1..name.len() - 1];
                    if idx == "@" || idx == "*" {
                        // Post-bash-5.1 behavior for [ -v name[@] ] / [ -v name[*] ]:
                        // - Assoc arrays: check if "@"/"*" is a literal key → usually false
                        // - Indexed arrays: check if the array has any elements → true/false
                        // - Scalars: check if the variable is set (even if empty)
                        if shell.assoc_arrays.contains_key(base) {
                            shell
                                .assoc_arrays
                                .get(base)
                                .is_some_and(|a| a.contains_key(idx))
                        } else if let Some(a) = shell.arrays.get(base) {
                            // Indexed array: true if any element is set (Some)
                            a.iter().any(|v| v.is_some())
                        } else {
                            // Scalar: [ -v scalar[@] ] checks if scalar is set
                            shell.vars.contains_key(base)
                        }
                    } else {
                        // Specific index: check if element exists
                        if shell.arrays.contains_key(base) {
                            // Use arithmetic evaluation for the subscript,
                            // matching bash's behavior where `test -v a[expr]`
                            // evaluates expr through arithmetic.
                            let aeo = shell
                                .shopt_options
                                .get("assoc_expand_once")
                                .copied()
                                .unwrap_or(false)
                                || shell
                                    .shopt_options
                                    .get("array_expand_once")
                                    .copied()
                                    .unwrap_or(false);
                            if aeo {
                                shell.arith_skip_comsub_expand = true;
                            }
                            let raw_idx = shell.eval_arith_expr(idx);
                            shell.arith_skip_comsub_expand = false;
                            if crate::expand::take_arith_error() {
                                false
                            } else {
                                let n = if raw_idx < 0 {
                                    let a = shell.arrays.get(base);
                                    let len = a
                                        .map(|a| crate::interpreter::array_effective_len(a) as i64)
                                        .unwrap_or(0);
                                    (len + raw_idx).max(0) as usize
                                } else {
                                    raw_idx as usize
                                };
                                shell
                                    .arrays
                                    .get(base)
                                    .is_some_and(|a| a.get(n).is_some_and(|v| v.is_some()))
                            }
                        } else if shell.assoc_arrays.contains_key(base) {
                            // Re-expand subscript when assoc_expand_once is off,
                            // matching bash's behavior where `test -v aa["$key"]`
                            // re-evaluates $() and $var in the subscript.
                            let aeo = shell
                                .shopt_options
                                .get("assoc_expand_once")
                                .copied()
                                .unwrap_or(false);
                            let effective_idx = if aeo {
                                idx.to_string()
                            } else {
                                shell.expand_assoc_subscript(idx)
                            };
                            shell
                                .assoc_arrays
                                .get(base)
                                .is_some_and(|a| a.contains_key(effective_idx.as_str()))
                        } else if let Some(_val) = shell.vars.get(base) {
                            // Scalar with subscript: [ -v scalar[0] ] → true if set
                            // [ -v scalar[N] ] for N>0 → false
                            // Use arithmetic evaluation for the subscript
                            let aeo = shell
                                .shopt_options
                                .get("assoc_expand_once")
                                .copied()
                                .unwrap_or(false)
                                || shell
                                    .shopt_options
                                    .get("array_expand_once")
                                    .copied()
                                    .unwrap_or(false);
                            if aeo {
                                shell.arith_skip_comsub_expand = true;
                            }
                            let raw_idx = shell.eval_arith_expr(idx);
                            shell.arith_skip_comsub_expand = false;
                            if crate::expand::take_arith_error() {
                                false
                            } else {
                                raw_idx == 0
                            }
                        } else {
                            false
                        }
                    }
                } else {
                    // Bare name without subscript:
                    // For arrays, bash checks if element [0] is set.
                    // For assoc arrays, bash checks if key "0" is set.
                    if let Some(a) = shell.arrays.get(name.as_str()) {
                        // Indexed array: check if element [0] is set (Some, not None)
                        a.first().is_some_and(|v| v.is_some())
                    } else if let Some(a) = shell.assoc_arrays.get(name.as_str()) {
                        // Assoc array: check if key "0" is set
                        a.contains_key("0")
                    } else {
                        // Scalar variable
                        shell.vars.contains_key(name.as_str())
                    }
                };
                return if is_set { 0 } else { 1 };
            }
            "-t" => {
                let fd: i32 = match args[1].parse() {
                    Ok(v) => v,
                    Err(_) => {
                        eprintln!(
                            "{}: {}: {}: integer expected",
                            shell.error_prefix(),
                            cmd_name,
                            args[1]
                        );
                        return 2;
                    }
                };
                #[cfg(unix)]
                {
                    return if nix::unistd::isatty(fd).unwrap_or(false) {
                        0
                    } else {
                        1
                    };
                }
                #[cfg(not(unix))]
                {
                    let _ = fd;
                    return 1;
                }
            }
            "-o" => {
                // Shell option test
                let opt = &args[1];
                let is_set = match opt.as_str() {
                    "errexit" => shell.opt_errexit,
                    "nounset" => shell.opt_nounset,
                    "xtrace" => shell.opt_xtrace,
                    "noclobber" => shell.opt_noclobber,
                    "noglob" => shell.opt_noglob,
                    "noexec" => shell.opt_noexec,
                    "posix" => shell.opt_posix,
                    "pipefail" => shell.opt_pipefail,
                    _ => false,
                };
                return if is_set { 0 } else { 1 };
            }
            "-R" => {
                // Nameref test
                return if shell.namerefs.contains_key(args[1].as_str()) {
                    0
                } else {
                    1
                };
            }
            op if op.starts_with('-') => {
                // Unknown unary operator
                eprintln!(
                    "{}: {}: {}: unary operator expected",
                    shell.error_prefix(),
                    cmd_name,
                    op
                );
                return 2;
            }
            _ => {
                if args[0] == "(" && sub_expr {
                    // ( ) as sub-expression — paren error
                    test_paren_error(shell, cmd_name);
                } else {
                    // Two args, first is not a known unary operator
                    eprintln!(
                        "{}: {}: {}: unary operator expected",
                        shell.error_prefix(),
                        cmd_name,
                        args[0]
                    );
                }
                return 2;
            }
        }
    }

    if args.len() == 3 {
        // Handle ( expr ) grouping
        if args[0] == "(" && args[2] == ")" {
            return eval_test_expr(&args[1..2], shell, cmd_name, true);
        }
        match args[1].as_str() {
            "=" | "==" => return if args[0] == args[2] { 0 } else { 1 },
            "!=" => return if args[0] != args[2] { 0 } else { 1 },
            "<" => return if args[0] < args[2] { 0 } else { 1 },
            ">" => return if args[0] > args[2] { 0 } else { 1 },
            "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
                let prefix = shell.error_prefix();
                let a = match args[0].parse::<i64>() {
                    Ok(v) => v,
                    Err(_) => {
                        eprintln!("{}: {}: {}: integer expected", prefix, cmd_name, args[0]);
                        return 2;
                    }
                };
                let b = match args[2].parse::<i64>() {
                    Ok(v) => v,
                    Err(_) => {
                        eprintln!("{}: {}: {}: integer expected", prefix, cmd_name, args[2]);
                        return 2;
                    }
                };
                return match args[1].as_str() {
                    "-eq" => {
                        if a == b {
                            0
                        } else {
                            1
                        }
                    }
                    "-ne" => {
                        if a != b {
                            0
                        } else {
                            1
                        }
                    }
                    "-lt" => {
                        if a < b {
                            0
                        } else {
                            1
                        }
                    }
                    "-le" => {
                        if a <= b {
                            0
                        } else {
                            1
                        }
                    }
                    "-gt" => {
                        if a > b {
                            0
                        } else {
                            1
                        }
                    }
                    "-ge" => {
                        if a >= b {
                            0
                        } else {
                            1
                        }
                    }
                    _ => unreachable!(),
                };
            }
            "-nt" | "-ot" | "-ef" => {
                return if compare_files(&args[0], &args[1], &args[2]) {
                    0
                } else {
                    1
                };
            }
            // -a and -o as binary (AND/OR) — fall through to general handler
            "-a" | "-o" => {}
            _ => {
                // 3 args: middle arg is not a valid binary operator
                if args[0] == "!" {
                    // ! expr — fall through to general handler
                } else if args[0] == "(" {
                    // ( X — missing )
                    test_paren_error(shell, cmd_name);
                    return 2;
                } else {
                    eprintln!(
                        "{}: {}: {}: binary operator expected",
                        shell.error_prefix(),
                        cmd_name,
                        args[1]
                    );
                    return 2;
                }
            }
        }
    }

    // Handle parenthesized grouping: ( expr )
    if args.first().map(|s| s.as_str()) == Some("(") {
        // Find matching close paren, handling nesting
        let mut depth = 0;
        let mut close = None;
        for (i, arg) in args.iter().enumerate() {
            if arg == "(" {
                depth += 1;
            } else if arg == ")" {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
        }
        if let Some(close_idx) = close {
            if close_idx == args.len() - 1 {
                // All args are inside parens
                return eval_test_expr(&args[1..close_idx], shell, cmd_name, true);
            }
            // Parens with stuff after — continue processing
        } else {
            // Missing closing )
            test_paren_error(shell, cmd_name);
            return 2;
        }
    }

    // For many-arg expressions, detect structural errors before splitting on -a/-o
    if !sub_expr && args.len() >= 4 {
        // Flatten args outside parens and check for structural issues
        let mut depth = 0;
        // Check for trailing -a/-o with no right operand (at top paren level)
        for (i, arg) in args.iter().enumerate() {
            if arg == "(" {
                depth += 1;
            } else if arg == ")" {
                depth -= 1;
            } else if depth == 0 {
                // trailing -a/-o
                if (arg == "-a" || arg == "-o") && i == args.len() - 1 {
                    eprintln!("{}: {}: argument expected", shell.error_prefix(), cmd_name);
                    return 2;
                }
                // Check for value followed by binary op at end (e.g. `4 -ne` with nothing after)
                if i + 2 == args.len()
                    && !arg.starts_with('-')
                    && arg != "("
                    && arg != ")"
                    && is_test_binop(&args[i + 1])
                {
                    eprintln!(
                        "{}: {}: syntax error: `{}' unexpected",
                        shell.error_prefix(),
                        cmd_name,
                        args[i + 1]
                    );
                    return 2;
                }
                // Check for unary op at end with no argument after a complete expression
                if i + 1 == args.len()
                    && is_test_unop(arg)
                    && i >= 2
                    && !is_test_binop(&args[i - 1])
                    && args[i - 1] != "-a"
                    && args[i - 1] != "-o"
                {
                    eprintln!(
                        "{}: {}: syntax error: `{}' unexpected",
                        shell.error_prefix(),
                        cmd_name,
                        arg
                    );
                    return 2;
                }
                // Adjacent non-operators after -a/-o (e.g. `-a 3 4`)
                if i >= 1
                    && (args[i - 1] == "-a" || args[i - 1] == "-o")
                    && !arg.starts_with('-')
                    && arg != "("
                    && arg != ")"
                    && i + 1 < args.len()
                    && !is_test_binop(&args[i + 1])
                    && args[i + 1] != "-a"
                    && args[i + 1] != "-o"
                    && args[i + 1] != ")"
                    && !args[i + 1].starts_with('-')
                {
                    eprintln!("{}: {}: too many arguments", shell.error_prefix(), cmd_name);
                    return 2;
                }
            }
        }
    }

    // Handle -a (and) and -o (or), skipping inside parentheses
    {
        let mut depth = 0;
        for (i, arg) in args.iter().enumerate() {
            if arg == "(" {
                depth += 1;
            } else if arg == ")" {
                depth -= 1;
            } else if arg == "-a" && depth == 0 && i > 0 && i < args.len() - 1 {
                let left = eval_test_expr(&args[..i], shell, cmd_name, true);
                if left == 2 {
                    return 2;
                }
                let right = eval_test_expr(&args[i + 1..], shell, cmd_name, true);
                if right == 2 {
                    return 2;
                }
                return if left == 0 && right == 0 { 0 } else { 1 };
            }
        }
    }
    {
        let mut depth = 0;
        for (i, arg) in args.iter().enumerate() {
            if arg == "(" {
                depth += 1;
            } else if arg == ")" {
                depth -= 1;
            } else if arg == "-o" && depth == 0 && i > 0 && i < args.len() - 1 {
                let left = eval_test_expr(&args[..i], shell, cmd_name, true);
                if left == 2 {
                    return 2;
                }
                let right = eval_test_expr(&args[i + 1..], shell, cmd_name, true);
                if right == 2 {
                    return 2;
                }
                return if left == 0 || right == 0 { 0 } else { 1 };
            }
        }
    }

    // Handle ! prefix with 3+ args
    if args[0] == "!" {
        return if eval_test_expr(&args[1..], shell, cmd_name, true) == 0 {
            1
        } else {
            0
        };
    }

    // For 4+ args that didn't match any pattern: report appropriate error
    if args.len() >= 4 {
        // Check for trailing -a/-o with no right operand
        if args.last().is_some_and(|last| last == "-a" || last == "-o") {
            eprintln!("{}: {}: argument expected", shell.error_prefix(), cmd_name);
            return 2;
        }
        // Check for repeated operators or misplaced tokens
        for i in 0..args.len() {
            let a = &args[i];
            if is_test_binop(a) && i + 1 < args.len() && is_test_binop(&args[i + 1]) {
                eprintln!(
                    "{}: {}: syntax error: `{}' unexpected",
                    shell.error_prefix(),
                    cmd_name,
                    args[i + 1]
                );
                return 2;
            }
            if is_test_unop(a) && i + 1 < args.len() && is_test_binop(&args[i + 1]) {
                eprintln!(
                    "{}: {}: syntax error: `{}' unexpected",
                    shell.error_prefix(),
                    cmd_name,
                    args[i + 1]
                );
                return 2;
            }
        }
        eprintln!("{}: {}: too many arguments", shell.error_prefix(), cmd_name);
        return 2;
    }

    1 // Default: false
}

pub(super) fn is_test_binop(s: &str) -> bool {
    matches!(
        s,
        "-eq"
            | "-ne"
            | "-lt"
            | "-le"
            | "-gt"
            | "-ge"
            | "-nt"
            | "-ot"
            | "-ef"
            | "="
            | "=="
            | "!="
            | "<"
            | ">"
    )
}

pub(super) fn is_test_unop(s: &str) -> bool {
    matches!(
        s,
        "-a" | "-b"
            | "-c"
            | "-d"
            | "-e"
            | "-f"
            | "-g"
            | "-h"
            | "-k"
            | "-n"
            | "-p"
            | "-r"
            | "-s"
            | "-t"
            | "-u"
            | "-w"
            | "-x"
            | "-z"
            | "-G"
            | "-L"
            | "-N"
            | "-O"
            | "-R"
            | "-S"
            | "-v"
            | "-o"
    )
}

/// What `test`, `[` and `[[` say about a file, or nothing if `op` is not about files.
pub fn file_test(op: &str, name: &str) -> Option<bool> {
    use nix::unistd::AccessFlags;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let path = super::to_os_string(name);
    let may = |mode| {
        // With the effective user, as is done when the file is opened.
        nix::unistd::faccessat(
            None,
            path.as_os_str(),
            mode,
            nix::fcntl::AtFlags::AT_EACCESS,
        )
        .is_ok()
    };
    let is =
        |check: fn(&std::fs::Metadata) -> bool| std::fs::metadata(&path).is_ok_and(|m| check(&m));
    Some(match op {
        "-e" | "-a" => is(|_| true),
        "-f" => is(|m| m.is_file()),
        "-d" => is(|m| m.is_dir()),
        "-s" => is(|m| m.len() > 0),
        "-b" => is(|m| m.file_type().is_block_device()),
        "-c" => is(|m| m.file_type().is_char_device()),
        "-p" => is(|m| m.file_type().is_fifo()),
        "-S" => is(|m| m.file_type().is_socket()),
        "-u" => is(|m| m.mode() & 0o4000 != 0),
        "-g" => is(|m| m.mode() & 0o2000 != 0),
        "-k" => is(|m| m.mode() & 0o1000 != 0),
        "-O" => is(|m| m.uid() == unsafe { libc::geteuid() }),
        "-G" => is(|m| m.gid() == unsafe { libc::getegid() }),
        "-N" => is(|m| (m.mtime(), m.mtime_nsec()) > (m.atime(), m.atime_nsec())),
        "-L" | "-h" => std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink()),
        "-r" => may(AccessFlags::R_OK),
        "-w" => may(AccessFlags::W_OK),
        "-x" => may(AccessFlags::X_OK),
        _ => return None,
    })
}

/// `-nt`, `-ot` and `-ef`. A file that exists is newer than one that does not.
pub fn compare_files(left: &str, op: &str, right: &str) -> bool {
    use std::os::unix::fs::MetadataExt;

    let [left, right] = [left, right].map(|name| std::fs::metadata(super::to_os_string(name)).ok());
    if op == "-ef" {
        let id = |m: std::fs::Metadata| (m.dev(), m.ino());
        return left.is_some() && left.map(id) == right.map(id);
    }
    let [left, right] = [left, right].map(|m| m.map(|m| (m.mtime(), m.mtime_nsec())));
    if op == "-nt" {
        left > right
    } else {
        left < right
    }
}
