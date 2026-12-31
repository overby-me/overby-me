#![allow(dead_code)]

mod ast;
mod classes;
mod format;
mod interpreter;
mod lexer;
mod long_options;
mod output;
mod parser;
mod pattern;
mod records;
mod sigpipe;
mod text;
mod time;
mod value;

use std::env;
use std::fs;

use interpreter::Interpreter;
use lexer::Lexer;
use parser::Parser;
use value::Value;

fn main() {
    sigpipe::restore();
    let args: Vec<String> = long_options::LongOptions {
        program: "awk",
        names: &[
            "assign=",
            "bignum",
            "characters-as-bytes",
            "csv",
            "field-separator=",
            "file=",
            "help",
            "lint=?",
            "lint-old",
            "no-optimize",
            "non-decimal-data",
            "optimize",
            "posix",
            "re-interval",
            "sandbox",
            "source=",
            "traditional",
            "use-lc-numeric",
            "version",
        ],
        short_with_value: "Fvfeil",
        in_order: true,
        failure: 1,
    }
    .complete(
        env::args_os()
            .skip(1)
            .map(|arg| text::decode(std::os::unix::ffi::OsStrExt::as_bytes(arg.as_os_str()))),
    )
    .into_iter()
    .map(|arg| {
        // The short forms say the same.
        for (long, short) in [
            ("--assign=", "-v"),
            ("--field-separator=", "-F"),
            ("--file=", "-f"),
            ("--source=", "-e"),
        ] {
            if let Some(value) = arg.strip_prefix(long) {
                return format!("{short}{value}");
            }
        }
        arg
    })
    .collect();
    let args: Vec<String> = env::args().take(1).chain(args).collect();
    let mut program_text = String::new();
    let mut input_files: Vec<String> = Vec::new();
    let mut var_assignments: Vec<(String, String)> = Vec::new();
    let mut field_sep: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--version" | "-V" => {
                println!("awk (oxidized-awk) {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-F" => {
                i += 1;
                if i < args.len() {
                    field_sep = Some(args[i].clone());
                }
            }
            s if s.starts_with("-F") => {
                field_sep = Some(s[2..].to_string());
            }
            "-v" => {
                i += 1;
                if i < args.len()
                    && let Some(eq_pos) = args[i].find('=')
                {
                    let name = args[i][..eq_pos].to_string();
                    let val = args[i][eq_pos + 1..].to_string();
                    var_assignments.push((name, val));
                }
            }
            s if s.starts_with("-v") => {
                let rest = &s[2..];
                if let Some(eq_pos) = rest.find('=') {
                    let name = rest[..eq_pos].to_string();
                    let val = rest[eq_pos + 1..].to_string();
                    var_assignments.push((name, val));
                }
            }
            "--help" => {
                println!("usage: awk [-F fs] [-v var=value] [-f progfile] 'program' [file ...]");
                std::process::exit(0);
            }
            s if s.starts_with("-e") => {
                let source = if s.len() > 2 {
                    s[2..].to_string()
                } else {
                    i += 1;
                    args.get(i).cloned().unwrap_or_default()
                };
                if !program_text.is_empty() {
                    program_text.push('\n');
                }
                program_text.push_str(&source);
            }
            s if s.starts_with("-f") => {
                let mut args = args.clone();
                if s.len() > 2 {
                    args[i] = s[2..].to_string();
                } else {
                    i += 1;
                }
                if i < args.len() {
                    // Read as bytes and map to a Latin-1-style Rust string so
                    // non-UTF-8 source files round-trip byte-for-byte through
                    // the lexer/parser and back out via `write_awk`.
                    match fs::read(&args[i]) {
                        Ok(bytes) => {
                            let content = text::decode(&bytes);
                            if !program_text.is_empty() {
                                program_text.push('\n');
                            }
                            program_text.push_str(&content);
                        }
                        Err(e) => {
                            eprintln!("awk: can't open source file {}: {}", args[i], e);
                            std::process::exit(2);
                        }
                    }
                }
            }
            "--" => {
                i += 1;
                if program_text.is_empty() && i < args.len() {
                    program_text = args[i].clone();
                    i += 1;
                }
                while i < args.len() {
                    input_files.push(args[i].clone());
                    i += 1;
                }
                break;
            }
            s if s.starts_with('-')
                && s.len() > 1
                && program_text.is_empty()
                && input_files.is_empty() =>
            {
                // Unknown flag, skip
                eprintln!("awk: unknown option: {s}");
            }
            _ => {
                if program_text.is_empty() && !args[i].contains('=') {
                    program_text = args[i].clone();
                } else if args[i].contains('=') && program_text.is_empty() {
                    // Could be assignment or program, treat as program if no program yet
                    program_text = args[i].clone();
                } else {
                    input_files.push(args[i].clone());
                }
            }
        }
        i += 1;
    }

    if program_text.is_empty() {
        eprintln!("usage: awk [-F fs] [-v var=value] [-f progfile] 'program' [file ...]");
        std::process::exit(1);
    }

    // Check for NUL bytes in source
    if program_text.contains('\0') {
        eprintln!("awk: fatal: error: invalid character '\\000' in source code");
        std::process::exit(2);
    }

    // Tokenize and parse
    let mut lexer = Lexer::new(&program_text);
    let tokens = lexer.tokenize();
    let token_lines = lexer.token_lines.clone();
    let token_cols = lexer.token_cols.clone();
    let mut parser = Parser::new_with_source(tokens, token_lines, token_cols, &program_text);
    let program = parser.parse();

    // Set up interpreter
    let mut interp = Interpreter::new();

    // Apply field separator
    if let Some(fs) = field_sep {
        let fs = if fs == "\\t" || fs == "\t" {
            "\t".to_string()
        } else {
            fs
        };
        interp.set_var("FS", Value::Str(fs));
    }

    for (name, value) in env::vars_os() {
        interp.set_array(
            "ENVIRON",
            &text::decode(std::os::unix::ffi::OsStrExt::as_bytes(name.as_os_str())),
            Value::StrNum(text::decode(std::os::unix::ffi::OsStrExt::as_bytes(
                value.as_os_str(),
            ))),
        );
    }

    // Apply variable assignments
    for (name, val) in &var_assignments {
        interp.set_var(name, Value::StrNum(interpreter::unescape(val)));
    }

    // Set up ARGV and ARGC
    // Use just the binary name for ARGV[0], not full path
    let argv0 = std::path::Path::new(&args[0])
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_else(|| args[0].clone());
    interp.set_array("ARGV", "0", Value::Str(argv0));
    for (i, file) in input_files.iter().enumerate() {
        interp.set_array("ARGV", &(i + 1).to_string(), Value::Str(file.clone()));
    }
    interp.set_var("ARGC", Value::Num((input_files.len() + 1) as f64));

    // Seed RNG
    interp.rng_state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(12345);

    // Run
    interp.run(&program);

    output::exit(interp.exit_code);
}
