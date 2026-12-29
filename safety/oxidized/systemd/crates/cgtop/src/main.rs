//! systemd-cgtop: `src/cgtop/cgtop.c`

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use sd_basic::stdio::stdout;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufReader, Write, stdin};
use std::process::ExitCode;
use std::time::Duration;

use nix::sys::signal::{SigHandler, Signal, signal};
use sd_basic::ansi_color::{
    ansi_highlight, ansi_highlight_underline, ansi_normal, ansi_underline, on_tty, terminal_is_dumb,
};
use sd_basic::cgroup_util::{
    CGroupFlags, CGroupMask, cg_enumerate_processes, cg_enumerate_subgroups,
    cg_get_attribute_as_uint64, cg_get_keyed_attribute_uint64, cg_get_path, cg_mask_supported,
    cg_read_pid, cg_read_subgroup,
};
use sd_basic::cpu_set_util::cpus_online;
use sd_basic::errno::errno_of;
use sd_basic::fileio::{LONG_LINE_MAX, read_one_line_file, read_stripped_line};
use sd_basic::format_util::format_bytes;
use sd_basic::parse_util::{safe_atou, safe_atou64};
use sd_basic::path_util::{
    empty_or_root, empty_to_root, path_compare, path_is_normalized, path_join, path_simplify,
    path_startswith,
};
use sd_basic::process_util::pid_is_kernel_thread;
use sd_basic::procfs_util::{
    procfs_cpu_get_usage, procfs_memory_get_used, procfs_tasks_get_current,
};

use sd_basic::string_util::ellipsize;
use sd_basic::terminal_util::{
    ANSI_HOME_CLEAR, columns, columns_lines_cache_reset, lines, read_one_char,
};
use sd_basic::time::{
    NSEC_PER_USEC, Nsec, USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan, now, now_nsec,
    parse_sec, usec_add, usec_sub_unsigned, usleep_safe,
};
use sd_basic::virt::detect_container;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_error_errno_field, string_table};
use sd_bus_shared::cgroup_show::show_cgroup_get_path_and_warn;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, MACHINE, Opt, VERSION, option, option_long, option_short,
};
use sd_shared::parse_argument::parse_boolean_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

#[derive(Default)]
struct Group {
    path: String,

    n_tasks: Option<u64>,

    cpu_iteration: u32,
    cpu_usage: Nsec,
    cpu_timestamp: Nsec,
    cpu_fraction: Option<f64>,

    memory: Option<u64>,

    io_iteration: u32,
    io_input: u64,
    io_output: u64,
    io_timestamp: Nsec,
    io_bps: Option<(u64, u64)>,
}

/// From the least to the most. The last one needs the pids controller.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PidsCount {
    UserspaceProcesses,
    AllProcesses,
    Pids,
}

string_table! {
    enum Order {
        Path = "path",
        Tasks = "tasks",
        Cpu = "cpu",
        Memory = "memory",
        Io = "io",
    }
}

string_table! {
    enum CpuType {
        Percentage = "percentage",
        Time = "time",
    }
}

struct Args {
    depth: u32,
    iterations: Option<u32>,
    batch: bool,
    raw: bool,
    delay: Usec,
    machine: Option<String>,
    root: Option<String>,
    recursive: bool,
    recursive_unset: bool,
    count: PidsCount,
    order: Order,
    cpu_type: CpuType,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-cgtop"],
    abstract_: "Show top control groups by their resource usage.",
    argspec: &["[CGROUP]"],
    man_pages: &["systemd-cgtop(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long(
        "order",
        "PROPERTY",
        "Order by specified property (path, tasks, cpu, memory, io)",
    ),
    option_short("p", "", "Same as --order=path, order by path"),
    option_short(
        "t",
        "",
        "Same as --order=tasks, order by number of tasks/processes",
    ),
    option_short("c", "", "Same as --order=cpu, order by CPU load"),
    option_short("m", "", "Same as --order=memory, order by memory load"),
    option_short("i", "", "Same as --order=io, order by IO load"),
    option("r", "raw", "", "Provide raw (not human-readable) numbers"),
    option_long(
        "cpu",
        "percentage|time",
        "Show CPU usage as percentage (default) or time",
    )
    .optional_arg(),
    option_short(
        "P",
        "",
        "Count userspace processes instead of tasks (excl. kernel)",
    ),
    option_short(
        "k",
        "",
        "Count all processes instead of tasks (incl. kernel)",
    ),
    option_long("recursive", "BOOL", "Sum up process count recursively"),
    option("d", "delay", "DELAY", "Delay between updates"),
    option(
        "n",
        "iterations",
        "N",
        "Run for N iterations before exiting",
    ),
    option_short("1", "", "Shortcut for --iterations=1"),
    option("b", "batch", "", "Run in batch mode, accepting no input"),
    option_long("depth", "DEPTH", "Maximum traversal depth (default: 3)"),
    MACHINE,
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        depth: 3,
        iterations: None,
        batch: false,
        raw: false,
        delay: USEC_PER_SEC,
        machine: None,
        root: None,
        recursive: true,
        recursive_unset: false,
        count: PidsCount::Pids,
        order: Order::Cpu,
        cpu_type: CpuType::Percentage,
    };
    let number = |what: &str, s: &str| {
        safe_atou(s).map_err(|e| log_error_errno!(e, "Failed to parse {what} parameter '{s}'"))
    };

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "order" => {
                args.order = Order::from_string(opts.arg()).ok_or_else(|| {
                    log_error_errno_field!(
                        Errno::EINVAL,
                        "Invalid argument to --order=: {}",
                        opts.arg()
                    )
                })?;
            }
            "p" => args.order = Order::Path,
            "t" => args.order = Order::Tasks,
            "c" => args.order = Order::Cpu,
            "m" => args.order = Order::Memory,
            "i" => args.order = Order::Io,
            "raw" => args.raw = true,
            "cpu" => {
                args.cpu_type = match opts.optional_arg() {
                    None => CpuType::Time,
                    Some(s) => CpuType::from_string(s).ok_or_else(|| {
                        log_error_errno_field!(Errno::EINVAL, "Unknown argument to --cpu=: {s}")
                    })?,
                }
            }
            "P" => args.count = PidsCount::UserspaceProcesses,
            "k" => args.count = PidsCount::AllProcesses,
            "recursive" => {
                args.recursive = parse_boolean_argument("--recursive=", Some(opts.arg()))?;
                args.recursive_unset = !args.recursive;
            }
            "delay" => {
                let s = opts.arg();
                args.delay = parse_sec(s)
                    .map_err(|e| log_error_errno!(e, "Failed to parse delay parameter '{s}'"))?;
                if args.delay == 0 {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Invalid delay parameter '{s}'"
                    ));
                }
            }
            "iterations" => args.iterations = Some(number("iterations", opts.arg())?),
            "1" => args.iterations = Some(1),
            "batch" => args.batch = true,
            "depth" => args.depth = number("depth", opts.arg())?,
            "machine" => args.machine = Some(opts.arg().into()),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    match &opts.args()[..] {
        [] => {}
        [p] => {
            let root = path_simplify(p);
            if !path_is_normalized(&root) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "CGroup path '{p}' cannot be normalized."
                ));
            }
            args.root = Some(root);
        }
        _ => return Err(log_error_synthetic!(Errno::EINVAL, "Too many arguments.")),
    }
    Ok(Some(args))
}

fn maybe_format_timespan(args: &Args, t: Usec) -> String {
    if args.raw {
        t.to_string()
    } else {
        format_timespan(t, 0)
    }
}

fn maybe_format_bytes(args: &Args, t: Option<u64>) -> String {
    match t {
        None => "-".into(),
        Some(t) if args.raw => t.to_string(),
        Some(t) => format_bytes(t),
    }
}

/// The root has only few attributes, what they would tell is in /proc.
///
/// With a control group namespace the path looks the same for a group that is not the root. There
/// is no nice way to tell, but container managers generally use these namespaces.
fn is_root_cgroup(path: &str) -> bool {
    !detect_container().is_ok_and(|v| v.is_container()) && empty_or_root(Some(path))
}

impl Group {
    fn process_tasks(&mut self, count: PidsCount) -> Result {
        if count == PidsCount::Pids {
            if is_root_cgroup(&self.path) {
                self.n_tasks = Some(procfs_tasks_get_current()?);
                return Ok(());
            }
            match cg_get_attribute_as_uint64(&self.path, "pids.current") {
                Ok(n) => self.n_tasks = Some(n).filter(|n| *n > 0),
                Err(Errno::ENODATA) => {}
                Err(e) => return Err(e),
            }
            return Ok(());
        }

        let mut f = match cg_enumerate_processes(&self.path) {
            Ok(f) => f,
            Err(Errno::ENOENT) => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut n = 0;
        while let Ok(Some(pid)) = cg_read_pid(&mut f, CGroupFlags::DONT_SKIP_UNMAPPED) {
            if count == PidsCount::AllProcesses || pid_is_kernel_thread(pid) != Ok(true) {
                n += 1;
            }
        }
        self.n_tasks = Some(n).filter(|n| *n > 0);
        Ok(())
    }

    fn process_memory(&mut self) -> Result {
        let memory = if is_root_cgroup(&self.path) {
            procfs_memory_get_used()?
        } else {
            match read_one_line_file(&cg_get_path(&self.path, Some("memory.current"))) {
                Ok(v) => safe_atou64(&v)?,
                Err(Errno::ENOENT) => return Ok(()),
                Err(e) => return Err(e),
            }
        };
        self.memory = Some(memory).filter(|m| *m > 0);
        Ok(())
    }

    fn process_io(&mut self, iteration: u32) -> Result {
        let f = match File::open(cg_get_path(&self.path, Some("io.stat"))) {
            Ok(f) => f,
            Err(e) => {
                return match errno_of(&e) {
                    Errno::ENOENT => Ok(()),
                    e => Err(e),
                };
            }
        };
        let mut f = BufReader::new(f);
        let (mut rd, mut wr) = (0u64, 0u64);
        while let Some(line) = read_stripped_line(&mut f, LONG_LINE_MAX)? {
            // The first word is the device.
            for word in line.split_ascii_whitespace().skip(1) {
                if let Some(k) = word
                    .strip_prefix("rbytes=")
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    rd = rd.wrapping_add(k);
                } else if let Some(k) = word
                    .strip_prefix("wbytes=")
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    wr = wr.wrapping_add(k);
                }
            }
        }
        let timestamp = now_nsec(libc::CLOCK_MONOTONIC);

        if self.io_iteration == iteration.wrapping_sub(1) {
            let x = u128::from(timestamp.wrapping_sub(self.io_timestamp).max(1));
            let yr = rd.saturating_sub(self.io_input);
            let yw = wr.saturating_sub(self.io_output);
            if yr > 0 || yw > 0 {
                let bps = |y: u64| (u128::from(y) * 1_000_000_000 / x) as u64;
                self.io_bps = Some((bps(yr), bps(yw)));
            }
        }
        self.io_input = rd;
        self.io_output = wr;
        self.io_timestamp = timestamp;
        self.io_iteration = iteration;
        Ok(())
    }

    fn process_cpu(&mut self, iteration: u32) -> Result {
        let new_usage = if is_root_cgroup(&self.path) {
            procfs_cpu_get_usage()?
        } else {
            match cg_get_keyed_attribute_uint64(&self.path, "cpu.stat", "usage_usec") {
                Ok(u) => u.wrapping_mul(NSEC_PER_USEC),
                Err(Errno::ENOENT | Errno::ENXIO) => return Ok(()),
                Err(e) => return Err(e),
            }
        };
        let timestamp = now_nsec(libc::CLOCK_MONOTONIC);

        if self.cpu_iteration == iteration.wrapping_sub(1) && new_usage > self.cpu_usage {
            let x = timestamp.wrapping_sub(self.cpu_timestamp).max(1);
            let y = new_usage - self.cpu_usage;
            #[expect(
                clippy::cast_precision_loss,
                reason = "a ratio that is shown with one decimal"
            )]
            let fraction = y as f64 / x as f64;
            self.cpu_fraction = Some(fraction);
        }
        self.cpu_usage = new_usage;
        self.cpu_timestamp = timestamp;
        self.cpu_iteration = iteration;
        Ok(())
    }
}

type Groups = HashMap<String, Group>;

/// Takes the group over from the last iteration if it was there.
fn process(args: &Args, path: &str, last: &mut Groups, iteration: u32) -> Result<Group> {
    let mut g = last.remove(path).unwrap_or_else(|| Group {
        path: path.into(),
        ..Default::default()
    });
    g.n_tasks = None;
    g.cpu_fraction = None;
    g.memory = None;
    g.io_bps = None;

    g.process_tasks(args.count)?;
    g.process_memory()?;
    g.process_io(iteration)?;
    g.process_cpu(iteration)?;
    Ok(g)
}

/// Returns the number of tasks if it is known.
fn refresh(
    args: &Args,
    path: &str,
    current: &mut Groups,
    last: &mut Groups,
    iteration: u32,
    depth: u32,
) -> Result<Option<u64>> {
    if depth > args.depth {
        return Ok(None);
    }
    let mut ours = process(args, path, last, iteration)?;
    let mut d = match cg_enumerate_subgroups(path) {
        Ok(d) => d,
        Err(e) => {
            current.insert(path.into(), ours);
            return if e == Errno::ENOENT { Ok(None) } else { Err(e) };
        }
    };
    while let Some(name) = cg_read_subgroup(&mut d)? {
        let p = path_simplify(&path_join(&[path, &name]));
        let n = refresh(args, &p, current, last, iteration, depth + 1)?;
        if args.recursive
            && args.count != PidsCount::Pids
            && let Some(n) = n
        {
            ours.n_tasks = Some(ours.n_tasks.unwrap_or(0) + n);
        }
    }
    let n = ours.n_tasks;
    current.insert(path.into(), ours);
    Ok(n)
}

/// The highest first, and those without a value last.
fn compare_values<T: PartialOrd + Copy>(x: Option<T>, y: Option<T>) -> Ordering {
    y.partial_cmp(&x).unwrap_or(Ordering::Equal)
}

fn group_compare(args: &Args, x: &Group, y: &Group) -> Ordering {
    // The parent always comes before the child. Except by tasks when they are not summed up, since
    // then a child may have more of them.
    if args.order != Order::Tasks || args.recursive {
        let (xp, yp) = (empty_to_root(Some(&x.path)), empty_to_root(Some(&y.path)));
        if path_startswith(yp, xp).is_some() {
            return Ordering::Less;
        }
        if path_startswith(xp, yp).is_some() {
            return Ordering::Greater;
        }
    }
    match args.order {
        Order::Path => Ordering::Equal,
        Order::Cpu if args.cpu_type == CpuType::Percentage => {
            compare_values(x.cpu_fraction, y.cpu_fraction)
        }
        Order::Cpu => y.cpu_usage.cmp(&x.cpu_usage),
        Order::Tasks => compare_values(x.n_tasks, y.n_tasks),
        Order::Memory => compare_values(x.memory, y.memory),
        Order::Io => {
            let sum = |g: &Group| g.io_bps.map(|(i, o)| i.wrapping_add(o));
            compare_values(sum(x), sum(y))
        }
    }
    .then_with(|| path_compare(&x.path, &y.path))
}

/// This is no total order if a child has more than its parent, for which the sort of the standard
/// library may panic.
fn sort_groups<'a>(args: &Args, groups: impl Iterator<Item = &'a Group>) -> Vec<&'a Group> {
    let mut sorted: Vec<&Group> = Vec::new();
    for g in groups {
        let i = sorted.partition_point(|other| group_compare(args, other, g).is_lt());
        sorted.insert(i, g);
    }
    sorted
}

fn print_header(args: &Args, path_columns: usize, cpu_columns: usize) {
    let column = |order: Order, title: String| {
        if args.order == order {
            format!("{}{title}{}", ansi_highlight_underline(), ansi_underline())
        } else {
            title
        }
    };
    let tasks = match args.count {
        PidsCount::Pids => "Tasks",
        PidsCount::UserspaceProcesses => "Procs",
        PidsCount::AllProcesses => "Proc+",
    };
    let cpu = if args.cpu_type == CpuType::Percentage {
        "%CPU"
    } else {
        "CPU Time"
    };
    println!(
        "{}{} {} {} {} {} {}{}",
        ansi_underline(),
        column(Order::Path, format!("{:<path_columns$}", "CGroup")),
        column(Order::Tasks, format!("{tasks:>7}")),
        column(Order::Cpu, format!("{cpu:>cpu_columns$}")),
        column(Order::Memory, format!("{:>8}", "Memory")),
        column(Order::Io, format!("{:>8}", "Input/s")),
        column(Order::Io, format!("{:>8}", "Output/s")),
        ansi_normal()
    );
}

fn display(args: &Args, groups: &Groups) {
    if !terminal_is_dumb() {
        print!("{ANSI_HOME_CLEAR}");
    }
    let shown = groups.values().filter(|g| {
        g.n_tasks.is_some() || g.cpu_fraction.is_some() || g.memory.is_some() || g.io_bps.is_some()
    });
    let array = sort_groups(args, shown);

    let cpu_time = |g: &Group| maybe_format_timespan(args, g.cpu_usage / NSEC_PER_USEC);
    let cpu_columns = match args.cpu_type {
        CpuType::Time => array.iter().map(|g| cpu_time(g).len()).max().unwrap_or(0),
        CpuType::Percentage => cpus_online()
            .map_or(0, |n| n.to_string().len() + "00.0".len())
            .max(6),
    };
    let path_columns = if on_tty() {
        let path_columns = (columns() as usize)
            .saturating_sub(36 + cpu_columns)
            .max(10);
        print_header(args, path_columns, cpu_columns);
        path_columns
    } else {
        // Less than 3 is too short to be ellipsized.
        array.iter().map(|g| g.path.len()).max().unwrap_or(0).max(3)
    };

    let rows = lines().max(10) as usize;
    for (j, g) in array.iter().enumerate() {
        if on_tty() && j + 6 > rows {
            break;
        }
        let path = empty_to_root(Some(&g.path));
        let ellipsized = ellipsize(path, path_columns, 33).unwrap_or_else(|| path.into());
        // Like printf(), which counts bytes and not characters.
        let padding = path_columns.saturating_sub(ellipsized.len());
        let n_tasks = g.n_tasks.map_or_else(|| "-".into(), |n| n.to_string());
        let cpu = match args.cpu_type {
            CpuType::Time => cpu_time(g),
            CpuType::Percentage => g
                .cpu_fraction
                .map_or_else(|| "-".into(), |f| format!("{:.1}", f * 100.0)),
        };
        println!(
            "{ellipsized}{:padding$} {n_tasks:>7} {cpu:>cpu_columns$} {:>8} {:>8} {:>8}",
            "",
            maybe_format_bytes(args, g.memory),
            maybe_format_bytes(args, g.io_bps.map(|(input, _)| input)),
            maybe_format_bytes(args, g.io_bps.map(|(_, output)| output)),
        );
    }
}

fn counting_what(count: PidsCount) -> &'static str {
    match count {
        PidsCount::Pids => "tasks",
        PidsCount::AllProcesses => "all processes (incl. kernel)",
        PidsCount::UserspaceProcesses => "userspace processes (excl. kernel)",
    }
}

fn show_message(message: &str, seconds: u64) {
    print!("{message}");
    let _ = stdout().flush();
    std::thread::sleep(Duration::from_secs(seconds));
}

fn toggle_count(args: &mut Args, count: PidsCount) {
    args.count = if args.count == count {
        PidsCount::Pids
    } else {
        count
    };
    show_message(&format!("\nCounting: {}.", counting_what(args.count)), 1);
}

fn show_keys() {
    let key = |k: &str| format!("<{}{k}{}>", ansi_highlight(), ansi_normal());
    show_message(
        &format!(
            "\t{} By path; {} By tasks/procs; {} By CPU; {} By memory; {} By I/O\n\
             \t{} Inc. delay; {} Dec. delay; {} Toggle time; {} Refresh\n\
             \t{} Toggle count userspace processes; {} Toggle count all processes\n\
             \t{} Count processes recursively; {} Quit",
            key("p"),
            key("t"),
            key("c"),
            key("m"),
            key("i"),
            key("+"),
            key("-"),
            key("%"),
            key("SPACE"),
            key("P"),
            key("k"),
            key("r"),
            key("q"),
        ),
        3,
    );
}

fn main_loop(args: &mut Args, root: &str) -> Result {
    let mut last = Groups::new();
    let mut iteration = 0u32;
    let mut last_refresh = 0;
    let mut immediate_refresh = false;

    loop {
        let t = now(libc::CLOCK_MONOTONIC);
        if t >= usec_add(last_refresh, args.delay) || immediate_refresh {
            let mut current = Groups::new();
            refresh(args, root, &mut current, &mut last, iteration, 0)
                .map_err(|e| log_error_errno!(e, "Failed to refresh"))?;
            iteration = iteration.wrapping_add(1);
            last = current;
            last_refresh = t;
            immediate_refresh = false;
        }

        display(args, &last);

        if args.iterations.is_some_and(|n| n > 0 && iteration >= n) {
            return Ok(());
        }
        if !on_tty() {
            // Separates the iterations.
            println!();
        }
        let _ = stdout().flush();

        let timeout = usec_add(usec_sub_unsigned(last_refresh, t), args.delay);
        let key = if args.batch {
            let _ = usleep_safe(timeout);
            None
        } else {
            match read_one_char(&mut stdin().lock(), timeout, false) {
                Ok((key, _)) => Some(key),
                Err(Errno::ETIMEDOUT) => continue,
                Err(e) => return Err(log_error_errno!(e, "Couldn't read key")),
            }
        };
        if on_tty() {
            // Covers the key.
            print!("\r \r");
            let _ = stdout().flush();
        }
        let Some(key) = key else { continue };

        match key {
            b' ' => immediate_refresh = true,
            b'q' => return Ok(()),
            b'p' => args.order = Order::Path,
            b't' => args.order = Order::Tasks,
            b'c' => args.order = Order::Cpu,
            b'm' => args.order = Order::Memory,
            b'i' => args.order = Order::Io,
            b'%' => {
                args.cpu_type = if args.cpu_type == CpuType::Time {
                    CpuType::Percentage
                } else {
                    CpuType::Time
                };
            }
            b'k' => toggle_count(args, PidsCount::AllProcesses),
            b'P' => toggle_count(args, PidsCount::UserspaceProcesses),
            b'r' if args.count == PidsCount::Pids => show_message(
                "\n\x07Cannot toggle recursive counting, not available in task counting mode.",
                1,
            ),
            b'r' => {
                args.recursive = !args.recursive;
                let yes_no = if args.recursive { "yes" } else { "no" };
                show_message(&format!("\nRecursive process counting: {yes_no}"), 1);
            }
            b'+' => {
                let step = if args.delay < USEC_PER_SEC {
                    USEC_PER_MSEC * 250
                } else {
                    USEC_PER_SEC
                };
                args.delay = usec_add(args.delay, step);
                show_message(
                    &format!("\nIncreased delay to {}.", format_timespan(args.delay, 0)),
                    1,
                );
            }
            b'-' => {
                args.delay = if args.delay <= USEC_PER_MSEC * 500 {
                    USEC_PER_MSEC * 250
                } else if args.delay < USEC_PER_MSEC * 1250 {
                    usec_sub_unsigned(args.delay, USEC_PER_MSEC * 250)
                } else {
                    usec_sub_unsigned(args.delay, USEC_PER_SEC)
                };
                show_message(
                    &format!("\nDecreased delay to {}.", format_timespan(args.delay, 0)),
                    1,
                );
            }
            b'?' | b'h' => show_keys(),
            b'!'..=b'\x7f' => {
                show_message(&format!("\nUnknown key '{}'. Ignoring.", key as char), 1)
            }
            _ => show_message(&format!("\nUnknown key '\\x{key:x}'. Ignoring."), 1),
        }
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let mask = cg_mask_supported()
        .map_err(|e| log_error_errno!(e, "Failed to determine supported controllers"))?;
    let possible_count = if mask.contains(CGroupMask::PIDS) {
        PidsCount::Pids
    } else {
        PidsCount::AllProcesses
    };
    args.count = args.count.min(possible_count);

    if args.recursive_unset && args.count == PidsCount::Pids {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Non-recursive counting is only supported when counting processes, not tasks. Use -P or -k."
        ));
    }

    let prefix = args.root.as_deref().map(|r| r.trim_start_matches('/'));
    let root = show_cgroup_get_path_and_warn(args.machine.as_deref(), prefix)
        .map_err(|e| log_error_errno!(e, "Failed to get root control group path"))?;
    log_debug!("CGroup path: {root}");

    // SAFETY: the handler only stores to atomics.
    let _ = unsafe {
        signal(
            Signal::SIGWINCH,
            SigHandler::Handler(columns_lines_cache_reset),
        )
    };

    if args.iterations.is_none() && !on_tty() {
        args.iterations = Some(1);
    }
    main_loop(&mut args, &root).map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(argv: &[&str]) -> Args {
        let argv = [&["systemd-cgtop"], argv].concat();
        parse_argv(argv.iter().map(Into::into).collect())
            .unwrap()
            .unwrap()
    }

    fn sorted(args: &Args, memory: &[(&str, Option<u64>)]) -> Vec<String> {
        let groups: Vec<Group> = memory
            .iter()
            .map(|(path, memory)| Group {
                path: (*path).into(),
                memory: *memory,
                n_tasks: *memory,
                ..Default::default()
            })
            .collect();
        let sorted = sort_groups(args, groups.iter());
        sorted.iter().map(|g| g.path.clone()).collect()
    }

    #[test]
    fn parents_come_before_their_children() {
        let groups = [
            ("/b", Some(5)),
            ("/a/x", Some(1)),
            ("/a", Some(3)),
            ("/c", None),
            ("", Some(9)),
            ("/a/w", Some(1)),
        ];
        assert_eq!(
            sorted(&args(&["-m"]), &groups),
            ["", "/b", "/a", "/a/w", "/a/x", "/c"]
        );
        assert_eq!(
            sorted(&args(&["-p"]), &groups),
            ["", "/a", "/a/w", "/a/x", "/b", "/c"]
        );
    }

    /// A parent may have fewer tasks when they are not summed up.
    #[test]
    fn tasks_that_are_not_summed_up_order_by_number() {
        let groups = [("", Some(1)), ("/a", Some(2)), ("/a/x", Some(7))];
        let by_number = args(&["-t", "-P", "--recursive=no"]);
        assert_eq!(sorted(&by_number, &groups), ["/a/x", "/a", ""]);
        assert_eq!(sorted(&args(&["-t"]), &groups), ["", "/a", "/a/x"]);
    }

    #[test]
    fn sorting_survives_children_with_more_than_their_parents() {
        let paths: Vec<String> = (0..200)
            .map(|i: u64| match i % 3 {
                0 => format!("/{}", i / 3),
                1 => format!("/{}/x", i / 3),
                _ => format!("/{}/x/y", i / 3),
            })
            .collect();
        let value = |i: usize| Some((i as u64).wrapping_mul(2_654_435_761) % 97);
        let groups: Vec<_> = paths
            .iter()
            .enumerate()
            .map(|(i, p)| (p.as_str(), value(i)))
            .collect();
        let mut all = sorted(&args(&["-m"]), &groups);
        all.sort();
        let mut expected = paths.clone();
        expected.sort();
        assert_eq!(all, expected);
    }
}
