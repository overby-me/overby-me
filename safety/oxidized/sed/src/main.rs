mod engine;
mod in_place;
mod input;
mod long_options;
mod parser;
mod posix;
mod regex_util;
mod sigpipe;
mod text;
mod types;
mod util;
mod written;

#[allow(unused_imports)]
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::process;

use engine::Engine;
use input::Input;
use parser::Parser;
use types::{Options, ScriptEntry, ScriptSource};

/// Format an IO error like GNU sed (strip Rust's "(os error N)" suffix)
pub fn fmt_io_err(e: &io::Error) -> String {
    let msg = e.to_string();
    if let Some(code) = e.raw_os_error() {
        msg.strip_suffix(&format!(" (os error {code})"))
            .unwrap_or(&msg)
            .to_string()
    } else {
        msg
    }
}

fn print_usage(out: &mut dyn io::Write, full: bool) {
    let _ = writeln!(out, "Usage: sed [OPTION]... {{script}} [input-file]...");
    let _ = writeln!(
        out,
        "  -n, --quiet, --silent    suppress automatic printing"
    );
    let _ = writeln!(out, "  -e script                add commands");
    let _ = writeln!(out, "  -f file                  add commands from file");
    let _ = writeln!(out, "  -i[SUFFIX]               edit files in place");
    let _ = writeln!(out, "  -E, -r, --regexp-extended use extended regexes");
    let _ = writeln!(out, "  -s, --separate           treat files as separate");
    let _ = writeln!(out, "  -u, --unbuffered         unbuffered I/O");
    let _ = writeln!(out, "  -z, --null-data          NUL-separated lines");
    let _ = writeln!(out, "  --posix                  disable extensions");
    let _ = writeln!(out, "  --version                print version");
    let _ = writeln!(out);
    if full {
        let _ = writeln!(out, "E-mail bug reports to: bug-sed@gnu.org");
    }
}

fn resolve_symlinks(path: &str) -> String {
    let mut current = std::path::PathBuf::from(text::to_os(path));
    for _ in 0..40 {
        // limit to prevent infinite loops
        match std::fs::read_link(&current) {
            Ok(target) => {
                if target.is_relative() {
                    if let Some(parent) = current.parent() {
                        current = parent.join(&target);
                    } else {
                        current = target;
                    }
                } else {
                    current = target;
                }
            }
            Err(_) => break, // not a symlink or error
        }
    }
    text::decode(current.as_os_str().as_encoded_bytes())
}

fn collect_labels(commands: &[types::SedCommand], labels: &mut std::collections::HashSet<String>) {
    for cmd in commands {
        if let types::Command::Label(l) = &cmd.command {
            labels.insert(l.clone());
        }
        if let types::Command::Block(inner) = &cmd.command {
            collect_labels(inner, labels);
        }
    }
}

fn collect_branches(commands: &[types::SedCommand], branches: &mut Vec<String>) {
    for cmd in commands {
        match &cmd.command {
            types::Command::Branch(Some(l))
            | types::Command::BranchIfSub(Some(l))
            | types::Command::BranchIfNoSub(Some(l)) => {
                branches.push(l.clone());
            }
            types::Command::Block(inner) => {
                collect_branches(inner, branches);
            }
            _ => {}
        }
    }
}

/// The files that `w` and `W` write to are there and empty from the start.
fn empty_written_files(commands: &[types::SedCommand]) {
    for command in commands {
        let file = match &command.command {
            types::Command::WriteFile(file) | types::Command::WriteFirstLine(file) => file,
            types::Command::Substitute { flags, .. } => match &flags.write_file {
                Some(file) => file,
                None => continue,
            },
            types::Command::Block(inner) => {
                empty_written_files(inner);
                continue;
            }
            _ => continue,
        };
        if matches!(file.as_str(), "/dev/stdout" | "/dev/stderr") {
            continue;
        }
        if let Err(e) = std::fs::File::create(text::to_os(file)) {
            eprintln!("sed: couldn't open file {file}: {}", fmt_io_err(&e));
            process::exit(4);
        }
    }
}

fn validate_labels(commands: &[types::SedCommand]) {
    let mut labels = std::collections::HashSet::new();
    let mut branches = Vec::new();
    collect_labels(commands, &mut labels);
    collect_branches(commands, &mut branches);
    for label in &branches {
        if !labels.contains(label) {
            eprintln!("sed: can't find label for jump to '{label}'");
            process::exit(1);
        }
    }
}

/// Whether `-e` or `-f` appears anywhere, which is what decides that no
/// operand is the script.
///
/// Reads the same grammar the walk below does, and stops at the first option
/// in a cluster that swallows the rest of it: `-e`/`-f` take what follows as
/// their argument, and `-i` takes it as a suffix - so the `e` in `-ie` is a
/// backup suffix, not an expression.
fn has_script_option(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            return false;
        }
        if arg == "--expression" || arg == "--file" {
            return true;
        }
        if arg.starts_with("--expression=") || arg.starts_with("--file=") {
            return true;
        }
        if !arg.starts_with('-') || arg.starts_with("--") || arg.len() < 2 {
            continue;
        }
        for c in arg[1..].chars() {
            match c {
                'e' | 'f' => return true,
                'i' => break,
                _ => {}
            }
        }
    }
    false
}

fn read_script_file(path: &str) -> Result<String, String> {
    let bytes = if path == "-" {
        let mut buf = Vec::new();
        io::stdin()
            .read_to_end(&mut buf)
            .map_err(|e| format!("sed: -: {}", fmt_io_err(&e)))?;
        buf
    } else {
        std::fs::read(text::to_os(path)).map_err(|e| format!("sed: {path}: {}", fmt_io_err(&e)))?
    };
    Ok(text::decode(&bytes))
}

fn parse_options() -> Options {
    let args = long_options::LongOptions {
        program: "sed",
        names: &[
            "binary",
            "debug",
            "expression=",
            "file=",
            "follow-symlinks",
            "help",
            "in-place=?",
            "line-length=",
            "null-data",
            "posix",
            "quiet",
            "regexp-extended",
            "sandbox",
            "separate",
            "silent",
            "unbuffered",
            "version",
            "zero-terminated",
        ],
        short_with_value: "efl",
        in_order: false,
        failure: 1,
    }
    .complete(
        std::env::args_os()
            .skip(1)
            .map(|arg| text::decode(std::os::unix::ffi::OsStrExt::as_bytes(arg.as_os_str()))),
    );
    let mut expr_count = 0usize; // tracks -e expression numbering
    let mut opts = Options {
        in_place: None,
        quiet: false,
        extended: false,
        scripts: Vec::new(),
        files: Vec::new(),
        posix: false,
        unbuffered: false,
        null_data: false,
        separate: false,
        sandbox: false,
        follow_symlinks: false,
        line_length: 70,
    };

    // Whether a script is supplied by an option, decided before the walk
    // rather than during it.
    //
    // POSIX and GNU both say the first operand is the script only when no -e
    // and no -f was given, and "was given" is about the whole command line,
    // not about what has been seen so far. Deciding it positionally makes
    // `sed -i FILE -e SCRIPT` take FILE as the script, which is the order
    // nixpkgs' libtool fixup uses: it failed with "can't find label for jump
    // to `.sh'", having parsed ./ltmain.sh as a `t` command.
    let scripted = has_script_option(&args);

    let mut i = 0;
    let mut saw_dashdash = false;

    while i < args.len() {
        if saw_dashdash {
            opts.files.push(args[i].clone());
            i += 1;
            continue;
        }

        match args[i].as_str() {
            "--" => {
                saw_dashdash = true;
                i += 1;
            }
            "--version" => {
                println!("sed (oxidized-sed) {}", env!("CARGO_PKG_VERSION"));
                process::exit(0);
            }
            "--help" => {
                print_usage(&mut io::stdout(), true);
                process::exit(0);
            }
            "-n" | "--quiet" | "--silent" => {
                opts.quiet = true;
                i += 1;
            }
            "-E" | "-r" | "--regexp-extended" => {
                opts.extended = true;
                i += 1;
            }
            "-e" => {
                i += 1;
                if i < args.len() {
                    expr_count += 1;
                    opts.scripts.push(ScriptEntry {
                        source: ScriptSource::Expression(expr_count),
                        content: args[i].clone(),
                    });
                }
                i += 1;
            }
            "-f" => {
                i += 1;
                if i < args.len() {
                    match read_script_file(&args[i]) {
                        Ok(content) => opts.scripts.push(ScriptEntry {
                            source: ScriptSource::File(args[i].clone()),
                            content,
                        }),
                        Err(e) => {
                            eprintln!("{e}");
                            process::exit(2);
                        }
                    }
                }
                i += 1;
            }
            "-i" => {
                opts.in_place = Some(String::new());
                i += 1;
            }
            "--debug" | "--binary" => i += 1,
            "--in-place" => {
                opts.in_place = Some(String::new());
                i += 1;
            }
            arg if arg.starts_with("--in-place=") => {
                opts.in_place = Some(arg["--in-place=".len()..].to_string());
                i += 1;
            }
            arg if arg.starts_with("--expression=") => {
                expr_count += 1;
                opts.scripts.push(ScriptEntry {
                    source: ScriptSource::Expression(expr_count),
                    content: arg["--expression=".len()..].to_string(),
                });
                i += 1;
            }
            arg if arg.starts_with("--file=") => {
                let file = &arg["--file=".len()..];
                match read_script_file(file) {
                    Ok(content) => opts.scripts.push(ScriptEntry {
                        source: ScriptSource::File(file.to_string()),
                        content,
                    }),
                    Err(e) => {
                        eprintln!("{e}");
                        process::exit(2);
                    }
                }
                i += 1;
            }
            arg if arg.starts_with("--line-length=") => {
                opts.line_length = arg["--line-length=".len()..].parse().unwrap_or(70);
                i += 1;
            }
            "-s" | "--separate" => {
                opts.separate = true;
                i += 1;
            }
            "-u" | "--unbuffered" => {
                opts.unbuffered = true;
                i += 1;
            }
            "-z" | "--null-data" | "--zero-terminated" => {
                opts.null_data = true;
                i += 1;
            }
            "--posix" => {
                opts.posix = true;
                i += 1;
            }
            "--sandbox" => {
                opts.sandbox = true;
                i += 1;
            }
            "--follow-symlinks" => {
                opts.follow_symlinks = true;
                i += 1;
            }
            "-l" => {
                i += 1;
                if i < args.len() {
                    opts.line_length = args[i].parse().unwrap_or(70);
                }
                i += 1;
            }
            arg if arg.starts_with("-i") => {
                opts.in_place = Some(arg[2..].to_string());
                i += 1;
            }
            arg if arg.starts_with("-e") => {
                expr_count += 1;
                opts.scripts.push(ScriptEntry {
                    source: ScriptSource::Expression(expr_count),
                    content: arg[2..].to_string(),
                });
                i += 1;
            }
            arg if arg.starts_with("-f") => {
                let file = &arg[2..];
                match read_script_file(file) {
                    Ok(content) => opts.scripts.push(ScriptEntry {
                        source: ScriptSource::File(file.to_string()),
                        content,
                    }),
                    Err(e) => {
                        eprintln!("{e}");
                        process::exit(2);
                    }
                }
                i += 1;
            }
            // Combined short flags like -ne, -nE
            arg if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 => {
                let chars: Vec<char> = arg[1..].chars().collect();
                let mut j = 0;
                while j < chars.len() {
                    match chars[j] {
                        'n' => opts.quiet = true,
                        'E' | 'r' => opts.extended = true,
                        'u' => opts.unbuffered = true,
                        'z' => opts.null_data = true,
                        's' => opts.separate = true,
                        'e' => {
                            expr_count += 1;
                            let rest: String = chars[j + 1..].iter().collect();
                            if !rest.is_empty() {
                                opts.scripts.push(ScriptEntry {
                                    source: ScriptSource::Expression(expr_count),
                                    content: rest,
                                });
                            } else {
                                i += 1;
                                if i < args.len() {
                                    opts.scripts.push(ScriptEntry {
                                        source: ScriptSource::Expression(expr_count),
                                        content: args[i].clone(),
                                    });
                                }
                            }
                            j = chars.len();
                            continue;
                        }
                        'f' => {
                            let rest: String = chars[j + 1..].iter().collect();
                            let file = if !rest.is_empty() {
                                rest
                            } else {
                                i += 1;
                                if i < args.len() {
                                    args[i].clone()
                                } else {
                                    String::new()
                                }
                            };
                            if !file.is_empty() {
                                match read_script_file(&file) {
                                    Ok(content) => opts.scripts.push(ScriptEntry {
                                        source: ScriptSource::File(file.clone()),
                                        content,
                                    }),
                                    Err(e) => {
                                        eprintln!("{e}");
                                        process::exit(2);
                                    }
                                }
                            }
                            j = chars.len();
                            continue;
                        }
                        'i' => {
                            let suffix: String = chars[j + 1..].iter().collect();
                            opts.in_place = Some(suffix);
                            j = chars.len();
                            continue;
                        }
                        'l' => {
                            let rest: String = chars[j + 1..].iter().collect();
                            let n = if !rest.is_empty() {
                                rest.parse().unwrap_or(70)
                            } else {
                                i += 1;
                                if i < args.len() {
                                    args[i].parse().unwrap_or(70)
                                } else {
                                    70
                                }
                            };
                            opts.line_length = n;
                            j = chars.len();
                            continue;
                        }
                        _ => {
                            eprintln!("sed: invalid option -- '{}'", chars[j]);
                            process::exit(2);
                        }
                    }
                    j += 1;
                }
                i += 1;
            }
            arg if arg.starts_with('-') && arg.len() > 2 => {
                eprintln!("sed: unrecognized option '{arg}'");
                process::exit(2);
            }
            _ => {
                if !scripted && opts.scripts.is_empty() {
                    expr_count += 1;
                    opts.scripts.push(ScriptEntry {
                        source: ScriptSource::Expression(expr_count),
                        content: args[i].clone(),
                    });
                } else {
                    opts.files.push(args[i].clone());
                }
                i += 1;
            }
        }
    }

    if opts.scripts.is_empty() {
        print_usage(&mut io::stderr(), false);
        process::exit(1);
    }

    // COLS env var sets default line width (overridden by -l flag)
    // GNU sed uses COLS - 1 as the wrap width
    if opts.line_length == 70 {
        // Only apply COLS if -l wasn't explicitly set
        if let Ok(cols) = std::env::var("COLS")
            && let Ok(n) = cols.parse::<usize>()
            && n > 1
        {
            opts.line_length = n - 1;
        }
        // COLS=0 or COLS=1 → use default
    }

    opts
}

fn main() {
    sigpipe::restore();
    let opts = parse_options();

    let mut commands = Vec::new();
    let mut hash_n_quiet = false;

    if opts.posix {
        // POSIX mode: parse each expression separately (for incomplete command detection)
        for (idx, script) in opts.scripts.iter().enumerate() {
            let mut parser = Parser::new(&script.content, opts.extended, script.source.clone());
            parser.sandbox = opts.sandbox;
            parser.posix = true;
            parser.is_last_script = idx == opts.scripts.len() - 1;
            match parser.parse_all(idx == 0) {
                Ok(cmds) => {
                    if idx == 0 && parser.hash_n_quiet {
                        hash_n_quiet = true;
                    }
                    commands.extend(cmds);
                }
                Err(e) => {
                    eprintln!("sed: {e}");
                    process::exit(1);
                }
            }
        }
    } else {
        // GNU mode: join all expressions with newlines (allows a/c/i continuation)
        let combined: String = opts
            .scripts
            .iter()
            .map(|s| s.content.clone())
            .collect::<Vec<_>>()
            .join("\n");
        let source = opts
            .scripts
            .first()
            .map(|s| s.source.clone())
            .unwrap_or(ScriptSource::Expression(1));
        let mut parser = Parser::new(&combined, opts.extended, source);
        parser.sandbox = opts.sandbox;
        parser.posix = false;
        parser.is_last_script = true;
        match parser.parse_all(true) {
            Ok(cmds) => {
                if parser.hash_n_quiet {
                    hash_n_quiet = true;
                }
                commands.extend(cmds);
            }
            Err(e) => {
                eprintln!("sed: {e}");
                process::exit(1);
            }
        }
    }

    // Validate branch targets
    validate_labels(&commands);
    empty_written_files(&commands);

    let quiet = opts.quiet || hash_n_quiet;
    let posix = opts.posix || std::env::var("POSIXLY_CORRECT").is_ok();

    let stdout = io::stdout();
    // Somebody who looks at it wants each line at once.
    let mut out: Box<dyn Write> = if opts.unbuffered || io::IsTerminal::is_terminal(&stdout) {
        Box::new(stdout.lock())
    } else {
        Box::new(io::BufWriter::new(stdout.lock()))
    };
    let separator = if opts.null_data { b'\0' } else { b'\n' };

    if opts.in_place.is_some() {
        let suffix = opts.in_place.as_deref().unwrap_or("");
        if opts.files.is_empty() {
            eprintln!("sed: no input files");
            process::exit(4);
        }
        let mut written = written::Written::default();
        let mut failed = false;
        for file in &opts.files {
            let actual_read = if opts.follow_symlinks {
                resolve_symlinks(file)
            } else {
                file.clone()
            };
            let path = text::to_os(&actual_read);
            let metadata = match std::fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(e) => {
                    let message = fmt_io_err(&e);
                    if opts.follow_symlinks {
                        eprintln!(
                            "{}",
                            format!("sed: couldn't readlink {file}: {message}").trim_end()
                        );
                        process::exit(4);
                    }
                    eprintln!("sed: can't read {file}: {message}");
                    failed = true;
                    continue;
                }
            };
            if !metadata.is_file() {
                let is_terminal = |file: std::fs::File| io::IsTerminal::is_terminal(&file);
                let kind = if std::fs::File::open(&path).is_ok_and(is_terminal) {
                    "is a terminal"
                } else {
                    "not a regular file"
                };
                eprintln!("sed: couldn't edit {file}: {kind}");
                process::exit(4);
            }
            let raw_content = match std::fs::read(&path) {
                Ok(content) => content,
                Err(e) => {
                    eprintln!("sed: can't read {file}: {}", fmt_io_err(&e));
                    failed = true;
                    continue;
                }
            };

            // Each file gets a fresh engine in in-place mode
            let mut engine = Engine::new(
                commands.clone(),
                quiet,
                posix,
                opts.sandbox,
                opts.line_length,
                opts.null_data,
                Input::of(raw_content, &actual_read, separator),
                true,
            );
            engine.writes_to_stdout = false;
            engine.written = std::mem::take(&mut written);
            let mut output = Vec::new();
            let code = engine.run(&mut output).unwrap_or_else(|e| {
                eprintln!("sed: {file}: {}", fmt_io_err(&e));
                1
            });

            written = engine.written;

            let backup = match suffix {
                "" => None,
                pattern if pattern.contains('*') => Some(pattern.replace('*', &actual_read)),
                suffix => Some(format!("{actual_read}{suffix}")),
            };
            let backup = backup.map(|name| std::path::PathBuf::from(text::to_os(&name)));
            if let Err(e) = in_place::replace(path.as_ref(), &output, backup.as_deref()) {
                match e {
                    in_place::Error::Temporary(name, e) => eprintln!(
                        "sed: couldn't open temporary file {}: {}",
                        name.display(),
                        fmt_io_err(&e)
                    ),
                    in_place::Error::Rename(from, to, e) => eprintln!(
                        "sed: cannot rename {} to {}: {}",
                        from.display(),
                        to.display(),
                        fmt_io_err(&e)
                    ),
                }
                process::exit(4);
            }

            if code != 0 {
                process::exit(code);
            }
        }
        if failed {
            process::exit(2);
        }
    } else {
        let files = if opts.files.is_empty() {
            vec!["-".to_string()]
        } else {
            opts.files
        };
        let input = Input::new(files, separator, opts.follow_symlinks, opts.unbuffered);
        let mut engine = Engine::new(
            commands,
            quiet,
            posix,
            opts.sandbox,
            opts.line_length,
            opts.null_data,
            input,
            opts.separate,
        );
        let result = engine
            .run(&mut out)
            .and_then(|code| out.flush().map(|()| code));
        engine.give_back_input();
        let code = result.unwrap_or_else(|e| {
            if e.kind() == io::ErrorKind::BrokenPipe {
                // Others die of a signal here.
                process::exit(128 + 13);
            }
            eprintln!("sed: couldn't write to stdout: {}", fmt_io_err(&e));
            4
        });
        process::exit(if code == 0 && engine.input_failed() {
            2
        } else {
            code
        });
    }
}
