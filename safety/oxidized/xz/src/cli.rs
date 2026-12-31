//! The command line.

use std::path::Path;
use std::process;

use crate::check::Check;
use crate::filter::{Filter, check_chain, parse_chain, parse_size};
use crate::long_options::LongOptions;
use crate::names;
use crate::options::{Format, MemoryLimits, Mode, Options, Threads, physical_memory};

pub const VERSION: &str = concat!("xz (oxidized-xz) ", env!("CARGO_PKG_VERSION"));

const LONG: LongOptions = LongOptions {
    program: "xz",
    names: &[
        "arm=?",
        "arm64=?",
        "armthumb=?",
        "best",
        "block-list=",
        "block-size=",
        "check=",
        "compress",
        "decompress",
        "delta=?",
        "extreme",
        "fast",
        "files=?",
        "files0=?",
        "filters=",
        "filters1=",
        "filters2=",
        "filters3=",
        "filters4=",
        "filters5=",
        "filters6=",
        "filters7=",
        "filters8=",
        "filters9=",
        "filters-help",
        "flush-timeout=",
        "force",
        "format=",
        "help",
        "ia64=?",
        "ignore-check",
        "info-memory",
        "keep",
        "list",
        "long-help",
        "lzma1=?",
        "lzma2=?",
        "memlimit=",
        "memlimit-compress=",
        "memlimit-decompress=",
        "memlimit-mt-decompress=",
        "memory=",
        "no-adjust",
        "no-sparse",
        "no-sync",
        "no-warn",
        "powerpc=?",
        "quiet",
        "riscv=?",
        "robot",
        "single-stream",
        "sparc=?",
        "stdout",
        "suffix=",
        "test",
        "threads=",
        "to-stdout",
        "uncompress",
        "verbose",
        "version",
        "x86=?",
    ],
    short_with_value: SHORT_WITH_VALUE,
    in_order: false,
    failure: 1,
};
const SHORT_WITH_VALUE: &str = "CFMST";

/// Ends the program if there is nothing more to do, or with a message about what is wrong.
pub fn parse_args() -> Options {
    let mut arguments = names::arguments();
    let program = arguments.next().unwrap_or_default();
    let program = Path::new(&program)
        .file_name()
        .and_then(|name| name.to_str());
    let mut options = Options::defaults_for(program.unwrap_or("xz"));
    let mut request = None;
    for variable in ["XZ_DEFAULTS", "XZ_OPT"] {
        let value = std::env::var(variable).unwrap_or_default();
        let words = value.split_whitespace().map(String::from);
        parse(&mut options, words, &mut request).unwrap_or_else(|problem| fail(&problem));
        // They are for options only.
        options.files.clear();
    }
    parse(&mut options, arguments, &mut request).unwrap_or_else(|problem| fail(&problem));
    match request {
        Some(Request::Version) if options.robot => {
            println!("XZ_VERSION=50080042\nLIBLZMA_VERSION=50080042")
        }
        Some(Request::Version) => println!("{VERSION}"),
        Some(Request::Help) => println!("{HELP}"),
        Some(Request::FilterHelp) => println!("{FILTER_HELP}"),
        Some(Request::Memory) => print_memory(&options),
        None => return options,
    }
    process::exit(0)
}

fn fail(problem: &str) -> ! {
    eprintln!("xz: {problem}");
    eprintln!("xz: Try 'xz --help' for more information.");
    process::exit(1)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Request {
    Help,
    FilterHelp,
    Version,
    Memory,
}

fn parse(
    options: &mut Options,
    arguments: impl IntoIterator<Item = String>,
    request: &mut Option<Request>,
) -> Result<(), String> {
    let mut arguments = LONG.complete(arguments).into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            options.files.extend(arguments);
            break;
        }
        if let Some(long) = argument.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            set(options, name, value.unwrap_or_default(), request)?;
            continue;
        }
        let Some(short) = argument.strip_prefix('-').filter(|short| !short.is_empty()) else {
            options.files.push(argument);
            continue;
        };
        for (at, option) in short.char_indices() {
            let name = match option {
                'z' => "compress",
                'd' => "decompress",
                't' => "test",
                'l' => "list",
                'k' => "keep",
                'f' => "force",
                'c' => "stdout",
                'S' => "suffix",
                'F' => "format",
                'C' => "check",
                'M' => "memlimit",
                'T' => "threads",
                'e' => "extreme",
                'q' => "quiet",
                'v' => "verbose",
                'Q' => "no-warn",
                'h' => "help",
                'H' => "long-help",
                'V' => "version",
                // That it once was a level for all.
                'r' => continue,
                '0'..='9' => {
                    set_level(options, option.to_digit(10).unwrap_or(6));
                    continue;
                }
                _ => return Err(format!("invalid option -- '{option}'")),
            };
            if !SHORT_WITH_VALUE.contains(option) {
                set(options, name, "", request)?;
                continue;
            }
            let rest = &short[at + 1..];
            let value = match rest {
                "" => arguments
                    .next()
                    .ok_or_else(|| format!("option requires an argument -- '{option}'"))?,
                rest => rest.to_string(),
            };
            set(options, name, &value, request)?;
            break;
        }
    }
    Ok(())
}

/// The last one of a level and of filters counts.
fn set_level(options: &mut Options, level: u32) {
    options.level = level;
    options.chain.clear();
}

fn set(
    options: &mut Options,
    name: &str,
    value: &str,
    request: &mut Option<Request>,
) -> Result<(), String> {
    match name {
        "compress" => options.mode = Mode::Compress,
        "decompress" | "uncompress" => options.mode = Mode::Decompress,
        "test" => options.mode = Mode::Test,
        "list" => options.mode = Mode::List,
        "keep" => options.keep = true,
        "force" => options.force = true,
        "stdout" | "to-stdout" => options.stdout = true,
        "single-stream" => options.single_stream = true,
        "no-sparse" => options.is_sparse = false,
        "suffix" => {
            if value.is_empty() || value.contains('/') {
                return Err(format!("{value}: Invalid filename suffix"));
            }
            options.suffix = Some(value.to_string());
        }
        "files" => read_names(value, b'\n', options)?,
        "files0" => read_names(value, b'\0', options)?,
        "format" => {
            options.format = match value {
                "auto" => Format::Auto,
                "xz" => Format::Xz,
                "lzma" | "alone" => Format::Lzma,
                "lzip" => Format::Lzip,
                "raw" => Format::Raw,
                _ => return Err(format!("{value}: Unknown file format type")),
            }
        }
        "check" => {
            let check = Check::parse(value);
            options.check =
                Some(check.ok_or_else(|| format!("{value}: Unsupported integrity check type"))?);
        }
        "ignore-check" => options.ignores_check = true,
        "extreme" => {
            options.extreme = true;
            options.chain.clear();
        }
        "fast" => set_level(options, 0),
        "best" => set_level(options, 9),
        "threads" => options.threads = parse_threads(value)?,
        "block-size" => options.block_size = Some(size(value)?).filter(|size| *size > 0),
        "block-list" => options.block_list = parse_block_list(value)?,
        "memlimit" | "memory" => {
            let limit = parse_limit(value)?;
            options.memory_limits = MemoryLimits {
                packing: limit,
                unpacking: limit,
            };
        }
        "memlimit-compress" => options.memory_limits.packing = parse_limit(value)?,
        "memlimit-decompress" => options.memory_limits.unpacking = parse_limit(value)?,
        // Files are not unpacked in threads here.
        "memlimit-mt-decompress" => drop(parse_limit(value)?),
        "no-adjust" => options.adjusts = false,
        // About a failure of the power, against which nothing is done here.
        "no-sync" => {}
        "filters" => {
            options.chain = complete_chain(value).map_err(|e| in_option("--filters", &e))?;
        }
        "quiet" => options.quiet += 1,
        "verbose" => options.verbose += 1,
        "no-warn" => options.no_warn = true,
        "robot" => options.robot = true,
        "help" | "long-help" => *request = request.or(Some(Request::Help)),
        "filters-help" => *request = request.or(Some(Request::FilterHelp)),
        "version" => *request = request.or(Some(Request::Version)),
        "info-memory" => *request = request.or(Some(Request::Memory)),
        "flush-timeout" => return Err("--flush-timeout is not supported".to_string()),
        numbered if numbered.starts_with("filters") => {
            let number = numbered["filters".len()..].parse().unwrap_or(0);
            let chain =
                complete_chain(value).map_err(|e| in_option(&format!("--{numbered}"), &e))?;
            options.numbered_chains[number] = Some(chain);
        }
        filter => {
            let filter = Filter::parse(filter, value)?;
            options.chain.push(filter);
        }
    }
    Ok(())
}

fn in_option(option: &str, problem: &str) -> String {
    format!("Error in {option}=FILTERS option: {problem}")
}

fn complete_chain(text: &str) -> Result<Vec<Filter>, String> {
    let chain = parse_chain(text)?;
    let problem = "The last filter must be LZMA1 or LZMA2, and there are at most four".to_string();
    check_chain(&chain).then_some(chain).ok_or(problem)
}

fn size(text: &str) -> Result<u64, String> {
    if !text.starts_with(|c: char| c.is_ascii_digit()) {
        return Err(format!(
            "{text}: Value is not a non-negative decimal integer"
        ));
    }
    parse_size(text).ok_or_else(|| format!("{text}: Invalid multiplier suffix"))
}

/// In bytes, or a part of the memory such as `50%`. Zero and `max` stand for none.
fn parse_limit(text: &str) -> Result<Option<u64>, String> {
    let limit = match text.strip_suffix('%') {
        _ if text == "max" => 0,
        Some(percent) => match percent.parse::<u64>() {
            Ok(percent @ 1..=100) => physical_memory() / 100 * percent,
            _ => return Err(format!("{text}: Value must be from 1% to 100%")),
        },
        None => size(text)?,
    };
    Ok(Some(limit).filter(|limit| *limit > 0))
}

/// `+1` is one thread that has a block in memory, as several have.
fn parse_threads(text: &str) -> Result<Threads, String> {
    let number = text.strip_prefix('+').unwrap_or(text);
    Ok(match number.parse::<usize>() {
        Ok(0) => Threads::Auto,
        Ok(1) if number == text => Threads::None,
        Ok(number) => Threads::Some(number.min(1024)),
        Err(_) => {
            return Err(format!(
                "{text}: Value is not a non-negative decimal integer"
            ));
        }
    })
}

/// Such as `2:10MiB,1:5MiB,,8MiB,0`: a chain before the colon, the last one again without a size, and 0 for all that is left.
fn parse_block_list(text: &str) -> Result<Vec<(usize, u64)>, String> {
    let mut blocks: Vec<(usize, u64)> = Vec::new();
    let parts: Vec<&str> = text.split(',').collect();
    for (at, part) in parts.iter().enumerate() {
        if part.is_empty() {
            let last = blocks.last().copied();
            blocks.push(last.ok_or_else(|| format!("{text}: Invalid argument to --block-list"))?);
            continue;
        }
        let (chain, length) = match part.split_once(':') {
            Some((chain, "")) => {
                return Err(format!(
                    "In --block-list, block size is missing after filter chain number '{chain}:'"
                ));
            }
            Some((chain, length)) => (chain.parse().ok().filter(|chain| *chain < 10), length),
            None => (Some(0), *part),
        };
        let chain = chain.ok_or_else(|| format!("{part}: Invalid argument to --block-list"))?;
        let length = match size(length)? {
            0 if at + 1 < parts.len() => {
                return Err("0 can only be used as the last element in --block-list".to_string());
            }
            0 => u64::MAX,
            length => length,
        };
        blocks.push((chain, length));
    }
    Ok(blocks)
}

/// From standard input if there is no name.
fn read_names(file: &str, separator: u8, options: &mut Options) -> Result<(), String> {
    let content = match file {
        "" | "-" => {
            let mut content = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin().lock(), &mut content).map(|_| content)
        }
        file => std::fs::read(names::to_path(file)),
    };
    let content = content.map_err(|e| format!("{}: {}", names::printable(file), describe(&e)))?;
    let list = content.split(|byte| *byte == separator);
    options
        .files
        .extend(list.filter(|name| !name.is_empty()).map(names::decode));
    Ok(())
}

/// Without the number that Rust adds.
pub fn describe(e: &std::io::Error) -> String {
    let text = e.to_string();
    match text.find(" (os error") {
        Some(at) => text[..at].to_string(),
        None => text,
    }
}

fn print_memory(options: &Options) {
    let memory = physical_memory();
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let MemoryLimits { packing, unpacking } = options.memory_limits;
    if options.robot {
        let [packing, unpacking] = [packing, unpacking].map(|limit| limit.unwrap_or(0));
        println!(
            "{memory}\t{packing}\t{unpacking}\t{unpacking}\t{}\t{threads}",
            memory / 4
        );
        return;
    }
    let in_words = |limit: Option<u64>| match limit {
        Some(limit) => format!("{} MiB ({limit} B)", limit.div_ceil(1 << 20)),
        None => "Disabled".to_string(),
    };
    println!("Hardware information:");
    println!(
        "  Amount of physical memory (RAM):  {}",
        in_words(Some(memory))
    );
    println!("  Number of processor threads:      {threads}");
    println!();
    println!("Memory usage limits:");
    println!("  Compression:                      {}", in_words(packing));
    println!(
        "  Decompression:                    {}",
        in_words(unpacking)
    );
    println!(
        "  Default for -T0:                  {}",
        in_words(Some(memory / 4))
    );
}

const HELP: &str = "Usage: xz [OPTION]... [FILE]...
Compress or decompress FILEs in the .xz format.

 Operation mode:

  -z, --compress          force compression
  -d, --decompress        force decompression
  -t, --test              test compressed file integrity
  -l, --list              list information about .xz files

 Operation modifiers:

  -k, --keep              keep (don't delete) input files
  -f, --force             force overwrite of output file and (de)compress links
  -c, --stdout            write to standard output and don't delete input files
      --single-stream     decompress only the first stream
      --no-sparse         do not create sparse files when decompressing
  -S, --suffix=.SUF       use the suffix '.SUF' on compressed files
      --files[=FILE]      read filenames to process from FILE, or from standard input
      --files0[=FILE]     like --files but use the null character as terminator

 Basic file format and compression options:

  -F, --format=FORMAT     file format: auto (default), xz, lzma, lzip, and raw
  -C, --check=NAME        integrity check: none, crc32, crc64 (default), or sha256
      --ignore-check      don't verify the integrity check when decompressing
  -0 ... -9               compression preset; default is 6
  -e, --extreme           try to improve compression ratio by using more CPU time
  -T, --threads=NUM       use at most NUM threads; the default 0 uses as many as
                          there are processors
      --block-size=SIZE   start a new block after every SIZE bytes of input
      --block-list=BLOCKS start new blocks after these sizes, each with an optional
                          number of a filter chain and a colon before it
      --memlimit-compress=LIMIT
      --memlimit-decompress=LIMIT
  -M, --memlimit=LIMIT    memory usage in bytes, % of RAM, or 0 for defaults
      --no-adjust         give an error instead of smaller settings if the memory
                          usage limit is too low

 Custom filter chain for compression (an alternative to presets):

      --filters=FILTERS   the chain in one string, see --filters-help
      --filters1=FILTERS ... --filters9=FILTERS
                          more chains, for --block-list
      --lzma1[=OPTS]      LZMA1 or LZMA2, with zero or more of these options:
      --lzma2[=OPTS]        preset=PRE  dict=NUM  lc=NUM  lp=NUM  pb=NUM
                            mode=fast|normal  nice=NUM  mf=hc4|bt4  depth=NUM
      --x86[=OPTS]        filters for the machine code of these processors, with
      --arm[=OPTS]        start=NUM for the address of the first byte
      --armthumb[=OPTS]
      --arm64[=OPTS]
      --powerpc[=OPTS]
      --ia64[=OPTS]
      --sparc[=OPTS]
      --riscv[=OPTS]
      --delta[=OPTS]      delta filter, with dist=NUM from 1 to 256

 Other options:

  -q, --quiet             suppress warnings; specify twice to suppress errors too
  -v, --verbose           be verbose; specify twice for even more verbose
  -Q, --no-warn           make warnings not affect the exit status
      --robot             use machine-parsable messages (useful for scripts)
      --info-memory       display the amount of RAM and the memory usage limits
  -h, --help              display this help and exit
  -V, --version           display the version number and exit

With no FILE, or when FILE is -, read standard input.";

const FILTER_HELP: &str = "Filter chains are set using the --filters=FILTERS or --filters1=FILTERS ...
--filters9=FILTERS options. Each filter in the chain can be separated by
spaces or '--'. Alternatively a preset <0-9>[e] can be specified instead of a
filter chain.

The supported filters and their options are:

  lzma1:preset=<0-9>[e],dict=<4KiB-1536MiB>,lc=<0-4>,lp=<0-4>,pb=<0-4>,mode=<fast|normal>,nice=<2-273>,mf=<hc3|hc4|bt2|bt3|bt4>,depth=<0-4294967295>
  lzma2:preset=<0-9>[e],dict=<4KiB-1536MiB>,lc=<0-4>,lp=<0-4>,pb=<0-4>,mode=<fast|normal>,nice=<2-273>,mf=<hc3|hc4|bt2|bt3|bt4>,depth=<0-4294967295>
  x86:start=<0-4294967295>
  arm:start=<0-4294967292>
  armthumb:start=<0-4294967294>
  arm64:start=<0-4294967292>
  riscv:start=<0-4294967294>
  powerpc:start=<0-4294967292>
  ia64:start=<0-4294967280>
  sparc:start=<0-4294967292>
  delta:dist=<1-256>";

#[cfg(test)]
mod tests {
    use super::{Request, parse, parse_block_list, parse_limit, parse_threads};
    use crate::options::{Format, Mode, Options, Threads};

    fn parsed(line: &str) -> Result<(Options, Option<Request>), String> {
        let mut options = Options::defaults_for("xz");
        let mut request = None;
        let words = line.split(' ').map(String::from);
        parse(&mut options, words, &mut request).map(|()| (options, request))
    }

    #[test]
    fn reads_short_options_in_one() {
        let (options, _) = parsed("-dkvvF lzma -9eT4 a -S.x -- -b").unwrap();
        assert_eq!(
            (options.mode, options.keep, options.verbose),
            (Mode::Decompress, true, 2)
        );
        assert_eq!(
            (options.format, options.level, options.extreme),
            (Format::Lzma, 9, true)
        );
        assert_eq!(options.threads, Threads::Some(4));
        assert_eq!(options.suffix.as_deref(), Some(".x"));
        assert_eq!(options.files, ["a", "-b"]);
    }

    #[test]
    fn takes_the_last_of_a_level_and_filters() {
        let count = |line| parsed(line).unwrap().0.chain.len();
        assert_eq!(count("-9 --x86 --lzma2=dict=1MiB"), 2);
        assert_eq!(count("--x86 --lzma2 -3"), 0);
        assert_eq!(count("--x86 --filters=lzma2"), 1);
    }

    #[test]
    fn refuses_what_makes_no_sense() {
        for line in [
            "-C md5",
            "-F zip",
            "-T x",
            "--filters=x86",
            "--block-list=0,1",
            "-S a/b",
            "-M 101%",
            "-y",
            "--delta=dist=0",
        ] {
            assert!(parsed(line).is_err(), "{line}");
        }
    }

    #[test]
    fn answers_the_first_question() {
        let request = |line| parsed(line).unwrap().1;
        assert_eq!(request("-V --help"), Some(Request::Version));
        assert_eq!(request("--robot --info-memory"), Some(Request::Memory));
        assert_eq!(request("-z"), None);
    }

    #[test]
    fn reads_numbers() {
        assert_eq!(parse_threads("0"), Ok(Threads::Auto));
        assert_eq!(parse_threads("1"), Ok(Threads::None));
        assert_eq!(parse_threads("+1"), Ok(Threads::Some(1)));
        assert_eq!(parse_limit("1MiB"), Ok(Some(1 << 20)));
        assert_eq!(parse_limit("max"), Ok(None));
        let blocks = parse_block_list("2:10KiB,1:5,,8,0").unwrap();
        assert_eq!(blocks, [(2, 10240), (1, 5), (1, 5), (0, 8), (0, u64::MAX)]);
        assert!(parse_block_list(",1").is_err());
    }
}
